//! Shared subscription login files: `/data/fleet-subscriptions/<subscription>/auth.json`.
//!
//! `GET /v1/login-files` reports, per subscription directory, when the file was last modified (the
//! CLI rewrites it on login/refresh) and whether its OAuth access token has expired without being
//! refreshed. The portal shows an expired login instead of letting tasks fail silently.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::Json;
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use base64::Engine;
use serde::Serialize;
use serde_json::{Value, json};
use std::sync::Arc;

use crate::AgentState;

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct LoginFileInfo {
    pub subscription: String,
    pub present: bool,
    /// Unix seconds (mtime of auth.json).
    pub modified_at: Option<f64>,
    /// Unix seconds of the OAuth access token expiry, when it says so.
    pub expires_at: Option<f64>,
    pub expired: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

fn expiry_secs(v: &Value) -> Option<f64> {
    let n = v.as_f64()?;
    Some(if n > 1e12 { n / 1000.0 } else { n })
}

/// `exp` of a JWT access token (base64url payload), seconds.
fn jwt_exp(token: &str) -> Option<f64> {
    let payload = token.split('.').nth(1)?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload)
        .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(payload))
        .ok()?;
    let doc: Value = serde_json::from_slice(&bytes).ok()?;
    doc.get("exp").and_then(Value::as_f64)
}

/// A login entry whose short-lived access token the CLI re-mints on its own, so an expired
/// `expires` says nothing about the login: Pi's and Oh My Pi's GitHub Copilot entry (github.com
/// and GHE.com alike) keeps the non-rotating GitHub OAuth token in `refresh` and exchanges it for
/// a ~30 min Copilot token (`access`) whenever that has run out.
fn renews_itself(key: &str, entry: &Value) -> bool {
    key == "github-copilot"
        && entry
            .get("refresh")
            .and_then(Value::as_str)
            .is_some_and(|r| !r.is_empty())
}

fn collect_expiries(v: &Value, out: &mut Vec<f64>) {
    match v {
        Value::Object(map) => {
            for key in ["expires", "expiresAt", "expires_at"] {
                if let Some(e) = map.get(key).and_then(expiry_secs) {
                    out.push(e);
                }
            }
            for key in ["access_token", "accessToken"] {
                if let Some(e) = map.get(key).and_then(Value::as_str).and_then(jwt_exp) {
                    out.push(e);
                }
            }
            for (key, child) in map {
                if !renews_itself(key, child) {
                    collect_expiries(child, out);
                }
            }
        }
        Value::Array(items) => {
            for child in items {
                collect_expiries(child, out);
            }
        }
        _ => {}
    }
}

/// Last refresh time and expired state of a login file's JSON content.
pub fn inspect(now: f64, content: &str) -> Result<(Option<f64>, bool), String> {
    let doc: Value = serde_json::from_str(content).map_err(|e| e.to_string())?;
    let mut exps = vec![];
    collect_expiries(&doc, &mut exps);
    if exps.is_empty() {
        return Ok((None, false));
    }
    let exp = exps
        .iter()
        .filter(|e| **e > now)
        .copied()
        .reduce(f64::min)
        .or_else(|| exps.iter().copied().reduce(f64::max));
    Ok((exp, exps.iter().all(|e| *e <= now)))
}

fn modified_secs(meta: &std::fs::Metadata) -> Option<f64> {
    meta.modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|d| d.as_secs_f64())
}

pub async fn list_login_files(st: &Arc<AgentState>) -> Vec<LoginFileInfo> {
    let dir = st.subscriptions_dir.clone();
    match tokio::task::spawn_blocking(move || scan(&dir)).await {
        Ok(logins) => logins,
        Err(e) => {
            tracing::warn!(error = %e, "login-file scan worker failed");
            vec![]
        }
    }
}

