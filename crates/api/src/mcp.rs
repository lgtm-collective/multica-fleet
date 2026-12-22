//! `McpServer`: an MCP server users may add to their agent profiles. Declarative only, like
//! `MachineProfile`: admins manage them in `fleet-system` (kubectl / GitOps), each assigned to one
//! or more OIDC groups. A user sees (and can pick) a server when they are in one of its groups; a
//! server without groups is available to everyone. The portal never writes them and offers no MCP
//! configuration of its own.
//!
//! An agent profile stores only the server *names* (`mcpServers`); the controller resolves them
//! from the current `McpServer` resources and the account's groups every time it copies the
//! profiles into the account namespace, so admin edits and group changes reach the machines
//! without anyone saving the profile again. Secrets go into the server config as `${VAR}`
//! placeholders, filled in per task from the variables of the agent's profiles.

use std::collections::BTreeMap;

use kube::CustomResource;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

#[derive(CustomResource, Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[kube(
    group = "fleet.multica-community.github.io",
    version = "v1alpha1",
    kind = "McpServer",
    namespaced,
    shortname = "fmcp",
    category = "fleet",
    printcolumn(name = "Type", type_ = "string", json_path = ".spec.type"),
    printcolumn(
        name = "Description",
        type_ = "string",
        json_path = ".spec.description"
    )
)]
#[serde(rename_all = "camelCase")]
pub struct McpServerSpec {
    /// One line shown to users.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// OIDC groups whose members may use the server; empty: every user.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub groups: Vec<String>,
    /// `stdio`, `http` or `sse`; empty: `stdio` with a command, `http` with a url.
    #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
    pub type_: Option<String>,
    /// stdio: the command (on the machine) and its arguments.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    /// stdio: environment of the server; values may be `${VAR}` placeholders.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// http/sse: the endpoint (may be a `${VAR}` placeholder).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// http/sse: request headers; values may be `${VAR}` placeholders.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    /// Seconds, 1–3600.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout: Option<u32>,
    /// Only for these CLIs (`claude`, `codex`, `pi`, `omp`); empty: all.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub harnesses: Vec<String>,
}

