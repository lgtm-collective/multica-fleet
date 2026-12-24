//! Agents page: the agents on the user's machines,
//! straight through the Multica API with the user's key; nothing is stored in Kubernetes.
//!
//! - The page is a list; creating and editing happen in dialogs.
//! - An agent uses at most one subscription of its CLI (`crate::subscriptions`) and none, one or
//!   several agent profiles. The portal keeps that in the agents map of the profiles Secret
//!   (`api::AGENTS_MAP_KEY`, keyed by the Multica agent id); the machine looks up the task's
//!   `MULTICA_AGENT_ID` (set by the daemon) there and applies `sub_<subscription_id>, a, b` in order.
//!   Nothing is written into the agent's custom env. Two of them must not set one variable to
//!   different values: the browser shows such a collision at once (keyed fingerprints of the
//!   values) and the server refuses to save it.
//! - The CLI (runtime) is picked when the agent is created and never changes; subscription,
//!   model, profiles and name can be edited. The description is generated: it points anyone
//!   editing the agent in Multica back to its page in this portal.
//! - Each agent shows what it is doing (its latest run from Multica); the agent detail page's
//!   Activity tab streams the live transcript of that run.
//! - The page renders without waiting for model discovery (a round trip through every machine's
//!   daemon); a form's model dropdown is loaded when its dialog opens and again whenever the
//!   CLI (runtime) changes (`/agents/models`).

use std::collections::{BTreeMap, HashMap};
use std::convert::Infallible;
use std::time::Duration;

use askama::Template;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Form, Router};
use futures_util::StreamExt;
use futures_util::future::join_all;
use kube::api::ListParams;
use kube::{Api, ResourceExt};
use multica_client::{AgentTask, Client, ModelEntry, NewAgent, TaskMessage};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use api::{Account, Machine, PiSharedProvider};
use k8s_openapi::api::core::v1::Secret;

use crate::session::{Session, User};
use crate::{AppError, AppState, page};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/agents", get(list).post(create))
        .route("/agents/{id}", get(detail).post(update))
        .route("/agents/{id}/delete", post(delete))
        .route("/agents/{id}/env-reveal", post(env_reveal))
        .route("/agents/{id}/activity", get(activity))
        .route("/agents/{id}/stream", get(live))
        .route("/agents/models", get(models))
}

