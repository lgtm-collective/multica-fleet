//! Demo portal for the README screenshots (`docs/screenshots/`): the real router against mocked
//! Kubernetes, Multica and fleet-agent APIs with sample data. Ignored; run it by hand:
//!
//! ```sh
//! FLEET_DEMO_PORT=8099 cargo test --workspace -- --ignored --nocapture screenshots::demo_portal
//! ```
//!
//! It prints the session cookie to set for `http://127.0.0.1:<port>` and serves until killed.

use std::time::Duration;

use axum::http::header;
use axum::response::IntoResponse;
use axum_extra::extract::PrivateCookieJar;
use portal::session::{self, CookieConfig, Session};
use portal::{Portal, providers, router};
use serde_json::{Value, json};
use wiremock::matchers::{method, path, path_regex};
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::common;

const ISSUER: &str = "https://id.example/oauth2/openid/fleet";

fn machine(name: &str, display: &str, profile: &str, phase: &str, tasks: u32) -> Value {
    json!({
        "apiVersion": "fleet.multica-community.github.io/v1alpha1", "kind": "Machine",
        "metadata": {"name": name, "namespace": "fleet-alice-1",
                     "creationTimestamp": "2026-12-01T09:00:00Z"},
        "spec": {"displayName": display, "profile": profile, "paused": phase == "Paused"},
        "status": {"phase": phase, "node": "worker-2", "activeTasks": tasks,
                   "image": "ghcr.io/lgtm-collective/multica-fleet-machine:sha-18c52d5",
                   "runtimes": [{"id": format!("rt-{name}"), "workspaceId": "ws-1"}],
                   "pendingChanges": []}
    })
}

fn profile(name: &str, description: &str, docker: bool, cpu: &str, mem: &str) -> Value {
    json!({
        "apiVersion": "fleet.multica-community.github.io/v1alpha1", "kind": "MachineProfile",
        "metadata": {"name": name, "namespace": "fleet-system"},
        "spec": {
            "description": description,
            "image": "ghcr.io/lgtm-collective/multica-fleet-machine:sha-18c52d5",
            "runtimeClassName": "kata-qemu",
            "docker": {"enabled": docker},
            "clis": ["claude", "codex", "pi"],
            "maxConcurrentTasks": 4,
            "resources": {"cpuRequest": "1", "memoryRequest": "4Gi", "cpuLimit": cpu, "memoryLimit": mem}
        }
    })
}

async fn kube() -> MockServer {
    let machines = vec![
        machine("dev", "Dev box", "default", "Online", 2),
        machine("gpu", "GPU runner", "large", "Online", 1),
        machine("review", "Reviews", "default", "Paused", 0),
    ];
    let k = common::kube_with(
        vec![common::account("alice-1", ISSUER, "sub-1", "u1")],
        machines,
    )
    .await;
    Mock::given(method("GET"))
        .and(path(format!(
            "{}/fleet-system/machineprofiles",
            common::NS_API
        )))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "apiVersion": "fleet.multica-community.github.io/v1alpha1",
            "kind": "MachineProfileList", "metadata": {},
            "items": [
                profile("default", "Standard machine with Docker and Nix", true, "8", "16Gi"),
                profile("large", "Big builds: 16 CPUs, 64 GiB", true, "16", "64Gi"),
                profile("light", "No Docker, small footprint", false, "2", "8Gi"),
            ]
        })))
        .with_priority(1)
        .mount(&k)
        .await;
    // Both MCP servers for everyone (the shared fixture limits "gitea" to group "dev").
    Mock::given(method("GET"))
        .and(path(format!("{}/fleet-system/mcpservers", common::NS_API)))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "apiVersion": "fleet.multica-community.github.io/v1alpha1",
            "kind": "McpServerList", "metadata": {},
            "items": [
                {"apiVersion": "fleet.multica-community.github.io/v1alpha1", "kind": "McpServer",
                 "metadata": {"name": "docs", "namespace": "fleet-system"},
                 "spec": {"url": "https://docs.example/mcp", "description": "Docs search"}},
                {"apiVersion": "fleet.multica-community.github.io/v1alpha1", "kind": "McpServer",
                 "metadata": {"name": "gitea", "namespace": "fleet-system"},
                 "spec": {"command": "gitea-mcp", "description": "Gitea issues and PRs",
                          "env": {"GITEA_TOKEN": "${GITEA_TOKEN}"}}}
            ]
        })))
        .with_priority(1)
        .mount(&k)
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
    use base64::Engine;
    let enc = |v: Value| base64::engine::general_purpose::STANDARD.encode(v.to_string());
    Mock::given(method("GET"))
        .and(path("/api/v1/namespaces/fleet-system/secrets/envp-alice-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "apiVersion": "v1", "kind": "Secret",
            "metadata": {"name": "envp-alice-1", "namespace": "fleet-system"},
            "data": {
                "gitea.json": enc(json!({"description": "Gitea access", "vars": {"GITEA_URL": "https://git.example", "GITEA_TOKEN": "demo"},
                                         "secretVars": ["GITEA_TOKEN"], "mcpServers": ["gitea"]})),
                "docs.json": enc(json!({"description": "Docs search", "mcpServers": ["docs"]})),
                "sub_claude_max.json": enc(json!({"harness": "claude", "vars": {"CLAUDE_CODE_OAUTH_TOKEN": "sk-ant-oat01-x"}})),
                "sub_codex_team.json": enc(json!({"harness": "codex", "vars": {"OPENAI_API_KEY": "sk-x"}})),
                "agents.map": enc(json!({
                    "ag-1": {"subscription": "claude_max", "profiles": ["user-gitea", "user-docs"]},
                    "ag-2": {"subscription": "codex_team", "profiles": ["user-docs"]}
                }))
            }
        })))
        .with_priority(1)
        .mount(&k)
        .await;
    Mock::given(method("GET"))
        .and(path_regex("^/api/v1/namespaces/fleet-alice-1/pods/[a-z]+-0/log$"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            "entrypoint: docker disk mounted at /data/docker\nentrypoint: starting fleet-agent on :8443\nentrypoint: multica daemon started\n",
        ))
        .mount(&k)
        .await;
    k
}

