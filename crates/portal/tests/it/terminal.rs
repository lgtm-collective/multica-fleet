//! Terminal proxy end to end: browser WebSocket → portal → (mock) fleet-agent WebSocket.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::header;
use axum::response::IntoResponse;
use axum_extra::extract::PrivateCookieJar;
use futures_util::{SinkExt, StreamExt};
use portal::session::{self, CookieConfig, Session};
use portal::{Portal, providers, router};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::{Error as WsError, Message};

use crate::common;

const ISSUER: &str = "https://id.example/oauth2/openid/fleet";
const ORIGIN: &str = "http://portal.test";

fn cookie_cfg() -> CookieConfig {
    CookieConfig {
        key: session::key_from_bytes(&[8; 64]).unwrap(),
        secure: false,
        ttl: Duration::from_secs(3600),
    }
}

fn cookie(s: &Session) -> String {
    let cfg = cookie_cfg();
    let r = (
        session::store(PrivateCookieJar::new(cfg.key.clone()), &cfg, s),
        (),
    )
        .into_response();
    let set = r.headers()[header::SET_COOKIE].to_str().unwrap();
    set.split(';').next().unwrap().to_string()
}

/// Mock fleet-agent: records the handshake, sends a greeting, echoes binary frames, closes with a
/// reason on the text frame "bye".
async fn agent(seen: Arc<Mutex<Vec<(String, String)>>>) -> String {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((tcp, _)) = l.accept().await {
            let seen = seen.clone();
            tokio::spawn(async move {
                let cb = |req: &Request, resp: Response| {
                    let auth = req
                        .headers()
                        .get("authorization")
                        .map(|v| v.to_str().unwrap().to_string())
                        .unwrap_or_default();
                    seen.lock().unwrap().push((req.uri().to_string(), auth));
                    Ok(resp)
                };
                let mut ws = tokio_tungstenite::accept_hdr_async(tcp, cb).await.unwrap();
                ws.send(Message::Binary("hello".into())).await.unwrap();
                while let Some(Ok(m)) = ws.next().await {
                    match m {
                        Message::Binary(b) => ws.send(Message::Binary(b)).await.unwrap(),
                        Message::Text(t) if t.as_str() == "bye" => {
                            let _ = ws
                                .close(Some(CloseFrame {
                                    code: CloseCode::Normal,
                                    reason: "idle timeout".into(),
                                }))
                                .await;
                        }
                        _ => {}
                    }
                }
            });
        }
    });
    format!("http://{addr}")
}

async fn serve(kube: &str, agent: &str, audit_dir: &std::path::Path) -> String {
    let providers = format!(
        "providers: [{{id: kanidm, displayName: Kanidm, issuer: '{ISSUER}', clientID: c, clientSecretRef: {{name: s, key: k}}}}]"
    );
    let app = router(Portal {
        config: api::Config::from_vars([
            ("FLEET_MULTICA_SERVER_URL", "http://multica"),
            ("FLEET_PORTAL_URL", ORIGIN),
        ])
        .unwrap(),
        providers: providers::parse(&providers).unwrap(),
        cookie: cookie_cfg(),
        oidc: portal::oidc::Oidc::new(ORIGIN, Default::default()),
        kube: portal::test_kube_client(kube),
        http: common::http(),
        agent_key: b"test-agent-key".to_vec(),
        agent_url_override: Some(agent.to_string()),
        audit: portal::audit::Audit::new(Some(audit_dir.to_path_buf()), Duration::from_secs(86400)),
    });
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    format!("ws://{addr}")
}

async fn connect(
    base: &str,
    query: &str,
    s: &Session,
    origin: &str,
) -> Result<
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
    WsError,
> {
    let mut req = format!("{base}/machines/web/terminal/ws?{query}")
        .into_client_request()
        .unwrap();
    req.headers_mut()
        .insert("cookie", cookie(s).parse().unwrap());
    req.headers_mut().insert("origin", origin.parse().unwrap());
    tokio_tungstenite::connect_async(req)
        .await
        .map(|(ws, _)| ws)
}

fn http_status(e: WsError) -> u16 {
    match e {
        WsError::Http(r) => r.status().as_u16(),
        other => panic!("expected an HTTP refusal, got {other}"),
    }
}