/// What the agents map says about an agent: (subscription, shared provider, profiles).
pub fn assignment_of(
    stored: &BTreeMap<String, Value>,
    agent: &str,
) -> (String, String, Vec<String>) {
    let e = &stored
        .get(crate::secrets::AGENTS_ENTRY)
        .unwrap_or(&Value::Null)[agent];
    (
        e["subscription"].as_str().unwrap_or_default().to_string(),
        e["shared"].as_str().unwrap_or_default().to_string(),
        e["profiles"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default(),
    )
}

/// Parses the Subscription select's value: `shared:<provider>` or a personal subscription name.
pub fn split_choice(raw: &str) -> (String, String) {
    let raw = raw.trim();
    if let Some(name) = raw.strip_prefix("shared:") {
        (String::new(), name.trim().to_string())
    } else {
        (raw.to_string(), String::new())
    }
}

/// Agent-map keys edited by their own form fields, kept when the assignment changes.
const DEDICATED_AGENT_KEYS: [&str; 3] = ["handoffDirectMaxTokens", "autoCompactThreshold", "group"];

/// The user group an agent is shared with (`user-<name>` or a `SharedUserGroup`; empty: private).
pub fn group_of(stored: &BTreeMap<String, Value>, agent: &str) -> String {
    stored
        .get(crate::secrets::AGENTS_ENTRY)
        .and_then(|m| m.get(agent))
        .and_then(|e| e.get("group"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

/// Checks the Sharing choice against the groups the user may use, then stores it (empty: private).
pub fn set_group(
    stored: &mut BTreeMap<String, Value>,
    agent: &str,
    group: &str,
    options: &[crate::groups::GroupOption],
) -> Result<(), String> {
    let group = group.trim();
    if !group.is_empty() && !options.iter().any(|o| o.name == group) {
        return Err(format!(
            "The user group {group} does not exist or is not available to you."
        ));
    }
    set_agent_field(
        stored,
        agent,
        "group",
        (!group.is_empty()).then(|| json!(group)),
    );
    Ok(())
}

fn assignment_entry(subscription: &str, shared: &str, profiles: &[String]) -> Value {
    let mut entry = json!({"subscription": subscription, "profiles": profiles});
    if !shared.is_empty() {
        entry["shared"] = json!(shared);
    }
    entry
}

/// Direct-handoff threshold of one agent (empty = installation default).
pub fn handoff_threshold_of(stored: &BTreeMap<String, Value>, agent: &str) -> String {
    stored
        .get(crate::secrets::AGENTS_ENTRY)
        .and_then(|m| m.get(agent))
        .and_then(|e| e.get("handoffDirectMaxTokens"))
        .and_then(Value::as_u64)
        .filter(|n| *n > 0)
        .map(|n| n.to_string())
        .unwrap_or_default()
}

/// Validates and stores the dedicated threshold field; empty removes it.
pub fn set_handoff_threshold(
    stored: &mut BTreeMap<String, Value>,
    agent: &str,
    raw: &str,
) -> Result<(), String> {
    let raw = raw.trim();
    let value = if raw.is_empty() {
        None
    } else {
        let n: u64 = raw
            .parse()
            .ok()
            .filter(|n| (1..=10_000_000).contains(n))
            .ok_or(
                "Handoff threshold must be a whole number of tokens between 1 and 10,000,000.",
            )?;
        Some(json!(n))
    };
    set_agent_field(stored, agent, "handoffDirectMaxTokens", value);
    Ok(())
}

/// Auto-compact threshold of one agent: `"80%"` or a token count (empty = the CLI's default).
pub fn auto_compact_threshold_of(stored: &BTreeMap<String, Value>, agent: &str) -> String {
    stored
        .get(crate::secrets::AGENTS_ENTRY)
        .and_then(|m| m.get(agent))
        .and_then(|e| e.get("autoCompactThreshold"))
        .and_then(Value::as_str)
        .and_then(normalize_auto_compact)
        .unwrap_or_default()
}

/// `"80%"` (1–99 %) or a token count (1,000–10,000,000), normalized; anything else is `None`.
pub fn normalize_auto_compact(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if let Some(pct) = raw.strip_suffix('%') {
        let n: u64 = pct.trim().parse().ok()?;
        return (1..=99).contains(&n).then(|| format!("{n}%"));
    }
    let n: u64 = raw.replace(['_', ','], "").parse().ok()?;
    (1_000..=10_000_000).contains(&n).then(|| n.to_string())
}

/// Validates and stores the dedicated auto-compact threshold; empty removes it (CLI default).
/// Auto compact itself stays on: there is deliberately no field to turn it off.
pub fn set_auto_compact_threshold(
    stored: &mut BTreeMap<String, Value>,
    agent: &str,
    raw: &str,
) -> Result<(), String> {
    let value = if raw.trim().is_empty() {
        None
    } else {
        Some(json!(normalize_auto_compact(raw).ok_or(
            "Auto-compact threshold must be a percentage of the context window from 1% to 99% \
             (e.g. 80%) or a token count between 1,000 and 10,000,000.",
        )?))
    };
    set_agent_field(stored, agent, "autoCompactThreshold", value);
    Ok(())
}

/// Placeholder agent id the forms validate their fields against (removed by [`forget_validated`]).
const VALIDATED: &str = "__validated__";

/// Removes the validation placeholder entry (and an agents map left empty by it).
fn forget_validated(stored: &mut BTreeMap<String, Value>) {
    if let Some(obj) = stored
        .get_mut(crate::secrets::AGENTS_ENTRY)
        .and_then(Value::as_object_mut)
    {
        obj.remove(VALIDATED);
        if obj.is_empty() {
            stored.remove(crate::secrets::AGENTS_ENTRY);
        }
    }
}

/// Sets (or with `None` removes) one dedicated key of an agent's map entry. The entry itself stays,
/// even when empty: the machine waits for a task's entry to appear (HOME-122), so every agent the
/// portal saved keeps one.
fn set_agent_field(
    stored: &mut BTreeMap<String, Value>,
    agent: &str,
    key: &str,
    value: Option<Value>,
) {
    let map = stored
        .entry(crate::secrets::AGENTS_ENTRY.to_string())
        .or_insert_with(|| json!({}));
    if !map.is_object() {
        *map = json!({});
    }
    let obj = map.as_object_mut().expect("object");
    match value {
        Some(v) => {
            let entry = obj.entry(agent.to_string()).or_insert_with(|| json!({}));
            if !entry.is_object() {
                *entry = json!({});
            }
            entry.as_object_mut().expect("object").insert(key.into(), v);
        }
        None => {
            if let Some(entry) = obj.get_mut(agent).and_then(Value::as_object_mut) {
                entry.remove(key);
            }
        }
    }
    if obj.is_empty() {
        stored.remove(crate::secrets::AGENTS_ENTRY);
    }
}

/// Sets an agent's entry in the agents map. An agent with none of subscription, shared provider or
/// profiles keeps an explicit empty entry, so its tasks do not wait for one (HOME-122).
pub fn set_assignment(
    stored: &mut BTreeMap<String, Value>,
    agent: &str,
    subscription: &str,
    shared: &str,
    profiles: &[String],
) {
    let map = stored
        .entry(crate::secrets::AGENTS_ENTRY.to_string())
        .or_insert_with(|| json!({}));
    if !map.is_object() {
        *map = json!({});
    }
    let obj = map.as_object_mut().expect("object");
    let mut entry = assignment_entry(subscription, shared, profiles);
    for key in DEDICATED_AGENT_KEYS {
        if let Some(v) = obj.get(agent).and_then(|e| e.get(key)) {
            entry[key] = v.clone();
        }
    }
    obj.insert(agent.to_string(), entry);
}

/// Skill sets an agent gets: the skill sets of its profiles, in order and without duplicates.
pub fn effective_skillsets(stored: &BTreeMap<String, Value>, profiles: &[String]) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    for profile in profiles {
        if let Some(entry) = stored.get(profile) {
            for name in crate::secrets::skillsets_of(entry) {
                if !out.contains(&name) {
                    out.push(name);
                }
            }
        }
    }
    out
}

/// How an entry of the chain is shown: `subscription max`, `shared provider gateway` or the
/// profile name.
pub fn entry_label(name: &str) -> String {
    if let Some(s) = name.strip_prefix(crate::secrets::SUBSCRIPTION_PREFIX) {
        format!("subscription {}", crate::subscriptions::short_name(s))
    } else if let Some(s) = name.strip_prefix("shared_") {
        format!("shared provider {s}")
    } else {
        name.to_string()
    }
}

/// The order the machine applies an agent's entries in: a shared provider first, then its
/// subscription, then its profiles.
pub fn chain(subscription: &str, shared: &str, profiles: &[String]) -> Vec<String> {
    let mut out = vec![];
    if !shared.is_empty() {
        out.push(api::pi_shared_provider::profile_name(shared));
    }
    if !subscription.is_empty() {
        out.push(crate::subscriptions::entry_name(subscription));
    }
    out.extend(profiles.iter().cloned());
    out
}

/// Variables two or more of the picked entries set to different values: `VAR (a ≠ b)`.
pub fn collisions(picked: &[String], profiles: &BTreeMap<String, Value>) -> Vec<String> {
    let mut seen: BTreeMap<String, (String, String)> = BTreeMap::new();
    let mut out = vec![];
    for name in picked {
        let Some(p) = profiles.get(name) else {
            continue;
        };
        for (k, v) in crate::secrets::vars_of(p) {
            match seen.get(&k) {
                Some((value, first)) if *value != v => out.push(format!(
                    "{k} ({} ≠ {})",
                    entry_label(first),
                    entry_label(name)
                )),
                Some(_) => {}
                None => {
                    seen.insert(k, (v, name.clone()));
                }
            }
        }
    }
    out
}

#[derive(Deserialize, Default)]
struct WsQuery {
    #[serde(default)]
    ws: Option<String>,
    #[serde(default)]
    error: Option<String>,
}

pub struct RuntimeRow {
    pub id: String,
    pub name: String,
    pub machine: String,
    pub provider: String,
    pub online: bool,
}

impl RuntimeRow {
    /// The CLI's display name (`Claude Code` for `claude`).
    pub fn cli_label(&self) -> String {
        crate::subscriptions::harness_label(&self.provider)
    }
}

/// What an agent is doing, from its latest run.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Activity {
    /// `working`, `queued`, `idle`, `failed`, `unknown`
    pub state: String,
    /// `HOME-22 · Implement the features` (or a chat thread name).
    pub what: String,
    /// `for 12m` / `2h ago`.
    pub when: String,
}

pub fn activity_of(task: Option<&AgentTask>, now: time::OffsetDateTime) -> Activity {
    let Some(t) = task else {
        return Activity {
            state: "idle".into(),
            what: "no runs yet".into(),
            when: String::new(),
        };
    };
    let what = if !t.issue_identifier.is_empty() {
        format!("{} · {}", t.issue_identifier, t.issue_title)
    } else if !t.thread_name.is_empty() {
        t.thread_name.clone()
    } else {
        "a task".into()
    };
    let ago = |ts: Option<&str>| {
        ts.and_then(|s| {
            time::OffsetDateTime::parse(s, &time::format_description::well_known::Rfc3339).ok()
        })
        .map(|t| crate::usage::duration((now - t).as_seconds_f64()))
    };
    if t.is_active() {
        Activity {
            state: "working".into(),
            what,
            when: ago(t.started_at.as_deref().or(Some(&t.created_at)))
                .map(|d| format!("for {d}"))
                .unwrap_or_default(),
        }
    } else if t.is_queued() {
        Activity {
            state: "queued".into(),
            what,
            when: ago(Some(&t.created_at))
                .map(|d| format!("waiting {d}"))
                .unwrap_or_default(),
        }
    } else {
        Activity {
            state: if t.status == "failed" {
                "failed"
            } else {
                "idle"
            }
            .into(),
            what: format!("last: {what} ({})", t.status),
            when: ago(t.completed_at.as_deref().or(Some(&t.created_at)))
                .map(|d| format!("{d} ago"))
                .unwrap_or_default(),
        }
    }
}

pub struct AgentRow {
    pub id: String,
    pub name: String,
    pub runtime_id: String,
    pub runtime: String,
    pub machine: String,
    pub provider: String,
    pub model: String,
    /// Runtime-native reasoning/effort token (empty: runtime default).
    pub thinking_level: String,
    /// Dedicated per-agent direct-handoff threshold in tokens (empty: installation default).
    pub handoff_direct_max_tokens: String,
    /// Dedicated per-agent auto-compact threshold, `80%` or tokens (empty: the CLI's default).
    pub auto_compact_threshold: String,
    /// Its subscription (empty: the machine's own login of the CLI).
    pub subscription: String,
    /// The subscription no longer exists.
    pub subscription_missing: bool,
    /// Picked shared provider (`PiSharedProvider` name), empty for none.
    pub shared: String,
    /// The shared provider no longer exists or is no longer available to this account.
    pub shared_missing: bool,
    /// Picked agent profiles, in order.
    pub profiles: Vec<String>,
    /// Picked profiles that no longer exist.
    pub missing_profiles: Vec<String>,
    /// Effective skill sets (from its profiles).
    pub skillsets: Vec<String>,
    /// User group it is shared with (empty: private).
    pub group: String,
    /// The group no longer exists or is no longer available (the agent is private).
    pub group_missing: bool,
    pub activity: Activity,
}

impl AgentsPage {
    /// Machines with at least one runtime, for the "new agent" form's machine picker (sorted).
    fn runtime_machines(&self) -> Vec<String> {
        let mut m: Vec<String> = self.runtimes.iter().map(|r| r.machine.clone()).collect();
        m.sort();
        m.dedup();
        m
    }
}

impl AgentRow {
    pub fn uses(&self, profile: &str) -> bool {
        self.profiles.iter().any(|p| p == profile)
    }

    pub fn missing(&self, profile: &str) -> bool {
        self.missing_profiles.iter().any(|p| p == profile)
    }

    /// `claude-code/max` for the subscription assignment id `claude_max`.
    pub fn subscription_display(&self) -> String {
        crate::subscriptions::display_name(
            &self.provider,
            &crate::subscriptions::short_name(&self.subscription),
        )
    }
}

/// A subscription as the agent forms offer it.
pub struct SubscriptionOption {
    /// Assignment id/option value: `{cli}_{name}`.
    pub id: String,
    pub name: String,
    pub harness: String,
    /// Machine a login-file subscription is tied to (empty: not tied).
    pub machine: String,
    /// Status line for a login-file subscription (empty: none/unknown).
    pub status_note: String,
    /// `subscription <name>` (for the collision message).
    pub label: String,
    pub fingerprints: String,
}

fn fingerprints(vars: &BTreeMap<String, String>, key: &[u8]) -> String {
    let fp: BTreeMap<&String, String> = vars
        .iter()
        .map(|(k, v)| (k, api::fingerprint(key, v)))
        .collect();
    serde_json::to_string(&fp).unwrap_or_else(|_| "{}".into())
}

impl SubscriptionOption {
    pub fn display(&self) -> String {
        crate::subscriptions::display_name(&self.harness, &self.name)
    }
}

pub fn subscription_options(
    stored: &BTreeMap<String, Value>,
    key: &[u8],
    statuses: &BTreeMap<String, crate::subscriptions::LoginStatusView>,
) -> Vec<SubscriptionOption> {
    crate::subscriptions::subscriptions_of(stored)
        .into_iter()
        .map(|s| {
            let status_note = statuses.get(&s.id).map(|st| st.line()).unwrap_or_default();
            SubscriptionOption {
                label: entry_label(&crate::subscriptions::entry_name(&s.id)),
                fingerprints: fingerprints(&s.vars, key),
                id: s.id,
                name: s.name,
                harness: s.harness,
                machine: s.machine.unwrap_or_default(),
                status_note,
            }
        })
        .collect()
}

/// An agent profile as the agent forms offer it.
pub struct ProfileOption {
    pub name: String,
    pub description: String,
    pub summary: String,
    /// `{"VAR": "<fingerprint>"}` for the browser's collision check.
    pub fingerprints: String,
}

pub fn profile_options(profiles: &BTreeMap<String, Value>, key: &[u8]) -> Vec<ProfileOption> {
    profiles
        .iter()
        .filter(|(name, _)| crate::secrets::is_profile(name))
        .map(|(name, p)| {
            let vars = crate::secrets::vars_of(p);
            let mcp = crate::secrets::mcp_of(p);
            let mut parts = vec![];
            if !vars.is_empty() {
                parts.push(format!("{} variable(s)", vars.len()));
            }
            if !mcp.is_empty() {
                parts.push(format!("MCP: {}", mcp.join(", ")));
            }
            let skillsets = crate::secrets::skillsets_of(p);
            if !skillsets.is_empty() {
                parts.push(format!("skills: {}", skillsets.join(", ")));
            }
            if crate::shared_agent_profiles::is_shared(p) {
                parts.insert(0, "shared".into());
            }
            ProfileOption {
                name: name.clone(),
                description: p["description"].as_str().unwrap_or_default().into(),
                summary: parts.join(" · "),
                fingerprints: fingerprints(&vars, key),
            }
        })
        .collect()
}

impl AgentsPage {
    /// Empty values for the "new agent" form.
    fn new_agent(&self) -> AgentRow {
        AgentRow {
            id: String::new(),
            name: String::new(),
            runtime_id: String::new(),
            runtime: String::new(),
            machine: String::new(),
            provider: String::new(),
            model: String::new(),
            thinking_level: String::new(),
            handoff_direct_max_tokens: String::new(),
            auto_compact_threshold: String::new(),
            subscription: String::new(),
            subscription_missing: false,
            shared: String::new(),
            shared_missing: false,
            profiles: vec![],
            missing_profiles: vec![],
            skillsets: vec![],
            group: String::new(),
            group_missing: false,
            activity: Activity::default(),
        }
    }
}

#[derive(Template)]
#[template(path = "agents.html")]
struct AgentsPage {
    csrf: Option<String>,
    user: Session,
    machine_usage: Option<crate::machines::NavUsage>,
    workspaces: Vec<(String, String)>,
    ws: String,
    runtimes: Vec<RuntimeRow>,
    agents: Vec<AgentRow>,
    profiles: Vec<ProfileOption>,
    subscriptions: Vec<SubscriptionOption>,
    shared_providers: Vec<crate::shared_providers::SharedProviderView>,
    /// Groups an agent can be shared with.
    user_groups: Vec<crate::groups::GroupOption>,
    /// The controller could not share every grouped agent as asked (`AgentSharing` condition).
    sharing_note: Option<String>,
    error: Option<String>,
}

/// The `AgentSharing` condition's message when sharing is not fully applied.
pub fn sharing_note(a: &Account) -> Option<String> {
    a.status
        .as_ref()?
        .conditions
        .iter()
        .find(|c| c.type_ == "AgentSharing")
        .filter(|c| c.status != "True" || c.reason.as_deref() != Some("Applied"))
        .and_then(|c| c.message.clone())
}

async fn account(st: &AppState, user: &Session) -> Result<Result<Account, Response>, AppError> {
    Ok(st
        .0
        .account_of(user)
        .await?
        .ok_or_else(|| Redirect::to("/account").into_response()))
}

/// Multica client with the account's own key (from its key Secret in the system namespace).
pub(crate) async fn client(st: &AppState, a: &Account) -> Result<Client, AppError> {
    let r = &a.spec.multica.key_secret_ref;
    let system_ns = &st.0.config.system_namespace;
    if &r.namespace != system_ns {
        return Err(AppError(
            StatusCode::CONFLICT,
            "account key is misconfigured".into(),
        ));
    }
    let key = Api::<Secret>::namespaced(st.0.kube.clone(), system_ns)
        .get_opt(&r.name)
        .await
        .map_err(AppError::kube)?
        .and_then(|s| s.data)
        .and_then(|d| d.get(crate::account::KEY_FIELD).cloned())
        .map(|b| String::from_utf8_lossy(&b.0).into_owned())
        .ok_or_else(|| {
            AppError(
                StatusCode::CONFLICT,
                "Your Multica key is missing; link it again on the account page.".into(),
            )
        })?;
    Ok(Client::with_http(
        st.0.http.clone(),
        &st.0.config.multica_server_url,
        key,
    ))
}

fn multica_err(server: &str, e: multica_client::Error) -> AppError {
    tracing::warn!(error = %e, %server, "multica API");
    let msg = match e.status().map(|s| s.as_u16()) {
        Some(401 | 403) => "Multica refused your key; replace it on the account page.".to_string(),
        _ => crate::multica_unreachable(server, &e),
    };
    AppError(StatusCode::BAD_GATEWAY, msg)
}

/// Runtime id → machine name, from the machines' status.
async fn fleet_runtimes(st: &AppState, a: &Account) -> Result<HashMap<String, String>, AppError> {
    let ns = api::account_namespace(&a.name_any());
    Ok(Api::<Machine>::namespaced(st.0.kube.clone(), &ns)
        .list(&ListParams::default())
        .await
        .map_err(AppError::kube)?
        .items
        .iter()
        .flat_map(|m| {
            let name = m.name_any();
            m.status
                .iter()
                .flat_map(|s| s.runtimes.clone())
                .map(move |r| (r.id, name.clone()))
        })
        .collect())
}

/// Result of asking Multica for a runtime's models.
#[derive(Clone, Debug, Default)]
pub struct ModelDiscovery {
    pub models: Vec<ModelEntry>,
    pub supported: bool,
    pub error: String,
}

/// Lists the models of a runtime's CLI through the Multica API. The server forwards the request
/// to the machine's daemon, which runs the CLI's own discovery, so the list is what the CLI
/// actually offers — not a hardcoded catalogue. A pending request is polled for a few seconds.
pub async fn discover_models(
    c: &Client,
    ws: &str,
    runtime_id: &str,
    online: bool,
) -> ModelDiscovery {
    if !online {
        return ModelDiscovery {
            error: "runtime is offline".into(),
            ..Default::default()
        };
    }
    let mut req = match c.list_runtime_models(ws, runtime_id, false).await {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(ws, runtime = runtime_id, error = %e, "listing runtime models failed");
            return ModelDiscovery {
                error: e.reason(),
                ..Default::default()
            };
        }
    };
    let mut polls = 0;
    while matches!(req.status.as_str(), "pending" | "running") && polls < 25 {
        tokio::time::sleep(Duration::from_millis(200)).await;
        polls += 1;
        match c.model_list_request(ws, runtime_id, &req.id).await {
            Ok(r) => req = r,
            Err(e) => {
                tracing::warn!(ws, runtime = runtime_id, request = %req.id, error = %e, "polling runtime model discovery failed");
                return ModelDiscovery {
                    error: e.reason(),
                    ..Default::default()
                };
            }
        }
    }
    if req.status == "completed" {
        ModelDiscovery {
            models: req.models,
            supported: req.supported,
            error: String::new(),
        }
    } else {
        let error = if req.error.is_empty() {
            match req.status.as_str() {
                "pending" | "running" => "model discovery did not answer in time".to_string(),
                other => format!("model discovery {other}"),
            }
        } else {
            req.error
        };
        ModelDiscovery {
            models: req.models,
            supported: req.supported,
            error,
        }
    }
}

/// Deduplicated model list of several runtimes, for the "new agent" form where the runtime is
/// picked in the same form.
pub fn union_models(lists: &[&[ModelEntry]]) -> Vec<ModelEntry> {
    let mut out: Vec<ModelEntry> = vec![];
    for list in lists {
        for m in *list {
            match out.iter_mut().find(|o| o.id == m.id) {
                Some(o) => {
                    if o.label.is_empty() {
                        o.label = m.label.clone();
                    }
                    o.default |= m.default;
                }
                None => out.push(m.clone()),
            }
        }
    }
    out
}

/// One effective environment variable of an agent's task.
#[derive(Clone, Debug, PartialEq)]
pub struct EnvVarView {
    pub name: String,
    /// The page's value; a shared provider key is empty there and a shared secret variable a
    /// placeholder (Reveal reads the real value from its Secret).
    pub value: String,
    /// Credential from a subscription, secret profile variable or shared provider: the agent
    /// detail page masks it until the user presses Reveal.
    pub hidden: bool,
    pub sources: Vec<String>,
}

/// One effective MCP server of an agent's task.
#[derive(Clone, Debug, PartialEq)]
pub struct AgentMcpView {
    pub name: String,
    pub kind: String,
    pub description: String,
    pub sources: Vec<String>,
    pub missing: bool,
    /// Placeholders the server needs that the agent's effective variables do not provide.
    pub missing_vars: Vec<String>,
}

/// One effective skill set of an agent's task.
#[derive(Clone, Debug, PartialEq)]
pub struct AgentSkillSetView {
    pub name: String,
    pub skills: Vec<String>,
    pub sources: Vec<String>,
    pub missing: bool,
}

/// Effective task environment of an agent in application order: shared provider, subscription,
/// then its agent profiles (later entries win, matching `agent-env-profile` on the machine).
/// Values of subscriptions and shared-provider keys stay hidden on the page.
pub fn effective_env(
    stored: &BTreeMap<String, Value>,
    subscription: &str,
    shared: &str,
    profiles: &[String],
    shared_key: Option<(&str, &str)>,
) -> Vec<EnvVarView> {
    let mut out: BTreeMap<String, EnvVarView> = BTreeMap::new();
    let mut apply = |source: String, vars: BTreeMap<String, String>, hidden: bool| {
        for (name, value) in vars {
            match out.get_mut(&name) {
                Some(v) => {
                    v.value = value;
                    // the flag describes the value that wins (the last source applied): a secret
                    // variable that overrides an earlier plain one must stay masked, and a plain
                    // one that overrides a secret may be shown
                    v.hidden = hidden;
                    if !v.sources.contains(&source) {
                        v.sources.push(source.clone());
                    }
                }
                None => {
                    out.insert(
                        name.clone(),
                        EnvVarView {
                            name,
                            value,
                            hidden,
                            sources: vec![source.clone()],
                        },
                    );
                }
            }
        }
    };
    if let Some((var, value)) = shared_key {
        apply(
            format!("shared provider {shared}"),
            BTreeMap::from([(var.to_string(), value.to_string())]),
            true,
        );
    }
    if !subscription.is_empty() {
        let entry = crate::subscriptions::entry_name(subscription);
        if let Some(p) = stored.get(&entry) {
            apply(
                format!(
                    "subscription {}",
                    crate::subscriptions::short_name(subscription)
                ),
                crate::secrets::vars_of(p),
                true,
            );
        }
    }
    for name in profiles {
        if !crate::secrets::is_profile(name) {
            continue;
        }
        if let Some(p) = stored.get(name) {
            let hidden = crate::shared_agent_profiles::secret_vars_of(p);
            let (secret, plain): (BTreeMap<_, _>, BTreeMap<_, _>) = crate::secrets::vars_of(p)
                .into_iter()
                .partition(|(k, _)| hidden.contains(k));
            apply(format!("profile {name}"), plain, false);
            apply(format!("profile {name}"), secret, true);
        }
    }
    out.into_values().collect()
}

/// Effective MCP servers an agent's profiles name, with their sources and unresolved variables.
pub fn effective_mcp(
    stored: &BTreeMap<String, Value>,
    profiles: &[String],
    views: &[crate::secrets::McpView],
    env_names: &[String],
) -> Vec<AgentMcpView> {
    let mut out: BTreeMap<String, AgentMcpView> = BTreeMap::new();
    for profile in profiles {
        if !crate::secrets::is_profile(profile) {
            continue;
        }
        let Some(entry) = stored.get(profile) else {
            continue;
        };
        for name in crate::secrets::mcp_of(entry) {
            let view = views.iter().find(|v| v.name == name);
            let e = out.entry(name.clone()).or_insert_with(|| AgentMcpView {
                name: name.clone(),
                kind: String::new(),
                description: String::new(),
                sources: vec![],
                missing: view.is_none(),
                missing_vars: vec![],
            });
            if let Some(v) = view {
                e.kind = v.kind.clone();
                e.description = v.description.clone();
                e.missing = false;
                e.missing_vars = v
                    .needs
                    .iter()
                    .filter(|n| !env_names.iter().any(|x| x == *n))
                    .cloned()
                    .collect();
            }
            let source = format!("profile {profile}");
            if !e.sources.contains(&source) {
                e.sources.push(source);
            }
        }
    }
    out.into_values().collect()
}

/// Effective skill sets of an agent's profiles, with the skills each set installs. `personal`
/// maps a personal set's short name to its skills; `shared` maps a shared set's name to its skills.
pub fn effective_skills(
    stored: &BTreeMap<String, Value>,
    profiles: &[String],
    personal: &BTreeMap<String, Vec<String>>,
    shared: &BTreeMap<String, Vec<String>>,
) -> Vec<AgentSkillSetView> {
    let mut order: Vec<String> = vec![];
    let mut out: BTreeMap<String, AgentSkillSetView> = BTreeMap::new();
    for profile in profiles {
        if !crate::secrets::is_profile(profile) {
            continue;
        }
        let Some(entry) = stored.get(profile) else {
            continue;
        };
        for name in crate::secrets::skillsets_of(entry) {
            if !order.contains(&name) {
                order.push(name.clone());
            }
            let e = out.entry(name.clone()).or_insert_with(|| {
                let skills = match name.strip_prefix("user-") {
                    Some(short) => personal.get(short).cloned(),
                    None => shared.get(&name).cloned(),
                };
                let missing = skills.is_none();
                AgentSkillSetView {
                    name: name.clone(),
                    skills: skills.unwrap_or_default(),
                    sources: vec![],
                    missing,
                }
            });
            let source = format!("profile {profile}");
            if !e.sources.contains(&source) {
                e.sources.push(source);
            }
        }
    }
    order.into_iter().filter_map(|n| out.remove(&n)).collect()
}

async fn list(
    State(st): State<AppState>,
    User(user): User,
    Query(q): Query<WsQuery>,
) -> Result<Response, AppError> {
    let a = match account(&st, &user).await? {
        Ok(a) => a,
        Err(r) => return Ok(r),
    };
    let server = st.0.config.multica_server_url.clone();
    // independent lookups in parallel: the Multica key + workspaces, the machines, the profiles
    let name = a.name_any();
    let (workspaces, machines, stored, shared_all, shared_profiles, shared_groups) = tokio::join!(
        async {
            let c = client(&st, &a).await?;
            let w = c.workspaces().await.map_err(|e| multica_err(&server, e))?;
            Ok::<_, AppError>((c, w))
        },
        fleet_runtimes(&st, &a),
        crate::secrets::load_profiles(&st, &name),
        crate::shared_providers::all(&st),
        crate::shared_agent_profiles::all(&st),
        crate::groups::all_shared(&st),
    );
    let (c, workspaces) = workspaces?;
    let machines = machines?;
    let stored =
        crate::shared_agent_profiles::for_agents(&stored?, &shared_profiles?, &user.groups);
    let shared_providers = crate::shared_providers::system_views(&shared_all?, &user.groups, false);
    let user_groups = crate::groups::options(&stored, &shared_groups?, &user.groups);
    let statuses = if crate::subscriptions::subscriptions_of(&stored)
        .iter()
        .any(|s| s.is_login_file())
    {
        crate::subscriptions::login_statuses(&st, &a).await
    } else {
        BTreeMap::new()
    };
    let Some(ws) =
        q.ws.filter(|w| workspaces.iter().any(|x| &x.id == w))
            .or_else(|| workspaces.first().map(|w| w.id.clone()))
    else {
        return Err(AppError(
            StatusCode::NOT_FOUND,
            "You are not a member of any Multica workspace.".into(),
        ));
    };
    let (runtimes, all_agents) = tokio::join!(c.my_runtimes(&ws), c.agents(&ws));
    let runtimes: Vec<_> = runtimes
        .map_err(|e| multica_err(&server, e))?
        .into_iter()
        .filter(|r| machines.contains_key(&r.id))
        .collect();
    let own: Vec<_> = all_agents
        .map_err(|e| multica_err(&server, e))?
        .into_iter()
        .filter(|ag| machines.contains_key(&ag.runtime_id)) // only agents on this account's machines
        .collect();
    // the latest run of every agent, in parallel (subscription and profiles come from the map)
    let details = join_all(own.iter().map(|ag| c.agent_tasks(&ws, &ag.id, 1))).await;
    let now = time::OffsetDateTime::now_utc();
    let mut agents: Vec<AgentRow> = vec![];
    for (ag, tasks) in own.into_iter().zip(details) {
        let (subscription, shared, profiles) = assignment_of(&stored, &ag.id);
        let activity = match &tasks {
            Ok(t) => activity_of(t.first(), now),
            Err(e) => {
                tracing::warn!(agent = %ag.id, ws = %ws, error = %e.reason(), "reading agent tasks failed");
                Activity {
                    state: "unknown".into(),
                    what: format!("status unavailable ({})", e.reason()),
                    when: String::new(),
                }
            }
        };
        let rt = runtimes.iter().find(|r| r.id == ag.runtime_id);
        let skillsets = effective_skillsets(&stored, &profiles);
        let group = group_of(&stored, &ag.id);
        agents.push(AgentRow {
            skillsets,
            group_missing: !group.is_empty() && !user_groups.iter().any(|o| o.name == group),
            group,
            missing_profiles: profiles
                .iter()
                .filter(|p| !stored.contains_key(*p))
                .cloned()
                .collect(),
            subscription_missing: !subscription.is_empty()
                && !stored.contains_key(&crate::subscriptions::entry_name(&subscription)),
            shared_missing: !shared.is_empty()
                && !shared_providers.iter().any(|v| v.name == shared),
            subscription,
            shared,
            profiles,
            activity,
            runtime: rt
                .map(|r| r.custom_name.clone().unwrap_or_else(|| r.name.clone()))
                .unwrap_or_default(),
            provider: rt.map(|r| r.provider.clone()).unwrap_or_default(),
            machine: machines.get(&ag.runtime_id).cloned().unwrap_or_default(),
            handoff_direct_max_tokens: handoff_threshold_of(&stored, &ag.id),
            auto_compact_threshold: auto_compact_threshold_of(&stored, &ag.id),
            id: ag.id,
            name: ag.name,
            runtime_id: ag.runtime_id,
            model: ag.model,
            thinking_level: ag.thinking_level,
        });
    }
    agents.sort_by_key(|a| a.name.to_lowercase());
    let machine_usage = Some(crate::machines::usage_for(&st, &a).await?);
    Ok(page(AgentsPage {
        csrf: Some(user.csrf.clone()),
        user: user.clone(),
        machine_usage,
        profiles: profile_options(&stored, user.csrf.as_bytes()),
        subscriptions: subscription_options(&stored, user.csrf.as_bytes(), &statuses),
        shared_providers,
        user_groups,
        sharing_note: sharing_note(&a),
        workspaces: workspaces
            .iter()
            .map(|w| (w.id.clone(), w.name.clone()))
            .collect(),
        runtimes: runtimes
            .into_iter()
            .map(|r| RuntimeRow {
                machine: machines.get(&r.id).cloned().unwrap_or_default(),
                name: r.custom_name.unwrap_or(r.name),
                online: r.status == "online",
                id: r.id,
                provider: r.provider,
            })
            .collect(),
        ws,
        agents,
        error: q.error,
    })?
    .into_response())
}

#[derive(Deserialize, Default)]
struct DetailQuery {
    #[serde(default)]
    ws: String,
}

#[derive(Template)]
#[template(path = "agent_detail.html")]
struct AgentDetailPage {
    csrf: Option<String>,
    user: Session,
    machine_usage: Option<crate::machines::NavUsage>,
    agent: AgentRow,
    env: Vec<EnvVarView>,
    mcp: Vec<AgentMcpView>,
    skills: Vec<AgentSkillSetView>,
    ws: String,
}

/// Agent detail: what the agent is doing and its effective task configuration — environment
/// variables, MCP servers and skills — resolved from its subscription and agent profiles.
async fn detail(
    State(st): State<AppState>,
    User(user): User,
    Path(id): Path<String>,
    Query(q): Query<DetailQuery>,
) -> Result<Response, AppError> {
    let a = match account(&st, &user).await? {
        Ok(a) => a,
        Err(r) => return Ok(r),
    };
    let server = st.0.config.multica_server_url.clone();
    let acc = a.name_any();
    let (workspaces, machines, stored, shared_all, all_mcp, shared_providers_all, shared_profiles) = tokio::join!(
        async {
            let c = client(&st, &a).await?;
            let w = c.workspaces().await.map_err(|e| multica_err(&server, e))?;
            Ok::<_, AppError>((c, w))
        },
        fleet_runtimes(&st, &a),
        crate::secrets::load_profiles(&st, &acc),
        crate::shared_skillsets::all(&st),
        crate::secrets::all_mcp(&st),
        crate::shared_providers::all(&st),
        crate::shared_agent_profiles::all(&st),
    );
    let (c, workspaces) = workspaces?;
    let machines = machines?;
    let stored =
        crate::shared_agent_profiles::for_agents(&stored?, &shared_profiles?, &user.groups);
    let (shared_all, all_mcp, shared_providers_all) =
        (shared_all?, all_mcp?, shared_providers_all?);
    let Some(first) = workspaces.first().map(|w| w.id.clone()) else {
        return Err(AppError(
            StatusCode::NOT_FOUND,
            "You are not a member of any Multica workspace.".into(),
        ));
    };
    let mut candidates: Vec<String> = vec![];
    if !q.ws.is_empty() && workspaces.iter().any(|w| w.id == q.ws) {
        candidates.push(q.ws.clone());
    }
    for w in &workspaces {
        if !candidates.contains(&w.id) {
            candidates.push(w.id.clone());
        }
    }
    if candidates.is_empty() {
        candidates.push(first);
    }
    let mut found = None;
    for ws in candidates {
        let list = c.agents(&ws).await.map_err(|e| multica_err(&server, e))?;
        if let Some(ag) = list.into_iter().find(|ag| ag.id == id) {
            if machines.contains_key(&ag.runtime_id) {
                found = Some((ws, ag));
            }
            break;
        }
    }
    let Some((ws, ag)) = found else {
        return Err(AppError(
            StatusCode::NOT_FOUND,
            "No such agent on your machines.".into(),
        ));
    };
    let (runtimes, tasks) = tokio::join!(c.my_runtimes(&ws), c.agent_tasks(&ws, &id, 1));
    let runtimes = runtimes.map_err(|e| multica_err(&server, e))?;
    let rt = runtimes.iter().find(|r| r.id == ag.runtime_id);
    let now = time::OffsetDateTime::now_utc();
    let activity = match &tasks {
        Ok(t) => activity_of(t.first(), now),
        Err(e) => Activity {
            state: "unknown".into(),
            what: format!("status unavailable ({})", e.reason()),
            when: String::new(),
        },
    };
    let (subscription, shared, profiles) = assignment_of(&stored, &id);
    let shared_providers =
        crate::shared_providers::system_views(&shared_providers_all, &user.groups, false);
    let shared_missing = !shared.is_empty() && !shared_providers.iter().any(|v| v.name == shared);
    let shared_key_var = shared_key_ref(&shared_providers_all, &shared, &user.groups)
        .map(|_| api::pi_shared_provider::key_var(&shared));
    let skillsets = effective_skillsets(&stored, &profiles);
    let group = group_of(&stored, &id);
    let user_groups = crate::groups::options(
        &stored,
        &crate::groups::all_shared(&st).await?,
        &user.groups,
    );
    let row = AgentRow {
        skillsets,
        group_missing: !group.is_empty() && !user_groups.iter().any(|o| o.name == group),
        group,
        missing_profiles: profiles
            .iter()
            .filter(|p| !stored.contains_key(*p))
            .cloned()
            .collect(),
        subscription_missing: !subscription.is_empty()
            && !stored.contains_key(&crate::subscriptions::entry_name(&subscription)),
        shared_missing,
        subscription,
        shared,
        profiles,
        activity,
        runtime: rt
            .map(|r| r.custom_name.clone().unwrap_or_else(|| r.name.clone()))
            .unwrap_or_default(),
        provider: rt.map(|r| r.provider.clone()).unwrap_or_default(),
        machine: machines.get(&ag.runtime_id).cloned().unwrap_or_default(),
        handoff_direct_max_tokens: handoff_threshold_of(&stored, &id),
        auto_compact_threshold: auto_compact_threshold_of(&stored, &id),
        id: ag.id,
        name: ag.name,
        runtime_id: ag.runtime_id,
        model: ag.model,
        thinking_level: ag.thinking_level,
    };
    let env = effective_env(
        &stored,
        &row.subscription,
        &row.shared,
        &row.profiles,
        shared_key_var.as_deref().map(|v| (v, "")),
    );
    let env_names: Vec<String> = env.iter().map(|v| v.name.clone()).collect();
    let mut mcp_views = crate::secrets::visible_mcp(&all_mcp, &user.groups);
    mcp_views.extend(crate::secrets::user_views(&stored));
    let mcp = effective_mcp(&stored, &row.profiles, &mcp_views, &env_names);
    let personal: BTreeMap<String, Vec<String>> =
        crate::skills::Store::new(&st.0.config.portal_skills_dir, &acc)
            .ok()
            .map(|s| s.list().into_iter().map(|x| (x.name, x.skills)).collect())
            .unwrap_or_default();
    let shared_skills: BTreeMap<String, Vec<String>> =
        crate::shared_skillsets::system_views(&shared_all, &user.groups, false)
            .into_iter()
            .map(|v| {
                (
                    v.name,
                    v.skills.into_iter().map(|s| s.name).collect::<Vec<_>>(),
                )
            })
            .collect();
    let skills = effective_skills(&stored, &row.profiles, &personal, &shared_skills);
    let machine_usage = Some(crate::machines::usage_for(&st, &a).await?);
    Ok(page(AgentDetailPage {
        csrf: Some(user.csrf.clone()),
        user,
        machine_usage,
        agent: row,
        env,
        mcp,
        skills,
        ws,
    })?
    .into_response())
}

#[derive(Deserialize)]
struct RevealForm {
    csrf: String,
    ws: String,
    name: String,
}

/// Secret reference of the key of shared provider `name` when the user's groups may use it and it
/// delivers its key to tasks (`apiKeySecretRef` set: `FLEET_PI_<NAME>_KEY` in the task env).
fn shared_key_ref<'a>(
    providers: &'a [PiSharedProvider],
    name: &str,
    groups: &[String],
) -> Option<&'a api::pi_shared_provider::PiSecretKeyRef> {
    if name.is_empty() {
        return None;
    }
    crate::shared_providers::find_allowed(providers, name, groups)?
        .spec
        .api_key_secret_ref
        .as_ref()
}

