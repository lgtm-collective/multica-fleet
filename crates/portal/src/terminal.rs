//! Terminal: xterm.js in the browser, WebSocket proxied to the machine's
//! fleet-agent, which runs a shell or an allowed login command as `agent` in a PTY.
//!
//! Who may open what is decided here (fleet-agent trusts its token holder):
//! - shell: the machine's owner, if the account's shell setting (or the installation default for
//!   users / admins) allows it;
//! - login: any owner, command name from `FLEET_LOGIN_COMMANDS`.

use std::time::Instant;

use askama::Template;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use futures_util::{SinkExt, StreamExt};
use kube::ResourceExt;
use serde::Deserialize;
use tokio_tungstenite::tungstenite;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

use api::{Account, Config};

use crate::audit::Audit;
use crate::session::{Session, User};
use crate::{AppError, AppState, page};

/// Shell for this user on this account's machines?
pub fn shell_allowed(account: &Account, user: &Session, cfg: &Config) -> bool {
    account
        .spec
        .shell
        .as_ref()
        .and_then(|s| s.enabled)
        .unwrap_or(if user.admin {
            cfg.shell_admins
        } else {
            cfg.shell_users
        })
}

/// Login names offered (`name` or `name=command`; only the name is shown and sent).
pub fn login_names(cfg: &Config) -> Vec<String> {
    cfg.login_commands
        .iter()
        .map(|l| l.split('=').next().unwrap_or_default().trim().to_string())
        .filter(|n| !n.is_empty())
        .collect()
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct TermQuery {
    #[serde(default)]
    pub mode: String,
    #[serde(default)]
    pub login: Option<String>,
    #[serde(default)]
    pub cols: Option<u16>,
    #[serde(default)]
    pub rows: Option<u16>,
}

/// What the request asks for, if permitted: `Ok(label)` (`shell` or the login name).
pub fn permit(
    q: &TermQuery,
    account: &Account,
    user: &Session,
    cfg: &Config,
) -> Result<String, &'static str> {
    match q.mode.as_str() {
        "shell" if shell_allowed(account, user, cfg) => Ok("shell".into()),
        "shell" => Err("Shells are not enabled for your account."),
        "login" => match &q.login {
            Some(l) if login_names(cfg).contains(l) => Ok(l.clone()),
            _ => Err("Unknown login command."),
        },
        _ => Err("Unknown terminal mode."),
    }
}

#[derive(Template)]
#[template(path = "terminal.html")]
struct TermPage {
    csrf: Option<String>,
    user: Session,
    machine_usage: Option<crate::machines::NavUsage>,
    machine: String,
    label: String,
    ws_path: String,
    /// Set when the machine's pod is not running: the phase, shown instead of the terminal.
    not_running: Option<String>,
}

/// A terminal needs the machine's pod: `None` when it runs (online, waiting for an update,
/// draining), otherwise the phase to report.
pub fn not_running(m: &api::Machine) -> Option<String> {
    use api::MachinePhase::*;
    let phase = m.status.as_ref().map(|s| s.phase).unwrap_or_default();
    match phase {
        Online | UpdatePending | Draining => None,
        p => Some(format!("{p:?}")),
    }
}

/// Same as for the browser: the WebSocket must come from the portal's own pages.
fn origin_ok(headers: &HeaderMap, cfg: &Config) -> bool {
    match (&cfg.portal_url, headers.get(header::ORIGIN)) {
        (Some(url), Some(o)) => o.to_str().is_ok_and(|o| o == url),
        (None, _) => true, // development without FLEET_PORTAL_URL
        (Some(_), None) => false,
    }
}

async fn owner_and_machine(
    st: &AppState,
    user: &Session,
    name: &str,
) -> Result<(Account, String, api::Machine), AppError> {
    let a =
        st.0.account_of(user)
            .await?
            .ok_or_else(|| AppError(StatusCode::FORBIDDEN, "no account".into()))?;
    let ns = api::account_namespace(&a.name_any());
    let m = kube::Api::<api::Machine>::namespaced(st.0.kube.clone(), &ns)
        .get_opt(name)
        .await
        .map_err(AppError::kube)?
        .ok_or_else(|| AppError(StatusCode::NOT_FOUND, "no such machine".into()))?;
    Ok((a, ns, m))
}

