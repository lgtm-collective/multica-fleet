//! Shared helpers: a mock Kubernetes API (wiremock) for the portal's reads and writes.
#![allow(dead_code)]

use std::sync::OnceLock;

use serde_json::{Value, json};
use wiremock::matchers::{method, path, path_regex};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// Shared HTTP client for portal integration tests (building reqwest clients with TLS roots is
/// surprisingly expensive; one per test process is enough and keeps the suite fast).
pub fn http() -> reqwest::Client {
    static HTTP: OnceLock<reqwest::Client> = OnceLock::new();
    HTTP.get_or_init(reqwest::Client::new).clone()
}

pub const ACCOUNTS: &str = "/apis/fleet.multica-community.github.io/v1alpha1/accounts";

pub fn account(name: &str, issuer: &str, subject: &str, multica_user: &str) -> Value {
    json!({
        "apiVersion": "fleet.multica-community.github.io/v1alpha1",
        "kind": "Account",
        "metadata": {"name": name},
        "spec": {
            "owner": {"issuer": issuer, "subject": subject, "email": "alice@example.org"},
            "multica": {"userID": multica_user,
                        "keySecretRef": {"namespace": "fleet-system", "name": format!("key-{name}")}}
        }
    })
}

/// Mock API server answering `GET accounts` with `items` (label selectors are not evaluated) and
/// accepting server-side applies of Secrets and Accounts.
pub async fn kube(items: Vec<Value>) -> MockServer {
    kube_with(items, vec![]).await
}

pub const NS_API: &str = "/apis/fleet.multica-community.github.io/v1alpha1/namespaces";

pub fn machine(name: &str, phase: &str, paused: bool, pending: &[&str]) -> Value {
    json!({
        "apiVersion": "fleet.multica-community.github.io/v1alpha1", "kind": "Machine",
        "metadata": {"name": name},
        "spec": {"displayName": format!("{name} box"), "profile": "default", "paused": paused},
        "status": {"phase": phase, "node": "n1", "activeTasks": 1, "pendingChanges": pending}
    })
}

fn list(kind: &str, items: Vec<Value>) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({
        "apiVersion": "fleet.multica-community.github.io/v1alpha1",
        "kind": kind, "metadata": {}, "items": items,
    }))
}