/// Plain-text value of one masked environment variable (subscription variable, secret variable of
/// a shared agent profile or the selected shared provider's key) of an agent on the user's
/// machines; the page asks for it when the user presses "Reveal". Secret variables and the shared
/// provider key are read from their Secrets in the system namespace, exactly as the controller
/// hands them to the machine (which gets them anyway), so the value is what the task sees.
async fn env_reveal(
    State(st): State<AppState>,
    User(user): User,
    Path(id): Path<String>,
    Form(f): Form<RevealForm>,
) -> Result<Response, AppError> {
    csrf_check(&user, &f.csrf)?;
    let a = match account(&st, &user).await? {
        Ok(a) => a,
        Err(r) => return Ok(r),
    };
    let server = st.0.config.multica_server_url.clone();
    let acc = a.name_any();
    let c = client(&st, &a).await?;
    let (fleet, raw, shared_profiles, providers) = tokio::join!(
        fleet_runtimes(&st, &a),
        crate::secrets::load_profiles(&st, &acc),
        crate::shared_agent_profiles::all(&st),
        crate::shared_providers::all(&st),
    );
    let fleet = fleet?;
    let (raw, shared_profiles, providers) = (raw?, shared_profiles?, providers?);
    let stored = crate::shared_agent_profiles::for_agents(&raw, &shared_profiles, &user.groups);
    let current = c
        .agents(&f.ws)
        .await
        .map_err(|e| multica_err(&server, e))?
        .into_iter()
        .find(|ag| ag.id == id);
    let Some(current) = current.filter(|ag| fleet.contains_key(&ag.runtime_id)) else {
        return Err(AppError(
            StatusCode::NOT_FOUND,
            "No such agent on your machines.".into(),
        ));
    };
    let (subscription, shared, profiles) = assignment_of(&stored, &id);
    // Secret references that can produce the requested variable: the selected shared provider's
    // key and the secret variables of this name in the agent's shared profiles (only those the
    // user's groups may use: `for_agents` lists no others).
    let key_ref = shared_key_ref(&providers, &shared, &user.groups);
    let key_var = key_ref.map(|_| api::pi_shared_provider::key_var(&shared));
    let mut refs: Vec<(String, String)> = Vec::new();
    if let Some(r) = key_ref.filter(|_| key_var.as_deref() == Some(f.name.as_str())) {
        refs.push((r.name.clone(), r.key.clone()));
    }
    for p in api::shared_agent_profile::allowed_profiles(&shared_profiles, &user.groups) {
        if !profiles.contains(&p.name_any()) {
            continue;
        }
        if let Some(r) = p.spec.secret_vars.get(&f.name) {
            refs.push((r.name.clone(), r.key.clone()));
        }
    }
    let mut values: BTreeMap<(String, String), Option<String>> = BTreeMap::new();
    let mut secrets: BTreeMap<String, BTreeMap<String, k8s_openapi::ByteString>> = BTreeMap::new();
    for (name, key) in refs {
        if !secrets.contains_key(&name) {
            let data = crate::secrets::api_(&st)
                .get_opt(&name)
                .await
                .map_err(AppError::kube)?
                .and_then(|s| s.data)
                .unwrap_or_default();
            secrets.insert(name.clone(), data);
        }
        let v = secrets[&name]
            .get(&key)
            .and_then(|v| String::from_utf8(v.0.clone()).ok());
        values.insert((name, key), v);
    }
    // references not read above belong to other variables: keep their placeholders
    let resolved =
        crate::shared_agent_profiles::for_agents_with(&raw, &shared_profiles, &user.groups, |r| {
            match values.get(&(r.name.clone(), r.key.clone())) {
                Some(v) => v.clone(),
                None => Some(crate::shared_agent_profiles::secret_placeholder(r)),
            }
        });
    let key_value = key_ref.and_then(|r| {
        values
            .get(&(r.name.clone(), r.key.clone()))
            .cloned()
            .flatten()
    });
    let shared_key = match (&key_var, &key_value) {
        (Some(var), Some(value)) => Some((var.as_str(), value.as_str())),
        _ => None,
    };
    let value = effective_env(&resolved, &subscription, &shared, &profiles, shared_key)
        .into_iter()
        .find(|v| v.name == f.name && v.hidden)
        .map(|v| v.value)
        .ok_or_else(|| {
            AppError(
                StatusCode::NOT_FOUND,
                "No revealable variable (or its Secret is missing).".into(),
            )
        })?;
    st.0.audit
        .record(crate::audit::Audit::event(
            &user,
            "agent.env.reveal",
            &id,
            format!("{}: {}", current.name, f.name),
        ))
        .await;
    Ok((
        [
            ("content-type", "text/plain; charset=utf-8"),
            ("cache-control", "no-store"),
        ],
        value,
    )
        .into_response())
}

