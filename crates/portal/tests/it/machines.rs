//! Machines page: list, create, edit, actions, live stream.

use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use axum::response::IntoResponse;
use axum_extra::extract::PrivateCookieJar;
use http_body_util::BodyExt;
use portal::session::{self, CookieConfig, Session};
use portal::{Portal, providers, router};
use serde_json::json;
use tower::ServiceExt;

use crate::common;

const ISSUER: &str = "https://id.example/oauth2/openid/fleet";

fn cookie_cfg() -> CookieConfig {
    CookieConfig {
        key: session::key_from_bytes(&[5; 64]).unwrap(),
        secure: true,
        ttl: Duration::from_secs(3600),
    }
}

fn app(kube: &str) -> axum::Router {
    app_a(kube, None)
}

fn app_a(kube: &str, agent: Option<String>) -> axum::Router {
    app_cfg(kube, agent, &[])
}

fn app_cfg(kube: &str, agent: Option<String>, extra: &[(&str, &str)]) -> axum::Router {
    let providers = format!(
        "providers: [{{id: kanidm, displayName: Kanidm, issuer: '{ISSUER}', clientID: c, clientSecretRef: {{name: s, key: k}}}}]"
    );
    let mut vars = vec![
        ("FLEET_MULTICA_SERVER_URL", "http://multica"),
        ("FLEET_DEFAULT_MAX_MACHINES_PER_USER", "2"),
    ];
    vars.extend_from_slice(extra);
    router(Portal {
        config: api::Config::from_vars(vars).unwrap(),
        providers: providers::parse(&providers).unwrap(),
        cookie: cookie_cfg(),
        oidc: portal::oidc::Oidc::new("https://portal.test", Default::default()),
        kube: portal::test_kube_client(kube),
        http: common::http(),
        agent_key: b"test-agent-key".to_vec(),
        agent_url_override: agent,
        audit: portal::audit::Audit::new(None, Default::default()),
    })
}

fn alice() -> Session {
    Session::new(
        "kanidm",
        "sub-1",
        "a@x",
        "Alice",
        false,
        Duration::from_secs(600),
    )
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

async fn kube(machines: Vec<serde_json::Value>) -> wiremock::MockServer {
    common::kube_with(
        vec![common::account("alice-1", ISSUER, "sub-1", "u1")],
        machines,
    )
    .await
}

async fn call(app: axum::Router, req: Request<Body>) -> (StatusCode, Option<String>, String) {
    let r = app.oneshot(req).await.unwrap();
    let st = r.status();
    let loc = r
        .headers()
        .get(header::LOCATION)
        .map(|l| l.to_str().unwrap().to_string());
    let body = r.into_body().collect().await.unwrap().to_bytes();
    (st, loc, String::from_utf8_lossy(&body).into_owned())
}

fn get(uri: &str, s: &Session) -> Request<Body> {
    Request::get(uri)
        .header(header::COOKIE, cookie(s))
        .body(Body::empty())
        .unwrap()
}

fn post(uri: &str, s: &Session, form: &str) -> Request<Body> {
    Request::post(uri)
        .header(header::COOKIE, cookie(s))
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(format!("csrf={}&{form}", s.csrf)))
        .unwrap()
}

const FORM: &str = "profile=default";