pub async fn page_handler(
    State(st): State<AppState>,
    User(user): User,
    Path(name): Path<String>,
    Query(q): Query<TermQuery>,
) -> Result<Response, AppError> {
    let (a, _, m) = owner_and_machine(&st, &user, &name).await?;
    let label = permit(&q, &a, &user, &st.0.config)
        .map_err(|m| AppError(StatusCode::FORBIDDEN, m.into()))?;
    let mut ws_path = format!("/machines/{name}/terminal/ws?mode={}", q.mode);
    if q.mode == "login" {
        ws_path.push_str(&format!("&login={label}"));
    }
    let machine_usage = Some(crate::machines::usage_for(&st, &a).await?);
    let not_running = not_running(&m);
    let status = if not_running.is_some() {
        StatusCode::CONFLICT
    } else {
        StatusCode::OK
    };
    let mut r = (
        status,
        page(TermPage {
            csrf: Some(user.csrf.clone()),
            user,
            machine_usage,
            machine: name,
            label,
            ws_path,
            not_running,
        })?,
    )
        .into_response();
    // xterm.js adds <style> elements at runtime
    r.headers_mut().insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(
            "default-src 'self'; connect-src 'self'; img-src 'self' data:; style-src 'self' 'unsafe-inline'; \
             object-src 'none'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'",
        ),
    );
    Ok(r)
}

type Upstream =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

