//! `PiSharedProvider`: a declarative shared model provider for Pi and Oh My Pi (OMP). Admins define
//! them in `fleet-system`, each assigned to one or more OIDC groups (empty: everyone). The
//! controller merges all providers the account's groups may use into the `providers` map of the Pi
//! and OMP model catalogs in the account's agent-profiles Secret; the machine copies them to
//! `~/.pi/agent/models.json` and `~/.omp/agent/models.yml` so the model picker and tasks see the
//! configured models. The portal lists the providers (their keys only through the audited Reveal
//! on the agent detail page) so users can pick one on the Agents page; a selected provider's
//! Secret key is delivered to its tasks as an env profile.

use std::collections::BTreeMap;

use kube::CustomResource;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

#[derive(CustomResource, Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[kube(
    group = "fleet.multica-community.github.io",
    version = "v1alpha1",
    kind = "PiSharedProvider",
    namespaced,
    shortname = "fpsp",
    category = "fleet",
    printcolumn(name = "API", type_ = "string", json_path = ".spec.api"),
    printcolumn(name = "Groups", type_ = "string", json_path = ".spec.groups")
)]
#[serde(rename_all = "camelCase")]
pub struct PiSharedProviderSpec {
    /// Name shown to users (defaults to the resource name).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub display_name: String,
    /// One line shown to users/admins.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// OIDC groups whose members get this provider; empty: every user.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub groups: Vec<String>,
    /// OpenAI-compatible (or native Pi) API base URL, e.g. `https://llm.example/v1`.
    pub base_url: String,
    /// Pi API adapter, e.g. `openai-completions`.
    pub api: String,
    /// API key or environment placeholder, e.g. `$LLM_API_KEY` / `${LLM_API_KEY}`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub api_key: String,
    /// Reference to a Secret key in `fleet-system` holding this provider's API key. When set it is
    /// delivered per task as `FLEET_PI_<NAME>_KEY` and wins over a literal `apiKey`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_secret_ref: Option<PiSecretKeyRef>,
    /// Passed through to Pi as `compat` (e.g. `{supportsDeveloperRole: false}`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub compat: BTreeMap<String, bool>,
    /// Hand-maintained model catalog (Pi has no dynamic model discovery).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<PiModel>,
}

/// Secret key holding a shared provider's API key (in `fleet-system`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct PiSecretKeyRef {
    pub name: String,
    pub key: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct PiModel {
    /// Model id sent to the provider.
    pub id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<bool>,
    /// Modalities the model accepts, e.g. `["text"]`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub input: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost: Option<PiCost>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u64>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct PiCost {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write: Option<f64>,
}

/// Env profile name (`shared_<provider>`) an agent's chain uses for a shared provider.
pub fn profile_name(name: &str) -> String {
    format!("shared_{name}")
}

/// Environment variable carrying a provider's key to tasks (`FLEET_PI_<NAME>_KEY`, `-` → `_`).
pub fn key_var(name: &str) -> String {
    let upper: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect();
    format!("FLEET_PI_{upper}_KEY")
}

/// A plain `$VAR` / `${VAR}` placeholder (not a literal key).
fn placeholder_var(raw: &str) -> Option<&str> {
    let raw = raw.trim();
    let inner = if let Some(rest) = raw.strip_prefix("${") {
        rest.strip_suffix('}')?
    } else {
        raw.strip_prefix('$')?
    };
    let valid = inner.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && inner
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_');
    valid.then_some(inner)
}

/// `apiKey` written into a CLI's catalog entry: Pi expands `$VAR`, OMP expands a bare variable name.
fn api_key_for(name: &str, s: &PiSharedProviderSpec, omp: bool) -> Option<String> {
    if s.api_key_secret_ref.is_some() {
        let var = key_var(name);
        return Some(if omp { var } else { format!("${var}") });
    }
    let raw = s.api_key.trim();
    if raw.is_empty() {
        return None;
    }
    if let Some(var) = placeholder_var(raw) {
        Some(if omp {
            var.to_string()
        } else {
            format!("${var}")
        })
    } else {
        Some(raw.to_string())
    }
}