async fn multica() -> MockServer {
    let m = MockServer::start().await;
    let rt = |id: &str, name: &str, provider: &str| {
        json!({"id": id, "workspace_id": "ws-1", "name": name,
        "provider": provider, "status": "online", "visibility": "private", "shared_with": []})
    };
    Mock::given(method("GET"))
        .and(path("/api/me"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"id": "u1", "email": "alice@example.org", "name": "Alice"})),
        )
        .mount(&m)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/workspaces"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(
                json!([{"id": "ws-1", "name": "Platform team", "slug": "platform"}]),
            ),
        )
        .mount(&m)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/runtimes"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            rt("rt-dev", "Dev box", "claude"),
            rt("rt-gpu", "GPU runner", "codex")
        ])))
        .mount(&m)
        .await;
    Mock::given(method("GET")).and(path("/api/agents"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            {"id": "ag-1", "workspace_id": "ws-1", "name": "Coder", "runtime_id": "rt-dev", "model": "claude-opus-5-5"},
            {"id": "ag-2", "workspace_id": "ws-1", "name": "Reviewer", "runtime_id": "rt-gpu", "model": "gpt-5.5"}
        ])))
        .mount(&m).await;
    Mock::given(method("POST"))
        .and(path_regex("^/api/runtimes/[a-z-]+/models$"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "req-1", "runtime_id": "rt-dev", "status": "completed", "supported": true,
            "models": [
                {"id": "claude-opus-5-5", "label": "Claude Opus 5.5", "default": true},
                {"id": "claude-sonnet-5-5", "label": "Claude Sonnet 5.5"}
            ]
        })))
        .mount(&m)
        .await;
    Mock::given(method("GET"))
        .and(path_regex("^/api/agents/ag-[0-9]/tasks$"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            {"id": "t-1", "status": "running", "issue_identifier": "HOME-22",
             "issue_title": "Add retry to the backup job", "started_at": "2026-12-23T20:40:00Z",
             "created_at": "2026-12-23T20:40:00Z"}
        ])))
        .mount(&m)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/tasks/t-1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            {"task_id": "t-1", "seq": 1, "type": "text", "content": "Reading the issue and the backup controller"},
            {"task_id": "t-1", "seq": 2, "type": "tool_use", "tool": "Bash", "input": {"command": "cargo test --workspace -- backup"}}
        ])))
        .mount(&m)
        .await;
    m
}

