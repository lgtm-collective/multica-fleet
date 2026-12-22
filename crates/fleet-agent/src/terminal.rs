//! Terminal into the machine: a PTY bridged to a WebSocket.
//!
//! `GET /v1/terminal?mode=shell|login&login=<name>&cols=&rows=` (WebSocket upgrade, token auth).
//! Binary frames carry terminal bytes both ways; text frames from the client are control messages
//! (`{"type":"resize","cols":120,"rows":40}`). The session ends when the program exits, the
//! client closes, or no input arrives for the idle timeout (`FLEET_SHELL_IDLE_TIMEOUT`).
//!
//! fleet-agent runs as `agent`, so the shell does too. Who may open a shell (owner only, shell
//! enabled for the account) is decided by the portal; a login terminal only runs a command from
//! the allow-list, by name and without user arguments (arguments would allow `claude -p ...`).

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Json;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::Instant;

use crate::AgentState;

/// Login command lines of well-known CLIs; other names run the program without arguments.
const BUILTIN_LOGINS: &[(&str, &str)] = &[
    ("claude", "claude setup-token"),
    ("codex", "codex login --device-auth"),
    ("gh", "gh auth login"),
    ("pi", "pi"),
    ("omp", "omp"),
];

/// Parses `FLEET_LOGIN_COMMANDS`: comma-separated `name` or `name=command line`.
pub fn parse_login_commands(list: &str) -> BTreeMap<String, Vec<String>> {
    list.split(',')
        .map(str::trim)
        .filter(|e| !e.is_empty())
        .filter_map(|entry| {
            let (name, line) = match entry.split_once('=') {
                Some((n, l)) => (n.trim(), l.trim().to_string()),
                None => {
                    let line = BUILTIN_LOGINS
                        .iter()
                        .find(|(n, _)| *n == entry)
                        .map_or(entry.to_string(), |(_, l)| l.to_string());
                    (entry, line)
                }
            };
            let argv: Vec<String> = line.split_whitespace().map(String::from).collect();
            (!name.is_empty() && !argv.is_empty()).then(|| (name.to_string(), argv))
        })
        .collect()
}

#[derive(Debug, Default, Deserialize)]
pub struct TerminalQuery {
    /// `shell` (default) or `login`.
    pub mode: Option<String>,
    /// Name from the login allow-list (mode `login`).
    pub login: Option<String>,
    pub cols: Option<u16>,
    pub rows: Option<u16>,
}