pub fn scan(dir: &Path) -> Vec<LoginFileInfo> {
    let mut out = vec![];
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) => {
            tracing::warn!(path = %dir.display(), error = %e, "reading subscription login directory failed");
            return out;
        }
    };
    for entry in entries.flatten() {
        if !entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            continue;
        }
        let subscription = entry.file_name().to_string_lossy().into_owned();
        let path = entry.path().join("auth.json");
        let mut info = LoginFileInfo {
            subscription,
            present: false,
            modified_at: None,
            expires_at: None,
            expired: false,
            error: None,
        };
        match std::fs::metadata(&path) {
            Ok(meta) if meta.is_file() => {
                info.present = true;
                info.modified_at = modified_secs(&meta);
                match std::fs::read_to_string(&path) {
                    Ok(text) => match inspect(
                        SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .map(|d| d.as_secs_f64())
                            .unwrap_or_default(),
                        &text,
                    ) {
                        Ok((exp, expired)) => {
                            info.expires_at = exp;
                            info.expired = expired;
                        }
                        Err(e) => {
                            tracing::warn!(subscription = %info.subscription, path = %path.display(), error = %e, "login file is not valid JSON");
                            info.error = Some(format!("not JSON: {e}"));
                        }
                    },
                    Err(e) => {
                        tracing::warn!(subscription = %info.subscription, path = %path.display(), error = %e, "reading login file failed");
                        info.error = Some(e.to_string());
                    }
                }
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                tracing::warn!(subscription = %info.subscription, path = %path.display(), error = %e, "reading login file metadata failed");
                info.error = Some(e.to_string());
            }
        }
        out.push(info);
    }
    out.sort_by(|a, b| a.subscription.cmp(&b.subscription));
    out
}

pub async fn login_files(State(st): State<Arc<AgentState>>) -> Response {
    Json(json!({ "logins": list_login_files(&st).await })).into_response()
}

/// Safe subscription directory name: `{cli}_{name}` (`claude_max`), lowercase letters, digits,
/// `-` and `_`.
pub fn valid_subscription(name: &str) -> bool {
    (1..=63).contains(&name.len())
        && name.starts_with(|c: char| c.is_ascii_lowercase())
        && !name.ends_with('-')
        && !name.ends_with('_')
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

pub fn shared_login_path(dir: &Path, sub: &str) -> Option<PathBuf> {
    valid_subscription(sub).then(|| dir.join(sub).join("auth.json"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inspects_oauth_files() {
        let pi = r#"{"anthropic":{"type":"oauth","access":"a","refresh":"r","expires":2000000}}"#;
        assert_eq!(inspect(1000.0, pi), Ok((Some(2_000_000.0), false)));
        assert_eq!(inspect(3_000_000.0, pi), Ok((Some(2_000_000.0), true)));
        // API keys only: nothing to expire
        assert_eq!(
            inspect(1000.0, r#"{"x":{"type":"api_key","key":"k"}}"#),
            Ok((None, false))
        );
        // Codex-style JWT access token inside tokens, exp in the payload
        let payload =
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(br#"{"exp":4000000}"#);
        let codex =
            json!({"tokens": {"access_token": format!("h.{payload}.s"), "refresh_token": "r"}})
                .to_string();
        assert_eq!(inspect(1000.0, &codex), Ok((Some(4_000_000.0), false)));
        assert_eq!(inspect(5_000_000.0, &codex), Ok((Some(4_000_000.0), true)));
        assert!(inspect(0.0, "not json").is_err());
        // GitHub Copilot (here GHE.com): the Copilot token expires every ~30 min and Pi mints a
        // new one from the GitHub token, so an idle login is not expired
        let copilot = r#"{"github-copilot":{"type":"oauth","refresh":"ghu_x","access":"tid=1;exp=1","expires":2000000,"enterpriseUrl":"acme.ghe.com"}}"#;
        assert_eq!(inspect(3_000_000.0, copilot), Ok((None, false)));
        let both = r#"{"github-copilot":{"type":"oauth","refresh":"ghu_x","access":"t","expires":2000000},
                       "anthropic":{"type":"oauth","access":"a","refresh":"r","expires":2500000}}"#;
        assert_eq!(inspect(3_000_000.0, both), Ok((Some(2_500_000.0), true)));
        // without the GitHub token nothing can renew it
        let broken =
            r#"{"github-copilot":{"type":"oauth","refresh":"","access":"t","expires":2000000}}"#;
        assert_eq!(inspect(3_000_000.0, broken), Ok((Some(2_000_000.0), true)));
    }

    #[test]
    fn scans_subscription_dirs() {
        let dir = std::env::temp_dir().join(format!("fleet-login-files-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("claude_max")).unwrap();
        std::fs::write(
            dir.join("claude_max/auth.json"),
            r#"{"x":{"type":"api_key","key":"k"}}"#,
        )
        .unwrap();
        std::fs::create_dir_all(dir.join("missing")).unwrap();
        let files = scan(&dir);
        assert_eq!(files.len(), 2);
        assert_eq!(files[0].subscription, "claude_max");
        assert!(files[0].present && !files[0].expired);
        assert_eq!(files[1].subscription, "missing");
        assert!(!files[1].present);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