/// Server name rule of the machine image (`agent_profiles.SERVER_NAME`).
pub fn valid_name(n: &str) -> bool {
    (1..=64).contains(&n.len())
        && n.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Effective transport.
pub fn kind(s: &McpServerSpec) -> &str {
    match s.type_.as_deref() {
        Some("streamable-http") => "http",
        Some(t) => t,
        None if s.command.is_some() => "stdio",
        None => "http",
    }
}

/// Consistency check; an invalid server is never handed to a machine.
pub fn validate(name: &str, s: &McpServerSpec) -> Result<(), String> {
    if !valid_name(name) {
        return Err("name: 1–64 characters of A-Z a-z 0-9 _ -".into());
    }
    match kind(s) {
        "stdio" => {
            if s.command.as_deref().is_none_or(|c| c.trim().is_empty()) {
                return Err("a stdio server needs a command".into());
            }
            if s.url.is_some() || !s.headers.is_empty() {
                return Err("url and headers are for http/sse servers".into());
            }
        }
        "http" | "sse" => {
            let url = s.url.as_deref().unwrap_or_default();
            if !(url.starts_with("http://") || url.starts_with("https://") || url.starts_with("${"))
            {
                return Err(format!("an {} server needs an http(s) url", kind(s)));
            }
            if s.command.is_some() || !s.args.is_empty() || !s.env.is_empty() || s.cwd.is_some() {
                return Err("command, args, env and cwd are for stdio servers".into());
            }
        }
        other => return Err(format!("type {other:?}: stdio, http or sse")),
    }
    if s.timeout.is_some_and(|t| !(1..=3600).contains(&t)) {
        return Err("timeout: 1–3600 seconds".into());
    }
    if let Some(h) = s
        .harnesses
        .iter()
        .find(|h| !crate::KNOWN_CLIS.contains(&h.as_str()))
    {
        return Err(format!("harnesses: unknown CLI {h:?}"));
    }
    Ok(())
}

/// A user in one of `groups` may use the server (no groups: everyone).
pub fn allowed(s: &McpServerSpec, groups: &[String]) -> bool {
    s.groups.is_empty() || s.groups.iter().any(|g| groups.contains(g))
}

/// The server in the machine image's profile format (`mcp.<name>` of an env profile).
pub fn server_config(s: &McpServerSpec) -> Value {
    let mut m = Map::new();
    m.insert("type".into(), json!(kind(s)));
    if kind(s) == "stdio" {
        m.insert(
            "command".into(),
            json!(s.command.clone().unwrap_or_default()),
        );
        m.insert("args".into(), json!(s.args));
        if !s.env.is_empty() {
            m.insert("env".into(), json!(s.env));
        }
        if let Some(c) = &s.cwd {
            m.insert("cwd".into(), json!(c));
        }
    } else {
        m.insert("url".into(), json!(s.url.clone().unwrap_or_default()));
        if !s.headers.is_empty() {
            m.insert("headers".into(), json!(s.headers));
        }
    }
    if let Some(t) = s.timeout {
        m.insert("timeout".into(), json!(t));
    }
    if !s.description.is_empty() {
        m.insert("description".into(), json!(s.description));
    }
    if !s.harnesses.is_empty() {
        m.insert("harnesses".into(), json!(s.harnesses));
    }
    Value::Object(m)
}

/// `${VAR}` / `${VAR:-default}` placeholders without a default: variables the agent's profiles
/// must provide.
pub fn placeholders(s: &McpServerSpec) -> Vec<String> {
    let mut texts: Vec<&str> = vec![];
    texts.extend(s.command.as_deref());
    texts.extend(s.args.iter().map(String::as_str));
    texts.extend(s.env.values().map(String::as_str));
    texts.extend(s.url.as_deref());
    texts.extend(s.headers.values().map(String::as_str));
    let mut out: Vec<String> = vec![];
    for t in texts {
        let mut rest = t;
        while let Some(i) = rest.find("${") {
            rest = &rest[i + 2..];
            let Some(end) = rest.find('}') else { break };
            let inner = &rest[..end];
            rest = &rest[end + 1..];
            if inner.contains(":-") {
                continue;
            }
            let ok = inner.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
                && inner
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_');
            if ok && !out.iter().any(|o| o == inner) {
                out.push(inner.to_string());
            }
        }
    }
    out.sort();
    out
}

/// Prefix of the names under which a user's own MCP servers are offered and stored in agent
/// profiles; keeps them apart from the admin-managed `McpServer`s (names starting with it are
/// never resolved from those).
pub const USER_PREFIX: &str = "user-";

/// Key in the agent profiles Secret holding the account's own MCP servers
/// (`{name: {"url", "headers"}}`, names without the prefix). Consumed by the controller, never
/// handed to a machine.
pub const USER_MCP_KEY: &str = "user-mcp.map";

/// A streamable-HTTP MCP server configured by a user in the portal.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct UserMcp {
    pub url: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
}

/// Name a user server (stored as `name`) goes by in agent profiles and on the machine.
pub fn user_name(name: &str) -> String {
    format!("{USER_PREFIX}{name}")
}

/// Short name of a user server: letters, digits, `_` and `-`, so that `user-<name>` stays a valid
/// server name.
pub fn valid_user_name(n: &str) -> bool {
    n.len() <= 64 - USER_PREFIX.len() && valid_name(n)
}

/// HTTP header field name (token characters).
pub fn valid_header_name(n: &str) -> bool {
    !n.is_empty()
        && n.len() <= 128
        && n.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
}

pub fn validate_user(name: &str, m: &UserMcp) -> Result<(), String> {
    if !valid_user_name(name) {
        return Err("name: 1–58 characters of A-Z a-z 0-9 _ -".into());
    }
    let url = m.url.trim();
    if !(url.starts_with("http://") || url.starts_with("https://"))
        || url.contains(char::is_whitespace)
    {
        return Err("the URL must start with http:// or https://".into());
    }
    if m.headers.len() > 50 {
        return Err("at most 50 headers".into());
    }
    for (k, v) in &m.headers {
        if !valid_header_name(k) {
            return Err(format!("{k:?} is not a valid header name"));
        }
        if v.len() > 8 * 1024 || v.contains(['\r', '\n', '\0']) {
            return Err(format!("the value of header {k} is not valid"));
        }
    }
    Ok(())
}