/// The program a terminal request runs, or why it is refused.
pub fn resolve(st: &AgentState, q: &TerminalQuery) -> Result<Vec<String>, (StatusCode, String)> {
    match q.mode.as_deref().unwrap_or("shell") {
        "shell" => Ok(st.shell.clone()),
        "login" => {
            let name = q.login.as_deref().unwrap_or_default();
            st.login_commands.get(name).cloned().ok_or_else(|| {
                (
                    StatusCode::FORBIDDEN,
                    format!("login command {name:?} is not allowed"),
                )
            })
        }
        other => Err((StatusCode::BAD_REQUEST, format!("unknown mode {other:?}"))),
    }
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum Control {
    Resize { cols: u16, rows: u16 },
}

pub async fn terminal(
    State(st): State<Arc<AgentState>>,
    Query(q): Query<TerminalQuery>,
    ws: WebSocketUpgrade,
) -> Response {
    let argv = match resolve(&st, &q) {
        Ok(a) => a,
        Err((code, msg)) => return (code, Json(json!({"error": msg}))).into_response(),
    };
    let size = (q.rows.unwrap_or(24), q.cols.unwrap_or(80));
    let label = q.login.clone().unwrap_or_else(|| "shell".into());
    ws.on_upgrade(move |socket| async move {
        tracing::info!(session = %label, "terminal opened");
        let reason = session(&st, socket, &argv, size).await;
        tracing::info!(session = %label, %reason, "terminal closed");
    })
}

async fn session(
    st: &AgentState,
    socket: WebSocket,
    argv: &[String],
    (rows, cols): (u16, u16),
) -> String {
    let (mut tx, mut rx) = socket.split();
    let spawned = (|| {
        let (pty, pts) = pty_process::open()?;
        pty.resize(pty_process::Size::new(rows, cols))?;
        let child = pty_process::Command::new(&argv[0])
            .args(&argv[1..])
            .current_dir(&st.home)
            .env("TERM", "xterm-256color")
            .kill_on_drop(true)
            .spawn(pts)?;
        Ok::<_, pty_process::Error>((pty, child))
    })();
    let (pty, mut child) = match spawned {
        Ok(x) => x,
        Err(e) => {
            let reason = format!("start {:?}: {e}", argv[0]);
            let _ = tx.send(close(1011, &reason)).await;
            return reason;
        }
    };
    let (mut out, mut input) = pty.into_split();
    let mut buf = vec![0u8; 16 * 1024];
    let mut last_input = Instant::now();

    let reason = loop {
        tokio::select! {
            n = out.read(&mut buf) => match n {
                // EIO once the program exited and its output is drained.
                Ok(0) | Err(_) => break "exited".to_string(),
                Ok(n) => {
                    let data = Message::Binary(buf[..n].to_vec().into());
                    if tx.send(data).await.is_err() {
                        break "client gone".to_string();
                    }
                }
            },
            msg = rx.next() => match msg {
                Some(Ok(Message::Binary(b))) => {
                    last_input = Instant::now();
                    if input.write_all(&b).await.is_err() {
                        break "exited".to_string();
                    }
                }
                Some(Ok(Message::Text(t))) => {
                    last_input = Instant::now();
                    if let Ok(Control::Resize { cols, rows }) = serde_json::from_str(&t) {
                        let _ = input.resize(pty_process::Size::new(rows, cols));
                    }
                }
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break "client closed".to_string(),
                Some(Ok(_)) => {}
            },
            _ = tokio::time::sleep_until(last_input + st.idle_timeout) => {
                break "idle timeout".to_string();
            }
        }
    };

    let _ = child.start_kill();
    let code = child.wait().await.ok().and_then(|s| s.code());
    let msg = match (reason.as_str(), code) {
        ("exited", Some(c)) => format!("exit {c}"),
        _ => reason,
    };
    let _ = tx.send(close(1000, &msg)).await;
    // Finish the closing handshake: wait (briefly) for the client's Close and read what it sent
    // meanwhile. Dropping the socket with unread input (e.g. the first resize of a program that
    // exited at once) makes the kernel answer with a TCP reset, and the client loses our Close
    // frame and its reason ("exit 0").
    if !matches!(msg.as_str(), "client closed" | "client gone") {
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while let Some(Ok(m)) = rx.next().await {
                if matches!(m, Message::Close(_)) {
                    break;
                }
            }
        })
        .await;
    }
    msg
}

fn close(code: u16, reason: &str) -> Message {
    // Close reasons are limited to 123 bytes.
    let mut r = reason.to_string();
    while r.len() > 120 {
        r.pop();
    }
    Message::Close(Some(CloseFrame {
        code,
        reason: r.into(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn login_commands_from_names_and_lines() {
        let m = parse_login_commands(" claude, codex ,mytool, x=/bin/echo hello world ,=bad, ");
        assert_eq!(m["claude"], ["claude", "setup-token"]);
        assert_eq!(m["codex"], ["codex", "login", "--device-auth"]);
        assert_eq!(m["mytool"], ["mytool"]);
        assert_eq!(m["x"], ["/bin/echo", "hello", "world"]);
        assert_eq!(m.len(), 4);
    }

    #[test]
    fn resolve_modes() {
        let mut st = AgentState::new("t".into(), "http://d".into(), vec![]);
        st.login_commands = parse_login_commands("gh");
        let q = |mode: Option<&str>, login: Option<&str>| TerminalQuery {
            mode: mode.map(Into::into),
            login: login.map(Into::into),
            ..Default::default()
        };
        assert_eq!(resolve(&st, &q(None, None)).unwrap(), st.shell);
        assert_eq!(
            resolve(&st, &q(Some("login"), Some("gh"))).unwrap(),
            ["gh", "auth", "login"]
        );
        assert_eq!(
            resolve(&st, &q(Some("login"), Some("bash"))).unwrap_err().0,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            resolve(&st, &q(Some("root"), None)).unwrap_err().0,
            StatusCode::BAD_REQUEST
        );
    }
}
