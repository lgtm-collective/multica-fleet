//! End-to-end: real server on a loopback port, WebSocket client, real PTY, real files.

use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;
use std::time::Duration;

use fleet_agent::{AgentState, router, terminal};
use futures_util::{SinkExt, StreamExt};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

async fn serve(state: AgentState) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router(Arc::new(state))).await });
    format!("127.0.0.1:{}", addr.port())
}

fn state(home: &std::path::Path) -> AgentState {
    let mut st = AgentState::new("secret".into(), "http://127.0.0.1:9".into(), vec![]);
    st.home = home.into();
    st.shell = vec!["/bin/sh".into()];
    // a script of our own: /bin/echo does not exist everywhere (NixOS)
    let login = home.join("login-hello.sh");
    std::fs::write(&login, "#!/bin/sh\necho logged-in\n").unwrap();
    std::fs::set_permissions(&login, std::fs::Permissions::from_mode(0o755)).unwrap();
    st.login_commands = terminal::parse_login_commands(&format!("hello={}", login.display()));
    st.idle_timeout = Duration::from_secs(1);
    st
}

/// Runs a terminal session: sends `input`, collects output until the server closes.
async fn session(addr: &str, query: &str, input: &[&str]) -> (String, String) {
    let mut req = format!("ws://{addr}/v1/terminal?{query}")
        .into_client_request()
        .unwrap();
    req.headers_mut()
        .insert("authorization", "Bearer secret".parse().unwrap());
    let (mut ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();
    ws.send(Message::text(r#"{"type":"resize","cols":100,"rows":30}"#))
        .await
        .unwrap();
    for i in input {
        ws.send(Message::binary(i.as_bytes().to_vec()))
            .await
            .unwrap();
    }
    let mut out = String::new();
    let mut reason = String::new();
    let deadline = tokio::time::sleep(Duration::from_secs(10));
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            m = ws.next() => match m {
                Some(Ok(Message::Binary(b))) => out.push_str(&String::from_utf8_lossy(&b)),
                Some(Ok(Message::Close(f))) => {
                    reason = f.map(|f| f.reason.to_string()).unwrap_or_default();
                    break;
                }
                Some(Ok(_)) => {}
                _ => break,
            },
            _ = &mut deadline => panic!("no close; output so far: {out:?}"),
        }
    }
    (out, reason)
}

#[tokio::test]
async fn shell_runs_commands_in_a_pty() {
    let home = tempfile::tempdir().unwrap();
    let addr = serve(state(home.path())).await;
    let (out, reason) = session(
        &addr,
        "mode=shell",
        &["echo hi-$((1+1)); pwd; stty size\n", "exit 3\n"],
    )
    .await;
    assert!(out.contains("hi-2"), "{out:?}");
    assert!(
        out.contains(home.path().to_str().unwrap()),
        "cwd is home: {out:?}"
    );
    assert!(out.contains("30 100"), "resized: {out:?}");
    assert_eq!(reason, "exit 3");
}

#[tokio::test]
async fn login_runs_allowed_command_only() {
    let home = tempfile::tempdir().unwrap();
    let addr = serve(state(home.path())).await;
    let (out, reason) = session(&addr, "mode=login&login=hello", &[]).await;
    assert!(out.contains("logged-in"), "{out:?}");
    assert_eq!(reason, "exit 0");

    let mut req = format!("ws://{addr}/v1/terminal?mode=login&login=bash")
        .into_client_request()
        .unwrap();
    req.headers_mut()
        .insert("authorization", "Bearer secret".parse().unwrap());
    let err = tokio_tungstenite::connect_async(req).await.unwrap_err();
    assert!(err.to_string().contains("403"), "{err}");
}

#[tokio::test]
async fn idle_terminal_is_closed() {
    let home = tempfile::tempdir().unwrap();
    let addr = serve(state(home.path())).await;
    let (_, reason) = session(&addr, "", &[]).await;
    assert_eq!(reason, "idle timeout");
}

#[tokio::test]
async fn terminal_needs_token() {
    let home = tempfile::tempdir().unwrap();
    let addr = serve(state(home.path())).await;
    let err = tokio_tungstenite::connect_async(format!("ws://{addr}/v1/terminal"))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("401"), "{err}");
}

#[tokio::test]
async fn upload_writes_private_file_below_home() {
    let home = tempfile::tempdir().unwrap();
    let addr = serve(state(home.path())).await;
    let http = reqwest::Client::new();
    let put = |path: &str, body: Vec<u8>, token: &str| {
        http.put(format!("http://{addr}/v1/files?path={path}"))
            .bearer_auth(token)
            .body(body)
            .send()
    };

    let r = put(".codex/auth.json", b"{\"k\":1}".to_vec(), "secret")
        .await
        .unwrap();
    assert_eq!(r.status(), 201);
    let file = home.path().join(".codex/auth.json");
    assert_eq!(std::fs::read(&file).unwrap(), b"{\"k\":1}");
    let mode = std::fs::metadata(&file).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    let dir_mode = std::fs::metadata(file.parent().unwrap())
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(dir_mode, 0o700);

    // Replacing keeps one file, no temp files left.
    put(".codex/auth.json", b"new".to_vec(), "secret")
        .await
        .unwrap();
    assert_eq!(std::fs::read(&file).unwrap(), b"new");
    assert_eq!(
        std::fs::read_dir(file.parent().unwrap()).unwrap().count(),
        1
    );

    let r = put("../escape", b"x".to_vec(), "secret").await.unwrap();
    assert_eq!(r.status(), 400);
    let r = put("x", b"x".to_vec(), "wrong").await.unwrap();
    assert_eq!(r.status(), 401);
    let r = put(
        "big",
        vec![0u8; fleet_agent::files::MAX_UPLOAD + 1],
        "secret",
    )
    .await
    .unwrap();
    assert_eq!(r.status(), 413);
}

#[tokio::test]
async fn login_file_reads_only_known_cli_files() {
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(home.path().join(".pi/agent")).unwrap();
    std::fs::write(home.path().join(".pi/agent/auth.json"), "{\"a\":1}").unwrap();
    let addr = serve(state(home.path())).await;
    let http = reqwest::Client::new();
    let get = |cli: &str, token: &str| {
        http.get(format!("http://{addr}/v1/login-file?cli={cli}"))
            .bearer_auth(token)
            .send()
    };
    let r = get("pi", "secret").await.unwrap();
    assert_eq!(r.status(), 200);
    let v: serde_json::Value = r.json().await.unwrap();
    assert_eq!(v["content"], "{\"a\":1}");
    assert_eq!(v["path"], "~/.pi/agent/auth.json");
    assert_eq!(get("omp", "secret").await.unwrap().status(), 404);
    assert_eq!(get("bash", "secret").await.unwrap().status(), 404);
    assert_eq!(get("pi", "wrong").await.unwrap().status(), 401);
}