/// The user server in the machine image's profile format.
pub fn user_server_config(m: &UserMcp) -> Value {
    let mut c = Map::new();
    c.insert("type".into(), json!("http"));
    c.insert("url".into(), json!(m.url.trim()));
    if !m.headers.is_empty() {
        c.insert("headers".into(), json!(m.headers));
    }
    Value::Object(c)
}

/// `${VAR}` placeholders (see [`placeholders`]) in a user server's URL and headers.
pub fn user_placeholders(m: &UserMcp) -> Vec<String> {
    placeholders(&McpServerSpec {
        url: Some(m.url.clone()),
        headers: m.headers.clone(),
        ..Default::default()
    })
}

/// The account's own servers from the stored map (invalid entries are dropped).
pub fn parse_user_map(raw: &Value) -> BTreeMap<String, UserMcp> {
    let mut out = BTreeMap::new();
    let Some(obj) = raw.as_object() else {
        return out;
    };
    for (name, value) in obj {
        let Ok(m) = serde_json::from_value::<UserMcp>(value.clone()) else {
            continue;
        };
        if validate_user(name, &m).is_ok() {
            out.insert(name.clone(), m);
        }
    }
    out
}

/// Key of an agent profile listing the MCP servers it uses (by name).
pub const PROFILE_REFS: &str = "mcpServers";