#[derive(Deserialize)]
struct DeleteForm {
    csrf: String,
    ws: String,
}

/// Deletes an agent of one of the account's machines (Multica archives it) and forgets its
/// subscription / profile / skill set assignment.
async fn delete(
    State(st): State<AppState>,
    User(user): User,
    Path(id): Path<String>,
    Form(f): Form<DeleteForm>,
) -> Result<Response, AppError> {
    csrf_check(&user, &f.csrf)?;
    let a = match account(&st, &user).await? {
        Ok(a) => a,
        Err(r) => return Ok(r),
    };
    let server = st.0.config.multica_server_url.clone();
    let c = client(&st, &a).await?;
    let fleet = fleet_runtimes(&st, &a).await?;
    let current = c
        .agents(&f.ws)
        .await
        .map_err(|e| multica_err(&server, e))?
        .into_iter()
        .find(|ag| ag.id == id);
    let Some(current) = current.filter(|ag| fleet.contains_key(&ag.runtime_id)) else {
        return Ok(back(&f.ws, Some("No such agent on your machines.")));
    };
    if let Err(e) = c.archive_agent(&f.ws, &id).await {
        return Ok(back(&f.ws, Some(&multica_err(&server, e).1)));
    }
    let acc = a.name_any();
    let guard = crate::secrets::lock_profiles_write().await;
    let mut stored = crate::secrets::load_profiles(&st, &acc).await?;
    if let Some(map) = stored
        .get_mut(crate::secrets::AGENTS_ENTRY)
        .and_then(Value::as_object_mut)
    {
        map.remove(&id);
        if map.is_empty() {
            stored.remove(crate::secrets::AGENTS_ENTRY);
        }
    }
    crate::secrets::save_profiles(&st, &acc, &stored).await?;
    drop(guard);
    st.0.audit
        .record(crate::audit::Audit::event(
            &user,
            "agent.delete",
            &id,
            current.name.clone(),
        ))
        .await;
    Ok(back(&f.ws, None))
}

#[derive(Deserialize)]
struct AgentForm {
    csrf: String,
    ws: String,
    name: String,
    /// Only read on create: the CLI of an agent never changes.
    #[serde(default)]
    runtime_id: String,
    #[serde(default)]
    subscription: String,
    #[serde(default)]
    model: String,
    #[serde(default)]
    thinking_level: String,
    /// Dedicated agent field, not an env-profile variable.
    #[serde(default)]
    handoff_direct_max_tokens: String,
    /// Dedicated agent field: `80%` or tokens, empty = the CLI's default.
    #[serde(default)]
    auto_compact_threshold: String,
    #[serde(default)]
    instructions: String,
    /// Sharing: a user group (`user-<name>` or a shared group), empty = private.
    #[serde(default)]
    group: String,
    /// Checkboxes `profile:<name>`.
    #[serde(flatten)]
    extra: BTreeMap<String, String>,
}

impl AgentForm {
    /// Picked profiles, in the order of the stored profiles (the form lists them that way).
    fn picked(&self, stored: &BTreeMap<String, Value>) -> Vec<String> {
        stored
            .keys()
            .filter(|n| crate::secrets::is_profile(n))
            .filter(|n| self.extra.contains_key(&format!("profile:{n}")))
            .cloned()
            .collect()
    }
}

fn csrf_check(user: &Session, token: &str) -> Result<(), AppError> {
    if user.csrf_ok(token) {
        Ok(())
    } else {
        Err(AppError(StatusCode::FORBIDDEN, "invalid CSRF token".into()))
    }
}

fn back(ws: &str, error: Option<&str>) -> Response {
    let mut url = format!("/agents?ws={}", urlencode(ws));
    if let Some(e) = error {
        url.push_str(&format!("&error={}", urlencode(e)));
    }
    Redirect::to(&url).into_response()
}

pub(crate) fn urlencode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// Description written to the agent in Multica: changes belong in this portal, so it points
/// there (including the agent's anchor on the agents page when its id is known).
pub fn agent_description(portal_url: Option<&str>, ws: &str, id: Option<&str>) -> String {
    match portal_url {
        Some(base) => {
            let mut url = format!("{}/agents?ws={}", base.trim_end_matches('/'), urlencode(ws));
            if let Some(id) = id.filter(|id| !id.is_empty()) {
                url.push_str(&format!("#agent-{}", urlencode(id)));
            }
            format!("Autogenerated: do not edit here. Changes must be done at {url}")
        }
        None => format!(
            "Autogenerated: do not edit here. Changes must be done in {}.",
            crate::app_name()
        ),
    }
}

/// Inputs of [`checked_chain`] (kept in a struct so the pure check stays readable).
pub struct ChainInput<'a> {
    pub subscription: &'a str,
    pub shared: &'a str,
    pub picked: &'a [String],
    pub provider: &'a str,
    pub machine: &'a str,
    /// The named shared provider resource (if it exists), checked for groups/validity here.
    pub shared_provider: Option<&'a PiSharedProvider>,
    pub groups: &'a [String],
    pub model: &'a str,
}

/// The agent's chain (a shared provider first, then subscription and profiles), checked: the
/// subscription must exist and be for the agent's CLI (`provider`), a shared provider must exist,
/// be valid and be allowed for the account's groups, must be for Pi/OMP, needs a model of that
/// provider, and no two entries may clash.
pub fn checked_chain(
    stored: &BTreeMap<String, Value>,
    input: ChainInput<'_>,
) -> Result<Vec<String>, String> {
    let subscription = input.subscription.trim();
    let shared = input.shared.trim();
    if !subscription.is_empty() && !shared.is_empty() {
        return Err("Pick either a subscription or a shared provider, not both.".into());
    }
    if !subscription.is_empty() {
        let found = crate::subscriptions::subscriptions_of(stored)
            .into_iter()
            .find(|s| s.id == subscription);
        match found {
            None => return Err(format!("Subscription {subscription} does not exist.")),
            Some(s) if s.harness != input.provider => {
                return Err(format!(
                    "Subscription {} is for {}, not for this agent's CLI ({}).",
                    s.display(),
                    s.harness_label(),
                    crate::subscriptions::harness_label(input.provider)
                ));
            }
            Some(s)
                if s.machine
                    .as_deref()
                    .is_some_and(|m| !m.is_empty() && m != input.machine) =>
            {
                return Err(format!(
                    "Subscription {} belongs to machine {}, not to {}.",
                    s.display(),
                    s.machine.unwrap_or_default(),
                    input.machine
                ));
            }
            Some(_) => {}
        }
    }
    if !shared.is_empty() {
        let Some(p) = input.shared_provider else {
            return Err(format!("Shared provider {shared} does not exist."));
        };
        if !api::pi_shared_provider::allowed(&p.spec, input.groups) {
            return Err(format!(
                "Shared provider {shared} is not available to your account."
            ));
        }
        if let Err(e) = api::pi_shared_provider::validate(&p.spec) {
            return Err(format!("Shared provider {shared} is invalid: {e}"));
        }
        if input.provider != "pi" && input.provider != "omp" {
            return Err(format!(
                "Shared providers are only for Pi and Oh My Pi, not for {}.",
                crate::subscriptions::harness_label(input.provider)
            ));
        }
        let model = input.model.trim();
        if model.is_empty() {
            return Err(format!("Pick a model of shared provider {shared}."));
        }
        let prefix = format!("{shared}/");
        if !model.starts_with(&prefix) || model[prefix.len()..].trim().is_empty() {
            return Err(format!(
                "Model {model} is not one of shared provider {shared}."
            ));
        }
    }
    let chain = chain(subscription, shared, input.picked);
    let clash = collisions(&chain, stored);
    if clash.is_empty() {
        Ok(chain)
    } else {
        Err(format!(
            "Not saved: these set the same variable to different values: {}.",
            clash.join(", ")
        ))
    }
}

