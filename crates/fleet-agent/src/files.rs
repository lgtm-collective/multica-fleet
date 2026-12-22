//! File upload into the home volume, e.g. Codex or Pi `auth.json`.
//!
//! `PUT /v1/files?path=<path relative to the home>` with the raw file as body (at most
//! [`MAX_UPLOAD`]). Parent directories are created (mode 0700); the file is written next to its
//! target and renamed into place, mode 0600, so a CLI never reads half a file.

use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::json;

use crate::AgentState;

/// Login files are small; this also bounds memory per request.
pub const MAX_UPLOAD: usize = 1024 * 1024;

/// A path below the home: relative, only normal components (no `..`, no `.`, not empty).
pub fn safe_relative(path: &str) -> Option<PathBuf> {
    let p = Path::new(path);
    let ok = !path.is_empty()
        && p.components().all(|c| matches!(c, Component::Normal(_)))
        && !path.ends_with('/');
    ok.then(|| p.to_path_buf())
}

#[derive(Deserialize)]
pub struct FileQuery {
    pub path: String,
}

fn error(code: StatusCode, msg: impl Into<String>) -> Response {
    (code, Json(json!({"error": msg.into()}))).into_response()
}

pub async fn put_file(
    State(st): State<Arc<AgentState>>,
    Query(q): Query<FileQuery>,
    body: Bytes,
) -> Response {
    let Some(rel) = safe_relative(&q.path) else {
        return error(
            StatusCode::BAD_REQUEST,
            "path must be relative to the home, without `..`",
        );
    };
    let target = st.home.join(&rel);
    let len = body.len();
    let target_for_log = target.clone();
    let rel_for_log = rel.clone();
    let res = tokio::task::spawn_blocking(move || write_atomic(&target, &body)).await;
    match res {
        Ok(Ok(())) => {
            tracing::info!(path = %rel.display(), bytes = len, "file uploaded");
            (
                StatusCode::CREATED,
                Json(json!({"path": rel, "bytes": len})),
            )
                .into_response()
        }
        Ok(Err(e)) => {
            tracing::warn!(path = %rel_for_log.display(), target = %target_for_log.display(), error = %e, "writing uploaded file failed");
            error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
        }
        Err(e) => {
            tracing::warn!(path = %rel_for_log.display(), error = %e, "file upload worker failed");
            error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
        }
    }
}

/// Login files of the CLIs that log in with a file (HOME-25): after a login terminal ran the CLI's
/// login, the portal copies the file into a subscription. Only these paths can be read.
pub const LOGIN_FILES: &[(&str, &str)] = &[
    ("codex", ".codex/auth.json"),
    ("pi", ".pi/agent/auth.json"),
    ("omp", ".omp/agent/auth.json"),
];

#[derive(Deserialize)]
pub struct LoginFileQuery {
    pub cli: String,
    /// Subscription name: its shared login file on the machine, when it exists, is the current one.
    #[serde(default)]
    pub sub: Option<String>,
}

/// `GET /v1/login-file?cli=<cli>`: `{"path", "content"}` of the CLI's login file in the home;
/// 404 when the CLI has no login file or it does not exist yet.
pub async fn get_login_file(
    State(st): State<Arc<AgentState>>,
    Query(q): Query<LoginFileQuery>,
) -> Response {
    let Some((_, rel)) = LOGIN_FILES.iter().find(|(c, _)| *c == q.cli) else {
        return error(
            StatusCode::NOT_FOUND,
            format!("{} has no login file", q.cli),
        );
    };
    let target = match q
        .sub
        .as_deref()
        .and_then(|s| crate::login_files::shared_login_path(&st.subscriptions_dir, s))
    {
        Some(shared) if tokio::fs::try_exists(&shared).await.unwrap_or(false) => shared,
        _ => st.home.join(rel),
    };
    match tokio::fs::read(&target).await {
        Ok(data) if data.len() <= MAX_UPLOAD => match String::from_utf8(data) {
            Ok(content) => {
                Json(json!({"path": format!("~/{rel}"), "content": content})).into_response()
            }
            Err(_) => error(
                StatusCode::UNPROCESSABLE_ENTITY,
                format!("~/{rel} is not text"),
            ),
        },
        Ok(_) => error(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("~/{rel} is too large"),
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => error(
            StatusCode::NOT_FOUND,
            format!("~/{rel} does not exist on this machine: log in first"),
        ),
        Err(e) => {
            tracing::warn!(path = %target.display(), error = %e, "reading login file failed");
            error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
        }
    }
}

fn write_atomic(target: &Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let dir = target.parent().unwrap_or(Path::new("."));
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    let name = target
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    // unique per upload: two concurrent uploads of one path must not share (and truncate) a file
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = dir.join(format!(".{name}.fleet-upload-{}-{seq}", std::process::id()));
    let res = (|| {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
        std::fs::rename(&tmp, target)
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_paths_below_home() {
        assert_eq!(
            safe_relative(".codex/auth.json"),
            Some(PathBuf::from(".codex/auth.json"))
        );
        assert_eq!(safe_relative("a"), Some(PathBuf::from("a")));
        for bad in ["", "/etc/passwd", "../x", "a/../../x", "./a", "a/"] {
            assert_eq!(safe_relative(bad), None, "{bad}");
        }
    }
}