/// Consistency check; an invalid provider is never handed to a machine.
pub fn validate(s: &PiSharedProviderSpec) -> Result<(), String> {
    if s.base_url.trim().is_empty() {
        return Err("baseUrl is required".into());
    }
    if !(s.base_url.starts_with("http://")
        || s.base_url.starts_with("https://")
        || s.base_url.contains("${"))
    {
        return Err("baseUrl must start with http(s):// or contain a ${VAR} placeholder".into());
    }
    if s.api.trim().is_empty() {
        return Err("api is required (e.g. openai-completions)".into());
    }
    if let Some(r) = &s.api_key_secret_ref
        && (r.name.trim().is_empty() || r.key.trim().is_empty())
    {
        return Err("apiKeySecretRef: name and key are required".into());
    }
    if s.models.is_empty() {
        return Err("models: add at least one model".into());
    }
    let mut seen = std::collections::BTreeSet::new();
    for m in &s.models {
        if m.id.trim().is_empty() {
            return Err("models: every model needs an id".into());
        }
        if !seen.insert(m.id.trim()) {
            return Err(format!("models: duplicate id {:?}", m.id));
        }
    }
    Ok(())
}

/// A user in one of `groups` may use the provider (no groups: everyone).
pub fn allowed(s: &PiSharedProviderSpec, groups: &[String]) -> bool {
    s.groups.is_empty() || s.groups.iter().any(|g| groups.contains(g))
}

/// One provider entry in Pi's/OMP's `models.json` shape. `omp` selects OMP's API-key syntax
/// (bare variable name; Pi uses `$VAR`).
pub fn provider_config_for(name: &str, s: &PiSharedProviderSpec, omp: bool) -> Value {
    let mut m = Map::new();
    m.insert("baseUrl".into(), json!(s.base_url.trim()));
    m.insert("api".into(), json!(s.api.trim()));
    if let Some(key) = api_key_for(name, s, omp) {
        m.insert("apiKey".into(), json!(key));
    }
    if !s.compat.is_empty() {
        m.insert("compat".into(), json!(s.compat));
    }
    let models: Vec<Value> = s
        .models
        .iter()
        .map(|model| {
            let mut out = Map::new();
            out.insert("id".into(), json!(model.id.trim()));
            if !model.name.trim().is_empty() {
                out.insert("name".into(), json!(model.name.trim()));
            }
            if let Some(r) = model.reasoning {
                out.insert("reasoning".into(), json!(r));
            }
            if !model.input.is_empty() {
                out.insert("input".into(), json!(model.input));
            }
            if let Some(c) = &model.cost {
                // Pi 1.10 rejects the whole file unless all four cost fields are present.
                out.insert(
                    "cost".into(),
                    json!({
                        "input": c.input.unwrap_or(0.0),
                        "output": c.output.unwrap_or(0.0),
                        "cacheRead": c.cache_read.unwrap_or(0.0),
                        "cacheWrite": c.cache_write.unwrap_or(0.0),
                    }),
                );
            }
            if let Some(v) = model.context_window {
                out.insert("contextWindow".into(), json!(v));
            }
            if let Some(v) = model.max_tokens {
                out.insert("maxTokens".into(), json!(v));
            }
            Value::Object(out)
        })
        .collect();
    m.insert("models".into(), json!(models));
    Value::Object(m)
}

/// Pi's catalog entry for a provider (`$VAR` placeholders).
pub fn provider_config(name: &str, s: &PiSharedProviderSpec) -> Value {
    provider_config_for(name, s, false)
}

/// Merges all providers the account's groups may use into the Pi `models.json` document
/// (`{"providers": {...}}`), sorted by resource name. `None` when none apply.
pub fn resolve(providers: &[PiSharedProvider], groups: &[String]) -> Option<Value> {
    resolve_for(providers, groups, false)
}