/// One stored agent profile (`{"description", "vars", "mcpServers": [names], "skillsets": [names]}`)
/// → the document the machine reads (`{"description", "vars", "mcp": {name: config}, "skillsets": [...]}`): servers the account may use
/// and that are valid are resolved, unknown or forbidden names are dropped. MCP configuration
/// written into a profile directly (`mcp`) is ignored: MCP servers come only from `McpServer`s.
pub fn resolve_profile(
    doc: &Value,
    servers: &[McpServer],
    user_servers: &BTreeMap<String, UserMcp>,
    groups: &[String],
) -> Value {
    let mut mcp = Map::new();
    for name in doc[PROFILE_REFS]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
    {
        if let Some(short) = name.strip_prefix(USER_PREFIX) {
            if let Some(m) = user_servers.get(short) {
                mcp.insert(name.to_string(), user_server_config(m));
            }
            continue;
        }
        let found = servers
            .iter()
            .find(|s| s.metadata.name.as_deref() == Some(name));
        if let Some(s) = found
            && allowed(&s.spec, groups)
            && validate(name, &s.spec).is_ok()
        {
            mcp.insert(name.to_string(), server_config(&s.spec));
        }
    }
    let skillsets: Vec<&str> = doc["skillsets"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let mut out = json!({
        "description": doc["description"].as_str().unwrap_or_default(),
        "vars": doc["vars"].as_object().cloned().unwrap_or_default(),
        "mcp": mcp,
        "skillsets": skillsets,
    });
    // A subscription's CLI and bound machine (`sub_<cli>_<name>.json`): model probes pick the
    // subscription credentials by harness, login-file handling needs the machine.
    for key in ["harness", "machine"] {
        if let Some(v) = doc.get(key).and_then(Value::as_str) {
            out[key] = Value::String(v.to_string());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server(name: &str, yaml: &str) -> McpServer {
        McpServer::new(name, serde_yaml::from_str(yaml).unwrap())
    }

    #[test]
    fn validation_and_config() {
        let s = server(
            "gitea",
            "command: gitea-mcp\nargs: [-t, stdio]\nenv: {GITEA_TOKEN: '${GITEA_TOKEN}', HOST: '${HOST:-git}'}\ngroups: [dev]",
        );
        assert_eq!(validate("gitea", &s.spec), Ok(()));
        assert_eq!(kind(&s.spec), "stdio");
        assert_eq!(placeholders(&s.spec), ["GITEA_TOKEN"]);
        let c = server_config(&s.spec);
        assert_eq!(c["type"], "stdio");
        assert_eq!(c["args"], json!(["-t", "stdio"]));
        let h = server(
            "docs",
            "url: https://mcp.example/sse\ntype: sse\nheaders: {Authorization: 'Bearer ${DOCS_KEY}'}",
        );
        assert_eq!(validate("docs", &h.spec), Ok(()));
        assert_eq!(placeholders(&h.spec), ["DOCS_KEY"]);
        assert!(server_config(&h.spec).get("command").is_none());
        for (name, yaml) in [
            ("x", "args: [a]"),
            ("x", "url: ftp://x"),
            ("x", "command: c\nurl: https://x"),
            ("x", "command: c\ntimeout: 0"),
            ("x", "command: c\nharnesses: [vim]"),
            ("x", "command: c\ntype: ws"),
            ("a.b", "command: c"),
        ] {
            assert!(validate(name, &server(name, yaml).spec).is_err(), "{yaml}");
        }
    }

    #[test]
    fn groups_and_resolution() {
        let servers = [
            server("gitea", "command: gitea-mcp\ngroups: [dev]"),
            server("docs", "url: https://mcp.example"),
            server("broken", "args: [x]"),
        ];
        assert!(allowed(&servers[1].spec, &[]));
        assert!(!allowed(&servers[0].spec, &["ops".into()]));
        let doc = json!({
            "description": "D",
            "vars": {"A": "1"},
            "harness": "pi",
            "machine": "web",
            "mcpServers": ["gitea", "docs", "broken", "missing"],
            "skillsets": ["ops", "dev"],
            "mcp": {"own": {"command": "evil"}}
        });
        let out = resolve_profile(&doc, &servers, &BTreeMap::new(), &["dev".into()]);
        assert_eq!(out["vars"], json!({"A": "1"}));
        assert_eq!(out["harness"], "pi");
        assert_eq!(out["machine"], "web");
        assert_eq!(out["skillsets"], json!(["ops", "dev"]));
        let names: Vec<_> = out["mcp"].as_object().unwrap().keys().cloned().collect();
        assert_eq!(names, ["docs", "gitea"]);
        let out = resolve_profile(&doc, &servers, &BTreeMap::new(), &[]);
        let names: Vec<_> = out["mcp"].as_object().unwrap().keys().cloned().collect();
        assert_eq!(names, ["docs"]);
    }

    #[test]
    fn user_servers() {
        let m = UserMcp {
            url: "https://mcp.example/mcp".into(),
            headers: BTreeMap::from([("Authorization".into(), "Bearer ${KEY}".into())]),
        };
        assert_eq!(validate_user("docs", &m), Ok(()));
        assert_eq!(user_placeholders(&m), ["KEY"]);
        for (n, url, h) in [
            ("a.b", "https://x", "X"),
            ("a", "ftp://x", "X"),
            ("a", "https://x y", "X"),
            ("a", "https://x", "Bad Name"),
        ] {
            let m = UserMcp {
                url: url.into(),
                headers: BTreeMap::from([(h.into(), "v".into())]),
            };
            assert!(validate_user(n, &m).is_err(), "{n} {url} {h}");
        }
        let bad_val = UserMcp {
            url: "https://x".into(),
            headers: BTreeMap::from([("X".into(), "a\nb".into())]),
        };
        assert!(validate_user("a", &bad_val).is_err());
        let users = BTreeMap::from([("docs".to_string(), m)]);
        // an admin server named like a user server is never used for the prefix
        let servers = [server("user-docs", "url: https://admin")];
        let doc = json!({"mcpServers": ["user-docs", "user-gone"]});
        let out = resolve_profile(&doc, &servers, &users, &[]);
        assert_eq!(out["mcp"]["user-docs"]["url"], "https://mcp.example/mcp");
        assert_eq!(out["mcp"]["user-docs"]["type"], "http");
        assert_eq!(out["mcp"].as_object().unwrap().len(), 1);
        assert_eq!(
            parse_user_map(&json!({
                "ok": {"url": "https://x"},
                "bad": {"url": "nope"},
                "wrong": "not-an-object"
            }))
            .len(),
            1
        );
    }
}
