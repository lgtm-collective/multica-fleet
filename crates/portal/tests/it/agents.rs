//! Agents page through the Multica API with the account's key.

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
use wiremock::matchers::{body_partial_json, header as hdr, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::common;

const ISSUER: &str = "https://id.example/oauth2/openid/fleet";

fn cookie_cfg() -> CookieConfig {
    CookieConfig {
        key: session::key_from_bytes(&[6; 64]).unwrap(),
        secure: true,
        ttl: Duration::from_secs(3600),
    }
}

fn app(kube: &str, multica: &str) -> axum::Router {
    app_with_agent(kube, multica, None)
}

fn app_with_agent(kube: &str, multica: &str, agent: Option<String>) -> axum::Router {
    let providers = format!(
        "providers: [{{id: kanidm, displayName: Kanidm, issuer: '{ISSUER}', clientID: c, clientSecretRef: {{name: s, key: k}}}}]"
    );
    router(Portal {
        config: api::Config::from_vars([
            ("FLEET_MULTICA_SERVER_URL", multica),
            ("FLEET_PORTAL_URL", "https://fleet.example"),
        ])
        .unwrap(),
        providers: providers::parse(&providers).unwrap(),
        cookie: cookie_cfg(),
        oidc: portal::oidc::Oidc::new("https://portal.test", Default::default()),
        kube: portal::test_kube_client(kube),
        http: common::http(),
        agent_key: b"k".to_vec(),
        agent_url_override: agent,
        audit: portal::audit::Audit::new(None, Default::default()),
    })
}

fn cookie(s: &Session) -> String {
    let cfg = cookie_cfg();
    let r = (
        session::store(PrivateCookieJar::new(cfg.key.clone()), &cfg, s),
        (),
    )
        .into_response();
    r.headers()[header::SET_COOKIE]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string()
}

async fn kube() -> MockServer {
    let mut web = common::machine("web", "Online", false, &[]);
    web["status"]["runtimes"] = json!([{"id": "rt-1", "workspaceId": "ws-1"}]);
    let k = common::kube_with(
        vec![common::account("alice-1", ISSUER, "sub-1", "u1")],
        vec![web],
    )
    .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/namespaces/fleet-system/secrets/key-alice-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "apiVersion": "v1", "kind": "Secret",
            "metadata": {"name": "key-alice-1", "namespace": "fleet-system"},
            "data": {"token": "bXVsX2tleV8x"} // mul_key_1
        })))
        .with_priority(1)
        .mount(&k)
        .await;
    // agent profiles: gitea and other clash on X, docs fits with both
    use base64::Engine;
    let enc =
        |v: serde_json::Value| base64::engine::general_purpose::STANDARD.encode(v.to_string());
    Mock::given(method("GET"))
        .and(path("/api/v1/namespaces/fleet-system/secrets/envp-alice-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "apiVersion": "v1", "kind": "Secret",
            "metadata": {"name": "envp-alice-1", "namespace": "fleet-system"},
            "data": {
                "gitea.json": enc(json!({"description": "Gitea", "vars": {"X": "1"}, "mcpServers": ["gitea"]})),
                "other.json": enc(json!({"vars": {"X": "2"}})),
                "docs.json": enc(json!({"vars": {"Y": "y"}})),
                "sub_claude_max.json": enc(json!({"harness": "claude", "vars": {"CLAUDE_CODE_OAUTH_TOKEN": "sk-ant-oat01-secret"}})),
                "sub_codex_cx.json": enc(json!({"harness": "codex", "vars": {"OPENAI_API_KEY": "k"}})),
                // which agent uses what (the machine looks up MULTICA_AGENT_ID here)
                "agents.map": enc(json!({"ag-1": {"subscription": "", "profiles": ["user-gitea", "user-gone"]}}))
            }
        })))
        .with_priority(1)
        .mount(&k)
        .await;
    k
}