fn shared_resource<'a>(all: &'a [PiSharedProvider], name: &str) -> Option<&'a PiSharedProvider> {
    if name.is_empty() {
        return None;
    }
    all.iter()
        .find(|p| p.metadata.name.as_deref() == Some(name))
}

/// Provider (CLI) of a runtime of the workspace.
async fn provider_of(
    c: &Client,
    server: &str,
    ws: &str,
    runtime: &str,
) -> Result<String, AppError> {
    Ok(c.my_runtimes(ws)
        .await
        .map_err(|e| multica_err(server, e))?
        .into_iter()
        .find(|r| r.id == runtime)
        .map(|r| r.provider)
        .unwrap_or_default())
}

async fn create(
    State(st): State<AppState>,
    User(user): User,
    Form(f): Form<AgentForm>,
) -> Result<Response, AppError> {
    csrf_check(&user, &f.csrf)?;
    let a = match account(&st, &user).await? {
        Ok(a) => a,
        Err(r) => return Ok(r),
    };
    if f.name.trim().is_empty() {
        return Ok(back(&f.ws, Some("Name the agent.")));
    }
    let fleet = fleet_runtimes(&st, &a).await?;
    let Some(machine) = fleet.get(&f.runtime_id).cloned() else {
        return Ok(back(&f.ws, Some("Pick a runtime of one of your machines.")));
    };
    let shared_all = crate::shared_providers::all(&st).await?;
    let server = st.0.config.multica_server_url.clone();
    let c = client(&st, &a).await?;
    let acc = a.name_any();
    let guard = crate::secrets::lock_profiles_write().await;
    let mut stored = crate::secrets::load_profiles(&st, &acc).await?;
    let provider = provider_of(&c, &server, &f.ws, &f.runtime_id).await?;
    if let Err(e) = set_handoff_threshold(&mut stored, VALIDATED, &f.handoff_direct_max_tokens)
        .and_then(|()| {
            set_auto_compact_threshold(&mut stored, VALIDATED, &f.auto_compact_threshold)
        })
    {
        // validate without leaving a placeholder entry
        return Ok(back(&f.ws, Some(&e)));
    }
    forget_validated(&mut stored);
    let view = crate::shared_agent_profiles::for_agents(
        &stored,
        &crate::shared_agent_profiles::all(&st).await?,
        &user.groups,
    );
    let picked = f.picked(&view);
    let user_groups = crate::groups::options(
        &stored,
        &crate::groups::all_shared(&st).await?,
        &user.groups,
    );
    if let Err(e) = set_group(&mut stored, VALIDATED, &f.group, &user_groups) {
        return Ok(back(&f.ws, Some(&e)));
    }
    forget_validated(&mut stored);
    let (subscription, shared) = split_choice(&f.subscription);
    let shared_provider = shared_resource(&shared_all, &shared);
    if let Err(e) = checked_chain(
        &view,
        ChainInput {
            subscription: &subscription,
            shared: &shared,
            picked: &picked,
            provider: &provider,
            machine: &machine,
            shared_provider,
            groups: &user.groups,
            model: &f.model,
        },
    ) {
        return Ok(back(&f.ws, Some(&e)));
    }
    let new = NewAgent {
        name: f.name.trim().into(),
        runtime_id: f.runtime_id.clone(),
        description: agent_description(st.0.config.portal_url.as_deref(), &f.ws, None),
        instructions: f.instructions.trim().into(),
        model: f.model.trim().into(),
        thinking_level: f.thinking_level.trim().into(),
        max_concurrent_tasks: Some(multica_client::MAX_AGENT_CONCURRENCY),
        ..Default::default()
    };
    match c.create_agent(&f.ws, &new).await {
        Ok(ag) => {
            let description =
                agent_description(st.0.config.portal_url.as_deref(), &f.ws, Some(&ag.id));
            if let Err(e) = c
                .update_agent(&f.ws, &ag.id, &json!({"description": description}))
                .await
            {
                return Ok(back(&f.ws, Some(&multica_err(&server, e).1)));
            }
            set_assignment(&mut stored, &ag.id, &subscription, &shared, &picked);
            set_group(&mut stored, &ag.id, &f.group, &user_groups)
                .map_err(|e| AppError(StatusCode::BAD_REQUEST, e))?;
            set_handoff_threshold(&mut stored, &ag.id, &f.handoff_direct_max_tokens)
                .map_err(|e| AppError(StatusCode::BAD_REQUEST, e))?;
            set_auto_compact_threshold(&mut stored, &ag.id, &f.auto_compact_threshold)
                .map_err(|e| AppError(StatusCode::BAD_REQUEST, e))?;
            crate::secrets::save_profiles(&st, &acc, &stored).await?;
            drop(guard);
            st.0.audit
                .record(crate::audit::Audit::event(
                    &user,
                    "agent.create",
                    &ag.id,
                    &new.name,
                ))
                .await;
            Ok(back(&f.ws, None))
        }
        Err(e) => Ok(back(&f.ws, Some(&multica_err(&server, e).1))),
    }
}

async fn update(
    State(st): State<AppState>,
    User(user): User,
    Path(id): Path<String>,
    Form(f): Form<AgentForm>,
) -> Result<Response, AppError> {
    csrf_check(&user, &f.csrf)?;
    let a = match account(&st, &user).await? {
        Ok(a) => a,
        Err(r) => return Ok(r),
    };
    let server = st.0.config.multica_server_url.clone();
    let c = client(&st, &a).await?;
    let fleet = fleet_runtimes(&st, &a).await?;
    let shared_all = crate::shared_providers::all(&st).await?;
    // the agent must run on one of this account's machines, before and after
    let current = c
        .agents(&f.ws)
        .await
        .map_err(|e| multica_err(&server, e))?
        .into_iter()
        .find(|ag| ag.id == id);
    let Some(current) = current.filter(|ag| fleet.contains_key(&ag.runtime_id)) else {
        return Ok(back(&f.ws, Some("No such agent on your machines.")));
    };
    if f.name.trim().is_empty() {
        return Ok(back(&f.ws, Some("Name the agent.")));
    }
    // The CLI (runtime), machine and subscription are fixed at creation; only the model,
    // thresholds, profiles and name change here.
    let acc = a.name_any();
    let guard = crate::secrets::lock_profiles_write().await;
    let mut stored = crate::secrets::load_profiles(&st, &acc).await?;
    let provider = provider_of(&c, &server, &f.ws, &current.runtime_id).await?;
    let machine = fleet.get(&current.runtime_id).cloned().unwrap_or_default();
    let view = crate::shared_agent_profiles::for_agents(
        &stored,
        &crate::shared_agent_profiles::all(&st).await?,
        &user.groups,
    );
    let profiles = f.picked(&view);
    let user_groups = crate::groups::options(
        &stored,
        &crate::groups::all_shared(&st).await?,
        &user.groups,
    );
    let previous_group = group_of(&stored, &id);
    let group = f.group.trim().to_string();
    // keep a group that is no longer offered as long as the user does not change it
    if group != previous_group || previous_group.is_empty() {
        if let Err(e) = set_group(&mut stored, VALIDATED, &group, &user_groups) {
            return Ok(back(&f.ws, Some(&e)));
        }
        forget_validated(&mut stored);
    }
    let (subscription, shared, _) = assignment_of(&stored, &id);
    let shared_provider = shared_resource(&shared_all, &shared);
    if let Err(e) = set_handoff_threshold(&mut stored, VALIDATED, &f.handoff_direct_max_tokens)
        .and_then(|()| {
            set_auto_compact_threshold(&mut stored, VALIDATED, &f.auto_compact_threshold)
        })
    {
        return Ok(back(&f.ws, Some(&e)));
    }
    forget_validated(&mut stored);
    let picked = match checked_chain(
        &view,
        ChainInput {
            subscription: &subscription,
            shared: &shared,
            picked: &profiles,
            provider: &provider,
            machine: &machine,
            shared_provider,
            groups: &user.groups,
            model: &f.model,
        },
    ) {
        Ok(p) => p,
        Err(e) => return Ok(back(&f.ws, Some(&e))),
    };
    let patch = json!({
        "name": f.name.trim(),
        "model": f.model.trim(),
        "thinking_level": f.thinking_level.trim(),
        "description": agent_description(st.0.config.portal_url.as_deref(), &f.ws, Some(&id)),
    });
    if let Err(e) = c.update_agent(&f.ws, &id, &patch).await {
        return Ok(back(&f.ws, Some(&multica_err(&server, e).1)));
    }
    // made private again: the controller only manages agents that have a group
    if group.is_empty() && !previous_group.is_empty() {
        let private = multica_client::member_permission(&[]);
        if let Err(e) = c.update_agent(&f.ws, &id, &private).await {
            return Ok(back(&f.ws, Some(&multica_err(&server, e).1)));
        }
    }
    set_assignment(&mut stored, &id, &subscription, &shared, &profiles);
    set_agent_field(
        &mut stored,
        &id,
        "group",
        (!group.is_empty()).then(|| json!(group)),
    );
    set_handoff_threshold(&mut stored, &id, &f.handoff_direct_max_tokens)
        .map_err(|e| AppError(StatusCode::BAD_REQUEST, e))?;
    set_auto_compact_threshold(&mut stored, &id, &f.auto_compact_threshold)
        .map_err(|e| AppError(StatusCode::BAD_REQUEST, e))?;
    crate::secrets::save_profiles(&st, &acc, &stored).await?;
    drop(guard);
    let value = picked.join(",");
    st.0.audit
        .record(crate::audit::Audit::event(
            &user,
            "agent.update",
            &id,
            format!("{} profiles={value} group={group}", current.name),
        ))
        .await;
    Ok(back(&f.ws, None))
}

// ------------------------------------------------------------------ activity

/// One line of a run's transcript.
#[derive(Clone, Debug, PartialEq)]
pub struct Step {
    /// `text`, `thinking`, `tool`, `result`, `error`
    pub kind: &'static str,
    pub label: String,
    pub body: String,
}

fn clip(s: &str, max: usize) -> String {
    let s = s.trim();
    if s.chars().count() <= max {
        s.to_string()
    } else {
        format!("{}…", s.chars().take(max).collect::<String>())
    }
}

/// A short summary of a tool call's input: the command, file, pattern or URL it works on.
pub fn tool_summary(input: Option<&serde_json::Map<String, Value>>) -> String {
    let Some(input) = input else {
        return String::new();
    };
    for key in [
        "command",
        "file_path",
        "path",
        "pattern",
        "url",
        "query",
        "description",
        "prompt",
    ] {
        if let Some(v) = input
            .get(key)
            .and_then(Value::as_str)
            .filter(|v| !v.trim().is_empty())
        {
            return clip(v, 240);
        }
    }
    input
        .values()
        .filter_map(Value::as_str)
        .find(|v| !v.trim().is_empty())
        .map(|v| clip(v, 240))
        .unwrap_or_default()
}

/// Clip lengths for one transcript line: (text, thinking, tool result, error).
const SHORT: [usize; 4] = [800, 300, 300, 600];
const LONG: [usize; 4] = [8000, 4000, 6000, 6000];

/// One transcript message as a step (`None` for unknown kinds and empty lines).
fn step_of(m: &TaskMessage, lim: [usize; 4]) -> Option<Step> {
    let s = match m.kind.as_str() {
        "text" => Step {
            kind: "text",
            label: String::new(),
            body: clip(&m.content, lim[0]),
        },
        "thinking" => Step {
            kind: "thinking",
            label: "thinking".into(),
            body: clip(&m.content, lim[1]),
        },
        "tool_use" => Step {
            kind: "tool",
            label: if m.tool.is_empty() {
                "tool".into()
            } else {
                m.tool.clone()
            },
            body: tool_summary(m.input.as_ref()),
        },
        "tool_result" => Step {
            kind: "result",
            label: "result".into(),
            body: clip(&m.output, lim[2]),
        },
        "error" => Step {
            kind: "error",
            label: "error".into(),
            body: clip(&m.content, lim[3]),
        },
        _ => return None,
    };
    (!(s.body.is_empty() && s.kind != "tool")).then_some(s)
}

/// The last `n` steps of a transcript, oldest first.
pub fn steps(messages: &[TaskMessage], n: usize) -> Vec<Step> {
    let start = messages.len().saturating_sub(n);
    messages[start..]
        .iter()
        .filter_map(|m| step_of(m, SHORT))
        .collect()
}

/// Steps of messages newer than `after` (by `seq`), with their seq, oldest first.
pub fn new_steps(messages: &[TaskMessage], after: i64) -> Vec<(i64, Step)> {
    let mut v: Vec<&TaskMessage> = messages.iter().filter(|m| m.seq > after).collect();
    v.sort_by_key(|m| m.seq);
    v.into_iter()
        .filter_map(|m| step_of(m, LONG).map(|s| (m.seq, s)))
        .collect()
}

#[derive(Template)]
#[template(path = "_agent_activity.html")]
struct ActivityPartial {
    activity: Activity,
    status: String,
    steps: Vec<Step>,
    error: Option<String>,
}