/// fleet-agent of every machine (the token is not checked here).
async fn agent() -> MockServer {
    let a = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/status"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "daemon_reachable": true, "active_task_count": 2, "daemon": {"version": "0.15.0"}
        })))
        .mount(&a)
        .await;
    Mock::given(method("GET"))
        .and(path("/v1/disk"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            {"path": "/home/agent", "size_bytes": 5368709120u64, "used_bytes": 1288490188u64, "avail_bytes": 4080218932u64},
            {"path": "/data", "size_bytes": 107374182400u64, "used_bytes": 41875931136u64, "avail_bytes": 65498251264u64},
            {"path": "/data/docker", "size_bytes": 53687091200u64, "used_bytes": 19327352832u64, "avail_bytes": 34359738368u64}
        ])))
        .mount(&a)
        .await;
    Mock::given(method("GET"))
        .and(path("/v1/tasks"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"tasks": [
            {"cli": "claude", "agent_id": "ag-1", "workspace_id": "ws-1", "model": "claude-opus-5-5",
             "running_seconds": 1450.0, "cpu": 182.4, "rss": 2147483648u64, "children": ["cargo", "rustc", "rustc"],
             "context": {"used": 312000, "window": 1000000, "model": "claude-opus-5-5", "compactions": 0,
                         "history": [{"t": 0.0, "used": 20000}, {"t": 600.0, "used": 180000}, {"t": 1400.0, "used": 312000}]}},
            {"cli": "codex", "agent_id": "ag-2", "workspace_id": "ws-1", "model": "gpt-5.5",
             "running_seconds": 320.0, "cpu": 12.0, "rss": 402653184u64, "children": ["git"],
             "context": {"used": 64000, "window": 400000, "model": "gpt-5.5", "compactions": 0,
                         "history": [{"t": 0.0, "used": 12000}, {"t": 300.0, "used": 64000}]}}
        ]})))
        .mount(&a)
        .await;
    let history: Vec<Value> = (0..60)
        .map(|i| {
            let f = i as f64;
            let cpu = 20.0 + 35.0 * (f / 6.0).sin().abs() + if i > 40 { 25.0 } else { 0.0 };
            json!({"t": f * 10.0, "cpu_percent": cpu, "mem_used": (3.0e9 + 2.5e9 * (f / 60.0)) as u64,
                   "procs_cores": cpu / 25.0, "procs_rss": (1.5e9 + 1.0e9 * (f / 60.0)) as u64,
                   "rx_rate": 40000.0 + 30000.0 * (f / 4.0).cos().abs(), "tx_rate": 8000.0 + 4000.0 * (f / 5.0).sin().abs()})
        })
        .collect();
    Mock::given(method("GET"))
        .and(path("/v1/stats"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "interval_seconds": 10.0,
            "latest": {"cpus": 8, "load": [2.4, 1.9, 1.2], "mem_total": 17179869184u64,
                       "process_count": 87, "rx_total": 1288490188u64, "tx_total": 214748364u64},
            "history": history
        })))
        .mount(&a)
        .await;
    Mock::given(method("GET"))
        .and(path("/v1/usage"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
        .mount(&a)
        .await;
    a
}

#[tokio::test]
#[ignore = "demo server for screenshots, runs until killed"]
async fn demo_portal() {
    let port: u16 = std::env::var("FLEET_DEMO_PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(8099);
    let (k, m, a) = (kube().await, multica().await, agent().await);
    let url = format!("http://127.0.0.1:{port}");
    let providers = format!(
        "providers: [{{id: kanidm, displayName: Kanidm, issuer: '{ISSUER}', clientID: c, clientSecretRef: {{name: s, key: k}}}}]"
    );
    let cookie = CookieConfig {
        key: session::key_from_bytes(&[7; 64]).unwrap(),
        secure: false,
        ttl: Duration::from_secs(24 * 3600),
    };
    let s = Session::new(
        "kanidm",
        "sub-1",
        "alice@example.org",
        "Alice",
        true,
        Duration::from_secs(24 * 3600),
    );
    let set = (
        session::store(PrivateCookieJar::new(cookie.key.clone()), &cookie, &s),
        (),
    )
        .into_response();
    let set = set.headers()[header::SET_COOKIE]
        .to_str()
        .unwrap()
        .to_string();
    let app = router(Portal {
        config: api::Config::from_vars([
            ("FLEET_MULTICA_SERVER_URL", m.uri().as_str()),
            ("FLEET_MULTICA_APP_URL", "https://multica.example"),
            ("FLEET_PORTAL_URL", url.as_str()),
            ("FLEET_DEFAULT_MAX_MACHINES_PER_USER", "5"),
        ])
        .unwrap(),
        providers: providers::parse(&providers).unwrap(),
        cookie,
        oidc: portal::oidc::Oidc::new(&url, Default::default()),
        kube: portal::test_kube_client(&k.uri()),
        http: common::http(),
        agent_key: b"demo-agent-key".to_vec(),
        agent_url_override: Some(a.uri()),
        audit: portal::audit::Audit::new(None, Default::default()),
    });
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
        .await
        .unwrap();
    println!("demo portal on {url}");
    println!("COOKIE {}", set.split(';').next().unwrap());
    axum::serve(listener, app).await.unwrap();
}