/// Like [`resolve`], for Pi (`omp = false`) or OMP (`omp = true`).
pub fn resolve_for(providers: &[PiSharedProvider], groups: &[String], omp: bool) -> Option<Value> {
    let mut out = Map::new();
    let mut list: Vec<_> = providers
        .iter()
        .filter(|p| allowed(&p.spec, groups) && validate(&p.spec).is_ok())
        .collect();
    list.sort_by_key(|p| p.metadata.name.clone().unwrap_or_default());
    for p in list {
        let name = p.metadata.name.clone().unwrap_or_default();
        out.insert(name.clone(), provider_config_for(&name, &p.spec, omp));
    }
    (!out.is_empty()).then(|| json!({ "providers": out }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn provider(name: &str, yaml: &str) -> PiSharedProvider {
        PiSharedProvider::new(name, serde_yaml::from_str(yaml).unwrap())
    }

    #[test]
    fn validates_and_merges_by_group() {
        let yaml = r#"
displayName: Internal gateway
baseUrl: https://llm.example/v1
api: openai-completions
apiKey: $LLM_API_KEY
compat: {supportsDeveloperRole: false}
models:
  - id: qwen-coder
    name: Qwen Coder
    reasoning: false
    input: [text]
    cost: {input: 0, output: 0}
    contextWindow: 128000
    maxTokens: 16384
groups: [dev]
"#;
        let p = provider("gateway", yaml);
        assert_eq!(p.spec.display_name, "Internal gateway");
        assert_eq!(validate(&p.spec), Ok(()));
        assert_eq!(
            resolve(std::slice::from_ref(&p), &["dev".into()]).unwrap()["providers"]["gateway"]["baseUrl"],
            "https://llm.example/v1"
        );
        let omp = resolve_for(std::slice::from_ref(&p), &["dev".into()], true).unwrap();
        assert_eq!(omp["providers"]["gateway"]["apiKey"], "LLM_API_KEY");
        assert!(
            resolve_for(std::slice::from_ref(&p), &["other".into()], true).is_none(),
            "group mismatch"
        );
        assert!(
            resolve_for(std::slice::from_ref(&p), &[], false).is_none(),
            "empty groups on provider means everyone, not on requester"
        );
        let public = provider("public", &yaml.replace("groups: [dev]", ""));
        assert!(resolve_for(&[public], &[], true).is_some());
        for bad in [
            "baseUrl: https://x\napi: ''\nmodels: [{id: m}]",
            "baseUrl: ftp://x\napi: x\nmodels: [{id: m}]",
            "baseUrl: https://x\napi: x\nmodels: []",
            "baseUrl: https://x\napi: x\nmodels: [{id: m}, {id: m}]",
            "baseUrl: https://x\napi: x\napiKeySecretRef: {name: s, key: ''}\nmodels: [{id: m}]",
        ] {
            let p = provider("bad", bad);
            assert!(validate(&p.spec).is_err(), "{bad}");
        }
        let empty = PiSharedProvider::new("bad", PiSharedProviderSpec::default());
        assert!(validate(&empty.spec).is_err());
        let c = provider_config("g", &provider("g", yaml).spec);
        assert_eq!(c["compat"]["supportsDeveloperRole"], false);
        assert_eq!(c["models"][0]["contextWindow"], 128000);
        // Pi 1.10 needs all four cost fields
        assert_eq!(c["models"][0]["cost"]["cacheRead"], 0.0);
        assert_eq!(c["models"][0]["cost"]["cacheWrite"], 0.0);
        assert_eq!(c["apiKey"], "$LLM_API_KEY");
    }

    #[test]
    fn secret_ref_key_var_and_literals() {
        let yaml = r#"
baseUrl: https://llm.example/v1
api: openai-completions
apiKeySecretRef: {name: gateway-key, key: api-key}
models: [{id: m1}]
"#;
        let p = provider("my-gateway", yaml);
        assert_eq!(validate(&p.spec), Ok(()));
        assert_eq!(key_var("my-gateway"), "FLEET_PI_MY_GATEWAY_KEY");
        assert_eq!(profile_name("my-gateway"), "shared_my-gateway");
        let pi = provider_config("my-gateway", &p.spec);
        assert_eq!(pi["apiKey"], "$FLEET_PI_MY_GATEWAY_KEY");
        let omp = provider_config_for("my-gateway", &p.spec, true);
        assert_eq!(omp["apiKey"], "FLEET_PI_MY_GATEWAY_KEY");
        let literal = r#"
baseUrl: https://llm.example/v1
api: openai-completions
apiKey: sk-test-literal
models: [{id: m1}]
"#;
        let l = provider("lit", literal);
        assert_eq!(
            provider_config_for("lit", &l.spec, true)["apiKey"],
            "sk-test-literal"
        );
        let braces = r#"
baseUrl: https://llm.example/v1
api: openai-completions
apiKey: ${MY_KEY}
models: [{id: m1}]
"#;
        let b = provider("braces", braces);
        assert_eq!(provider_config("braces", &b.spec)["apiKey"], "$MY_KEY");
        assert_eq!(
            provider_config_for("braces", &b.spec, true)["apiKey"],
            "MY_KEY"
        );
    }
}