#[tokio::test]
async fn login_terminal_is_proxied_and_audited() {
    let k = common::kube_with(
        vec![common::account("alice-1", ISSUER, "sub-1", "u1")],
        vec![common::machine("web", "Online", false, &[])],
    )
    .await;
    let seen = Arc::new(Mutex::new(vec![]));
    let agent = agent(seen.clone()).await;
    let dir = std::env::temp_dir().join(format!("term-audit-{}", session::random_token()));
    std::fs::create_dir_all(&dir).unwrap();
    let base = serve(&k.uri(), &agent, &dir).await;
    let alice = Session::new(
        "kanidm",
        "sub-1",
        "a@x",
        "Alice",
        false,
        Duration::from_secs(600),
    );

    let mut ws = connect(
        &base,
        "mode=login&login=claude&cols=100&rows=30",
        &alice,
        ORIGIN,
    )
    .await
    .unwrap();
    let first = ws.next().await.unwrap().unwrap();
    assert_eq!(first, Message::Binary("hello".into()));
    ws.send(Message::Binary("abc".into())).await.unwrap();
    assert_eq!(
        ws.next().await.unwrap().unwrap(),
        Message::Binary("abc".into())
    );
    ws.send(Message::Text("bye".into())).await.unwrap();
    match ws.next().await.unwrap().unwrap() {
        Message::Close(Some(f)) => assert_eq!(f.reason.as_str(), "idle timeout"),
        other => panic!("expected close, got {other:?}"),
    }

    let (uri, auth) = seen.lock().unwrap()[0].clone();
    assert_eq!(uri, "/v1/terminal?mode=login&login=claude&cols=100&rows=30");
    assert_eq!(
        auth,
        format!(
            "Bearer {}",
            api::agent_token(b"test-agent-key", "fleet-alice-1", "web")
        )
    );

    // audit: open + close
    let audit = portal::audit::Audit::new(Some(dir.clone()), Duration::from_secs(86400));
    let mut events = vec![];
    for _ in 0..50 {
        events = audit.recent(10).await;
        if events.len() >= 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let actions: Vec<_> = events.iter().map(|e| e.action.as_str()).collect();
    assert_eq!(actions, ["terminal.close", "terminal.open"]);
    assert_eq!(events[1].target, "fleet-alice-1/web");
    assert_eq!(events[1].detail, "claude");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn refusals() {
    let k = common::kube_with(
        vec![common::account("alice-1", ISSUER, "sub-1", "u1")],
        vec![common::machine("web", "Online", false, &[])],
    )
    .await;
    let seen = Arc::new(Mutex::new(vec![]));
    let agent = agent(seen.clone()).await;
    let dir = std::env::temp_dir();
    let base = serve(&k.uri(), &agent, &dir.join("unused-audit")).await;
    let alice = Session::new(
        "kanidm",
        "sub-1",
        "a@x",
        "Alice",
        false,
        Duration::from_secs(600),
    );
    let admin = Session::new(
        "kanidm",
        "sub-1",
        "a@x",
        "Alice",
        true,
        Duration::from_secs(600),
    );

    // shell off for users by default; on for admins
    let e = connect(&base, "mode=shell", &alice, ORIGIN)
        .await
        .unwrap_err();
    assert_eq!(http_status(e), 403);
    assert!(connect(&base, "mode=shell", &admin, ORIGIN).await.is_ok());
    // login not in the allow-list
    let e = connect(&base, "mode=login&login=bash", &alice, ORIGIN)
        .await
        .unwrap_err();
    assert_eq!(http_status(e), 403);
    // cross-site origin
    let e = connect(
        &base,
        "mode=login&login=claude",
        &alice,
        "https://evil.example",
    )
    .await
    .unwrap_err();
    assert_eq!(http_status(e), 403);
    // another user's account has no machine "web" here → no account → 403
    let bob = Session::new(
        "kanidm",
        "sub-2",
        "b@x",
        "Bob",
        true,
        Duration::from_secs(600),
    );
    let e = connect(&base, "mode=shell", &bob, ORIGIN)
        .await
        .unwrap_err();
    assert_eq!(http_status(e), 403);
    // only the admin's shell reached the agent
    assert_eq!(seen.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn stopped_machine_is_refused() {
    let k = common::kube_with(
        vec![common::account("alice-1", ISSUER, "sub-1", "u1")],
        vec![common::machine("web", "Starting", false, &[])],
    )
    .await;
    let seen = Arc::new(Mutex::new(vec![]));
    let agent = agent(seen.clone()).await;
    let dir = std::env::temp_dir();
    let base = serve(&k.uri(), &agent, &dir.join("unused-audit-stopped")).await;
    let alice = Session::new(
        "kanidm",
        "sub-1",
        "a@x",
        "Alice",
        false,
        Duration::from_secs(600),
    );
    let e = connect(&base, "mode=login&login=claude", &alice, ORIGIN)
        .await
        .unwrap_err();
    assert_eq!(http_status(e), 409);
    assert!(seen.lock().unwrap().is_empty());
}
