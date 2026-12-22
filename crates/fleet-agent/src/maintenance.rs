//! Disk maintenance for the portal's machine page: workspace data, Docker prune, Nix GC.
//!
//! | Route | Purpose |
//! |---|---|
//! | `GET /v1/workspaces` | workspaces and task directories with size and in-use state |
//! | `POST /v1/workspaces/delete` | delete idle workspaces / task directories (`{"items":[{dir,task?,confirm}]}`) |
//! | `POST /v1/maintenance` | `{"action":"docker-prune"\|"nix-gc", ...}`: run the cleanup, return its output |
//!
//! Listing and deleting go through [`crate::workspaces`] (never deletes anything that is or looks
//! in use). Docker and Nix commands are built here from a closed set of actions and validated
//! numbers; no part of the request becomes a shell word.

use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{AgentState, workspaces};

/// Deleting a big workspace can take a while.
const DELETE_TIMEOUT: Duration = Duration::from_secs(300);
const LIST_TIMEOUT: Duration = Duration::from_secs(150);
const MAINTENANCE_TIMEOUT: Duration = Duration::from_secs(900);

#[derive(Debug, Deserialize, PartialEq)]
#[serde(tag = "action", rename_all = "kebab-case")]
pub enum Maintenance {
    /// `docker system prune -f [-a] [--volumes] --filter until=<hours>h`
    DockerPrune {
        #[serde(default)]
        older_than_hours: u32,
        /// Also remove unused (not only dangling) images.
        #[serde(default)]
        all_images: bool,
        #[serde(default)]
        volumes: bool,
    },
    /// `nix-collect-garbage [--delete-older-than <days>d]`
    NixGc {
        #[serde(default)]
        older_than_days: u32,
    },
}

impl Maintenance {
    /// Program and arguments. Numbers only, so nothing from the request is interpreted by a shell.
    pub fn command(&self) -> (&'static str, Vec<String>) {
        match self {
            Maintenance::DockerPrune {
                older_than_hours,
                all_images,
                volumes,
            } => {
                let mut a = vec!["system".to_string(), "prune".into(), "-f".into()];
                if *all_images {
                    a.push("-a".into());
                }
                if *volumes {
                    a.push("--volumes".into());
                }
                if *older_than_hours > 0 {
                    a.push("--filter".into());
                    a.push(format!("until={older_than_hours}h"));
                }
                ("docker", a)
            }
            Maintenance::NixGc { older_than_days } => {
                let mut a = vec![];
                if *older_than_days > 0 {
                    a.push("--delete-older-than".into());
                    a.push(format!("{older_than_days}d"));
                }
                ("nix-collect-garbage", a)
            }
        }
    }
}

fn err(code: StatusCode, msg: impl ToString) -> Response {
    (code, Json(json!({"error": msg.to_string()}))).into_response()
}

/// What the scan asks outside the file system: workspace names and the daemon's state.
async fn context(st: &AgentState) -> workspaces::Context {
    workspaces::Context {
        names: st.workspace_names.get(&st.workspaces).await,
        daemon: workspaces::daemon_status(&st.http, &st.daemon_url).await,
    }
}

/// Runs a scan or deletion off the async workers, one at a time, within `timeout`.
async fn blocking<T: Send + 'static>(
    st: &Arc<AgentState>,
    timeout: Duration,
    f: impl FnOnce(&workspaces::Config) -> T + Send + 'static,
) -> Result<T, Response> {
    let _one = st.workspace_lock.lock().await;
    let cfg = st.workspaces.clone();
    match tokio::time::timeout(timeout, tokio::task::spawn_blocking(move || f(&cfg))).await {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(e)) => {
            tracing::warn!(error = %e, "workspace worker failed");
            Err(err(StatusCode::INTERNAL_SERVER_ERROR, e))
        }
        Err(_) => {
            tracing::warn!(
                timeout_secs = timeout.as_secs(),
                "workspace operation timed out"
            );
            Err(err(
                StatusCode::GATEWAY_TIMEOUT,
                format!("timed out after {}s", timeout.as_secs()),
            ))
        }
    }
}