pub async fn ws_handler(
    State(st): State<AppState>,
    User(user): User,
    Path(name): Path<String>,
    Query(q): Query<TermQuery>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Result<Response, AppError> {
    if !origin_ok(&headers, &st.0.config) {
        return Err(AppError(StatusCode::FORBIDDEN, "bad origin".into()));
    }
    let (a, ns, m) = owner_and_machine(&st, &user, &name).await?;
    let label = permit(&q, &a, &user, &st.0.config)
        .map_err(|m| AppError(StatusCode::FORBIDDEN, m.into()))?;
    if let Some(phase) = not_running(&m) {
        return Err(AppError(
            StatusCode::CONFLICT,
            format!("Machine {name} is not running ({phase})."),
        ));
    }

    let (base, token) = st.0.agent(&ns, &name);
    let mut params = vec![("mode", q.mode.clone())];
    if q.mode == "login" {
        params.push(("login", label.clone()));
    }
    params.push(("cols", q.cols.unwrap_or(80).to_string()));
    params.push(("rows", q.rows.unwrap_or(24).to_string()));
    let url = reqwest::Url::parse_with_params(
        &format!("{}/v1/terminal", base.replacen("http", "ws", 1)),
        &params,
    )
    .map_err(|e| {
        tracing::warn!(machine = %name, %ns, error = %e, "building terminal URL failed");
        AppError(StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
    })?;
    let mut req = url.as_str().into_client_request().map_err(|e| {
        tracing::warn!(machine = %name, %ns, error = %e, "building terminal request failed");
        AppError(StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
    })?;
    req.headers_mut().insert(
        header::AUTHORIZATION,
        HeaderValue::from_str(&format!("Bearer {token}")).expect("hex token"),
    );
    let connecting = Instant::now();
    let connected = tokio_tungstenite::connect_async(req).await;
    let code = match &connected {
        Ok((_, r)) => r.status().as_str().to_string(),
        Err(tungstenite::Error::Http(r)) => r.status().as_str().to_string(),
        Err(_) => "unreachable".into(),
    };
    crate::metrics::get().agent_request("GET", "/v1/terminal", &code, connecting.elapsed());
    let (upstream, _) = connected.map_err(|e| {
        tracing::warn!(machine = %name, %ns, error = %e, "terminal: fleet-agent not reachable");
        AppError(
            StatusCode::BAD_GATEWAY,
            "The machine is not reachable.".into(),
        )
    })?;

    let target = format!("{ns}/{name}");
    st.0.audit
        .record(Audit::event(&user, "terminal.open", &target, &label))
        .await;
    Ok(ws.on_upgrade(move |socket| async move {
        let started = Instant::now();
        let open = crate::metrics::get().terminal_opened();
        pump(socket, upstream).await;
        drop(open);
        st.0.audit
            .record(Audit::event(
                &user,
                "terminal.close",
                &target,
                format!("{label}, {} s", started.elapsed().as_secs()),
            ))
            .await;
    }))
}

/// Copies frames both ways until one side closes; the agent's close reason (idle timeout,
/// program exited) reaches the browser.
async fn pump(client: WebSocket, upstream: Upstream) {
    let (mut c_tx, mut c_rx) = client.split();
    let (mut u_tx, mut u_rx) = upstream.split();
    let to_agent = async {
        while let Some(Ok(m)) = c_rx.next().await {
            let m = match m {
                Message::Binary(b) => tungstenite::Message::Binary(b),
                Message::Text(t) => tungstenite::Message::Text(t.as_str().into()),
                Message::Close(_) => break,
                _ => continue,
            };
            if u_tx.send(m).await.is_err() {
                break;
            }
        }
        let _ = u_tx.close().await;
    };
    let to_browser = async {
        while let Some(Ok(m)) = u_rx.next().await {
            let m = match m {
                tungstenite::Message::Binary(b) => Message::Binary(b),
                tungstenite::Message::Text(t) => Message::Text(t.as_str().into()),
                tungstenite::Message::Close(f) => {
                    let _ = c_tx
                        .send(Message::Close(f.map(|f| CloseFrame {
                            code: f.code.into(),
                            reason: f.reason.as_str().into(),
                        })))
                        .await;
                    return;
                }
                _ => continue,
            };
            if c_tx.send(m).await.is_err() {
                return;
            }
        }
        let _ = c_tx.close().await;
    };
    tokio::select! {
        _ = to_agent => {}
        _ = to_browser => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use api::account::ShellSettings;
    use std::time::Duration;

    fn cfg(vars: &[(&str, &str)]) -> Config {
        let mut v = vec![("FLEET_MULTICA_SERVER_URL", "http://m")];
        v.extend_from_slice(vars);
        Config::from_vars(v).unwrap()
    }

    fn user(admin: bool) -> Session {
        Session::new("p", "s", "e", "n", admin, Duration::from_secs(60))
    }

    #[test]
    fn shell_defaults_and_override() {
        let mut a = Account::new("a", Default::default());
        let c = cfg(&[]);
        assert!(!shell_allowed(&a, &user(false), &c));
        assert!(shell_allowed(&a, &user(true), &c));
        a.spec.shell = Some(ShellSettings {
            enabled: Some(true),
        });
        assert!(shell_allowed(&a, &user(false), &c));
        a.spec.shell = Some(ShellSettings {
            enabled: Some(false),
        });
        assert!(!shell_allowed(&a, &user(true), &c));
        let c = cfg(&[("FLEET_SHELL_USERS", "true")]);
        a.spec.shell = None;
        assert!(shell_allowed(&a, &user(false), &c));
    }

    #[test]
    fn permits() {
        let a = Account::new("a", Default::default());
        let c = cfg(&[(
            "FLEET_LOGIN_COMMANDS",
            "claude, pi, mytool=mytool auth login",
        )]);
        assert_eq!(login_names(&c), ["claude", "pi", "mytool"]);
        let q = |mode: &str, login: Option<&str>| TermQuery {
            mode: mode.into(),
            login: login.map(String::from),
            ..Default::default()
        };
        assert_eq!(
            permit(&q("login", Some("mytool")), &a, &user(false), &c),
            Ok("mytool".into())
        );
        assert!(permit(&q("login", Some("bash")), &a, &user(false), &c).is_err());
        assert!(permit(&q("login", None), &a, &user(false), &c).is_err());
        assert!(permit(&q("shell", None), &a, &user(false), &c).is_err());
        assert_eq!(
            permit(&q("shell", None), &a, &user(true), &c),
            Ok("shell".into())
        );
        assert!(permit(&q("exec", None), &a, &user(true), &c).is_err());
    }

    #[test]
    fn origin() {
        let c = cfg(&[("FLEET_PORTAL_URL", "https://fleet.example")]);
        let mut h = HeaderMap::new();
        assert!(!origin_ok(&h, &c));
        h.insert(
            header::ORIGIN,
            HeaderValue::from_static("https://evil.example"),
        );
        assert!(!origin_ok(&h, &c));
        h.insert(
            header::ORIGIN,
            HeaderValue::from_static("https://fleet.example"),
        );
        assert!(origin_ok(&h, &c));
    }
}