#[derive(Deserialize)]
struct ActivityQuery {
    ws: String,
}

/// Non-streaming snapshot of an agent's latest run (the Activity tab uses the SSE stream).
async fn activity(
    State(st): State<AppState>,
    User(user): User,
    Path(id): Path<String>,
    Query(q): Query<ActivityQuery>,
) -> Result<Response, AppError> {
    let a = match account(&st, &user).await? {
        Ok(a) => a,
        Err(r) => return Ok(r),
    };
    let server = st.0.config.multica_server_url.clone();
    let c = client(&st, &a).await?;
    let fleet = fleet_runtimes(&st, &a).await?;
    let own = c
        .agents(&q.ws)
        .await
        .map_err(|e| multica_err(&server, e))?
        .into_iter()
        .any(|ag| ag.id == id && fleet.contains_key(&ag.runtime_id));
    if !own {
        return Err(AppError(
            StatusCode::NOT_FOUND,
            "No such agent on your machines.".into(),
        ));
    }
    let now = time::OffsetDateTime::now_utc();
    let partial = match c.agent_tasks(&q.ws, &id, 1).await {
        Ok(tasks) => {
            let latest = tasks.first();
            let (steps, error) = match latest {
                Some(t) => match c.task_messages(&q.ws, &t.id).await {
                    Ok(m) => (steps(&m, 40), None),
                    Err(e) => {
                        tracing::warn!(ws = %q.ws, agent = %id, task = %t.id, error = %e, "reading task transcript failed");
                        (
                            vec![],
                            Some(format!("Transcript unavailable: {}", e.reason())),
                        )
                    }
                },
                None => (vec![], None),
            };
            ActivityPartial {
                activity: activity_of(latest, now),
                status: latest.map(|t| t.status.clone()).unwrap_or_default(),
                steps,
                error,
            }
        }
        Err(e) => {
            tracing::warn!(ws = %q.ws, agent = %id, error = %e, "reading agent activity failed");
            ActivityPartial {
                activity: Activity::default(),
                status: String::new(),
                steps: vec![],
                error: Some(format!("Status unavailable: {}", e.reason())),
            }
        }
    };
    Ok(Html(partial.render()?).into_response())
}

#[derive(Serialize)]
struct LiveHead {
    task: String,
    state: String,
    what: String,
    when: String,
    status: String,
}

/// One sub-tab of the Activity tab: a run of the agent.
#[derive(Serialize, PartialEq)]
struct LiveRun {
    task: String,
    /// `HOME-22` (or the chat thread name).
    label: String,
    state: String,
}

fn live_event(name: &str, v: &impl Serialize) -> Result<Event, Infallible> {
    Ok(Event::default()
        .event(name)
        .data(serde_json::to_string(v).unwrap_or_default()))
}

/// How many of the agent's newest tasks the live view looks at.
const LIVE_TASKS: u32 = 10;

/// The runs the Activity tab shows: every active or queued task, plus the newest finished one.
/// Newest first.
fn live_runs(tasks: &[AgentTask]) -> Vec<&AgentTask> {
    let mut shown: Vec<&AgentTask> = tasks
        .iter()
        .filter(|t| t.is_active() || t.is_queued())
        .collect();
    if let Some(done) = tasks.iter().find(|t| !t.is_active() && !t.is_queued()) {
        shown.push(done);
    }
    shown.sort_by(|a, b| b.created_at.cmp(&a.created_at));
    shown
}

struct LiveState {
    c: Client,
    ws: String,
    id: String,
    /// Last transcript `seq` sent, last head and context sent, per task.
    seqs: HashMap<String, i64>,
    heads: HashMap<String, String>,
    contexts: HashMap<String, String>,
    runs: String,
    first: bool,
    /// The agent's machine (namespace, name) for its context window, and its handoff threshold.
    portal: std::sync::Arc<crate::Portal>,
    machine: Option<(String, String)>,
    threshold: Option<u64>,
    /// Polls so far (the context is read every [`LIVE_CONTEXT_EVERY`]th).
    ticks: u64,
}

/// The live view reads the context window every this many polls (seconds).
const LIVE_CONTEXT_EVERY: u64 = 5;