/// Like `kube`, plus `machines` in every account namespace, one shared profile `default`
/// (in `fleet-system`), and accepted Machine applies, merge patches and deletes.
pub async fn kube_with(items: Vec<Value>, machines: Vec<Value>) -> MockServer {
    let s = MockServer::start().await;
    let one = format!("^{NS_API}/fleet-[a-z0-9-]+/machines/([a-z0-9-]+)$");
    Mock::given(method("GET"))
        .and(path_regex(format!("^{NS_API}/fleet-[a-z0-9-]+/machines$")))
        .respond_with(list("MachineList", machines.clone()))
        .mount(&s)
        .await;
    Mock::given(method("GET"))
        .and(path(
            "/apis/fleet.multica-community.github.io/v1alpha1/machines",
        ))
        .respond_with(list("MachineList", machines.clone()))
        .mount(&s)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/nodes"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "apiVersion": "v1", "kind": "NodeList", "metadata": {},
            "items": [{"metadata": {"name": "n1"},
                       "status": {"allocatable": {"cpu": "16", "memory": "64Gi"}}}]
        })))
        .mount(&s)
        .await;
    for m in &machines {
        let name = m["metadata"]["name"].as_str().unwrap().to_string();
        Mock::given(method("GET"))
            .and(path_regex(format!(
                "^{NS_API}/fleet-[a-z0-9-]+/machines/{name}$"
            )))
            .respond_with(ResponseTemplate::new(200).set_body_json(m.clone()))
            .mount(&s)
            .await;
    }
    Mock::given(method("GET"))
        .and(path_regex(one.clone()))
        .respond_with(ResponseTemplate::new(404).set_body_json(json!({
            "kind": "Status", "apiVersion": "v1", "status": "Failure",
            "reason": "NotFound", "code": 404, "message": "not found"
        })))
        .mount(&s)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("{NS_API}/fleet-system/machineprofiles")))
        .respond_with(list(
            "MachineProfileList",
            vec![json!({
                "apiVersion": "fleet.multica-community.github.io/v1alpha1", "kind": "MachineProfile",
                "metadata": {"name": "default", "namespace": "fleet-system"},
                "spec": {"image": "img:1"}
            })],
        ))
        .mount(&s)
        .await;
    Mock::given(method("GET"))
        .and(path_regex(format!(
            "^{NS_API}/fleet-[a-z0-9-]+/machineprofiles$"
        )))
        .respond_with(list("MachineProfileList", vec![]))
        .mount(&s)
        .await;
    let prof = format!("^{NS_API}/fleet-[a-z0-9-]+/machineprofiles/[a-z0-9-]+$");
    Mock::given(method("GET"))
        .and(path_regex(prof.clone()))
        .respond_with(ResponseTemplate::new(404).set_body_json(json!({
            "kind": "Status", "apiVersion": "v1", "status": "Failure",
            "reason": "NotFound", "code": 404, "message": "not found"
        })))
        .mount(&s)
        .await;
    Mock::given(wiremock::matchers::any())
        .and(path_regex(prof))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "apiVersion": "fleet.multica-community.github.io/v1alpha1", "kind": "MachineProfile",
            "metadata": {"name": "x"}, "spec": {"image": "img:1"}
        })))
        .mount(&s)
        .await;
    Mock::given(wiremock::matchers::any())
        .and(path_regex(one))
        .respond_with(ResponseTemplate::new(200).set_body_json(machine("x", "Pending", false, &[])))
        .mount(&s)
        .await;
    Mock::given(method("GET"))
        .and(path(ACCOUNTS))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "apiVersion": "fleet.multica-community.github.io/v1alpha1",
            "kind": "AccountList", "metadata": {}, "items": items,
        })))
        .mount(&s)
        .await;
    // MCP servers: "docs" for everyone, "gitea" for group "dev"
    Mock::given(method("GET"))
        .and(path(format!("{NS_API}/fleet-system/mcpservers")))
        .respond_with(list(
            "McpServerList",
            vec![
                json!({
                    "apiVersion": "fleet.multica-community.github.io/v1alpha1", "kind": "McpServer",
                    "metadata": {"name": "docs", "namespace": "fleet-system"},
                    "spec": {"url": "https://docs.example/mcp", "description": "Docs search"}
                }),
                json!({
                    "apiVersion": "fleet.multica-community.github.io/v1alpha1", "kind": "McpServer",
                    "metadata": {"name": "gitea", "namespace": "fleet-system"},
                    "spec": {"command": "gitea-mcp", "groups": ["dev"],
                             "env": {"GITEA_TOKEN": "${GITEA_TOKEN}"}}
                }),
            ],
        ))
        .mount(&s)
        .await;
    // Pi shared providers: one valid provider available to everyone (key must never reach the UI)
    Mock::given(method("GET"))
        .and(path(format!("{NS_API}/fleet-system/pisharedproviders")))
        .respond_with(list(
            "PiSharedProviderList",
            vec![json!({
                "apiVersion": "fleet.multica-community.github.io/v1alpha1",
                "kind": "PiSharedProvider",
                "metadata": {"name": "gateway", "namespace": "fleet-system"},
                "spec": {
                    "displayName": "Internal gateway",
                    "description": "Internal LLM gateway",
                    "baseUrl": "https://llm.example/v1",
                    "api": "openai-completions",
                    "apiKey": "sk-test-literal",
                    "models": [
                        {"id": "combo-text", "name": "Text"},
                        {"id": "combo-research", "name": "Research"}
                    ]
                }
            })],
        ))
        .mount(&s)
        .await;
    // Shared agent profiles: "teamenv" for everyone (one plain, one secret variable)
    Mock::given(method("GET"))
        .and(path(format!("{NS_API}/fleet-system/sharedagentprofiles")))
        .respond_with(list(
            "SharedAgentProfileList",
            vec![json!({
                "apiVersion": "fleet.multica-community.github.io/v1alpha1",
                "kind": "SharedAgentProfile",
                "metadata": {"name": "teamenv", "namespace": "fleet-system"},
                "spec": {
                    "description": "Team defaults",
                    "vars": {"TEAM_URL": "https://team"},
                    "secretVars": {"TEAM_TOKEN": {"name": "team", "key": "token"}}
                }
            })],
        ))
        .mount(&s)
        .await;
    // Shared user groups: "reviewers" for everyone
    Mock::given(method("GET"))
        .and(path(format!("{NS_API}/fleet-system/sharedusergroups")))
        .respond_with(list(
            "SharedUserGroupList",
            vec![json!({
                "apiVersion": "fleet.multica-community.github.io/v1alpha1",
                "kind": "SharedUserGroup",
                "metadata": {"name": "reviewers", "namespace": "fleet-system"},
                "spec": {"description": "Code reviewers", "members": ["rev@example.com"]}
            })],
        ))
        .mount(&s)
        .await;
    // Shared skill sets: "team" for everyone, "devops" for group dev, one invalid
    Mock::given(method("GET"))
        .and(path(format!("{NS_API}/fleet-system/sharedskillsets")))
        .respond_with(list(
            "SharedSkillsetList",
            vec![
                json!({
                    "apiVersion": "fleet.multica-community.github.io/v1alpha1",
                    "kind": "SharedSkillset",
                    "metadata": {"name": "team", "namespace": "fleet-system"},
                    "spec": {
                        "description": "Shared team skills",
                        "skills": {"review": "---\nname: review\ndescription: Review\n---\n# Review\n"}
                    }
                }),
                json!({
                    "apiVersion": "fleet.multica-community.github.io/v1alpha1",
                    "kind": "SharedSkillset",
                    "metadata": {"name": "devops", "namespace": "fleet-system"},
                    "spec": {
                        "description": "DevOps skills",
                        "groups": ["dev"],
                        "skills": {"ci": "# CI\n"}
                    }
                }),
                json!({
                    "apiVersion": "fleet.multica-community.github.io/v1alpha1",
                    "kind": "SharedSkillset",
                    "metadata": {"name": "broken", "namespace": "fleet-system"},
                    "spec": {"skills": {"bad/name": "x"}}
                }),
                json!({
                    "apiVersion": "fleet.multica-community.github.io/v1alpha1",
                    "kind": "SharedSkillset",
                    "metadata": {"name": "gitdocs", "namespace": "fleet-system"},
                    "spec": {
                        "description": "Git docs",
                        "source": {"git": {"url": "https://git.example/skills.git", "ref": "main", "interval": "30m"}}
                    },
                    "status": {
                        "resolvedRef": "main",
                        "resolvedCommit": "0123456789abcdef",
                        "lastSyncedAt": "2026-01-01T00:00:00Z",
                        "lastCheckedAt": "2026-01-01T00:00:00Z",
                        "conditions": [{"type": "Synced", "status": "True", "reason": "Synced", "message": "1 skills"}]
                    }
                })
            ],
        ))
        .mount(&s)
        .await;
    // Resolved Git skill set cache ConfigMaps in fleet-system
    Mock::given(method("GET"))
        .and(path("/api/v1/namespaces/fleet-system/configmaps"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "apiVersion": "v1", "kind": "ConfigMapList", "metadata": {},
            "items": [{
                "apiVersion": "v1", "kind": "ConfigMap",
                "metadata": {
                    "name": "shared-skillset-gitdocs",
                    "namespace": "fleet-system",
                    "labels": {"fleet.multica-community.github.io/shared-skillset-cache": "true"}
                },
                "data": {"skills": "{\"guide\": \"# Guide\\n\"}"}
            }]
        })))
        .mount(&s)
        .await;
    Mock::given(method("GET"))
        .and(path_regex(
            "^/api/v1/namespaces/fleet-system/secrets/[a-z0-9-]+$",
        ))
        .respond_with(ResponseTemplate::new(404).set_body_json(json!({
            "kind": "Status", "apiVersion": "v1", "status": "Failure",
            "reason": "NotFound", "code": 404, "message": "not found"
        })))
        .mount(&s)
        .await;
    Mock::given(method("DELETE"))
        .and(path_regex(
            "^/api/v1/namespaces/fleet-system/secrets/[a-z0-9-]+$",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "kind": "Status", "apiVersion": "v1", "status": "Success"
        })))
        .mount(&s)
        .await;
    Mock::given(method("PATCH"))
        .and(path_regex("^/api/v1/namespaces/fleet-system/secrets/[a-z0-9-]+$"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "apiVersion": "v1", "kind": "Secret", "metadata": {"name": "x", "namespace": "fleet-system"}
        })))
        .mount(&s)
        .await;
    Mock::given(method("PATCH"))
        .and(path_regex(format!("^{ACCOUNTS}/[a-z0-9-]+$")))
        .respond_with(ResponseTemplate::new(200).set_body_json(account("x", "i", "s", "u")))
        .mount(&s)
        .await;
    s
}

/// Bodies of the PATCH requests the portal sent, as (path, JSON).
pub async fn applied(s: &MockServer) -> Vec<(String, Value)> {
    s.received_requests()
        .await
        .unwrap_or_default()
        .into_iter()
        .filter(|r| matches!(r.method.as_str(), "PATCH" | "DELETE"))
        .map(|r| {
            let body = serde_json::from_slice(&r.body).unwrap_or(Value::Null);
            (format!("{} {}", r.method, r.url.path()), body)
        })
        .collect()
}