#[tokio::test]
async fn list_shows_rows_and_actions() {
    let k = kube(vec![
        common::machine("web", "Online", false, &[]),
        common::machine("gpu", "UpdatePending", true, &["image"]),
    ])
    .await;
    let s = alice();
    let (st, _, body) = call(app(&k.uri()), get("/", &s)).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert!(body.contains("web box") && body.contains("phase-Online"));
    assert!(body.contains(r#"action="/machines/gpu/resume""#));
    assert!(body.contains(r#"action="/machines/web/pause""#));
    // restart next to pause, only for running machines
    assert!(body.contains(r#"action="/machines/web/restart""#));
    assert!(!body.contains(r#"action="/machines/gpu/restart""#));
    // changes wait until no task runs: there is no "apply now"
    assert!(!body.contains("apply-now"));
    assert!(body.contains(r#"sse-connect="/machines/stream""#));
    // limit 2 reached, and the used/allowed count is shown in the menu and the header
    assert!(body.contains("Limit of 2 machines reached"));
    assert!(body.contains("<small>2 / 2</small>"), "{body}");
    assert!(body.contains("2 of 2 machines used"), "{body}");

    let (st, _, rows) = call(app(&k.uri()), get("/machines/rows", &s)).await;
    assert_eq!(st, StatusCode::OK);
    assert!(rows.trim_start().starts_with("<tr>"));
}

#[tokio::test]
async fn create_validates_and_applies() {
    let k = kube(vec![common::machine("web", "Online", false, &[])]).await;
    let s = alice();
    let (st, _, body) = call(app(&k.uri()), get("/machines/new", &s)).await;
    assert_eq!(st, StatusCode::OK);
    assert!(body.contains(r#"value="default" checked"#), "{body}");

    let (st, _, body) = call(
        app(&k.uri()),
        post("/machines/new", &s, &format!("name=Bad_Name&{FORM}")),
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(body.contains("Name:"));
    let (st, _, body) = call(
        app(&k.uri()),
        post("/machines/new", &s, &format!("name=web&{FORM}")),
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(body.contains("exists already"));
    assert!(common::applied(&k).await.is_empty());

    let (st, loc, _) = call(
        app(&k.uri()),
        post("/machines/new", &s, &format!("name=dev&{FORM}")),
    )
    .await;
    assert_eq!((st, loc.as_deref()), (StatusCode::SEE_OTHER, Some("/")));
    let applied = common::applied(&k).await;
    let (p, m) = &applied[0];
    assert_eq!(
        p,
        &format!("PATCH {}/fleet-alice-1/machines/dev", common::NS_API)
    );
    // everything else comes from the profile
    assert_eq!(
        m["spec"],
        json!({"displayName": "dev", "profile": "default", "paused": false})
    );

    // bad CSRF
    let req = Request::post("/machines/new")
        .header(header::COOKIE, cookie(&s))
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(format!("csrf=x&name=x2&{FORM}")))
        .unwrap();
    assert_eq!(call(app(&k.uri()), req).await.0, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn create_with_restore_source() {
    let restore = [
        ("FLEET_BACKUP_VOLUMES", "home"),
        (
            "FLEET_BACKUP_RESTORE_OBJECTS",
            "apiVersion: volsync.backube/v1alpha1\nkind: ReplicationDestination\nmetadata: {name: \"{PVC}-restore\"}",
        ),
    ];
    let k = kube(vec![common::machine("web", "Online", false, &[])]).await;
    let s = alice();
    let (st, _, body) = call(app_cfg(&k.uri(), None, &restore), get("/machines/new", &s)).await;
    assert_eq!(st, StatusCode::OK);
    assert!(
        body.contains(r#"name="restore_from" value="self""#),
        "{body}"
    );
    assert!(body.contains(r#"<option value="web">"#), "{body}");
    // without restore on create there is no choice
    let (_, _, body) = call(app(&k.uri()), get("/machines/new", &s)).await;
    assert!(!body.contains("restore_from"));

    let (st, _, _) = call(
        app_cfg(&k.uri(), None, &restore),
        post(
            "/machines/new",
            &s,
            &format!("name=dev&restore_from=web&{FORM}"),
        ),
    )
    .await;
    assert_eq!(st, StatusCode::SEE_OTHER);
    let applied = common::applied(&k).await;
    assert_eq!(applied[0].1["spec"]["restoreFrom"], "web");
}

#[tokio::test]
async fn detail_shows_backups() {
    let mut m = common::machine("web", "Online", false, &[]);
    m["status"]["backups"] = json!([{
        "volume": "home", "kind": "ReplicationSource", "name": "web-home",
        "lastSyncTime": "2026-12-19T06:00:00Z", "lastSyncDuration": "1m2s",
        "result": "Successful", "restoredFrom": "old"
    }]);
    let k = kube(vec![m]).await;
    let s = alice();
    let (st, _, body) = call(app(&k.uri()), get("/machines/web", &s)).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert!(body.contains("<h2>Backups</h2>"), "{body}");
    assert!(body.contains(r#"<time datetime="2026-12-19T06:00:00Z">"#));
    assert!(body.contains("state-ok\">Successful") && body.contains("<code>old</code>"));
    let k = kube(vec![common::machine("web", "Online", false, &[])]).await;
    let (_, _, body) = call(app(&k.uri()), get("/machines/web", &s)).await;
    assert!(!body.contains("<h2>Backups</h2>"));
}

#[tokio::test]
async fn limit_blocks_create() {
    let k = kube(vec![
        common::machine("a", "Online", false, &[]),
        common::machine("b", "Online", false, &[]),
    ])
    .await;
    let s = alice();
    let (st, _, body) = call(
        app(&k.uri()),
        post("/machines/new", &s, &format!("name=c&{FORM}")),
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(body.contains("machine limit"));
}

/// HOME-143: without the quota's machine count the portal alone refuses a machine above the limit.
#[tokio::test]
async fn limit_blocks_create_without_quota_machine_count() {
    let k = kube(vec![
        common::machine("a", "Online", false, &[]),
        common::machine("b", "Online", false, &[]),
    ])
    .await;
    let s = alice();
    let (st, _, body) = call(
        app_cfg(&k.uri(), None, &[("FLEET_QUOTA_MACHINE_COUNT", "false")]),
        post("/machines/new", &s, &format!("name=c&{FORM}")),
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(body.contains("machine limit"));
    assert!(common::applied(&k).await.is_empty());
}

#[tokio::test]
async fn edit_and_actions() {
    let k = kube(vec![common::machine(
        "web",
        "UpdatePending",
        true,
        &["image"],
    )])
    .await;
    let s = alice();
    let (st, _, body) = call(app(&k.uri()), get("/machines/web/edit", &s)).await;
    assert_eq!(st, StatusCode::OK);
    assert!(body.contains("Name: <code>web</code>") && !body.contains(r#"name="display_name""#));
    assert_eq!(
        call(app(&k.uri()), get("/machines/nope/edit", &s)).await.0,
        StatusCode::NOT_FOUND
    );

    call(app(&k.uri()), post("/machines/web/edit", &s, FORM)).await;
    call(app(&k.uri()), post("/machines/web/resume", &s, "")).await;
    let (st, loc, _) = call(app(&k.uri()), post("/machines/web/restart", &s, "")).await;
    assert_eq!((st, loc.as_deref()), (StatusCode::SEE_OTHER, Some("/")));
    let (st, _, body) = call(app(&k.uri()), get("/machines/web/delete", &s)).await;
    assert_eq!(st, StatusCode::OK);
    assert!(body.contains("Volumes are kept"));
    call(app(&k.uri()), post("/machines/web/delete", &s, "")).await;

    let applied = common::applied(&k).await;
    let ops: Vec<_> = applied
        .iter()
        .map(|(p, _)| p.split(' ').next().unwrap())
        .collect();
    assert_eq!(ops, ["PATCH", "PATCH", "PATCH", "DELETE"]);
    // edit keeps paused from the current object
    assert_eq!(applied[0].1["spec"]["paused"], json!(true));
    assert_eq!(applied[1].1, json!({"spec": {"paused": false}}));
    // restart: a new request time, nothing else
    let req = applied[2].1["spec"]["restartRequest"].as_str().unwrap();
    assert!(req.ends_with('Z') && applied[2].1["spec"].as_object().unwrap().len() == 1);
}

#[tokio::test]
async fn stream_sends_rows() {
    let k = kube(vec![common::machine("web", "Starting", false, &[])]).await;
    let s = alice();
    let r = app(&k.uri())
        .oneshot(get("/machines/stream", &s))
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(r.headers()[header::CONTENT_TYPE], "text/event-stream");
    let mut body = r.into_body();
    let frame = tokio::time::timeout(Duration::from_secs(5), body.frame())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let text = String::from_utf8_lossy(frame.data_ref().unwrap()).into_owned();
    assert!(text.starts_with("event: machines\n"), "{text}");
    assert!(text.contains("phase-Starting"));
}

#[tokio::test]
async fn machine_page_and_upload_use_the_derived_token() {
    use wiremock::matchers::{body_string, header as hdr, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    let k = kube(vec![common::machine("web", "Online", false, &[])]).await;
    let agent = MockServer::start().await;
    let token = api::agent_token(b"test-agent-key", "fleet-alice-1", "web");
    let auth = format!("Bearer {token}");
    Mock::given(method("GET"))
        .and(path("/v1/status"))
        .and(hdr("authorization", auth.as_str()))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "daemon_reachable": true, "active_task_count": 3, "daemon": {"version": "0.15.0"}
        })))
        .mount(&agent)
        .await;
    Mock::given(method("GET"))
        .and(path("/v1/disk"))
        .and(hdr("authorization", auth.as_str()))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            {"path": "/data", "size_bytes": 1073741824u64, "used_bytes": 268435456u64, "avail_bytes": 805306368u64}
        ])))
        .mount(&agent)
        .await;
    Mock::given(method("GET"))
        .and(path("/v1/tasks"))
        .and(hdr("authorization", auth.as_str()))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"tasks": [
            {"cli": "claude", "agent_id": "ag-9", "workspace_id": "ws-9", "model": "opus", "running_seconds": 750.0, "cpu": 42.4,
             "rss": 536870912u64, "children": ["cargo", "rustc"],
             "context": {"used": 84000, "window": 200000, "model": "claude-opus-4-5", "compactions": 1,
                         "history": [{"t": 0.0, "used": 10000}, {"t": 10.0, "used": 84000}]}}
        ]})))
        .mount(&agent)
        .await;
    Mock::given(method("GET"))
        .and(path("/v1/stats"))
        .and(hdr("authorization", auth.as_str()))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "interval_seconds": 5.0,
            "latest": {"cpus": 4, "load": [1.0, 0.5, 0.25], "mem_total": 4294967296u64,
                       "process_count": 12, "rx_total": 1048576, "tx_total": 0},
            "history": [
                {"t": 0.0, "cpu_percent": 10.0, "mem_used": 1073741824u64, "procs_cores": 0.5,
                 "procs_rss": 1, "rx_rate": 0.0, "tx_rate": 0.0},
                {"t": 60.0, "cpu_percent": 25.0, "mem_used": 2147483648u64, "procs_cores": 1.25,
                 "procs_rss": 1073741824u64, "rx_rate": 2048.0, "tx_rate": 100.0}
            ]
        })))
        .mount(&agent)
        .await;
    Mock::given(method("PUT"))
        .and(path("/v1/files"))
        .and(query_param("path", ".codex/auth.json"))
        .and(hdr("authorization", auth.as_str()))
        .and(body_string("{\"k\":1}"))
        .respond_with(ResponseTemplate::new(204))
        .mount(&agent)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/namespaces/fleet-alice-1/pods/web-0/log"))
        .and(query_param("container", "machine"))
        .respond_with(ResponseTemplate::new(200).set_body_string("entrypoint ready\n"))
        .mount(&k)
        .await;

    let s = alice();
    let a = || app_a(&k.uri(), Some(agent.uri()));
    let (st, _, body) = call(a(), get("/machines/web", &s)).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert!(body.contains("<dt>Tasks running</dt><dd>3</dd>"), "{body}");
    // no raw daemon health document any more
    assert!(!body.contains("0.15.0") && !body.contains("Daemon health"));
    assert!(
        body.contains("256.0 MiB of 1.0 GiB") && body.contains("25% used"),
        "{body}"
    );
    assert!(body.contains(r#"hx-get="/machines/web/running""#));
    // workspaces have their own tab, scanned only once it is shown; forms return to their tab
    assert!(body.contains(r#"data-tab="workspaces""#), "{body}");
    assert!(
        body.contains(r#"hx-get="/machines/web/workspaces" hx-trigger="intersect once""#),
        "{body}"
    );
    assert!(body.contains(r#"action="/machines/web/maintenance#storage""#));
    // machine log has its own tab, loaded lazily and downloadable
    assert!(body.contains(r#"data-tab="logs""#), "{body}");
    assert!(
        body.contains(r#"hx-get="/machines/web/logs" hx-trigger="intersect once""#),
        "{body}"
    );
    let (st, _, body) = call(a(), get("/machines/web/logs", &s)).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert!(body.contains("entrypoint ready"), "{body}");
    assert!(body.contains("Last 500 lines"), "{body}");
    assert!(
        body.contains(r#"href="/machines/web/logs/download""#) && body.contains("Download log"),
        "{body}"
    );
    assert!(
        body.contains(r##"data-copy="#machine-log-text""##)
            && body.contains(r#"id="machine-log-text""#),
        "{body}"
    );
    let resp = a()
        .oneshot(get("/machines/web/logs/download", &s))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers()[header::CONTENT_TYPE],
        "text/plain; charset=utf-8"
    );
    assert_eq!(
        resp.headers()[header::CONTENT_DISPOSITION],
        "attachment; filename=\"web.log\""
    );
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(String::from_utf8_lossy(&bytes), "entrypoint ready\n");
    let (st, _, body) = call(a(), get("/machines/web/running", &s)).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert!(
        body.contains("claude · opus") && body.contains("for 12m") && body.contains("CPU 42%"),
        "{body}"
    );
    assert!(
        body.contains("memory 512.0 MiB") && body.contains("runs cargo, rustc"),
        "{body}"
    );
    // context window meter with the run's sparkline and the handoff threshold (HOME-56)
    assert!(
        body.contains("84k / 200k · 42 %")
            && body.contains(r#"<progress class="meter " max="100" value="42">"#)
            && body.contains(r#"class="ctx-threshold""#)
            && body.contains("handoff threshold 150k · compacted 1×"),
        "{body}"
    );
    // each run links to its agent's Activity tab
    assert!(
        body.contains("/agents/") && body.contains("#activity"),
        "{body}"
    );
    // usage charts (HOME-43): polled fragment with current values and sparklines
    let (_, _, page) = call(a(), get("/machines/web", &s)).await;
    assert!(page.contains(r#"hx-get="/machines/web/stats""#), "{page}");
    let (st, _, body) = call(a(), get("/machines/web/stats", &s)).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    for want in [
        "25%",
        "4 CPUs · load 1.00 0.50 0.25",
        "2.0 GiB",
        "of 4.0 GiB",
        "1.25 cores",
        "12 processes · 1.0 GiB RSS",
        "2.0 KiB/s",
        "out 100 B/s · 1.0 MiB received",
        "Last 1m, sampled every 5s",
        r#"class="spark-line" d="M0.0,"#,
    ] {
        assert!(body.contains(want), "{want}: {body}");
    }

    let boundary = "XyZ";
    let multipart = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"csrf\"\r\n\r\n{}\r\n\
         --{boundary}\r\nContent-Disposition: form-data; name=\"path\"\r\n\r\n.codex/auth.json\r\n\
         --{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"auth.json\"\r\n\
         Content-Type: application/json\r\n\r\n{{\"k\":1}}\r\n--{boundary}--\r\n",
        s.csrf
    );
    let req = Request::post("/machines/web/files")
        .header(header::COOKIE, cookie(&s))
        .header(
            header::CONTENT_TYPE,
            format!("multipart/form-data; boundary={boundary}"),
        )
        .body(Body::from(multipart))
        .unwrap();
    let (st, _, body) = call(a(), req).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert!(body.contains("Saved ~/.codex/auth.json."), "{body}");

    // a paused machine is not asked
    let k2 = kube(vec![common::machine("web", "Paused", true, &[])]).await;
    let (_, _, body) = call(
        app_a(&k2.uri(), Some(agent.uri())),
        get("/machines/web", &s),
    )
    .await;
    assert!(body.contains("machine is not running"));
    let (_, _, body) = call(
        app_a(&k2.uri(), Some(agent.uri())),
        get("/machines/web/stats", &s),
    )
    .await;
    assert!(body.contains("The machine is not running."), "{body}");
}

fn decode(b64: &serde_json::Value) -> serde_json::Value {
    use base64::Engine;
    let raw = base64::engine::general_purpose::STANDARD
        .decode(b64.as_str().unwrap())
        .unwrap();
    serde_json::from_slice(&raw).unwrap()
}

#[tokio::test]
async fn agent_profiles() {
    let k = kube(vec![common::machine("web", "Online", false, &[])]).await;
    let s = alice(); // no groups: sees "docs" but not "gitea"
    let (st, _, body) = call(app(&k.uri()), get("/agent-profiles", &s)).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert!(body.contains(r#"name="mcp:docs""#), "{body}");
    assert!(!body.contains(r#"name="mcp:gitea""#));
    // shared skill sets follow the same group visibility as MCP servers
    assert!(body.contains(r#"name="skillset:team""#), "{body}");
    assert!(!body.contains(r#"name="skillset:devops""#), "{body}");
    assert!(!body.contains(r#"name="skillset:broken""#), "{body}");
    // the admins' shared agent profiles are listed read-only with the env sets they pick
    assert!(
        body.contains("Shared agent profiles")
            && body.contains("<strong>teamenv</strong>")
            && body.contains("$ team"),
        "{body}"
    );
    // variables use the key/value editor; there is no separate Claude token form
    assert!(!body.contains("claude-token") && !body.contains("/agent-profiles/import/"));
    // variables come from env sets: no variable editor, an env set picker with priorities
    assert!(!body.contains("data-kv"), "{body}");
    assert!(
        body.contains(r#"name="envset:team""#) && body.contains(r#"name="envset-prio:team""#),
        "{body}"
    );

    // env sets, MCP servers and skill sets the user may not use are refused
    let (st, _, body) = call(
        app(&k.uri()),
        post("/agent-profiles", &s, "name=ai&envset%3Auser-nope=on"),
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        body.contains("Env set user-nope is not available to you")
            && body.contains("data-open-on-load"),
        "{body}"
    );
    let (st, _, body) = call(
        app(&k.uri()),
        post("/agent-profiles", &s, "name=ai&mcp%3Agitea=on"),
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(body.contains("not available to you"));
    assert!(common::applied(&k).await.is_empty());
    let (st, _, body) = call(
        app(&k.uri()),
        post("/agent-profiles", &s, "name=ai&skillset%3Adevops=on"),
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        body.contains("Skill set devops is not available to you"),
        "{body}"
    );
    assert!(common::applied(&k).await.is_empty());

    let (st, loc, _) = call(
        app(&k.uri()),
        post(
            "/agent-profiles",
            &s,
            "name=ai&description=AI&envset%3Ateam=on&envset-prio%3Ateam=1&mcp%3Adocs=on&skillset%3Ateam=on",
        ),
    )
    .await;
    assert_eq!(
        (st, loc.as_deref()),
        (StatusCode::SEE_OTHER, Some("/agent-profiles"))
    );
    let applied = common::applied(&k).await;
    let (p, secret) = &applied[0];
    assert!(p.ends_with("/secrets/envp-alice-1"), "{p}");
    let ai = decode(&secret["data"]["ai.json"]);
    assert_eq!(ai["envSets"], json!(["team"]));
    assert!(ai.get("vars").is_none());
    assert_eq!(ai["mcpServers"], json!(["docs"]));
    assert_eq!(ai["skillsets"], json!(["team"]));
    assert!(ai.get("mcp").is_none());
    assert_eq!(
        secret["metadata"]["annotations"]["fleet.multica-community.github.io/copy-as"],
        json!("env-profiles")
    );

    // a member of "dev" may pick gitea
    let mut dev = alice();
    dev.groups = vec!["dev".into()];
    let (st, _, body) = call(app(&k.uri()), get("/agent-profiles", &dev)).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert!(
        body.contains(r#"name="skillset:team""#) && body.contains(r#"name="skillset:devops""#),
        "{body}"
    );
    let (st, _, _) = call(
        app(&k.uri()),
        post(
            "/agent-profiles",
            &dev,
            "name=git&mcp%3Agitea=on&skillset%3Adevops=on",
        ),
    )
    .await;
    assert_eq!(st, StatusCode::SEE_OTHER);
}

#[tokio::test]
async fn env_sets_page() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, ResponseTemplate};
    let k = kube(vec![]).await;
    let s = alice();
    let (st, _, body) = call(app(&k.uri()), get("/env-sets", &s)).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert!(
        body.contains("No env sets yet") && body.contains("data-kv"),
        "{body}"
    );
    // the shared set lists its secret variable by name only
    assert!(
        body.contains("<strong>team</strong>")
            && body.contains("<code>TEAM_TOKEN</code> 🔒")
            && body.contains(r#"title="https://team""#),
        "{body}"
    );
    let (st, _, body) = call(
        app(&k.uri()),
        post("/env-sets", &s, "name=ops&vars=MULTICA_TOKEN%3Dx"),
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(body.contains("set by the machine itself") && body.contains("data-open-on-load"));
    assert!(common::applied(&k).await.is_empty());
    let (st, loc, _) = call(
        app(&k.uri()),
        post(
            "/env-sets",
            &s,
            "name=ops&description=Ops&vars=%23+note%0AGH_TOKEN%3Dt",
        ),
    )
    .await;
    assert_eq!(
        (st, loc.as_deref()),
        (StatusCode::SEE_OTHER, Some("/env-sets"))
    );
    let applied = common::applied(&k).await;
    let sets = decode(&applied[0].1["data"]["user-envsets.map"]);
    assert_eq!(
        sets,
        json!({"ops": {"description": "Ops", "vars": {"GH_TOKEN": "t"}}})
    );

    // deleting a set removes it from the profiles that pick it
    use base64::Engine;
    let enc =
        |v: serde_json::Value| base64::engine::general_purpose::STANDARD.encode(v.to_string());
    let k = kube(vec![]).await;
    Mock::given(method("GET"))
        .and(path("/api/v1/namespaces/fleet-system/secrets/envp-alice-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "apiVersion": "v1", "kind": "Secret",
            "metadata": {"name": "envp-alice-1", "namespace": "fleet-system"},
            "data": {
                "ai.json": enc(json!({"envSets": ["user-ops", "team"]})),
                "user-envsets.map": enc(json!({"ops": {"vars": {"A": "1"}}, "dev": {"vars": {}}}))
            }
        })))
        .with_priority(1)
        .mount(&k)
        .await;
    let (_, _, body) = call(app(&k.uri()), get("/env-sets", &s)).await;
    assert!(
        body.contains("<strong>user-ops</strong>") && body.contains(">ai</span>"),
        "{body}"
    );
    let (st, _, _) = call(app(&k.uri()), post("/env-sets/ops/delete", &s, "")).await;
    assert_eq!(st, StatusCode::SEE_OTHER);
    let applied = common::applied(&k).await;
    let data = &applied[0].1["data"];
    assert_eq!(decode(&data["ai.json"])["envSets"], json!(["team"]));
    assert_eq!(
        decode(&data["user-envsets.map"]),
        json!({"dev": {"vars": {}}})
    );
}

#[tokio::test]
async fn subscriptions() {
    let k = kube(vec![common::machine("web", "Online", false, &[])]).await;
    let s = alice();
    let (st, _, body) = call(app(&k.uri()), get("/subscriptions", &s)).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    // one credential field per CLI, no variable editor
    assert!(
        body.contains(r#"<option value="claude" selected>Claude Code</option>"#),
        "{body}"
    );
    assert!(
        body.contains(r#"<input type="password" name="cred_claude_token""#),
        "{body}"
    );
    assert!(
        body.contains(r#"<textarea name="cred_pi_login-file""#),
        "{body}"
    );
    assert!(
        body.contains(r#"<input type="checkbox" name="from_pi_login-file""#),
        "{body}"
    );
    assert!(
        body.contains(r#"<select name="machine_pi_login-file" data-login-machine="pi">"#),
        "{body}"
    );
    // Claude Code's token credential has the login terminal for `claude setup-token` too
    assert!(
        body.contains(r#"<select name="machine_claude_token" data-login-machine="claude">"#),
        "{body}"
    );
    assert!(body.contains(r#"data-login-link="claude""#), "{body}");
    assert!(!body.contains(r#"name="from_claude_token""#), "{body}");
    assert!(!body.contains("pick a machine"), "{body}");
    assert!(!body.contains("data-kv"), "{body}");
    // first options: Pi login file (no Claude token option), Codex API key
    assert!(
        body.contains(r#"name="method_pi" value="login-file" checked"#)
            && !body.contains(r#"value="claude-token""#)
            && body.contains(r#"name="method_pi" value="api-key""#),
        "{body}"
    );
    assert!(
        body.contains(r#"name="method_codex" value="api-key" checked"#),
        "{body}"
    );
    // login terminals: one machine dropdown + one button inside the credential block, no own card
    assert!(body.contains(r#"data-login-machine="pi""#), "{body}");
    assert!(body.contains(r#"data-login-link="pi""#), "{body}");
    assert!(!body.contains("<h2>Log in with a CLI</h2>"), "{body}");

    let (st, _, body) = call(
        app(&k.uri()),
        post(
            "/subscriptions",
            &s,
            "name=max&harness=claude&method_claude=token&cred_claude_token=ghp_nope",
        ),
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(body.contains("not a Claude token") && body.contains("data-open-on-load"));
    assert!(
        !body.contains("ghp_nope"),
        "credentials are not echoed back"
    );
    assert!(common::applied(&k).await.is_empty());

    let (st, loc, _) = call(
        app(&k.uri()),
        post(
            "/subscriptions",
            &s,
            "name=max&harness=claude&method_claude=token&cred_claude_token=sk-ant-oat01-abcdef0123456789%20abc",
        ),
    )
    .await;
    assert_eq!(
        (st, loc.as_deref()),
        (StatusCode::SEE_OTHER, Some("/subscriptions"))
    );
    let applied = common::applied(&k).await;
    let (p, secret) = &applied[0];
    assert!(p.ends_with("/secrets/envp-alice-1"), "{p}");
    let max = decode(&secret["data"]["sub_claude_max.json"]);
    assert_eq!(max["harness"], json!("claude"));
    assert_eq!(
        max["vars"],
        json!({"CLAUDE_CODE_OAUTH_TOKEN": "sk-ant-oat01-abcdef0123456789abc"})
    );

    // same name for another CLI is allowed; the same CLI again is refused
    use base64::Engine;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    let enc =
        |v: serde_json::Value| base64::engine::general_purpose::STANDARD.encode(v.to_string());
    Mock::given(method("GET"))
        .and(path("/api/v1/namespaces/fleet-system/secrets/envp-alice-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "apiVersion": "v1", "kind": "Secret",
            "metadata": {"name": "envp-alice-1", "namespace": "fleet-system"},
            "data": {
                "sub_claude_max.json": enc(json!({
                    "harness": "claude",
                    "vars": {"CLAUDE_CODE_OAUTH_TOKEN": "sk-ant-oat01-abcdef0123456789abc"}
                }))
            }
        })))
        .with_priority(1)
        .mount(&k)
        .await;
    let (st, loc, body) = call(
        app(&k.uri()),
        post(
            "/subscriptions",
            &s,
            "name=max&harness=codex&method_codex=api-key&cred_codex_api-key=sk-openai-12345",
        ),
    )
    .await;
    assert_eq!(
        (st, loc.as_deref()),
        (StatusCode::SEE_OTHER, Some("/subscriptions")),
        "{body}"
    );
    let applied = common::applied(&k).await;
    let data = &applied.last().unwrap().1["data"];
    let codex = decode(&data["sub_codex_max.json"]);
    assert_eq!(codex["harness"], json!("codex"));
    assert_eq!(codex["vars"], json!({"OPENAI_API_KEY": "sk-openai-12345"}));
    assert!(data.get("sub_claude_max.json").is_some());
    let before = common::applied(&k).await.len();
    let (st, _, body) = call(
        app(&k.uri()),
        post(
            "/subscriptions",
            &s,
            "name=max&harness=claude&method_claude=token&cred_claude_token=sk-ant-oat01-abcdef0123456789xyz",
        ),
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(body.contains("exists already"), "{body}");
    assert_eq!(common::applied(&k).await.len(), before);

    // Pi: the login file is taken from the running machine
    let agent = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/login-file"))
        .and(query_param("cli", "pi"))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            json!({"path": "~/.pi/agent/auth.json", "content": "{\"anthropic\": {\"type\": \"oauth\"}}"}),
        ))
        .mount(&agent)
        .await;
    let (st, loc, body) = call(
        app_a(&k.uri(), Some(agent.uri())),
        post(
            "/subscriptions",
            &s,
            "name=pi1&harness=pi&method_pi=login-file&cred_pi_login-file=&from_pi_login-file=1&machine_pi_login-file=web",
        ),
    )
    .await;
    assert_eq!(
        (st, loc.as_deref()),
        (StatusCode::SEE_OTHER, Some("/subscriptions")),
        "{body}"
    );
    let applied = common::applied(&k).await;
    let pi = decode(&applied.last().unwrap().1["data"]["sub_pi_pi1.json"]);
    assert_eq!(
        pi["vars"]["PI_AUTH_JSON"],
        json!(r#"{"anthropic":{"type":"oauth"}}"#)
    );
    assert_eq!(pi["machine"], json!("web"));

    let (st, loc, _) = call(
        app(&k.uri()),
        get("/subscriptions/login?machine=web&login=claude", &s),
    )
    .await;
    assert_eq!(
        (st, loc.as_deref()),
        (
            StatusCode::SEE_OTHER,
            Some("/machines/web/terminal?mode=login&login=claude")
        )
    );
    let (st, _, _) = call(
        app(&k.uri()),
        get("/subscriptions/login?machine=web&login=bash", &s),
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn claude_login_terminal_offers_copy_and_back() {
    let k = kube(vec![common::machine("web", "Online", false, &[])]).await;
    let (st, _, body) = call(
        app(&k.uri()),
        get("/machines/web/terminal?mode=login&login=claude", &alice()),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert!(
        body.contains(
            r#"id="copy-token-back" data-href="/subscriptions?resume=1&amp;login=claude""#
        ) && body.contains(
            r#"href="/subscriptions?resume=1&amp;login=claude">Back to the subscription"#
        ) && body.contains("terminal.js"),
        "{body}"
    );
}

#[tokio::test]
async fn terminal_of_a_stopped_machine_shows_an_error() {
    let k = kube(vec![common::machine("web", "Paused", true, &[])]).await;
    let s = alice();
    let (st, _, body) = call(
        app(&k.uri()),
        get("/machines/web/terminal?mode=login&login=claude", &s),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT, "{body}");
    assert!(
        body.contains("Machine web is not running") && body.contains("<strong>Paused</strong>"),
        "{body}"
    );
    assert!(!body.contains("terminal.js") && !body.contains(r#"id="terminal""#));
}

#[tokio::test]
async fn profiles_page_is_read_only() {
    let k = kube(vec![common::machine("web", "Online", false, &[])]).await;
    let s = alice();
    let (st, _, body) = call(app(&k.uri()), get("/profiles", &s)).await;
    assert_eq!(st, StatusCode::OK);
    assert!(
        body.contains("<code>default</code>") && body.contains("<code>img:1</code>"),
        "{body}"
    );
    assert!(!body.contains("Your machines"), "{body}");
    assert!(body.contains("kubectl / GitOps"), "{body}");
    // the sidebar menu shows machine usage on every page
    assert!(body.contains("<small>1 / 2</small>"), "{body}");
    // no write routes: profiles are declarative
    for path in [
        "/profiles/new",
        "/profiles/default/delete",
        "/admin/profiles/new",
    ] {
        let (st, _, _) = call(app(&k.uri()), post(path, &s, "name=big&image=x")).await;
        assert!(
            st == StatusCode::NOT_FOUND || st == StatusCode::METHOD_NOT_ALLOWED,
            "{path}: {st}"
        );
    }
    assert!(common::applied(&k).await.is_empty());
}

#[tokio::test]
async fn admin_restore_in_place() {
    let cfg = [
        ("FLEET_BACKUP_VOLUMES", "home"),
        (
            "FLEET_BACKUP_RESTORE_IN_PLACE_OBJECTS",
            "apiVersion: volsync.backube/v1alpha1\nkind: ReplicationDestination\nmetadata: {name: \"{PVC}-restore-now\"}",
        ),
    ];
    let mut web = common::machine("web", "Online", false, &[]);
    web["metadata"]["namespace"] = json!("fleet-alice-1");
    let k = kube(vec![web]).await;
    let admin = Session::new(
        "kanidm",
        "sub-9",
        "root@x",
        "Root",
        true,
        Duration::from_secs(600),
    );
    let (_, _, body) = call(app_cfg(&k.uri(), None, &cfg), get("/admin", &admin)).await;
    assert!(
        body.contains(r#"action="/admin/machines/fleet-alice-1/web/restore""#),
        "{body}"
    );
    assert!(
        body.contains(r#"data-open-dialog="restore-fleet-alice-1-web""#),
        "{body}"
    );
    assert!(
        body.contains(r#"<dialog id="restore-fleet-alice-1-web" class="modal">"#),
        "{body}"
    );
    let (_, _, body) = call(app(&k.uri()), get("/admin", &admin)).await;
    assert!(!body.contains("/web/restore"));
    // without in-place restore configured the action does not exist
    let (st, _, _) = call(
        app(&k.uri()),
        post("/admin/machines/fleet-alice-1/web/restore", &admin, ""),
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    let (st, _, _) = call(
        app_cfg(&k.uri(), None, &cfg),
        post(
            "/admin/machines/fleet-alice-1/web/restore",
            &admin,
            "as_of=2026-12-18T06:00&from=self",
        ),
    )
    .await;
    assert_eq!(st, StatusCode::SEE_OTHER);
    let (st, _, _) = call(
        app_cfg(&k.uri(), None, &cfg),
        post(
            "/admin/machines/fleet-alice-1/web/restore-cancel",
            &admin,
            "",
        ),
    )
    .await;
    assert_eq!(st, StatusCode::SEE_OTHER);
    let applied = common::applied(&k).await;
    let req = &applied[0].1["spec"]["restoreRequest"];
    assert!(req["id"].as_str().unwrap().starts_with("r-"), "{req}");
    assert_eq!(req["asOf"], "2026-12-18T06:00:00Z");
    assert!(req.get("from").is_none());
    assert_eq!(applied[1].1, json!({"spec": {"restoreRequest": null}}));
}

#[tokio::test]
async fn admin_page() {
    let mut web = common::machine("web", "Online", false, &[]);
    web["metadata"]["namespace"] = json!("fleet-alice-1");
    let k = kube(vec![web]).await;
    let user = alice();
    assert_eq!(
        call(app(&k.uri()), get("/admin", &user)).await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        call(
            app(&k.uri()),
            post("/admin/accounts/alice-1", &user, "max_machines=5&shell=on")
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    let admin = Session::new(
        "kanidm",
        "sub-9",
        "root@x",
        "Root",
        true,
        Duration::from_secs(600),
    );
    let (st, _, body) = call(app(&k.uri()), get("/admin", &admin)).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert!(
        body.contains("<code>alice-1</code>") && body.contains("web box"),
        "{body}"
    );
    assert!(body.contains(r#"action="/admin/machines/fleet-alice-1/web/pause""#));
    assert!(
        body.contains(r#"action="/admin/accounts/alice-1/block""#),
        "{body}"
    );
    assert!(!body.contains("name=\"reason\""), "{body}");
    assert!(!body.contains("name=\"force_stop\""), "{body}");
    assert!(!body.contains("Force stop now"), "{body}");
    assert!(
        body.contains("<code>n1</code>") && body.contains("1.0 / 16.0"),
        "{body}"
    );
    // profiles: read-only list with usage across accounts
    assert!(!body.contains("/admin/profiles/"), "{body}");
    // shared providers are managed elsewhere; no Pi shared providers tab on the admin page
    assert!(
        !body.contains(r#"data-tab="shared""#) && !body.contains("Pi shared providers"),
        "{body}"
    );

    let (st, _, _) = call(
        app(&k.uri()),
        post("/admin/accounts/alice-1", &admin, "max_machines=5&shell=on"),
    )
    .await;
    assert_eq!(st, StatusCode::SEE_OTHER);
    let (st, _, _) = call(
        app(&k.uri()),
        post(
            "/admin/accounts/alice-1",
            &admin,
            "max_machines=lots&shell=on",
        ),
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    call(
        app(&k.uri()),
        post("/admin/machines/fleet-alice-1/web/pause", &admin, ""),
    )
    .await;
    assert_eq!(
        call(
            app(&k.uri()),
            post("/admin/machines/kube-system/x/delete", &admin, "")
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
    let applied = common::applied(&k).await;
    assert_eq!(applied[0].0, format!("PATCH {}/alice-1", common::ACCOUNTS));
    assert_eq!(
        applied[0].1,
        json!({"spec": {"limits": {"maxMachines": 5}, "shell": {"enabled": true}}})
    );
    assert_eq!(applied[1].1, json!({"spec": {"paused": true}}));
    assert_eq!(applied.len(), 2);

    // machine image prefetch: one DaemonSet per image in fleet-system
    assert!(
        body.contains("Machine images") && body.contains("not prefetched"),
        "{body}"
    );
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, ResponseTemplate};
    let ds_path = format!(
        "/apis/apps/v1/namespaces/fleet-system/daemonsets/{}",
        portal::prefetch::name_for("img:1")
    );
    Mock::given(method("PATCH"))
        .and(path(ds_path.clone()))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "apiVersion": "apps/v1", "kind": "DaemonSet",
            "metadata": {"name": "x", "namespace": "fleet-system"}
        })))
        .mount(&k)
        .await;
    let (st, loc, _) = call(
        app(&k.uri()),
        post("/admin/prefetch/start", &admin, "image=img%3A1"),
    )
    .await;
    assert_eq!(
        (st, loc.as_deref()),
        (StatusCode::SEE_OTHER, Some("/admin#images"))
    );
    let applied = common::applied(&k).await;
    let (p, ds) = applied
        .iter()
        .find(|(p, _)| p.starts_with(&format!("PATCH {ds_path}")))
        .expect("patched the image's DaemonSet");
    assert_eq!(
        ds["spec"]["template"]["spec"]["containers"][0]["image"], "img:1",
        "{p} {ds}"
    );
    // an image that is not in use is rejected
    assert_eq!(
        call(
            app(&k.uri()),
            post("/admin/prefetch/start", &admin, "image=evil%3A1")
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
    // users cannot
    assert_eq!(
        call(app(&k.uri()), post("/admin/prefetch/start", &alice(), ""))
            .await
            .0,
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn kept_volumes_exclude_live_machines_and_reject_their_deletion() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, ResponseTemplate};
    let k = kube(vec![common::machine("web", "Online", false, &[])]).await;
    let s = alice();
    let pvc = |name: &str| {
        json!({
            "apiVersion": "v1", "kind": "PersistentVolumeClaim",
            "metadata": {"name": name, "namespace": "fleet-alice-1",
                "labels": {"fleet.multica-community.github.io/released": "true"},
                "annotations": {"fleet.multica-community.github.io/released-at": "2026-01-01T00:00:00Z"}},
            "spec": {"resources": {"requests": {"storage": "10Gi"}}}
        })
    };
    let list_path = "/api/v1/namespaces/fleet-alice-1/persistentvolumeclaims";
    Mock::given(method("GET"))
        .and(path(list_path))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "apiVersion": "v1", "kind": "PersistentVolumeClaimList", "metadata": {},
            "items": [pvc("web-data"), pvc("old-data")]
        })))
        .mount(&k)
        .await;
    let old_path = format!("{list_path}/old-data");
    Mock::given(method("GET"))
        .and(path(&old_path))
        .respond_with(ResponseTemplate::new(200).set_body_json(pvc("old-data")))
        .mount(&k)
        .await;
    Mock::given(method("DELETE"))
        .and(path(&old_path))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "kind": "Status", "apiVersion": "v1", "status": "Success"
        })))
        .mount(&k)
        .await;

    let (st, _, body) = call(app(&k.uri()), get("/", &s)).await;
    assert_eq!(st, StatusCode::OK);
    assert!(
        body.contains("old-data") && !body.contains("web-data"),
        "{body}"
    );

    let (st, _, body) = call(app(&k.uri()), post("/volumes/web-data/delete", &s, "")).await;
    assert_eq!(st, StatusCode::CONFLICT);
    assert!(body.contains("machine still exists"), "{body}");
    let (st, loc, _) = call(app(&k.uri()), post("/volumes/old-data/delete", &s, "")).await;
    assert_eq!(st, StatusCode::SEE_OTHER);
    assert_eq!(loc.as_deref(), Some("/"));
    let deletes: Vec<_> = common::applied(&k)
        .await
        .into_iter()
        .filter(|(p, _)| p.starts_with("DELETE "))
        .collect();
    assert_eq!(deletes.len(), 1, "{deletes:?}");
    assert!(deletes[0].0.ends_with("/persistentvolumeclaims/old-data"));
}

#[tokio::test]
async fn editing_requires_existing_entries_and_bound_machine_exists() {
    let k = kube(vec![common::machine("web", "Online", false, &[])]).await;
    let s = alice();
    let (st, _, body) = call(
        app(&k.uri()),
        post("/agent-profiles", &s, "editing=1&name=ghost&vars=A%3D1"),
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(body.contains("no longer exists"), "{body}");
    let (st, _, body) = call(
        app(&k.uri()),
        post(
            "/subscriptions",
            &s,
            "editing=1&name=ghost&harness=claude&method_claude=token&cred_claude_token=sk-ant-oat01-abcdef0123456789",
        ),
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(body.contains("no longer exists"), "{body}");
    let (st, _, body) = call(
        app(&k.uri()),
        post(
            "/subscriptions",
            &s,
            "name=pix&harness=pi&method_pi=login-file&cred_pi_login-file=%7B%22anthropic%22%3A%7B%22type%22%3A%22oauth%22%7D%7D&machine_pi_login-file=ghost",
        ),
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(body.contains("does not exist in your account"), "{body}");
    assert!(common::applied(&k).await.is_empty());
}

#[tokio::test]
async fn workspaces_and_maintenance_are_forwarded() {
    use wiremock::matchers::{body_json, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    let k = kube(vec![common::machine("web", "Online", false, &[])]).await;
    let agent = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/workspaces"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"workspaces": [
                {"dir": "acme-123", "name": "Acme", "size_bytes": 1048576, "deletable": true,
                 "last_activity_seconds": 864000.0,
                 "tasks": [{"name": "home-1-abc", "size_bytes": 1024, "deletable": true,
                            "last_activity_seconds": 864000.0}]}
            ]})),
        )
        .mount(&agent)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/workspaces/delete"))
        .and(body_json(json!({"items": [
            {"dir": "acme-123", "task": "home-1-abc", "confirm": "home-1-abc"}]})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "deleted": [{"size_bytes": 1024}], "failed": [], "skipped": []})))
        .expect(1)
        .mount(&agent)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/maintenance"))
        .and(body_json(
            json!({"action": "nix-gc", "older_than_days": 14}),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true, "output": "1 store paths deleted, 5.0 MiB freed", "error": ""})))
        .expect(1)
        .mount(&agent)
        .await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&agent)
        .await;

    let s = alice();
    let a = || app_a(&k.uri(), Some(agent.uri()));
    let (st, _, body) = call(a(), get("/machines/web/workspaces", &s)).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert!(
        body.contains("Acme") && body.contains("home-1-abc"),
        "{body}"
    );
    assert!(
        body.contains("<dt>Task directories</dt><dd>1</dd>")
            && body.contains("<dt>In use now</dt><dd>0</dd>")
            && body.contains(r#"action="/machines/web/workspaces/delete#workspaces""#),
        "{body}"
    );
    let form = "dir=acme-123&task=home-1-abc".to_string();
    let (st, _, body) = call(a(), post("/machines/web/workspaces/delete", &s, &form)).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert!(body.contains("Deleted 1 directory"), "{body}");
    let form = "action=nix-gc&older_than=14".to_string();
    let (st, _, body) = call(a(), post("/machines/web/maintenance", &s, &form)).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert!(
        body.contains("Nix garbage collection: 1 store paths deleted"),
        "{body}"
    );
}

#[tokio::test]
async fn admin_blocks_and_unblocks_account() {
    let mut web = common::machine("web", "Online", false, &[]);
    web["metadata"]["namespace"] = json!("fleet-alice-1");
    let k = kube(vec![web]).await;
    let admin = Session::new(
        "kanidm",
        "sub-9",
        "root@x",
        "Root",
        true,
        Duration::from_secs(600),
    );
    let self_admin = Session::new(
        "kanidm",
        "sub-1",
        "a@x",
        "Alice admin",
        true,
        Duration::from_secs(600),
    );
    // self-block is refused (must come from another admin's account)
    let (st, _, body) = call(
        app(&k.uri()),
        post("/admin/accounts/alice-1/block", &self_admin, ""),
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(body.contains("cannot block your own account"), "{body}");
    assert!(common::applied(&k).await.is_empty());

    // another admin can block; blocking always force-stops and takes no reason
    let (st, loc, _) = call(
        app(&k.uri()),
        post("/admin/accounts/alice-1/block", &admin, ""),
    )
    .await;
    assert_eq!(
        (st, loc.as_deref()),
        (StatusCode::SEE_OTHER, Some("/admin"))
    );
    let applied = common::applied(&k).await;
    assert_eq!(applied[0].0, format!("PATCH {}/alice-1", common::ACCOUNTS));
    assert_eq!(
        applied[0].1,
        json!({"spec": {
            "blocked": true,
            "blockedReason": null,
            "forceStop": true
        }})
    );
    assert_eq!(
        applied[1].0,
        format!("PATCH {}/fleet-alice-1/machines/web", common::NS_API)
    );
    assert_eq!(applied[1].1, json!({"spec": {"paused": true}}));

    // unblock clears the flags (machines stay paused for an explicit resume)
    let (st, _, _) = call(
        app(&k.uri()),
        post("/admin/accounts/alice-1/unblock", &admin, ""),
    )
    .await;
    assert_eq!(st, StatusCode::SEE_OTHER);
    let applied = common::applied(&k).await;
    assert_eq!(
        applied.last().unwrap().0,
        format!("PATCH {}/alice-1", common::ACCOUNTS)
    );
    assert_eq!(
        applied.last().unwrap().1,
        json!({"spec": {"blocked": false, "blockedReason": null, "forceStop": false}})
    );
}

#[tokio::test]
async fn blocked_account_denied_everywhere_but_admin_can_manage() {
    let mut account = common::account("alice-1", ISSUER, "sub-1", "u1");
    account["spec"]["blocked"] = json!(true);
    account["spec"]["blockedReason"] = json!("incident 42");
    let mut web = common::machine("web", "Online", false, &[]);
    web["metadata"]["namespace"] = json!("fleet-alice-1");
    let k = common::kube_with(vec![account], vec![web]).await;
    let alice = alice();
    // existing session and all pages are refused, with a clear blocked page and cleared cookie
    for path in ["/", "/machines/web", "/account", "/admin"] {
        let r = app(&k.uri()).oneshot(get(path, &alice)).await.unwrap();
        assert_eq!(r.status(), StatusCode::FORBIDDEN, "{path}");
        assert!(
            r.headers()
                .get_all(header::SET_COOKIE)
                .iter()
                .any(|v| v.to_str().unwrap().contains("Max-Age=0")),
            "{path}"
        );
        let body = r.into_body().collect().await.unwrap().to_bytes();
        let body = String::from_utf8_lossy(&body);
        assert!(
            body.contains("Account blocked") && body.contains("incident 42"),
            "{path}: {body}"
        );
    }
    // static assets stay reachable so the blocked page renders
    let r = app(&k.uri())
        .oneshot(
            Request::get("/static/portal.css")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);

    // admin page shows the blocked account and refuses to resume its machines
    let admin = Session::new(
        "kanidm",
        "sub-9",
        "root@x",
        "Root",
        true,
        Duration::from_secs(600),
    );
    let (st, _, body) = call(app(&k.uri()), get("/admin", &admin)).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert!(
        body.contains("blocked") && body.contains("incident 42") && body.contains("/unblock"),
        "{body}"
    );
    let (st, _, body) = call(
        app(&k.uri()),
        post("/admin/machines/fleet-alice-1/web/resume", &admin, ""),
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(body.contains("unblock it before resuming"), "{body}");
}

#[tokio::test]
async fn machine_log_tail_lines_are_configurable() {
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, ResponseTemplate};
    let k = kube(vec![common::machine("web", "Online", false, &[])]).await;
    Mock::given(method("GET"))
        .and(path("/api/v1/namespaces/fleet-alice-1/pods/web-0/log"))
        .and(query_param("container", "machine"))
        .and(query_param("tailLines", "1234"))
        .respond_with(ResponseTemplate::new(200).set_body_string("custom tail\n"))
        .mount(&k)
        .await;
    let s = alice();
    let app = || {
        app_cfg(
            &k.uri(),
            None,
            &[("FLEET_PORTAL_MACHINE_LOG_LINES", "1234")],
        )
    };
    let (st, _, body) = call(app(), get("/machines/web/logs", &s)).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert!(body.contains("Last 1234 lines"), "{body}");
    assert!(body.contains("custom tail"), "{body}");
}

#[tokio::test]
async fn machine_logs_explain_a_missing_pod() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, ResponseTemplate};
    let k = kube(vec![common::machine("web", "Online", false, &[])]).await;
    Mock::given(method("GET"))
        .and(path("/api/v1/namespaces/fleet-alice-1/pods/web-0/log"))
        .respond_with(ResponseTemplate::new(404).set_body_json(json!({
            "kind": "Status", "apiVersion": "v1", "status": "Failure",
            "reason": "NotFound", "code": 404, "message": "not found"
        })))
        .mount(&k)
        .await;
    let s = alice();
    let (st, _, body) = call(app(&k.uri()), get("/machines/web/logs", &s)).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert!(body.contains("no running pod right now"), "{body}");
    let (st, _, body) = call(app(&k.uri()), get("/machines/web/logs/download", &s)).await;
    assert_eq!(st, StatusCode::NOT_FOUND, "{body}");
    assert!(body.contains("no running pod right now"), "{body}");
}

#[tokio::test]
async fn users_shorten_task_dir_retention_up_to_the_installation_limit() {
    let k = kube(vec![]).await;
    let s = alice();
    let (st, _, body) = call(app(&k.uri()), get("/account", &s)).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert!(
        body.contains("Task data cleanup")
            && body.contains(r#"name="completed" value="" placeholder="14d""#)
            && body.contains("at most 12h"),
        "{body}"
    );
    // above the installation value: refused, nothing written
    let (st, loc, _) = call(
        app(&k.uri()),
        post("/account/retention", &s, "completed=30d"),
    )
    .await;
    assert_eq!(st, StatusCode::SEE_OTHER);
    assert!(loc.unwrap().starts_with("/account?retention_error="));
    let (st, _, body) = call(
        app(&k.uri()),
        get(
            "/account?retention_error=Completed%20task%20directories%3A%20at%20most%2014d",
            &s,
        ),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(
        body.contains("at most 14d") && body.contains("alert-error"),
        "{body}"
    );
    let patches = |all: Vec<(String, serde_json::Value)>| {
        all.into_iter()
            .filter(|(p, b)| p.contains("/accounts/") && b["spec"].get("retention").is_some())
            .map(|(_, b)| b)
            .collect::<Vec<_>>()
    };
    assert!(patches(common::applied(&k).await).is_empty());
    let (st, loc, _) = call(
        app(&k.uri()),
        post(
            "/account/retention",
            &s,
            "completed=3d&artifacts=&idleChat=2h",
        ),
    )
    .await;
    assert_eq!(
        (st, loc.as_deref()),
        (
            StatusCode::SEE_OTHER,
            Some("/account?retention=saved#retention")
        )
    );
    assert_eq!(
        patches(common::applied(&k).await),
        [
            serde_json::json!({"spec": {"retention": {"taskDirs": {"completed": "3d", "artifacts": null, "idleChat": "2h"}}}})
        ]
    );
}