pub async fn list(State(st): State<Arc<AgentState>>) -> Response {
    let ctx = context(&st).await;
    match blocking(&st, LIST_TIMEOUT, move |cfg| {
        workspaces::snapshot(cfg, &ctx)
    })
    .await
    {
        Ok(v) => Json(v).into_response(),
        Err(r) => r,
    }
}

pub async fn delete(State(st): State<Arc<AgentState>>, Json(body): Json<Value>) -> Response {
    let ctx = context(&st).await;
    match blocking(&st, DELETE_TIMEOUT, move |cfg| {
        workspaces::delete_many(cfg, &ctx, &body)
    })
    .await
    {
        Ok(Ok(v)) => Json(v).into_response(),
        Ok(Err(e)) => {
            let status = StatusCode::from_u16(e.status).unwrap_or(StatusCode::BAD_REQUEST);
            if status.is_server_error() {
                tracing::warn!(%status, error = %e.message, "workspace deletion failed");
            } else {
                tracing::debug!(%status, error = %e.message, "workspace deletion refused");
            }
            (
                status,
                Json(json!({"error": e.message, "deleted": [], "failed": [], "skipped": []})),
            )
                .into_response()
        }
        Err(r) => r,
    }
}

/// Last lines of command output (docker prune prints one line per removed object).
fn tail(text: &[u8], lines: usize) -> String {
    let s = String::from_utf8_lossy(text);
    let all: Vec<&str> = s.lines().collect();
    all[all.len().saturating_sub(lines)..].join("\n")
}

pub async fn maintenance(State(st): State<Arc<AgentState>>, Json(body): Json<Value>) -> Response {
    let action = match serde_json::from_value::<Maintenance>(body) {
        Ok(action) => action,
        Err(e) => {
            tracing::debug!(error = %e, "invalid maintenance request");
            return err(StatusCode::BAD_REQUEST, "unknown or invalid action");
        }
    };
    let (program, args) = match &st.maintenance_programs {
        Some(dir) => {
            let (p, a) = action.command();
            (dir.join(p).to_string_lossy().into_owned(), a)
        }
        None => {
            let (p, a) = action.command();
            (p.to_string(), a)
        }
    };
    let run = tokio::process::Command::new(&program)
        .args(&args)
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output();
    match tokio::time::timeout(MAINTENANCE_TIMEOUT, run).await {
        Ok(Ok(o)) => {
            let ok = o.status.success();
            let error = tail(&o.stderr, 20);
            if ok {
                tracing::info!(%program, ?args, "maintenance run");
            } else {
                tracing::warn!(%program, ?args, status = %o.status, error = %error, "maintenance run failed");
            }
            Json(json!({
                "ok": ok,
                "command": format!("{program} {}", args.join(" ")).trim().to_string(),
                "output": tail(&o.stdout, 40),
                "error": error,
            }))
            .into_response()
        }
        Ok(Err(e)) => {
            tracing::warn!(%program, error = %e, "maintenance command failed to start");
            err(StatusCode::BAD_GATEWAY, format!("{program}: {e}"))
        }
        Err(_) => {
            tracing::warn!(%program, "maintenance command timed out");
            err(StatusCode::GATEWAY_TIMEOUT, "timed out")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_builds_commands() {
        let m: Maintenance = serde_json::from_value(
            json!({"action": "docker-prune", "older_than_hours": 72, "all_images": true}),
        )
        .unwrap();
        assert_eq!(
            m.command(),
            (
                "docker",
                ["system", "prune", "-f", "-a", "--filter", "until=72h"]
                    .map(String::from)
                    .to_vec()
            )
        );
        let m: Maintenance =
            serde_json::from_value(json!({"action": "nix-gc", "older_than_days": 14})).unwrap();
        assert_eq!(
            m.command(),
            (
                "nix-collect-garbage",
                ["--delete-older-than", "14d"].map(String::from).to_vec()
            )
        );
        assert!(serde_json::from_value::<Maintenance>(json!({"action": "rm"})).is_err());
        assert!(
            serde_json::from_value::<Maintenance>(
                json!({"action": "nix-gc", "older_than_days": "x; id"})
            )
            .is_err()
        );
    }
}