/// Read-only live view of an agent's work (Server-Sent Events). The portal polls Multica's run
/// messages every second and sends only the new ones. An agent can work on several tasks at once:
/// `runs` lists the runs shown (one sub-tab each), every other event carries its `task`: `head`
/// the state, `step` one transcript line, `context` the context window meter. The stream never
/// writes anything.
async fn live(
    State(st): State<AppState>,
    User(user): User,
    Path(id): Path<String>,
    Query(q): Query<ActivityQuery>,
) -> Result<Response, AppError> {
    let a = match account(&st, &user).await? {
        Ok(a) => a,
        Err(r) => return Ok(r),
    };
    let server = st.0.config.multica_server_url.clone();
    let c = client(&st, &a).await?;
    let fleet = fleet_runtimes(&st, &a).await?;
    let machine = c
        .agents(&q.ws)
        .await
        .map_err(|e| multica_err(&server, e))?
        .into_iter()
        .find(|ag| ag.id == id)
        .and_then(|ag| fleet.get(&ag.runtime_id).cloned());
    if machine.is_none() {
        return Err(AppError(
            StatusCode::NOT_FOUND,
            "No such agent on your machines.".into(),
        ));
    }
    let stored = crate::secrets::load_profiles(&st, &a.name_any())
        .await
        .unwrap_or_default();
    let threshold =
        crate::context::threshold_of(&stored, &id, st.0.config.handoff_direct_max_tokens);
    let init = LiveState {
        c,
        ws: q.ws,
        id,
        seqs: HashMap::new(),
        heads: HashMap::new(),
        contexts: HashMap::new(),
        runs: String::new(),
        first: true,
        portal: st.0.clone(),
        machine: machine.map(|m| (api::account_namespace(&a.name_any()), m)),
        threshold,
        ticks: 0,
    };
    let s = futures_util::stream::unfold(init, |mut s| async move {
        if !s.first {
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        s.first = false;
        let mut out: Vec<Result<Event, Infallible>> = vec![];
        match s.c.agent_tasks(&s.ws, &s.id, LIVE_TASKS).await {
            Ok(tasks) => {
                let now = time::OffsetDateTime::now_utc();
                let shown = live_runs(&tasks);
                let runs: Vec<LiveRun> = shown
                    .iter()
                    .map(|t| LiveRun {
                        task: t.id.clone(),
                        label: if !t.issue_identifier.is_empty() {
                            t.issue_identifier.clone()
                        } else if !t.thread_name.is_empty() {
                            t.thread_name.clone()
                        } else {
                            "task".into()
                        },
                        state: activity_of(Some(t), now).state,
                    })
                    .collect();
                let key = serde_json::to_string(&runs).unwrap_or_default();
                if key != s.runs {
                    s.runs = key;
                    let keep: Vec<&str> = shown.iter().map(|t| t.id.as_str()).collect();
                    s.seqs.retain(|k, _| keep.contains(&k.as_str()));
                    s.heads.retain(|k, _| keep.contains(&k.as_str()));
                    s.contexts.retain(|k, _| keep.contains(&k.as_str()));
                    out.push(live_event("runs", &runs));
                }
                // the context windows of the machine's running tasks, every few polls
                let read_ctx = s.ticks.is_multiple_of(LIVE_CONTEXT_EVERY);
                let machine_tasks = match (&s.machine, read_ctx) {
                    (Some((ns, m)), true) if shown.iter().any(|t| t.is_active()) => s
                        .portal
                        .agent_tasks_within(ns, m, crate::context::LOOKUP)
                        .await
                        .ok()
                        .map(|r| r.tasks),
                    _ => None,
                };
                for t in &shown {
                    let act = activity_of(Some(t), now);
                    let head = LiveHead {
                        task: t.id.clone(),
                        state: act.state.clone(),
                        what: act.what,
                        when: act.when,
                        status: t.status.clone(),
                    };
                    let seq = s.seqs.get(&t.id).copied().unwrap_or(-1);
                    match s.c.task_messages(&s.ws, &t.id).await {
                        Ok(m) => {
                            let mut seq = seq;
                            for (n, step) in new_steps(&m, seq) {
                                seq = seq.max(n);
                                out.push(live_event(
                                    "step",
                                    &serde_json::json!({"task": t.id, "kind": step.kind, "label": step.label, "body": step.body}),
                                ));
                            }
                            s.seqs.insert(t.id.clone(), seq);
                        }
                        Err(e) => {
                            tracing::warn!(ws = %s.ws, agent = %s.id, task = %t.id, error = %e, "live transcript request failed");
                            out.push(live_event(
                                "problem",
                                &format!("Transcript unavailable: {}", e.reason()),
                            ))
                        }
                    }
                    let key = serde_json::to_string(&head).unwrap_or_default();
                    if s.heads.get(&t.id) != Some(&key) {
                        s.heads.insert(t.id.clone(), key);
                        out.push(live_event("head", &head));
                    }
                    if read_ctx || !t.is_active() {
                        let view = match (&machine_tasks, t.is_active()) {
                            (Some(list), true) => list
                                .iter()
                                .find(|r| r.task_id == t.id)
                                .and_then(|r| crate::context::of_task(r, s.threshold)),
                            _ => None,
                        };
                        let key = serde_json::to_string(&view).unwrap_or_default();
                        // an unreadable machine list keeps the last meter of an active run
                        let keep = t.is_active() && machine_tasks.is_none();
                        if !keep && s.contexts.get(&t.id) != Some(&key) {
                            s.contexts.insert(t.id.clone(), key);
                            out.push(live_event(
                                "context",
                                &serde_json::json!({"task": t.id, "view": view}),
                            ));
                        }
                    }
                }
                s.ticks += 1;
            }
            Err(e) => {
                tracing::warn!(ws = %s.ws, agent = %s.id, error = %e, "live agent task request failed");
                out.push(live_event(
                    "problem",
                    &format!("Status unavailable: {}", e.reason()),
                ))
            }
        }
        Some((futures_util::stream::iter(out), s))
    })
    .flatten();
    Ok(Sse::new(s).keep_alive(KeepAlive::default()).into_response())
}

#[derive(Deserialize)]
struct ModelsQuery {
    ws: String,
    /// The CLI (runtime) picked in the form.
    runtime: String,
    /// The agent's current model; kept selectable even when the CLI does not list it.
    #[serde(default)]
    current: String,
    /// The agent's persisted thinking/effort level.
    #[serde(default)]
    thinking: String,
    /// Pick only this shared provider's models, taken from its CRD catalog.
    #[serde(default)]
    shared: String,
}

pub struct ThinkingView {
    pub levels: Vec<multica_client::ThinkingLevel>,
    pub current: String,
    pub keep_current: bool,
}

#[derive(Template)]
#[template(path = "_agent_models.html")]
struct ModelsPartial {
    models: Vec<ModelEntry>,
    /// Label of the CLI's default model, if it names one.
    default: Option<String>,
    current: String,
    keep_current: bool,
    thinking: Option<ThinkingView>,
    thinking_current: String,
    hint: String,
    /// A shared provider is picked: no "Default of the CLI" (it would be an Anthropic model).
    shared: bool,
}

/// Models of one shared provider from a runtime's discovered list. Matches the provider field or
/// the `provider/id` prefix; a bare id from the provider gets the prefix Pi/OMP need.
pub fn models_of_shared(models: &[ModelEntry], shared: &str) -> Vec<ModelEntry> {
    let prefix = format!("{shared}/");
    models
        .iter()
        .filter_map(|m| {
            let by_provider = m.provider == shared;
            if !by_provider && !m.id.starts_with(&prefix) {
                return None;
            }
            let mut out = m.clone();
            if by_provider && !m.id.starts_with(&prefix) {
                out.id = format!("{prefix}{}", m.id);
            }
            Some(out)
        })
        .collect()
}

/// Models not belonging to any shared provider (matched by provider field or `provider/id`).
pub fn without_shared(models: &[ModelEntry], providers: &[String]) -> Vec<ModelEntry> {
    models
        .iter()
        .filter(|m| {
            !providers
                .iter()
                .any(|p| m.provider == *p || m.id.starts_with(&format!("{p}/")))
        })
        .cloned()
        .collect()
}

/// Fallback model list of a shared provider from its CRD catalog, with `provider/id` ids.
pub fn catalog_models(shared: &str, spec: &api::PiSharedProviderSpec) -> Vec<ModelEntry> {
    spec.models
        .iter()
        .map(|m| ModelEntry {
            id: format!("{shared}/{}", m.id.trim()),
            label: if m.name.trim().is_empty() {
                m.id.trim().to_string()
            } else {
                m.name.trim().to_string()
            },
            provider: shared.to_string(),
            default: false,
            thinking: None,
        })
        .collect()
}

/// Model list of a picked shared provider. The CRD catalog is authoritative: the daemon caches a
/// CLI's model list (15 minutes, then stale-while-revalidate), so a model just added to the
/// provider would otherwise stay invisible for a while, and a removed one would linger. The
/// discovered list only contributes what the catalog does not know: the thinking/effort levels
/// of models the machine already reports.
pub fn shared_models(
    shared: &str,
    spec: &api::PiSharedProviderSpec,
    discovered: &[ModelEntry],
) -> Vec<ModelEntry> {
    let found = models_of_shared(discovered, shared);
    catalog_models(shared, spec)
        .into_iter()
        .map(|mut m| {
            if let Some(d) = found.iter().find(|d| d.id == m.id) {
                m.thinking = d.thinking.clone();
            }
            m
        })
        .collect()
}

/// The model dropdown of a form, loaded when its dialog opens and whenever its CLI changes: asks
/// the runtime's CLI (through Multica and the machine's daemon) which models it offers. Never
/// blocks the page itself.
async fn models(
    State(st): State<AppState>,
    User(user): User,
    Query(q): Query<ModelsQuery>,
) -> Result<Response, AppError> {
    let a = match account(&st, &user).await? {
        Ok(a) => a,
        Err(r) => return Ok(r),
    };
    let server = st.0.config.multica_server_url.clone();
    let (c, fleet) = tokio::join!(client(&st, &a), fleet_runtimes(&st, &a));
    let (c, fleet) = (c?, fleet?);
    if !fleet.contains_key(&q.runtime) {
        return Err(AppError(
            StatusCode::NOT_FOUND,
            "No such runtime on your machines.".into(),
        ));
    }
    let runtimes: Vec<_> = c
        .my_runtimes(&q.ws)
        .await
        .map_err(|e| multica_err(&server, e))?
        .into_iter()
        .filter(|r| r.id == q.runtime)
        .collect();
    let shared = q.shared.trim().to_string();
    let all_shared = crate::shared_providers::all(&st).await?;
    let shared_provider = if shared.is_empty() {
        None
    } else {
        let Some(p) = crate::shared_providers::find_allowed(&all_shared, &shared, &user.groups)
        else {
            return Err(AppError(
                StatusCode::FORBIDDEN,
                format!("Shared provider {shared} is not available to your account."),
            ));
        };
        if !runtimes
            .iter()
            .any(|r| r.provider == "pi" || r.provider == "omp")
        {
            return Err(AppError(
                StatusCode::BAD_REQUEST,
                "Shared providers are only for Pi and Oh My Pi.".into(),
            ));
        }
        Some(p)
    };
    let found = join_all(
        runtimes
            .iter()
            .map(|r| discover_models(&c, &q.ws, &r.id, r.status == "online")),
    )
    .await;
    let lists: Vec<&[ModelEntry]> = found
        .iter()
        .filter(|d| d.supported)
        .map(|d| d.models.as_slice())
        .collect();
    let discovered = union_models(&lists);
    let (models, shared_active) = if let Some(p) = shared_provider {
        (shared_models(&shared, &p.spec, &discovered), true)
    } else {
        // Probes apply every shared provider of the account so they can be picked; with a
        // personal subscription (or no subscription) they must not appear in the model list.
        let names: Vec<String> = all_shared
            .iter()
            .filter(|p| {
                api::pi_shared_provider::allowed(&p.spec, &user.groups)
                    && api::pi_shared_provider::validate(&p.spec).is_ok()
            })
            .map(|p| p.name_any())
            .collect();
        (without_shared(&discovered, &names), false)
    };
    let hint = if shared_active || !models.is_empty() {
        String::new()
    } else if let Some(d) = found.iter().find(|d| !d.error.is_empty()) {
        format!("Model list unavailable: {}", d.error)
    } else if runtimes.is_empty() {
        "Model list unavailable: the runtime is not registered".into()
    } else {
        "This CLI has no model selection; it uses its default.".into()
    };
    let default = if shared_active {
        None
    } else {
        models.iter().find(|m| m.default).map(|m| {
            if m.label.is_empty() {
                m.id.clone()
            } else {
                m.label.clone()
            }
        })
    };
    let current = if q.current.is_empty() && shared_active {
        models.first().map(|m| m.id.clone()).unwrap_or_default()
    } else {
        q.current.clone()
    };
    let keep_current = !q.current.is_empty() && !models.iter().any(|m| m.id == q.current);
    let selected = if !current.is_empty() {
        models.iter().find(|m| m.id == current)
    } else {
        models.iter().find(|m| m.default).or_else(|| models.first())
    };
    let thinking = selected.and_then(|m| {
        let t = m.thinking.as_ref()?;
        if t.supported_levels.is_empty() {
            return None;
        }
        let keep =
            !q.thinking.is_empty() && !t.supported_levels.iter().any(|l| l.value == q.thinking);
        Some(ThinkingView {
            levels: t.supported_levels.clone(),
            current: q.thinking.clone(),
            keep_current: keep,
        })
    });
    Ok(Html(
        ModelsPartial {
            models,
            default,
            current,
            keep_current,
            thinking,
            thinking_current: q.thinking,
            hint,
            shared: shared_active,
        }
        .render()?,
    )
    .into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls_and_profile_lists() {
        assert_eq!(urlencode("a b&c"), "a%20b%26c");
    }

    #[test]
    fn effective_agent_configuration() {
        let stored = BTreeMap::from([
            (
                "sub_claude_max".to_string(),
                json!({"harness": "claude", "vars": {
                    "CLAUDE_CODE_OAUTH_TOKEN": "sk-secret", "SHARED": "same"
                }}),
            ),
            (
                "p1".to_string(),
                json!({"vars": {"X": "1", "SHARED": "same"},
                       "mcpServers": ["gitea", "gone"],
                       "skillsets": ["user-mine", "team", "lost"]}),
            ),
        ]);
        let env = effective_env(
            &stored,
            "claude_max",
            "",
            &["p1".to_string()],
            Some(("FLEET_PI_GATEWAY_KEY", "")),
        );
        let env = env
            .iter()
            .map(|v| {
                (
                    v.name.as_str(),
                    (v.hidden, v.value.as_str(), v.sources.clone()),
                )
            })
            .collect::<BTreeMap<_, _>>();
        assert_eq!(
            env["CLAUDE_CODE_OAUTH_TOKEN"],
            (true, "sk-secret", vec!["subscription max".to_string()])
        );
        assert_eq!(env["X"], (false, "1", vec!["profile p1".to_string()]));
        assert_eq!(
            env["SHARED"].2,
            vec!["subscription max".to_string(), "profile p1".to_string()]
        );
        assert!(!env["SHARED"].0);
        assert_eq!(
            env["FLEET_PI_GATEWAY_KEY"],
            (true, "", vec!["shared provider ".to_string()])
        );

        // a shared profile's secret variable that overrides an earlier plain one stays masked
        // (and a plain one that overrides a secret may be shown)
        let masked = BTreeMap::from([
            (
                "user-mine".to_string(),
                json!({"vars": {"GITEA_TOKEN": "(Secret s/k)", "PLAIN": "(Secret s/k)"}}),
            ),
            (
                "team".to_string(),
                json!({"vars": {"GITEA_TOKEN": "(Secret s/k)", "PLAIN": "shown"},
                       "secretVars": ["GITEA_TOKEN"], "shared": true}),
            ),
        ]);
        let masked_views = effective_env(
            &masked,
            "",
            "",
            &["user-mine".to_string(), "team".to_string()],
            None,
        );
        let masked_env = masked_views
            .iter()
            .map(|v| (v.name.as_str(), (v.hidden, v.value.as_str())))
            .collect::<BTreeMap<_, _>>();
        assert_eq!(masked_env["GITEA_TOKEN"], (true, "(Secret s/k)"));
        assert_eq!(masked_env["PLAIN"], (false, "shown"));

        let views = vec![crate::secrets::McpView {
            name: "gitea".into(),
            description: "Gitea".into(),
            kind: "stdio".into(),
            needs: vec!["GITEA_TOKEN".into(), "X".into()],
            groups: vec![],
            valid: Ok(()),
        }];
        let mcp = effective_mcp(
            &stored,
            &["p1".to_string()],
            &views,
            &env.keys().map(|s| s.to_string()).collect::<Vec<_>>(),
        );
        assert_eq!(mcp.len(), 2);
        assert_eq!(mcp[0].name, "gitea");
        assert_eq!(mcp[0].kind, "stdio");
        assert_eq!(mcp[0].sources, ["profile p1"]);
        assert_eq!(mcp[0].missing_vars, ["GITEA_TOKEN"]);
        assert!(!mcp[0].missing);
        assert_eq!(mcp[1].name, "gone");
        assert!(mcp[1].missing);

        let skills = effective_skills(
            &stored,
            &["p1".to_string()],
            &BTreeMap::from([("mine".to_string(), vec!["s1".to_string()])]),
            &BTreeMap::from([("team".to_string(), vec!["t1".to_string()])]),
        );
        let skills = skills
            .iter()
            .map(|s| (s.name.as_str(), s.skills.clone(), s.missing))
            .collect::<Vec<_>>();
        assert_eq!(
            skills,
            vec![
                ("user-mine", vec!["s1".to_string()], false),
                ("team", vec!["t1".to_string()], false),
                ("lost", vec![], true),
            ]
        );
    }

    fn plain<'a>(
        subscription: &'a str,
        shared: &'a str,
        picked: &'a [String],
        provider: &'a str,
        machine: &'a str,
        model: &'a str,
    ) -> ChainInput<'a> {
        ChainInput {
            subscription,
            shared,
            picked,
            provider,
            machine,
            shared_provider: None,
            groups: &[],
            model,
        }
    }

    #[test]
    fn subscription_chain() {
        let stored = BTreeMap::from([
            (
                "sub_claude_max".to_string(),
                json!({"harness": "claude", "vars": {"CLAUDE_CODE_OAUTH_TOKEN": "t1"}}),
            ),
            (
                "sub_codex_team".to_string(),
                json!({"harness": "codex", "vars": {"OPENAI_API_KEY": "k"}}),
            ),
            (
                "gh".to_string(),
                json!({"vars": {"CLAUDE_CODE_OAUTH_TOKEN": "t2", "GH_TOKEN": "g"}}),
            ),
            ("docs".to_string(), json!({"vars": {"X": "1"}})),
        ]);
        assert_eq!(
            checked_chain(
                &stored,
                plain("claude_max", "", &["docs".into()], "claude", "web", "")
            )
            .unwrap(),
            ["sub_claude_max", "docs"]
        );
        assert_eq!(
            checked_chain(&stored, plain("", "", &["gh".into()], "codex", "web", "")).unwrap(),
            ["gh"]
        );
        assert!(
            checked_chain(&stored, plain("codex_team", "", &[], "claude", "web", ""))
                .unwrap_err()
                .contains("is for Codex")
        );
        assert!(
            checked_chain(&stored, plain("nope", "", &[], "claude", "web", ""))
                .unwrap_err()
                .contains("does not exist")
        );
        // a login-file subscription tied to one machine is refused on another
        let mut machine_bound = stored.clone();
        machine_bound.insert(
            "sub_pi_home".to_string(),
            json!({"harness": "pi", "vars": {"PI_AUTH_JSON": "{}"}, "machine": "web"}),
        );
        assert_eq!(
            checked_chain(&machine_bound, plain("pi_home", "", &[], "pi", "web", "")).unwrap(),
            ["sub_pi_home"]
        );
        assert!(
            checked_chain(&machine_bound, plain("pi_home", "", &[], "pi", "other", ""))
                .unwrap_err()
                .contains("belongs to machine web")
        );
        let clash = checked_chain(
            &stored,
            plain("claude_max", "", &["gh".into()], "claude", "web", ""),
        )
        .unwrap_err();
        assert!(
            clash.contains("CLAUDE_CODE_OAUTH_TOKEN (subscription max ≠ gh)"),
            "{clash}"
        );
        // the agents map: one entry per agent, an explicit empty one when it uses nothing
        let mut st = stored.clone();
        set_assignment(&mut st, "ag-1", "claude_max", "", &["docs".into()]);
        assert_eq!(
            assignment_of(&st, "ag-1"),
            (
                "claude_max".to_string(),
                String::new(),
                vec!["docs".to_string()]
            )
        );
        assert_eq!(
            assignment_of(&st, "ag-2"),
            (String::new(), String::new(), vec![])
        );
        assert_eq!(
            profile_options(&st, b"k").len(),
            2,
            "the map is not a profile"
        );
        set_assignment(&mut st, "ag-1", "", "", &[]);
        assert_eq!(
            st[crate::secrets::AGENTS_ENTRY]["ag-1"],
            json!({"subscription": "", "profiles": []})
        );
        // skill sets come from the agent's profiles, merged without duplicates
        st.insert(
            "p1".into(),
            json!({"vars": {}, "skillsets": ["ops", "dev"]}),
        );
        st.insert(
            "p2".into(),
            json!({"vars": {}, "skillsets": ["dev", "web"]}),
        );
        assert_eq!(
            effective_skillsets(&st, &["p1".into(), "p2".into()]),
            ["ops", "dev", "web"]
        );
        // profiles and subscriptions are offered separately
        assert_eq!(profile_options(&stored, b"k").len(), 2);
        let subs = subscription_options(&stored, b"k", &BTreeMap::new());
        assert_eq!(subs.len(), 2);
        assert_eq!(subs[0].label, "subscription max");
        assert!(!subs[0].fingerprints.contains("t1"));
    }

    #[test]
    fn shared_provider_choice() {
        let provider = PiSharedProvider::new(
            "gateway",
            serde_yaml::from_str(
                r#"
displayName: Internal gateway
description: Internal LLM gateway
groups: [dev]
baseUrl: https://llm.example/v1
api: openai-completions
apiKey: sk-test
models:
  - {id: combo-text, name: Text}
  - {id: combo-research, name: Research}
"#,
            )
            .unwrap(),
        );
        let dev = vec!["dev".to_string()];
        let stored = BTreeMap::new();
        fn input<'a>(
            subscription: &'a str,
            shared: &'a str,
            provider_name: &'a str,
            model: &'a str,
            groups: &'a [String],
            p: Option<&'a PiSharedProvider>,
        ) -> ChainInput<'a> {
            ChainInput {
                subscription,
                shared,
                picked: &[],
                provider: provider_name,
                machine: "web",
                shared_provider: p,
                groups,
                model,
            }
        }
        assert_eq!(
            checked_chain(
                &stored,
                input(
                    "",
                    "gateway",
                    "pi",
                    "gateway/combo-text",
                    &dev,
                    Some(&provider)
                )
            )
            .unwrap(),
            ["shared_gateway"]
        );
        assert_eq!(
            checked_chain(
                &stored,
                input(
                    "",
                    "gateway",
                    "omp",
                    "gateway/combo-text",
                    &dev,
                    Some(&provider)
                )
            )
            .unwrap(),
            ["shared_gateway"]
        );
        assert!(
            checked_chain(
                &stored,
                input(
                    "",
                    "gateway",
                    "claude",
                    "gateway/combo-text",
                    &dev,
                    Some(&provider)
                )
            )
            .unwrap_err()
            .contains("only for Pi")
        );
        assert!(
            checked_chain(
                &stored,
                input("", "gateway", "pi", "", &dev, Some(&provider))
            )
            .unwrap_err()
            .contains("Pick a model")
        );
        assert!(
            checked_chain(
                &stored,
                input(
                    "",
                    "gateway",
                    "pi",
                    "other/combo-text",
                    &dev,
                    Some(&provider)
                )
            )
            .unwrap_err()
            .contains("not one of")
        );
        assert!(
            checked_chain(
                &stored,
                input(
                    "",
                    "gateway",
                    "pi",
                    "gateway/combo-text",
                    &[],
                    Some(&provider)
                )
            )
            .unwrap_err()
            .contains("not available")
        );
        assert!(
            checked_chain(&stored, input("", "missing", "pi", "missing/x", &dev, None))
                .unwrap_err()
                .contains("does not exist")
        );
        assert!(
            checked_chain(
                &stored,
                input(
                    "max",
                    "gateway",
                    "pi",
                    "gateway/combo-text",
                    &dev,
                    Some(&provider)
                )
            )
            .unwrap_err()
            .contains("either")
        );
        assert_eq!(
            split_choice("shared:gateway"),
            (String::new(), "gateway".to_string())
        );
        assert_eq!(split_choice("max"), ("max".to_string(), String::new()));
        // shared assignment is stored beside subscription/profiles
        let mut st = stored.clone();
        set_assignment(&mut st, "ag-1", "", "gateway", &["docs".into()]);
        assert_eq!(
            assignment_of(&st, "ag-1"),
            (
                String::new(),
                "gateway".to_string(),
                vec!["docs".to_string()]
            )
        );
        assert_eq!(
            st[crate::secrets::AGENTS_ENTRY]["ag-1"]["shared"],
            "gateway"
        );
        set_assignment(&mut st, "ag-1", "", "", &[]);
        assert_eq!(assignment_of(&st, "ag-1").1, "");
        assert!(
            st[crate::secrets::AGENTS_ENTRY]["ag-1"]
                .get("shared")
                .is_none()
        );
        // discovered models are filtered by provider and bare ids get provider/ prefix
        let discovered = vec![
            ModelEntry {
                id: "combo-text".into(),
                label: "Text".into(),
                provider: "gateway".into(),
                ..Default::default()
            },
            ModelEntry {
                id: "gateway/combo-research".into(),
                label: "Research".into(),
                provider: "pi".into(),
                ..Default::default()
            },
            ModelEntry {
                id: "gateway".into(),
                label: "not a model".into(),
                provider: "pi".into(),
                ..Default::default()
            },
            ModelEntry {
                id: "claude-opus".into(),
                provider: "claude".into(),
                ..Default::default()
            },
        ];
        let filtered = models_of_shared(&discovered, "gateway");
        let ids: Vec<_> = filtered.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, ["gateway/combo-text", "gateway/combo-research"]);
        // shared-provider models are hidden when no shared provider is picked
        let own = without_shared(&discovered, &["gateway".to_string()]);
        let ids: Vec<_> = own.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, ["gateway", "claude-opus"]);
        let catalog = catalog_models("gateway", &provider.spec);
        assert_eq!(catalog[0].id, "gateway/combo-text");
        assert_eq!(catalog[0].provider, "gateway");
        assert_eq!(catalog[1].label, "Research");
        // a picked shared provider always lists its catalog: a model only the catalog knows
        // (machine's list still cached) shows up, one only the machine still reports is dropped,
        // and thinking levels of models the machine reports are kept
        let thinking = multica_client::ModelThinking {
            supported_levels: vec![multica_client::ThinkingLevel {
                value: "high".into(),
                ..Default::default()
            }],
            default_level: "high".into(),
        };
        let stale = vec![
            ModelEntry {
                id: "gateway/combo-text".into(),
                provider: "gateway".into(),
                thinking: Some(thinking.clone()),
                ..Default::default()
            },
            ModelEntry {
                id: "gateway/removed".into(),
                provider: "gateway".into(),
                ..Default::default()
            },
        ];
        let listed = shared_models("gateway", &provider.spec, &stale);
        let ids: Vec<_> = listed.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, ["gateway/combo-text", "gateway/combo-research"]);
        assert_eq!(listed[0].label, "Text");
        assert_eq!(listed[0].thinking, Some(thinking));
        assert_eq!(listed[1].thinking, None);
        assert_eq!(shared_models("gateway", &provider.spec, &[]).len(), 2);
    }

    #[test]
    fn collision_check() {
        let p = |vars: Value| json!({"vars": vars});
        let stored = BTreeMap::from([
            ("a".to_string(), p(json!({"X": "1", "Y": "same"}))),
            ("b".to_string(), p(json!({"X": "2", "Y": "same"}))),
            ("c".to_string(), p(json!({"Z": "3"}))),
        ]);
        assert!(collisions(&["a".into(), "c".into()], &stored).is_empty());
        assert_eq!(
            collisions(&["a".into(), "b".into()], &stored),
            ["X (a ≠ b)"]
        );
        // the browser gets fingerprints that match for equal values only, never the values
        let opts = profile_options(&stored, b"session");
        assert!(!opts[0].fingerprints.contains("same"));
        let fa: BTreeMap<String, String> = serde_json::from_str(&opts[0].fingerprints).unwrap();
        let fb: BTreeMap<String, String> = serde_json::from_str(&opts[1].fingerprints).unwrap();
        assert_eq!(fa["Y"], fb["Y"]);
        assert_ne!(fa["X"], fb["X"]);
    }

    #[test]
    fn live_cursor() {
        let m = |seq, kind: &str, content: &str| TaskMessage {
            seq,
            kind: kind.into(),
            content: content.into(),
            ..Default::default()
        };
        let all = vec![
            m(2, "text", "b"),
            m(1, "text", "a"),
            m(3, "text", "c"),
            m(4, "x", "?"),
        ];
        let v = new_steps(&all, -1);
        assert_eq!(v.iter().map(|(s, _)| *s).collect::<Vec<_>>(), vec![1, 2, 3]);
        let v = new_steps(&all, 2);
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].1.body, "c");
        assert!(new_steps(&all, 4).is_empty());
    }

    #[test]
    fn activity_lines() {
        let now = time::OffsetDateTime::parse(
            "2026-12-14T18:12:00Z",
            &time::format_description::well_known::Rfc3339,
        )
        .unwrap();
        let t = AgentTask {
            status: "running".into(),
            issue_identifier: "HOME-22".into(),
            issue_title: "Features".into(),
            started_at: Some("2026-12-14T18:00:00Z".into()),
            ..Default::default()
        };
        let a = activity_of(Some(&t), now);
        assert_eq!(
            (a.state.as_str(), a.what.as_str(), a.when.as_str()),
            ("working", "HOME-22 · Features", "for 12m")
        );
        let done = AgentTask {
            status: "failed".into(),
            completed_at: Some("2026-12-14T16:12:00Z".into()),
            ..t.clone()
        };
        let a = activity_of(Some(&done), now);
        assert_eq!(a.state, "failed");
        assert_eq!(a.when, "2h 0m ago");
        assert_eq!(activity_of(None, now).state, "idle");

        let msg = |kind: &str, tool: &str, content: &str, input: Value| TaskMessage {
            kind: kind.into(),
            tool: tool.into(),
            content: content.into(),
            input: input.as_object().cloned(),
            ..Default::default()
        };
        let s = steps(
            &[
                msg("text", "", "old", json!(null)),
                msg("text", "", "Reading the issue", json!(null)),
                msg("tool_use", "Bash", "", json!({"command": "cargo test"})),
                msg("tool_result", "", "", json!(null)),
                msg("weird", "", "x", json!(null)),
            ],
            4,
        );
        assert_eq!(s.len(), 2);
        assert_eq!(
            (s[1].label.as_str(), s[1].body.as_str()),
            ("Bash", "cargo test")
        );
    }
    #[test]
    fn auto_compact_threshold_is_dedicated_and_validated() {
        let mut st = BTreeMap::new();
        assert_eq!(auto_compact_threshold_of(&st, "ag-1"), "");
        set_auto_compact_threshold(&mut st, "ag-1", " 80 % ").unwrap();
        assert_eq!(auto_compact_threshold_of(&st, "ag-1"), "80%");
        set_auto_compact_threshold(&mut st, "ag-2", "150_000").unwrap();
        assert_eq!(auto_compact_threshold_of(&st, "ag-2"), "150000");
        for bad in ["0%", "100%", "999", "abc", "-5", "20000000"] {
            assert!(
                set_auto_compact_threshold(&mut st, "ag-1", bad).is_err(),
                "{bad}"
            );
        }
        set_assignment(&mut st, "ag-1", "sub", "", &[]);
        assert_eq!(auto_compact_threshold_of(&st, "ag-1"), "80%");
        set_assignment(&mut st, "ag-2", "", "", &[]);
        assert_eq!(auto_compact_threshold_of(&st, "ag-2"), "150000");
        set_auto_compact_threshold(&mut st, "ag-2", "").unwrap();
        assert_eq!(auto_compact_threshold_of(&st, "ag-2"), "");
        set_auto_compact_threshold(&mut st, "ag-3", "90%").unwrap();
        set_auto_compact_threshold(&mut st, "ag-3", "").unwrap();
        assert_eq!(st[crate::secrets::AGENTS_ENTRY]["ag-3"], json!({}));
    }

    #[test]
    fn sharing_note_only_when_not_applied() {
        let acc = |reason: &str| -> Account {
            serde_json::from_value(json!({
                "apiVersion": "fleet.multica-community.github.io/v1alpha1", "kind": "Account",
                "metadata": {"name": "a"},
                "spec": {"owner": {"issuer": "i", "subject": "s"},
                         "multica": {"userID": "u", "keySecretRef": {"namespace": "n", "name": "k"}}},
                "status": {"conditions": [{"type": "AgentSharing", "status": "True",
                                           "reason": reason, "message": "m"}]}
            }))
            .unwrap()
        };
        assert_eq!(sharing_note(&acc("Applied")), None);
        assert_eq!(
            sharing_note(&acc("NobodyToShareWith")).as_deref(),
            Some("m")
        );
    }

    #[test]
    fn group_is_checked_and_kept_by_assignment_changes() {
        let opts = [crate::groups::GroupOption {
            name: "user-team".into(),
            description: String::new(),
            members: 2,
            shared: false,
        }];
        let mut st = BTreeMap::new();
        assert!(set_group(&mut st, "ag-1", "ops", &opts).is_err());
        set_group(&mut st, "ag-1", "user-team", &opts).unwrap();
        // an entry with only a group stays, and a new assignment keeps it
        set_assignment(&mut st, "ag-1", "", "", &[]);
        assert_eq!(group_of(&st, "ag-1"), "user-team");
        set_assignment(&mut st, "ag-1", "max", "", &[]);
        assert_eq!(group_of(&st, "ag-1"), "user-team");
        set_group(&mut st, "ag-1", "", &opts).unwrap();
        assert_eq!(group_of(&st, "ag-1"), "");
        set_assignment(&mut st, "ag-1", "", "", &[]);
        assert!(
            st[crate::secrets::AGENTS_ENTRY]["ag-1"]
                .get("group")
                .is_none()
        );
        // what `create` stores for an agent without any settings: an explicit entry (HOME-122)
        let mut st = BTreeMap::new();
        set_assignment(&mut st, "ag-5", "", "", &[]);
        set_group(&mut st, "ag-5", "", &opts).unwrap();
        set_handoff_threshold(&mut st, "ag-5", "").unwrap();
        set_auto_compact_threshold(&mut st, "ag-5", "").unwrap();
        assert_eq!(
            st[crate::secrets::AGENTS_ENTRY]["ag-5"],
            json!({"subscription": "", "profiles": []})
        );
    }

    #[test]
    fn handoff_threshold_is_dedicated_in_agents_map() {
        let mut st = BTreeMap::new();
        assert_eq!(handoff_threshold_of(&st, "ag-1"), "");
        set_handoff_threshold(&mut st, "ag-1", "90000").unwrap();
        assert_eq!(handoff_threshold_of(&st, "ag-1"), "90000");
        // assignment updates keep the dedicated field
        set_assignment(&mut st, "ag-1", "max", "", &["docs".into()]);
        assert_eq!(handoff_threshold_of(&st, "ag-1"), "90000");
        assert!(set_handoff_threshold(&mut st, "ag-1", "0").is_err());
        assert!(set_handoff_threshold(&mut st, "ag-1", "abc").is_err());
        // empty removes only the threshold; other fields remain
        set_handoff_threshold(&mut st, "ag-1", "").unwrap();
        assert_eq!(handoff_threshold_of(&st, "ag-1"), "");
        assert!(
            st[&crate::secrets::AGENTS_ENTRY.to_string()]["ag-1"]
                .get("handoffDirectMaxTokens")
                .is_none()
        );
        set_handoff_threshold(&mut st, "ag-2", "120000").unwrap();
        assert_eq!(handoff_threshold_of(&st, "ag-2"), "120000");
        set_handoff_threshold(&mut st, "ag-2", "").unwrap();
        assert_eq!(
            st[&crate::secrets::AGENTS_ENTRY.to_string()]["ag-2"],
            json!({})
        );
        // Legacy fallback chains in existing maps are dropped on the next assignment write.
        st.get_mut(crate::secrets::AGENTS_ENTRY).unwrap()["ag-1"]["fallbackAgents"] =
            json!(["ag-2"]);
        set_assignment(&mut st, "ag-1", "max", "", &["docs".into()]);
        assert!(
            st[crate::secrets::AGENTS_ENTRY]["ag-1"]
                .get("fallbackAgents")
                .is_none()
        );
        let mut only = BTreeMap::new();
        set_handoff_threshold(&mut only, "ag-3", "120000").unwrap();
        assert!(only.contains_key(crate::secrets::AGENTS_ENTRY));
        set_handoff_threshold(&mut only, "ag-3", "").unwrap();
        assert_eq!(only[crate::secrets::AGENTS_ENTRY]["ag-3"], json!({}));
        // the forms' validation placeholder is not stored
        set_handoff_threshold(&mut only, VALIDATED, "1000").unwrap();
        forget_validated(&mut only);
        assert!(only[crate::secrets::AGENTS_ENTRY].get(VALIDATED).is_none());
        let mut fresh = BTreeMap::new();
        set_handoff_threshold(&mut fresh, VALIDATED, "1000").unwrap();
        forget_validated(&mut fresh);
        assert!(fresh.is_empty());
    }
}