async fn multica() -> MockServer {
    let m = MockServer::start().await;
    let auth = "Bearer mul_key_1";
    let rt = |id: &str, name: &str| json!({"id": id, "workspace_id": "ws-1", "name": name, "provider": "claude", "status": "online", "visibility": "private", "shared_with": []});
    Mock::given(method("GET"))
        .and(path("/api/workspaces"))
        .and(hdr("authorization", auth))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!([{"id": "ws-1", "name": "Team", "slug": "team"}])),
        )
        .mount(&m)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/runtimes"))
        .and(hdr("x-workspace-id", "ws-1"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!([rt("rt-1", "web box"), rt("rt-9", "laptop")])),
        )
        .mount(&m)
        .await;
    Mock::given(method("GET")).and(path("/api/agents"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            {"id": "ag-1", "workspace_id": "ws-1", "name": "Coder", "runtime_id": "rt-1", "model": "opus"},
            {"id": "ag-2", "workspace_id": "ws-1", "name": "Elsewhere", "runtime_id": "rt-9"}
        ])))
        .mount(&m).await;
    // model discovery goes through Multica: the daemon runs the CLI's own model list
    Mock::given(method("POST"))
        .and(path("/api/runtimes/rt-1/models"))
        .and(hdr("x-workspace-id", "ws-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "req-1", "runtime_id": "rt-1", "status": "completed", "supported": true,
            "models": [
                {"id": "claude-opus-5-5", "label": "Claude Opus 5.5", "default": true,
                 "thinking": {"default_level": "medium", "supported_levels": [
                    {"value": "low", "label": "Low"}, {"value": "high", "label": "High"}]}},
                {"id": "claude-sonnet-5-5", "label": "Claude Sonnet 5.5"}
            ]
        })))
        .mount(&m)
        .await;
    // what the agent is doing: its latest run and the run's transcript
    Mock::given(method("GET"))
        .and(path("/api/agents/ag-1/tasks"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            {"id": "t-1", "status": "running", "issue_identifier": "HOME-22",
             "issue_title": "Implement the features", "started_at": "2026-12-14T18:00:00Z",
             "created_at": "2026-12-14T18:00:00Z"}
        ])))
        .mount(&m)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/tasks/t-1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            {"task_id": "t-1", "seq": 1, "type": "text", "content": "Reading <the> issue"},
            {"task_id": "t-1", "seq": 2, "type": "tool_use", "tool": "Bash", "input": {"command": "cargo test"}}
        ])))
        .mount(&m)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/agents"))
        .and(body_partial_json(
            json!({"name": "Rev", "runtime_id": "rt-1", "max_concurrent_tasks": 50}),
        ))
        .respond_with(ResponseTemplate::new(201).set_body_json(
            json!({"id": "ag-3", "workspace_id": "ws-1", "name": "Rev", "runtime_id": "rt-1"}),
        ))
        .mount(&m)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/agents"))
        .and(body_partial_json(json!({"name": "Sub"})))
        .respond_with(ResponseTemplate::new(201).set_body_json(
            json!({"id": "ag-4", "workspace_id": "ws-1", "name": "Sub", "runtime_id": "rt-1"}),
        ))
        .mount(&m)
        .await;
    for id in ["ag-1", "ag-3", "ag-4"] {
        Mock::given(method("PUT"))
            .and(path(format!("/api/agents/{id}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                json!({"id": id, "workspace_id": "ws-1", "name": "Updated", "runtime_id": "rt-1"}),
            ))
            .mount(&m)
            .await;
    }
    m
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

fn post(uri: &str, s: &Session, form: &str) -> Request<Body> {
    Request::post(uri)
        .header(header::COOKIE, cookie(s))
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(format!("csrf={}&{form}", s.csrf)))
        .unwrap()
}

#[tokio::test]
async fn agents_on_own_machines() {
    let (k, m) = (kube().await, multica().await);
    let s = Session::new(
        "kanidm",
        "sub-1",
        "a@x",
        "Alice",
        false,
        Duration::from_secs(600),
    );
    let get = Request::get("/agents")
        .header(header::COOKIE, cookie(&s))
        .body(Body::empty())
        .unwrap();
    let (st, _, body) = call(app(&k.uri(), &m.uri()), get).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert!(
        body.contains("Coder")
            && body.contains(r#"<span class="tag tag-profile">user-gitea</span>"#),
        "{body}"
    );
    assert!(body.contains(r#"id="agent-ag-1""#), "{body}");
    // activity lives in a tab on the agent detail page; the list has no activity button/dialog
    assert!(
        !body.contains("#activity") && !body.contains(r#"id="agent-activity-"#),
        "{body}"
    );
    // shared providers are offered for Pi/OMP agents; their API key never reaches the page
    assert!(
        body.contains(r#"value="shared:gateway""#) && body.contains("⚡ Internal gateway"),
        "{body}"
    );
    assert!(
        !body.contains("sk-test-literal"),
        "shared provider key leaked: {body}"
    );
    assert!(
        body.contains("gone?"),
        "a missing profile is marked: {body}"
    );
    assert!(!body.contains("Elsewhere") && !body.contains("laptop"));
    // no runtime sharing block any more; forms live in dialogs
    assert!(!body.contains("sharing") && body.contains(r#"id="agent-edit-ag-1""#));
    // what it is doing right now
    assert!(body.contains("state-working") && body.contains("HOME-22 · Implement the features"));
    // profiles as checkboxes with value fingerprints (never values) for the collision check
    assert!(
        body.contains(
            r#"name="profile:user-gitea" data-profile="user-gitea" data-vars="{&#34;X&#34;:&#34;"#
        ),
        "{body}"
    );
    assert!(!body.contains(r#":&#34;1&#34;"#));
    // a shared agent profile of the admins is offered next to the own ones, never its values
    assert!(
        body.contains(r#"name="profile:teamenv" data-profile="teamenv""#)
            && !body.contains("https://team")
            && !body.contains("(Secret team/token)"),
        "{body}"
    );
    // subscriptions: a select on create, never their values; an edit form keeps it fixed
    assert!(
        body.contains("data-subscription")
            && body.contains(r#"value="claude_max" data-harness="claude""#)
    );
    assert!(!body.contains("sk-ant-oat01-secret"));
    let edit = &body[body.find(r#"id="agent-edit-ag-1""#).unwrap()..];
    let edit = &edit[..edit.find("</dialog>").unwrap()];
    assert!(
        edit.contains("Subscription <small class=\"hint\">fixed once created")
            && !edit.contains("name=\"subscription\"")
            && !edit.contains(r#"value="claude_max""#),
        "{edit}"
    );
    // the create dialog is a two-step wizard: step 1 picks machine/CLI/subscription
    // and step 2 picks name plus the rest
    assert!(
        body.contains(r#"data-wizard="1""#)
            && body.contains(r#"data-create-step="1""#)
            && body.contains(r#"data-create-step="2" hidden"#)
            && body.contains(r#"data-create-next"#),
        "{body}"
    );
    let step1 = &body[body.find(r#"data-create-step="1""#).unwrap()..];
    let step1 = &step1[..step1.find(r#"data-create-step="2""#).unwrap()];
    let step2 = &body[body.find(r#"data-create-step="2""#).unwrap()..];
    let step2 = &step2[..step2.find("</form>").unwrap()];
    assert!(
        !step1.contains(r#"name="name""#) && step2.contains(r#"name="name""#),
        "the name field belongs to step 2: {body}"
    );
    assert!(
        !edit.contains(r#"name="runtime_id""#),
        "the CLI is fixed: {edit}"
    );
    assert!(
        !edit.contains(r#"name="description""#),
        "the description is not editable in the portal: {edit}"
    );
    // the page does not wait for model discovery: each form loads its dropdown when it opens
    // (and again when its CLI changes); until then the current model stays selected
    assert!(
        body.contains(r#"data-models="/agents/models?ws=ws-1" data-runtime="rt-1" data-current="opus" data-thinking-current="" data-shared-fixed=""><select name="model"><option value="">Default of the CLI</option><option value="opus" selected>"#),
        "{body}"
    );
    assert!(
        body.contains("opus</option>")
            && body.contains(r#"data-machine="web" title="runtime "#)
            && body.contains(">Claude Code<"),
        "{body}"
    );
    let discovered = |reqs: Vec<wiremock::Request>| {
        reqs.iter()
            .filter(|r| r.url.path().ends_with("/models"))
            .count()
    };
    assert_eq!(discovered(m.received_requests().await.unwrap()), 0);
    // the dropdown lists what the chosen CLI reported, not a hardcoded catalogue
    let models = |q: &str| {
        Request::get(format!("/agents/models?{q}"))
            .header(header::COOKIE, cookie(&s))
            .body(Body::empty())
            .unwrap()
    };
    let (st, _, body) = call(
        app(&k.uri(), &m.uri()),
        models("ws=ws-1&runtime=rt-1&current=claude-sonnet-5-5"),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert!(
        body.contains(r#"<option value="">Default of the CLI (Claude Opus 5.5)</option><option value="claude-opus-5-5" data-thinking="[{&#34;value&#34;:&#34;low&#34;,&#34;label&#34;:&#34;Low&#34;,&#34;description&#34;:&#34;&#34;},{&#34;value&#34;:&#34;high&#34;,&#34;label&#34;:&#34;High&#34;,&#34;description&#34;:&#34;&#34;}]">Claude Opus 5.5</option><option value="claude-sonnet-5-5" data-thinking="[]" selected>Claude Sonnet 5.5</option></select>"#),
        "{body}"
    );
    assert!(body.contains(r#"data-thinking-picker hidden"#), "{body}");
    // a model with a thinking catalog gets the thinking/effort dropdown; one without hides it
    let (_, _, body) = call(
        app(&k.uri(), &m.uri()),
        models("ws=ws-1&runtime=rt-1&current=claude-opus-5-5&thinking=high"),
    )
    .await;
    assert!(
        body.contains(r#"data-thinking-picker>Thinking / effort"#)
            && body.contains(r#"<option value="high" selected>High</option>"#),
        "{body}"
    );
    let (_, _, body) = call(
        app(&k.uri(), &m.uri()),
        models("ws=ws-1&runtime=rt-1&current=claude-sonnet-5-5&thinking=high"),
    )
    .await;
    assert!(body.contains(r#"data-thinking-picker hidden"#), "{body}");
    // a current model the CLI does not offer stays selectable instead of being lost on save
    let (_, _, body) = call(
        app(&k.uri(), &m.uri()),
        models("ws=ws-1&runtime=rt-1&current=opus"),
    )
    .await;
    assert!(
        body.contains(r#"<option value="opus" selected>opus (not offered by this CLI)</option>"#),
        "{body}"
    );
    // another daemon's runtime, or no runtime at all: refused
    let (st, _, _) = call(app(&k.uri(), &m.uri()), models("ws=ws-1&runtime=rt-9")).await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    let (st, _, _) = call(app(&k.uri(), &m.uri()), models("ws=ws-1")).await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    // the non-streaming activity snapshot: escaped transcript of the latest run
    let get = Request::get("/agents/ag-1/activity?ws=ws-1")
        .header(header::COOKIE, cookie(&s))
        .body(Body::empty())
        .unwrap();
    let (st, _, body) = call(app(&k.uri(), &m.uri()), get).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert!(
        body.contains("Reading &#60;the&#62; issue") || body.contains("Reading &lt;the&gt; issue"),
        "{body}"
    );
    assert!(body.contains("cargo test") && body.contains("Bash"));
    let get = Request::get("/agents/ag-2/activity?ws=ws-1")
        .header(header::COOKIE, cookie(&s))
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        call(app(&k.uri(), &m.uri()), get).await.0,
        StatusCode::NOT_FOUND
    );

    // two profiles setting X differently: refused before calling Multica
    let (_, loc, _) = call(
        app(&k.uri(), &m.uri()),
        post(
            "/agents",
            &s,
            "ws=ws-1&name=Rev&runtime_id=rt-1&profile%3Auser-gitea=on&profile%3Auser-other=on",
        ),
    )
    .await;
    assert!(loc.unwrap().contains("same%20variable"));
    let (st, loc, _) = call(
        app(&k.uri(), &m.uri()),
        post(
            "/agents",
            &s,
            "ws=ws-1&name=Rev&runtime_id=rt-1&profile%3Auser-gitea=on&profile%3Auser-docs=on",
        ),
    )
    .await;
    assert_eq!(
        (st, loc.as_deref()),
        (StatusCode::SEE_OTHER, Some("/agents?ws=ws-1"))
    );
    // runtime of another daemon: refused before calling Multica
    let (_, loc, _) = call(
        app(&k.uri(), &m.uri()),
        post("/agents", &s, "ws=ws-1&name=X&runtime_id=rt-9"),
    )
    .await;
    assert!(loc.unwrap().contains("error="));
    // subscriptions: only one of the agent's CLI; it goes first in the chain
    let (_, loc, _) = call(
        app(&k.uri(), &m.uri()),
        post(
            "/agents",
            &s,
            "ws=ws-1&name=Sub&runtime_id=rt-1&subscription=codex_cx",
        ),
    )
    .await;
    assert!(loc.unwrap().contains("Codex"));
    let (_, loc, _) = call(
        app(&k.uri(), &m.uri()),
        post(
            "/agents",
            &s,
            "ws=ws-1&name=Sub&runtime_id=rt-1&subscription=claude_max&profile%3Auser-docs=on",
        ),
    )
    .await;
    assert_eq!(loc.as_deref(), Some("/agents?ws=ws-1"));
    // edit: no profile picked; the runtime is not changed
    let (_, loc, _) = call(
        app(&k.uri(), &m.uri()),
        post(
            "/agents/ag-1",
            &s,
            "ws=ws-1&name=Coder+2&runtime_id=rt-9&model=opus",
        ),
    )
    .await;
    assert_eq!(loc.as_deref(), Some("/agents?ws=ws-1"));
    let (_, loc, _) = call(
        app(&k.uri(), &m.uri()),
        post("/agents/ag-2", &s, "ws=ws-1&name=Y&runtime_id=rt-1"),
    )
    .await;
    assert!(loc.unwrap().contains("error="));

    let sent: Vec<String> = m
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.method.as_str() != "GET")
        .map(|r| format!("{} {}", r.method, r.url.path()))
        .collect();
    assert_eq!(
        sent,
        [
            "POST /api/runtimes/rt-1/models",
            "POST /api/runtimes/rt-1/models",
            "POST /api/runtimes/rt-1/models",
            "POST /api/runtimes/rt-1/models",
            "POST /api/agents",
            "PUT /api/agents/ag-3",
            "POST /api/agents",
            "PUT /api/agents/ag-4",
            "PUT /api/agents/ag-1",
        ]
    );
    let put = m
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .find(|r| r.method.as_str() == "PUT" && r.url.path() == "/api/agents/ag-1")
        .unwrap();
    let put: serde_json::Value = serde_json::from_slice(&put.body).unwrap();
    assert!(put.get("runtime_id").is_none(), "{put}");
    assert_eq!(put["model"], "opus");
    assert_eq!(
        put["description"],
        "Autogenerated: do not edit here. Changes must be done at https://fleet.example/agents?ws=ws-1#agent-ag-1"
    );
    let created = m
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .find(|r| r.method.as_str() == "PUT" && r.url.path() == "/api/agents/ag-3")
        .unwrap();
    let created: serde_json::Value = serde_json::from_slice(&created.body).unwrap();
    assert_eq!(
        created["description"],
        "Autogenerated: do not edit here. Changes must be done at https://fleet.example/agents?ws=ws-1#agent-ag-3"
    );

    // subscription and profiles are kept in the agents map of the profiles Secret, keyed by the
    // agent id (the machine looks up MULTICA_AGENT_ID there), not in the agent's custom env
    use base64::Engine;
    let maps: Vec<serde_json::Value> = common::applied(&k)
        .await
        .into_iter()
        .filter(|(p, _)| p.ends_with("/secrets/envp-alice-1"))
        .map(|(_, body)| match body["data"]["agents.map"].as_str() {
            Some(b) => serde_json::from_slice(
                &base64::engine::general_purpose::STANDARD.decode(b).unwrap(),
            )
            .unwrap(),
            None => serde_json::Value::Null,
        })
        .collect();
    assert_eq!(maps.len(), 3, "{maps:?}");
    assert_eq!(
        maps[0]["ag-3"],
        json!({"subscription": "", "profiles": ["user-docs", "user-gitea"]})
    );
    assert_eq!(
        maps[1]["ag-4"],
        json!({"subscription": "claude_max", "profiles": ["user-docs"]})
    );
    // ag-1 saved without anything keeps an explicit empty entry, so the machine does not wait for
    // one (HOME-122)
    assert_eq!(maps[2]["ag-1"], json!({"subscription": "", "profiles": []}));

    // shared providers are refused for non-Pi CLIs, both on save and in the model picker
    let (_, loc, _) = call(
        app(&k.uri(), &m.uri()),
        post(
            "/agents",
            &s,
            "ws=ws-1&name=Shared&runtime_id=rt-1&subscription=shared%3Agateway&model=gateway%2Fcombo-text",
        ),
    )
    .await;
    assert!(
        loc.unwrap().contains("only%20for%20Pi"),
        "shared provider accepted for claude"
    );
    let (st, _, _) = call(
        app(&k.uri(), &m.uri()),
        Request::get("/agents/models?ws=ws-1&runtime=rt-1&shared=gateway")
            .header(header::COOKIE, cookie(&s))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn agent_detail_shows_effective_configuration() {
    let (k, m) = (kube().await, multica().await);
    let mut s = Session::new(
        "kanidm",
        "sub-1",
        "a@x",
        "Alice",
        false,
        Duration::from_secs(600),
    );
    s.groups = vec!["dev".into()];
    let get = |uri: &str| {
        Request::get(uri)
            .header(header::COOKIE, cookie(&s))
            .body(Body::empty())
            .unwrap()
    };
    let (st, _, body) = call(app(&k.uri(), &m.uri()), get("/agents/ag-1?ws=ws-1")).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert!(
        body.contains("Coder") && body.contains("Claude Code"),
        "{body}"
    );
    assert!(
        body.contains("profile user-gitea") && body.contains("<code>X</code>"),
        "{body}"
    );
    assert!(body.contains(r#"<code class="wrap">1</code>"#), "{body}");
    assert!(body.contains("gitea") && body.contains("stdio"), "{body}");
    assert!(body.contains("gone?"), "{body}");
    assert!(
        body.contains("Environment variables")
            && body.contains("MCP servers")
            && body.contains("Skills"),
        "{body}"
    );
    assert!(
        body.contains(r#"data-tab="activity""#)
            && body
                .contains(r#"data-tab-panel="activity" data-live="/agents/ag-1/stream?ws=ws-1""#)
            && body.contains("data-live-body"),
        "{body}"
    );
    // an agent on another machine's runtime is not visible here
    let (st, _, _) = call(app(&k.uri(), &m.uri()), get("/agents/ag-2?ws=ws-1")).await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    // without ws the route still finds the agent (single-workspace account)
    let (st, _, body) = call(app(&k.uri(), &m.uri()), get("/agents/ag-1")).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert!(body.contains("Coder"), "{body}");
}

/// Every masked variable has a Reveal button, and Reveal returns the value the task gets: the
/// subscription value, a shared profile's secret variable and the shared provider key read from
/// their Secrets (HOME-121).
#[tokio::test]
async fn env_reveal_returns_real_values_of_all_masked_variables() {
    use base64::Engine;
    let b64 = |v: &str| base64::engine::general_purpose::STANDARD.encode(v);
    let mut web = common::machine("web", "Online", false, &[]);
    web["status"]["runtimes"] = json!([{"id": "rt-1", "workspaceId": "ws-1"}]);
    let k = common::kube_with(
        vec![common::account("alice-1", ISSUER, "sub-1", "u1")],
        vec![web],
    )
    .await;
    let secret = |name: &str, data: serde_json::Value| {
        ResponseTemplate::new(200).set_body_json(json!({
            "apiVersion": "v1", "kind": "Secret",
            "metadata": {"name": name, "namespace": "fleet-system"},
            "data": data
        }))
    };
    for (name, data) in [
        ("key-alice-1", json!({"token": b64("mul_key_1")})),
        ("team", json!({"token": b64("team-secret")})),
        ("gw", json!({"key": b64("gw-secret")})),
        (
            "envp-alice-1",
            json!({
                "sub_claude_max.json": b64(&json!({"harness": "claude", "vars": {"CLAUDE_CODE_OAUTH_TOKEN": "sk-ant-oat01-secret"}}).to_string()),
                "docs.json": b64(&json!({"vars": {"Y": "y"}}).to_string()),
                "agents.map": b64(&json!({"ag-1": {"subscription": "claude_max", "shared": "gateway", "profiles": ["teamenv", "user-docs"]}}).to_string())
            }),
        ),
    ] {
        Mock::given(method("GET"))
            .and(path(format!(
                "/api/v1/namespaces/fleet-system/secrets/{name}"
            )))
            .respond_with(secret(name, data))
            .with_priority(1)
            .mount(&k)
            .await;
    }
    // the shared provider delivers its key from a Secret
    Mock::given(method("GET"))
        .and(path(
            "/apis/fleet.multica-community.github.io/v1alpha1/namespaces/fleet-system/pisharedproviders",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "apiVersion": "fleet.multica-community.github.io/v1alpha1",
            "kind": "PiSharedProviderList", "metadata": {},
            "items": [{
                "apiVersion": "fleet.multica-community.github.io/v1alpha1",
                "kind": "PiSharedProvider",
                "metadata": {"name": "gateway", "namespace": "fleet-system"},
                "spec": {"baseUrl": "https://llm.example/v1", "api": "openai-completions",
                         "apiKeySecretRef": {"name": "gw", "key": "key"},
                         "models": [{"id": "m"}]}
            }]
        })))
        .with_priority(1)
        .mount(&k)
        .await;
    let m = multica().await;
    let s = Session::new(
        "kanidm",
        "sub-1",
        "a@x",
        "Alice",
        false,
        Duration::from_secs(600),
    );
    let page = Request::get("/agents/ag-1?ws=ws-1")
        .header(header::COOKIE, cookie(&s))
        .body(Body::empty())
        .unwrap();
    let (st, _, body) = call(app(&k.uri(), &m.uri()), page).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    for name in [
        "CLAUDE_CODE_OAUTH_TOKEN",
        "TEAM_TOKEN",
        "FLEET_PI_GATEWAY_KEY",
    ] {
        assert!(
            body.contains(&format!(r#"data-name="{name}">Reveal</button>"#)),
            "{name}: {body}"
        );
    }
    assert!(!body.contains("(hidden)"), "{body}");
    for secret in [
        "sk-ant-oat01-secret",
        "team-secret",
        "gw-secret",
        "(Secret team/token)",
    ] {
        assert!(!body.contains(secret), "{secret}: {body}");
    }
    let reveal = |name: &str| {
        post(
            "/agents/ag-1/env-reveal",
            &s,
            &format!("ws=ws-1&name={name}"),
        )
    };
    for (name, want) in [
        ("CLAUDE_CODE_OAUTH_TOKEN", "sk-ant-oat01-secret"),
        ("TEAM_TOKEN", "team-secret"),
        ("FLEET_PI_GATEWAY_KEY", "gw-secret"),
    ] {
        let (st, _, body) = call(app(&k.uri(), &m.uri()), reveal(name)).await;
        assert_eq!((st, body.as_str()), (StatusCode::OK, want), "{name}");
    }
    // plain variables are already on the page; unknown ones do not exist
    for name in ["Y", "TEAM_URL", "NOPE"] {
        let (st, _, _) = call(app(&k.uri(), &m.uri()), reveal(name)).await;
        assert_eq!(st, StatusCode::NOT_FOUND, "{name}");
    }
}

/// The working agent's context window from its machine's fleet-agent: an inline meter in the
/// list and a `context` event in the agent Activity tab (HOME-56).
#[tokio::test]
async fn agents_workspace_dropdown_switches_on_change() {
    let k = kube().await;
    let m = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/workspaces"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            {"id": "ws-1", "name": "Alpha", "slug": "alpha"},
            {"id": "ws-2", "name": "Beta", "slug": "beta"}
        ])))
        .mount(&m)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/runtimes"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .mount(&m)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/agents"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .mount(&m)
        .await;
    let s = Session::new(
        "kanidm",
        "sub-1",
        "alice@example.org",
        "Alice",
        false,
        Duration::from_secs(600),
    );
    let page = Request::get("/agents")
        .header(header::COOKIE, cookie(&s))
        .body(Body::empty())
        .unwrap();
    let (st, _, body) = call(app(&k.uri(), &m.uri()), page).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert!(
        body.contains(r#"<select name="ws" aria-label="Workspace" data-auto-submit>"#),
        "{body}"
    );
    assert!(
        body.contains(r#"<option value="ws-2">Beta</option>"#),
        "{body}"
    );
    assert!(
        !body.contains(">Switch<"),
        "the workspace switches on change: {body}"
    );
    let page = Request::get("/agents?ws=ws-2")
        .header(header::COOKIE, cookie(&s))
        .body(Body::empty())
        .unwrap();
    let (st, _, body) = call(app(&k.uri(), &m.uri()), page).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert!(
        body.contains(r#"<option value="ws-2" selected>Beta</option>"#),
        "{body}"
    );
}

#[tokio::test]
async fn agents_show_the_context_window_of_running_tasks() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    let (k, m) = (kube().await, multica().await);
    let agent = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/tasks"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"tasks": [
            {"cli": "claude", "agent_id": "ag-1", "task_id": "t-1",
             "context": {"used": 190000, "window": 200000, "history": [
                 {"t": 0.0, "used": 50000}, {"t": 10.0, "used": 190000}]}}
        ]})))
        .mount(&agent)
        .await;
    let s = Session::new(
        "kanidm",
        "sub-1",
        "a@x",
        "Alice",
        false,
        Duration::from_secs(600),
    );
    let req = |uri: &str| {
        Request::get(uri)
            .header(header::COOKIE, cookie(&s))
            .body(Body::empty())
            .unwrap()
    };
    let a = || app_with_agent(&k.uri(), &m.uri(), Some(agent.uri()));
    let (st, _, body) = call(a(), req("/agents")).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    // the list shows no meter: an agent can run several tasks, each has its own on the Activity tab
    assert!(!body.contains("190k / 200k"), "{body}");
    let (st, _, body) = call(a(), req("/agents/ag-1?ws=ws-1")).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert!(body.contains("data-live-context"), "{body}");

    // the live stream sends the meter as JSON (read until it arrives)
    let resp = a()
        .oneshot(req("/agents/ag-1/stream?ws=ws-1"))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let mut body = resp.into_body();
    let mut text = String::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !text.contains("event: context") && tokio::time::Instant::now() < deadline {
        match tokio::time::timeout_at(deadline, body.frame()).await {
            Ok(Some(Ok(f))) => {
                if let Some(d) = f.data_ref() {
                    text.push_str(&String::from_utf8_lossy(d));
                }
            }
            _ => break,
        }
    }
    let line = text
        .lines()
        .skip_while(|l| *l != "event: context")
        .nth(1)
        .unwrap_or_default();
    let v: serde_json::Value =
        serde_json::from_str(line.strip_prefix("data: ").unwrap_or_default()).expect(&text);
    let v = &v["view"];
    assert_eq!(v["value"], "190k / 200k");
    assert_eq!(
        (v["percent"].as_u64(), v["level"].as_str()),
        (Some(95), Some("meter-full"))
    );
    assert_eq!(v["note"], "handoff threshold 150k");
}

#[tokio::test]
async fn groups_page_lists_shared_and_saves_own_groups() {
    let k = kube().await;
    let m = multica().await;
    let s = Session::new(
        "kanidm",
        "sub-1",
        "alice@example.org",
        "Alice",
        false,
        Duration::from_secs(600),
    );
    let get = Request::get("/groups")
        .header(header::COOKIE, cookie(&s))
        .body(Body::empty())
        .unwrap();
    let (st, _, body) = call(app(&k.uri(), &m.uri()), get).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert!(
        body.contains("reviewers") && body.contains("rev@example.com"),
        "{body}"
    );
    assert!(body.contains("No groups yet"), "{body}");

    let (st, loc, body) = call(
        app(&k.uri(), &m.uri()),
        post(
            "/groups",
            &s,
            "name=team&description=Mine&members=bob%40x.io%0Acarol%40x.io%2C+bob%40X.io",
        ),
    )
    .await;
    assert_eq!(
        (st, loc.as_deref()),
        (StatusCode::SEE_OTHER, Some("/groups")),
        "{body}"
    );
    let (st, _, body) = call(
        app(&k.uri(), &m.uri()),
        post("/groups", &s, "name=bad&members=not-an-email"),
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(body.contains("is not an email address"), "{body}");

    use base64::Engine;
    let saved: Vec<serde_json::Value> = common::applied(&k)
        .await
        .into_iter()
        .filter(|(p, _)| p.ends_with("/secrets/envp-alice-1"))
        .filter_map(|(_, b)| b["data"]["user-groups.map"].as_str().map(String::from))
        .map(|b| {
            serde_json::from_slice(&base64::engine::general_purpose::STANDARD.decode(b).unwrap())
                .unwrap()
        })
        .collect();
    assert_eq!(
        saved,
        [json!({"team": {"description": "Mine", "members": ["bob@x.io", "carol@x.io"]}})]
    );
}

#[tokio::test]
async fn agents_are_shared_with_one_user_group() {
    let k = kube().await;
    let m = multica().await;
    let s = Session::new(
        "kanidm",
        "sub-1",
        "alice@example.org",
        "Alice",
        false,
        Duration::from_secs(600),
    );
    let page = Request::get("/agents?ws=ws-1")
        .header(header::COOKIE, cookie(&s))
        .body(Body::empty())
        .unwrap();
    let (st, _, body) = call(app(&k.uri(), &m.uri()), page).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert!(
        body.contains("Private (only you)") && body.contains("value=\"reviewers\""),
        "{body}"
    );
    let (_, loc, _) = call(
        app(&k.uri(), &m.uri()),
        post(
            "/agents/ag-1",
            &s,
            "ws=ws-1&name=Coder&model=opus&group=user-nope",
        ),
    )
    .await;
    let loc = loc.unwrap();
    assert!(loc.contains("not") && loc.contains("available"), "{loc}");
    let (_, loc, _) = call(
        app(&k.uri(), &m.uri()),
        post(
            "/agents/ag-1",
            &s,
            "ws=ws-1&name=Coder&model=opus&group=reviewers",
        ),
    )
    .await;
    assert_eq!(loc.as_deref(), Some("/agents?ws=ws-1"));
    use base64::Engine;
    let maps: Vec<serde_json::Value> = common::applied(&k)
        .await
        .into_iter()
        .filter(|(p, _)| p.ends_with("/secrets/envp-alice-1"))
        .filter_map(|(_, b)| b["data"]["agents.map"].as_str().map(String::from))
        .map(|b| {
            serde_json::from_slice(&base64::engine::general_purpose::STANDARD.decode(b).unwrap())
                .unwrap()
        })
        .collect();
    assert_eq!(maps.len(), 1, "{maps:?}");
    assert_eq!(maps[0]["ag-1"]["group"], "reviewers");
    // the agent was not private before: no permission change from the portal (the controller
    // applies the group)
    let puts: Vec<serde_json::Value> = m
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|r| r.method.as_str() == "PUT")
        .map(|r| serde_json::from_slice(&r.body).unwrap())
        .collect();
    assert!(
        puts.iter().all(|b| b.get("permission_mode").is_none()),
        "{puts:?}"
    );
}
