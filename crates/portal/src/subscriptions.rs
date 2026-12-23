//! Subscriptions (`/subscriptions`): the credentials of one agent CLI ("harness"), e.g. a Claude
//! Code subscription token. A subscription has a type — the harness it is for — and one credential:
//! a token / API key or, for CLIs that log in with a file, the CLI's `auth.json` file (HOME-25).
//! Each agent uses at most one subscription of its CLI, picked on the Agents page.
//!
//! Storage: the agent profiles Secret (`crate::secrets`), entry `sub_<cli>_<name>.json` =
//! `{"harness", "vars", "machine", "mcpServers": []}`. The same name may exist once per CLI.
//! Login-file subscriptions are tied to the machine their login came from (`machine`); the machine
//! keeps the one shared login file per subscription under
//! `/data/fleet-subscriptions/<cli>_<name>/auth.json` and links it into the
//! agent homes, so OAuth refresh-token rotation affects all agents of that subscription together.

use std::collections::BTreeMap;

use askama::Template;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Form, Router};
use futures_util::future::join_all;
use kube::api::ListParams;
use kube::{Api, ResourceExt};
use serde::Deserialize;
use serde_json::{Value, json};

use api::{Account, Machine};

use crate::secrets::{
    SUBSCRIPTION_PREFIX, load_profiles, lock_profiles_write, save_profiles, valid_name, vars_of,
};
use crate::session::{Session, User};
use crate::{AppError, AppState, page};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/subscriptions", get(list).post(save))
        .route("/subscriptions/{name}/delete", post(delete))
        .route("/subscriptions/login", get(login))
}

/// How a CLI's subscription credential is entered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CredKind {
    /// A token or API key in one input field.
    Secret,
    /// The CLI's login file (JSON), pasted or taken from a machine; the path is in the home.
    LoginFile(&'static str),
}

/// One credential option of a CLI.
pub struct Credential {
    /// Form id (`method_<cli>=<id>`, `cred_<cli>_<id>`).
    pub id: &'static str,
    /// The one variable the subscription sets.
    pub var: &'static str,
    pub kind: CredKind,
    /// Label of the credential field.
    pub field: &'static str,
    /// How to get the credential.
    pub hint: &'static str,
    /// Login command (`FLEET_LOGIN_COMMANDS` name) that produces it, if any.
    pub login: Option<&'static str>,
    /// Does not rotate / can be shared across machines and agents.
    pub non_rotating: bool,
}

/// An agent CLI a subscription can be for. `id` is the Multica runtime `provider`.
pub struct Harness {
    pub id: &'static str,
    pub label: &'static str,
    /// Credential options; the first is the preferred (non-rotating) one.
    pub creds: &'static [Credential],
}

/// Variable Claude Code reads a `claude setup-token` token from.
pub const CLAUDE_TOKEN_VAR: &str = "CLAUDE_CODE_OAUTH_TOKEN";
/// Variable Pi / Oh My Pi read a `claude setup-token` token from.
pub const ANTHROPIC_OAUTH_TOKEN_VAR: &str = "ANTHROPIC_OAUTH_TOKEN";

const CLAUDE_CREDS: &[Credential] = &[Credential {
    id: "token",
    var: CLAUDE_TOKEN_VAR,
    kind: CredKind::Secret,
    field: "OAuth token",
    hint: "Run `claude setup-token` in a login terminal (Pro/Max plan) and paste the sk-ant-… token it prints.",
    login: Some("claude"),
    non_rotating: true,
}];

const CODEX_CREDS: &[Credential] = &[
    Credential {
        id: "api-key",
        var: "OPENAI_API_KEY",
        kind: CredKind::Secret,
        field: "OPENAI_API_KEY",
        hint: "Recommended: an OpenAI API key. Billed per API use, not through a ChatGPT plan; it does not rotate and works on every machine.",
        login: None,
        non_rotating: true,
    },
    Credential {
        id: "login-file",
        var: "CODEX_AUTH_JSON",
        kind: CredKind::LoginFile(".codex/auth.json"),
        field: "Login file ~/.codex/auth.json",
        hint: "OAuth login: run `codex login --device-auth` in a login terminal, then take its login file from that machine (or paste it). Tied to one machine: sharing copies across machines can log the others out.",
        login: Some("codex"),
        non_rotating: false,
    },
];

const PI_CREDS: &[Credential] = &[
    Credential {
        id: "login-file",
        var: "PI_AUTH_JSON",
        kind: CredKind::LoginFile(".pi/agent/auth.json"),
        field: "Login file ~/.pi/agent/auth.json",
        hint: "OAuth login (Claude, ChatGPT, GitHub Copilot, …): run pi in a login terminal and log in with /login — for GitHub Copilot of a GHE.com enterprise enter its domain (e.g. acme.ghe.com), blank for github.com — then take its login file from that machine (or paste it). Tied to one machine: sharing copies across machines can log the others out.",
        login: Some("pi"),
        non_rotating: false,
    },
    Credential {
        id: "api-key",
        var: "OPENCODE_API_KEY",
        kind: CredKind::Secret,
        field: "OPENCODE_API_KEY",
        hint: "An OpenCode Zen / Go API key. It does not rotate and works on every machine.",
        login: None,
        non_rotating: true,
    },
];

const OMP_CREDS: &[Credential] = &[
    Credential {
        id: "login-file",
        var: "OMP_AUTH_JSON",
        kind: CredKind::LoginFile(".omp/agent/auth.json"),
        field: "Login file ~/.omp/agent/auth.json",
        hint: "OAuth login (Claude, ChatGPT, GitHub Copilot, …): run omp in a login terminal and log in with /login — for GitHub Copilot of a GHE.com enterprise enter its domain (e.g. acme.ghe.com), blank for github.com — then take its login file from that machine (or paste it). Tied to one machine: sharing copies across machines can log the others out.",
        login: Some("omp"),
        non_rotating: false,
    },
    Credential {
        id: "api-key",
        var: "OPENCODE_API_KEY",
        kind: CredKind::Secret,
        field: "OPENCODE_API_KEY",
        hint: "An OpenCode Zen / Go API key. It does not rotate and works on every machine.",
        login: None,
        non_rotating: true,
    },
];

pub const HARNESSES: &[Harness] = &[
    Harness {
        id: "claude",
        label: "Claude Code",
        creds: CLAUDE_CREDS,
    },
    Harness {
        id: "codex",
        label: "Codex",
        creds: CODEX_CREDS,
    },
    Harness {
        id: "pi",
        label: "Pi",
        creds: PI_CREDS,
    },
    Harness {
        id: "omp",
        label: "Oh My Pi",
        creds: OMP_CREDS,
    },
];

impl Credential {
    /// Checks and normalises a credential of this option.
    pub fn clean(&self, raw: &str) -> Result<String, String> {
        match self.kind {
            CredKind::Secret if self.var == CLAUDE_TOKEN_VAR || self.var == ANTHROPIC_OAUTH_TOKEN_VAR => {
                clean_claude_token(raw).ok_or_else(|| {
                    "That is not a Claude token: paste the sk-ant-… value that `claude setup-token` printed.".into()
                })
            }
            CredKind::Secret => {
                let t = raw.trim();
                if (8..=1024).contains(&t.len()) && t.bytes().all(|b| b.is_ascii_graphic()) {
                    Ok(t.to_string())
                } else {
                    Err(format!("{}: 8 to 1024 characters without spaces.", self.field))
                }
            }
            CredKind::LoginFile(path) => clean_login_file(raw)
                .map_err(|e| format!("~/{path} is not a valid login file: {e}.")),
        }
    }

    pub fn needs_machine(&self) -> bool {
        matches!(self.kind, CredKind::LoginFile(_))
    }

    pub fn file(&self) -> Option<&'static str> {
        match self.kind {
            CredKind::LoginFile(p) => Some(p),
            CredKind::Secret => None,
        }
    }

    pub fn kind_label(&self) -> &'static str {
        if self.needs_machine() {
            "login file"
        } else {
            "token"
        }
    }
}

impl Harness {
    pub fn credential(&self, id: &str) -> Option<&'static Credential> {
        self.creds.iter().find(|c| c.id == id)
    }
}

/// A login file: a non-empty JSON object (≤ 64 KiB), stored compact.
pub fn clean_login_file(raw: &str) -> Result<String, String> {
    let raw = raw.trim();
    if raw.len() > 64 * 1024 {
        return Err("larger than 64 KiB".into());
    }
    match serde_json::from_str::<Value>(raw) {
        Ok(Value::Object(m)) if !m.is_empty() => Ok(Value::Object(m).to_string()),
        Ok(Value::Object(_)) => Err("it is empty: log in first".into()),
        Ok(_) => Err("expected a JSON object".into()),
        Err(e) => Err(format!("not JSON ({e})")),
    }
}

pub fn harness(id: &str) -> Option<&'static Harness> {
    HARNESSES.iter().find(|h| h.id == id)
}

/// Display label of a harness id (the id itself when unknown).
pub fn harness_label(id: &str) -> String {
    harness(id)
        .map(|h| h.label.to_string())
        .unwrap_or_else(|| id.to_string())
}

/// Display name of a subscription: `{cli}/{name}`, e.g. `claude-code/work`, `pi/home`, `omp/lab`.
pub fn display_name(harness: &str, name: &str) -> String {
    let cli = if harness == "claude" {
        "claude-code"
    } else {
        harness
    };
    format!("{cli}/{name}")
}

/// Key suffix of a subscription under `sub_`: `{cli}_{name}`, so the same name can exist once
/// per CLI (`claude_max` and `codex_max`).
pub fn subscription_id(harness: &str, name: &str) -> String {
    format!("{harness}_{name}")
}

/// The user-facing name part of a subscription id (`claude_max` -> `max`).
pub fn short_name(id: &str) -> String {
    HARNESSES
        .iter()
        .find_map(|h| id.strip_prefix(&format!("{}_", h.id)))
        .unwrap_or(id)
        .to_string()
}

/// Key of a subscription in the agent profiles Secret (`sub_<id>`).
pub fn entry_name(id: &str) -> String {
    format!("{SUBSCRIPTION_PREFIX}{id}")
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 63
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

/// A `claude setup-token` token (`sk-ant-…`); whitespace from copying out of a terminal (line
/// wraps) is removed.
pub fn clean_claude_token(raw: &str) -> Option<String> {
    let t: String = raw.chars().filter(|c| !c.is_whitespace()).collect();
    (t.starts_with("sk-ant-")
        && (20..=512).contains(&t.len())
        && t.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'))
    .then_some(t)
}

/// Status of a subscription's shared login file on its machine.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LoginStatusView {
    pub machine: String,
    pub display: String,
    pub expired: bool,
    pub modified_at: Option<f64>,
    pub expires_at: Option<f64>,
}

impl LoginStatusView {
    /// Short line for the subscriptions list ("expired on web" or "shared login on web").
    pub fn line(&self) -> String {
        let where_ = if self.display.is_empty() {
            &self.machine
        } else {
            &self.display
        };
        if self.expired {
            format!("login expired – log in again on {where_}")
        } else if let Some(t) = self.modified_at {
            let now = time::OffsetDateTime::now_utc().unix_timestamp() as f64;
            let ago = if t > 0.0 {
                crate::usage::duration((now - t).max(0.0))
            } else {
                String::new()
            };
            if ago.is_empty() {
                format!("shared login on {where_}")
            } else {
                format!("shared login on {where_}, last refreshed {ago} ago")
            }
        } else {
            format!("shared login on {where_}")
        }
    }
}

/// A stored subscription.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Subscription {
    /// Entry/assignment id: `{cli}_{name}`.
    pub id: String,
    pub name: String,
    pub harness: String,
    pub vars: BTreeMap<String, String>,
    /// Machine a login-file subscription is tied to (HOME-25).
    pub machine: Option<String>,
    /// Chosen credential id in the edit form after a validation error (not stored).
    pub cred_id: String,
    /// Shared login status, filled when rendering.
    pub status: Option<LoginStatusView>,
}

impl Subscription {
    pub fn harness_label(&self) -> String {
        harness_label(&self.harness)
    }
    pub fn display(&self) -> String {
        display_name(&self.harness, &self.name)
    }
    pub fn var_names(&self) -> Vec<String> {
        self.vars.keys().cloned().collect()
    }
    pub fn has_var(&self, var: &str) -> bool {
        self.vars.contains_key(var)
    }
    pub fn selects(&self, cred_id: &str, first: &bool) -> bool {
        let current = self.cred_id_of();
        current == cred_id || (current.is_empty() && *first)
    }
    pub fn selects_in(&self, harness_id: &str, cred_id: &str, first: &bool) -> bool {
        if self.harness != harness_id {
            return *first;
        }
        self.selects(cred_id, first)
    }
    pub fn machine_is(&self, name: &str) -> bool {
        self.machine.as_deref() == Some(name)
    }
    /// Credential options of this CLI with the current one marked.
    pub fn cred_id_of(&self) -> String {
        if !self.cred_id.is_empty() {
            return self.cred_id.clone();
        }
        if let Some(h) = harness(&self.harness)
            && let Some(c) = h.creds.iter().find(|c| self.vars.contains_key(c.var))
        {
            return c.id.to_string();
        }
        String::new()
    }
    /// The login-file option currently stored, if any.
    pub fn login_file(&self) -> Option<&'static str> {
        let h = harness(&self.harness)?;
        h.creds
            .iter()
            .find(|c| self.vars.contains_key(c.var))
            .and_then(|c| c.file())
    }
    pub fn is_login_file(&self) -> bool {
        self.login_file().is_some()
    }
    /// What the list shows about the stored credential (never its value).
    pub fn credential_summary(&self) -> String {
        let Some(h) = harness(&self.harness) else {
            return format!("{} variable(s)", self.vars.len());
        };
        if let Some(c) = h.creds.iter().find(|c| self.vars.contains_key(c.var)) {
            return match c.kind {
                CredKind::LoginFile(p) => format!("login file ~/{p}"),
                CredKind::Secret => c.var.to_string(),
            };
        }
        "no credential".into()
    }
    pub fn value(&self) -> Value {
        let mut v = json!({
            "harness": self.harness,
            "vars": self.vars,
            api::mcp::PROFILE_REFS: [],
        });
        if let Some(m) = &self.machine {
            v["machine"] = json!(m);
        }
        v
    }
}

/// The subscriptions among the stored entries (sorted by name, then CLI).
pub fn subscriptions_of(stored: &BTreeMap<String, Value>) -> Vec<Subscription> {
    let mut out: Vec<Subscription> = stored
        .iter()
        .filter_map(|(k, v)| {
            let id = k.strip_prefix(SUBSCRIPTION_PREFIX)?.to_string();
            let harness_id = v["harness"].as_str().unwrap_or_default().to_string();
            let name = id.strip_prefix(&format!("{harness_id}_"))?.to_string();
            let vars = vars_of(v);
            let cred_id = harness(&harness_id)
                .and_then(|h| h.creds.iter().find(|c| vars.contains_key(c.var)))
                .map(|c| c.id.to_string())
                .unwrap_or_default();
            Some(Subscription {
                id,
                name,
                harness: harness_id,
                vars,
                machine: v["machine"]
                    .as_str()
                    .filter(|m| !m.trim().is_empty())
                    .map(String::from),
                cred_id,
                status: None,
            })
        })
        .collect();
    out.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.harness.cmp(&b.harness)));
    out
}

/// Checks a submitted subscription. `credential`: the value typed for the selected option (empty:
/// keep `current`, the stored variables, when editing). `machine`: the machine a login-file login
/// belongs to. `cred_id`: selected credential option (empty: infer/use first).
#[allow(clippy::too_many_arguments)]
pub fn check(
    name: &str,
    harness_id: &str,
    cred_id: &str,
    credential: &str,
    machine: Option<&str>,
    current: Option<&BTreeMap<String, String>>,
    current_machine: Option<&str>,
    editing: bool,
    exists: bool,
) -> Result<Subscription, String> {
    let name = name.trim();
    if !valid_name(name) {
        return Err("Name: lowercase letters, digits and -, at most 30.".into());
    }
    if !editing && exists {
        return Err(format!(
            "A subscription named {name} for this CLI exists already; edit it instead."
        ));
    }
    if editing && !exists {
        return Err(format!(
            "The subscription named {name} no longer exists; reload the page."
        ));
    }
    let Some(h) = harness(harness_id) else {
        return Err("Pick the CLI this subscription is for.".into());
    };
    let cred = if !cred_id.is_empty() {
        h.credential(cred_id)
            .ok_or_else(|| "Pick a credential type for this CLI.".to_string())?
    } else if let Some(v) = current {
        h.creds
            .iter()
            .find(|c| v.contains_key(c.var))
            .unwrap_or(&h.creds[0])
    } else {
        &h.creds[0]
    };
    let login_file = matches!(cred.kind, CredKind::LoginFile(_));
    let vars = if credential.trim().is_empty() {
        match current {
            Some(v) if editing && v.contains_key(cred.var) => v.clone(),
            _ => return Err(format!("{}: {}", cred.field, cred.hint)),
        }
    } else {
        BTreeMap::from([(cred.var.to_string(), cred.clean(credential)?)])
    };
    let bound_machine = if login_file {
        let picked = machine.map(str::trim).filter(|m| !m.is_empty());
        let m = match picked {
            Some(m) => Some(m.to_string()),
            None if editing && credential.trim().is_empty() => current_machine.map(String::from),
            None => None,
        };
        match m {
            Some(m) if crate::machines::valid_name(&m) => Some(m),
            Some(m) => return Err(format!("Machine {m:?} is not a valid machine name.")),
            None => {
                return Err(
                    "Pick the machine this login belongs to (login files are tied to one machine)."
                        .into(),
                );
            }
        }
    } else {
        None
    };
    Ok(Subscription {
        id: subscription_id(harness_id, name),
        name: name.to_string(),
        harness: harness_id.to_string(),
        vars,
        machine: bound_machine,
        cred_id: cred.id.to_string(),
        status: None,
    })
}

// ------------------------------------------------------------------ handlers

async fn account(st: &AppState, user: &Session) -> Result<Result<Account, Response>, AppError> {
    Ok(st
        .0
        .account_of(user)
        .await?
        .ok_or_else(|| Redirect::to("/account").into_response()))
}

fn csrf_check(user: &Session, token: &str) -> Result<(), AppError> {
    if user.csrf_ok(token) {
        Ok(())
    } else {
        Err(AppError(StatusCode::FORBIDDEN, "invalid CSRF token".into()))
    }
}

/// Running machines of the account (name, display name), for the login terminals.
pub(crate) async fn running_machines(
    st: &AppState,
    a: &Account,
) -> Result<Vec<(String, String)>, AppError> {
    let ns = api::account_namespace(&a.name_any());
    let mut out: Vec<(String, String)> = Api::<Machine>::namespaced(st.0.kube.clone(), &ns)
        .list(&ListParams::default())
        .await
        .map_err(AppError::kube)?
        .items
        .iter()
        .filter(|m| !m.spec.paused && m.metadata.deletion_timestamp.is_none())
        .map(|m| (m.name_any(), m.spec.display_name.clone()))
        .collect();
    out.sort();
    Ok(out)
}

/// All machines of the account that are not being deleted, to bind a login file to one.
async fn all_machines(st: &AppState, a: &Account) -> Result<Vec<(String, String)>, AppError> {
    let ns = api::account_namespace(&a.name_any());
    let mut out: Vec<(String, String)> = Api::<Machine>::namespaced(st.0.kube.clone(), &ns)
        .list(&ListParams::default())
        .await
        .map_err(AppError::kube)?
        .items
        .iter()
        .filter(|m| m.metadata.deletion_timestamp.is_none())
        .map(|m| (m.name_any(), m.spec.display_name.clone()))
        .collect();
    out.sort();
    Ok(out)
}

/// Shared login-file status per subscription, from the running machines.
pub async fn login_statuses(st: &AppState, a: &Account) -> BTreeMap<String, LoginStatusView> {
    let mut out = BTreeMap::new();
    let machines = match running_machines(st, a).await {
        Ok(machines) => machines,
        Err(e) => {
            tracing::warn!(status = e.0.as_u16(), error = %e.1, "listing machines for login statuses failed");
            return out;
        }
    };
    let ns = api::account_namespace(&a.name_any());
    let results = join_all(machines.iter().map(|(machine, _display)| {
        let portal = st.0.clone();
        let ns = ns.clone();
        let machine = machine.clone();
        async move {
            let files = portal.agent_login_files(&ns, &machine).await;
            (machine, files)
        }
    }))
    .await;
    for (machine, files) in results {
        let files = match files {
            Ok(files) => files,
            Err(e) => {
                tracing::warn!(%machine, error = %e, "reading shared login files failed");
                continue;
            }
        };
        let display = machines
            .iter()
            .find(|(n, _)| *n == machine)
            .map(|(_, d)| d.clone())
            .unwrap_or_default();
        for f in files {
            if !f.present {
                continue;
            }
            let view = LoginStatusView {
                machine: machine.clone(),
                display: display.clone(),
                expired: f.expired,
                modified_at: f.modified_at,
                expires_at: f.expires_at,
            };
            let replace = match out.get(&f.subscription) {
                None => true,
                Some(old) => {
                    (old.expired && !view.expired)
                        || (old.expired == view.expired
                            && view.modified_at.unwrap_or(0.0) > old.modified_at.unwrap_or(0.0))
                }
            };
            if replace {
                out.insert(f.subscription, view);
            }
        }
    }
    out
}

#[derive(Template)]
#[template(path = "subscriptions.html")]
struct SubscriptionsPage {
    csrf: Option<String>,
    user: Session,
    machine_usage: Option<crate::machines::NavUsage>,
    subscriptions: Vec<Subscription>,
    shared_providers: Vec<crate::shared_providers::SharedProviderView>,
    harnesses: Vec<HarnessView>,
    machines: Vec<(String, String)>,
    all_machines: Vec<(String, String)>,
    /// The form to show again after an error (its dialog opens on load); credentials are not
    /// echoed back.
    form: Subscription,
    editing: bool,
    error: Option<String>,
}

impl SubscriptionsPage {
    /// Empty form for a new subscription (Claude Code first), or the one that failed.
    fn new_form(&self) -> Subscription {
        if self.error.is_some() && !self.editing {
            return self.form.clone();
        }
        Subscription {
            harness: HARNESSES[0].id.into(),
            cred_id: HARNESSES[0].creds[0].id.into(),
            ..Default::default()
        }
    }
    /// The error inside the dialog that failed (also shown on the page).
    fn dialog_error(&self, editing: bool) -> String {
        match &self.error {
            Some(e) if self.editing == editing => e.clone(),
            _ => String::new(),
        }
    }
}

/// A credential option as the form shows it.
pub struct CredView {
    pub id: &'static str,
    pub var: &'static str,
    pub field: &'static str,
    pub hint: &'static str,
    pub file: Option<&'static str>,
    pub login: Option<&'static str>,
    pub needs_machine: bool,
    pub non_rotating: bool,
    pub kind_label: &'static str,
    pub first: bool,
}

/// A harness as the form shows it.
pub struct HarnessView {
    pub id: &'static str,
    pub label: &'static str,
    pub creds: Vec<CredView>,
}

fn harness_views(logins: &[String]) -> Vec<HarnessView> {
    HARNESSES
        .iter()
        .map(|h| HarnessView {
            id: h.id,
            label: h.label,
            creds: h
                .creds
                .iter()
                .enumerate()
                .map(|(i, c)| CredView {
                    id: c.id,
                    var: c.var,
                    field: c.field,
                    hint: c.hint,
                    file: c.file(),
                    login: c.login.filter(|l| logins.iter().any(|n| n == l)),
                    needs_machine: c.needs_machine(),
                    non_rotating: c.non_rotating,
                    kind_label: c.kind_label(),
                    first: i == 0,
                })
                .collect(),
        })
        .collect()
}

async fn render(
    st: &AppState,
    user: Session,
    a: &Account,
    form: Subscription,
    editing: bool,
    error: Option<String>,
) -> Result<Response, AppError> {
    let status = if error.is_some() {
        StatusCode::UNPROCESSABLE_ENTITY
    } else {
        StatusCode::OK
    };
    let acc = a.name_any();
    let (stored, machines, all, statuses) = tokio::join!(
        load_profiles(st, &acc),
        running_machines(st, a),
        all_machines(st, a),
        login_statuses(st, a)
    );
    let logins = crate::terminal::login_names(&st.0.config);
    let mut subscriptions = subscriptions_of(&stored?);
    for s in &mut subscriptions {
        s.status = statuses.get(&s.id).cloned();
    }
    let shared_providers = crate::shared_providers::system_views(
        &crate::shared_providers::all(st).await?,
        &user.groups,
        false,
    );
    let machine_usage = Some(crate::machines::usage_for(st, a).await?);
    Ok((
        status,
        page(SubscriptionsPage {
            csrf: Some(user.csrf.clone()),
            user,
            machine_usage,
            subscriptions,
            shared_providers,
            harnesses: harness_views(&logins),
            machines: machines?,
            all_machines: all?,
            form,
            editing,
            error,
        })?,
    )
        .into_response())
}

async fn list(State(st): State<AppState>, User(user): User) -> Result<Response, AppError> {
    let a = match account(&st, &user).await? {
        Ok(a) => a,
        Err(r) => return Ok(r),
    };
    render(&st, user, &a, Subscription::default(), false, None).await
}

/// The form: one credential block per CLI (`method_<cli>`, `cred_<cli>_<cred>`), and for login
/// files the machine to take it from (`from_<cli>_<cred>`) and to bind it to
/// (`machine_<cli>_<cred>`).
#[derive(Deserialize)]
struct SubscriptionForm {
    csrf: String,
    name: String,
    #[serde(default)]
    id: String,
    #[serde(default)]
    editing: String,
    #[serde(default)]
    harness: String,
    #[serde(flatten)]
    fields: BTreeMap<String, String>,
}

/// A login file from a running machine of the account (after a login terminal ran there).
async fn login_file_from(
    st: &AppState,
    a: &Account,
    machine: &str,
    cli: &str,
    sub: &str,
) -> Result<String, String> {
    let ns = api::account_namespace(&a.name_any());
    let running = running_machines(st, a)
        .await
        .map_err(|e| {
            tracing::error!(status = e.0.as_u16(), error = %e.1, machine, "listing running machines failed");
            "The cluster API is not available right now; please try again.".to_string()
        })?;
    if !running.iter().any(|(n, _)| n == machine) {
        return Err(format!("Machine {machine} is not running."));
    }
    st.0.agent_login_file(&ns, machine, cli, Some(sub))
        .await
        .map_err(|e| {
            tracing::warn!(machine, cli, error = %e, "reading login file from machine failed");
            format!("Could not read the login file from {machine}: {e}")
        })
}

async fn save(
    State(st): State<AppState>,
    User(user): User,
    Form(f): Form<SubscriptionForm>,
) -> Result<Response, AppError> {
    csrf_check(&user, &f.csrf)?;
    let a = match account(&st, &user).await? {
        Ok(a) => a,
        Err(r) => return Ok(r),
    };
    let acc = a.name_any();
    let editing = !f.editing.is_empty();
    let name = f.name.trim();
    let _guard = lock_profiles_write().await;
    let mut stored = load_profiles(&st, &acc).await?;
    // the type of a stored subscription never changes (agents of that CLI use it)
    let harness_id = if editing {
        let existing_id = if f.id.trim().is_empty() {
            subscription_id(&f.harness, name)
        } else {
            f.id.trim().to_string()
        };
        stored
            .get(&entry_name(&existing_id))
            .and_then(|v| v["harness"].as_str())
            .unwrap_or(&f.harness)
            .to_string()
    } else {
        f.harness.clone()
    };
    let id = if editing && !f.id.trim().is_empty() {
        f.id.trim().to_string()
    } else {
        subscription_id(&harness_id, name)
    };
    let key = entry_name(&id);
    // Credential option: the radio (method_<cli>) or, when absent, the stored/first one.
    let raw_field = |p: &str| {
        f.fields
            .get(p)
            .map(|v| v.trim().to_string())
            .unwrap_or_default()
    };
    let existing_machine = stored
        .get(&key)
        .and_then(|v| v["machine"].as_str())
        .map(String::from);
    let existing_vars = stored.get(&key).map(vars_of);
    let chosen_id = {
        let method = raw_field(&format!("method_{harness_id}"));
        if !method.is_empty() {
            method
        } else if let Some(h) = harness(&harness_id) {
            existing_vars
                .as_ref()
                .and_then(|v| {
                    h.creds
                        .iter()
                        .find(|c| v.contains_key(c.var))
                        .map(|c| c.id.to_string())
                })
                .unwrap_or_else(|| h.creds[0].id.to_string())
        } else {
            String::new()
        }
    };
    let chosen_cred = harness(&harness_id).and_then(|h| h.credential(&chosen_id));
    let is_login = chosen_cred.is_some_and(|c| c.needs_machine());
    let mut credential = raw_field(&format!("cred_{harness_id}_{chosen_id}"));
    let mut machine = raw_field(&format!("machine_{harness_id}_{chosen_id}"));
    // the checkbox only asks to take the file from the machine chosen above
    let from = if raw_field(&format!("from_{harness_id}_{chosen_id}")).is_empty() {
        String::new()
    } else {
        machine.clone()
    };
    let mut checked = Ok(());
    if is_login && credential.is_empty() && !from.is_empty() {
        match login_file_from(&st, &a, &from, &harness_id, &id).await {
            Ok(c) => credential = c,
            Err(e) => checked = Err(e),
        }
    }
    // binding a login-file subscription: keep an existing binding when taking/keeping the file
    if is_login && machine.is_empty() && editing {
        machine = existing_machine.clone().unwrap_or_default();
    }
    let bound_machine = if is_login && !machine.is_empty() {
        Some(machine.as_str())
    } else {
        None
    };
    let checked = checked.and_then(|()| {
        let exists = if editing {
            stored.contains_key(&key)
        } else {
            subscriptions_of(&stored)
                .iter()
                .any(|s| s.harness == harness_id && s.name == name)
        };
        check(
            name,
            &harness_id,
            &chosen_id,
            &credential,
            bound_machine,
            existing_vars.as_ref(),
            existing_machine.as_deref(),
            editing,
            exists,
        )
    });
    let mut sub = match checked {
        Ok(s) => s,
        Err(e) => {
            let form = Subscription {
                id: id.clone(),
                name: name.into(),
                harness: harness_id,
                vars: BTreeMap::new(),
                machine: (!machine.is_empty()).then_some(machine.clone()),
                cred_id: chosen_id,
                status: None,
            };
            return render(&st, user, &a, form, editing, Some(e)).await;
        }
    };
    sub.id = id.clone();
    if let Some(bound) = &sub.machine {
        let machines = all_machines(&st, &a).await?;
        if !machines.iter().any(|(n, _)| n == bound) {
            let e = format!("Machine {bound} does not exist in your account.");
            let form = Subscription {
                id: id.clone(),
                name: name.into(),
                harness: sub.harness.clone(),
                vars: BTreeMap::new(),
                machine: Some(bound.clone()),
                cred_id: chosen_id,
                status: None,
            };
            return render(&st, user, &a, form, editing, Some(e)).await;
        }
    }
    stored.insert(key, sub.value());
    save_profiles(&st, &acc, &stored).await?;
    st.0.audit
        .record(crate::audit::Audit::event(
            &user,
            "subscription.save",
            &format!("{acc}/{}", sub.id),
            format!(
                "{} vars {}{}",
                sub.harness,
                sub.var_names().join(","),
                sub.machine
                    .as_ref()
                    .map(|m| format!(" machine {m}"))
                    .unwrap_or_default()
            ),
        ))
        .await;
    Ok(Redirect::to("/subscriptions").into_response())
}

#[derive(Deserialize)]
struct CsrfOnly {
    csrf: String,
}

async fn delete(
    State(st): State<AppState>,
    User(user): User,
    Path(id): Path<String>,
    Form(f): Form<CsrfOnly>,
) -> Result<Response, AppError> {
    csrf_check(&user, &f.csrf)?;
    let a = match account(&st, &user).await? {
        Ok(a) => a,
        Err(r) => return Ok(r),
    };
    let acc = a.name_any();
    let _guard = lock_profiles_write().await;
    let mut stored = load_profiles(&st, &acc).await?;
    if valid_id(&id) && stored.remove(&entry_name(&id)).is_some() {
        save_profiles(&st, &acc, &stored).await?;
        st.0.audit
            .record(crate::audit::Audit::event(
                &user,
                "subscription.delete",
                &format!("{acc}/{id}"),
                "",
            ))
            .await;
    }
    Ok(Redirect::to("/subscriptions").into_response())
}

#[derive(Deserialize)]
struct LoginQuery {
    machine: String,
    login: String,
}

/// Opens a CLI's login command in a terminal on one of the user's machines (the terminal page
/// checks the permission again).
async fn login(
    State(st): State<AppState>,
    User(user): User,
    Query(q): Query<LoginQuery>,
) -> Result<Response, AppError> {
    let a = match account(&st, &user).await? {
        Ok(a) => a,
        Err(r) => return Ok(r),
    };
    if !crate::terminal::login_names(&st.0.config).contains(&q.login) {
        return Err(AppError(StatusCode::NOT_FOUND, "unknown login".into()));
    }
    if !running_machines(&st, &a)
        .await?
        .iter()
        .any(|(n, _)| *n == q.machine)
    {
        return Err(AppError(
            StatusCode::NOT_FOUND,
            "no such running machine".into(),
        ));
    }
    Ok(Redirect::to(&format!(
        "/machines/{}/terminal?mode=login&login={}",
        q.machine, q.login
    ))
    .into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_tokens() {
        let t = "sk-ant-oat01-AbC_d-0123456789xyz";
        assert_eq!(clean_claude_token(t).as_deref(), Some(t));
        assert_eq!(
            clean_claude_token("sk-ant-oat01-AbC_d-01234\n56789xyz  ").as_deref(),
            Some(t)
        );
        assert_eq!(clean_claude_token("ghp_123456789012345678901234"), None);
        assert_eq!(clean_claude_token("sk-ant-oat01-a;rm -rf"), None);
    }

    #[test]
    fn checks() {
        let ok = check(
            "max",
            "claude",
            "token",
            "sk-ant-oat01-abcdef0123456789",
            None,
            None,
            None,
            false,
            false,
        )
        .unwrap();
        let v = ok.value();
        assert_eq!(ok.id, "claude_max");
        assert_eq!(v["harness"], "claude");
        assert_eq!(v["vars"][CLAUDE_TOKEN_VAR], "sk-ant-oat01-abcdef0123456789");
        assert_eq!(ok.credential_summary(), CLAUDE_TOKEN_VAR);
        let old = BTreeMap::from([(entry_name("max"), v), ("gh".to_string(), json!({}))]);
        assert!(
            subscriptions_of(&old).is_empty(),
            "old sub_<name> keys are ignored"
        );
        let stored = BTreeMap::from([
            (entry_name(&ok.id), ok.value()),
            ("gh".to_string(), json!({})),
        ]);
        assert_eq!(subscriptions_of(&stored), std::slice::from_ref(&ok));
        // same name for another CLI is a separate subscription; the ids stay distinct
        let codex = check(
            "max",
            "codex",
            "api-key",
            "sk-openai-12345",
            None,
            None,
            None,
            false,
            false,
        )
        .unwrap();
        assert_eq!(codex.id, "codex_max");
        let both = BTreeMap::from([
            (entry_name(&ok.id), ok.value()),
            (entry_name(&codex.id), codex.value()),
        ]);
        let subs = subscriptions_of(&both);
        assert_eq!(
            subs.iter()
                .map(|s| (s.id.as_str(), s.name.as_str(), s.harness.as_str()))
                .collect::<Vec<_>>(),
            [
                ("claude_max", "max", "claude"),
                ("codex_max", "max", "codex")
            ]
        );
        assert_eq!(short_name("claude_max"), "max");
        assert_eq!(display_name("claude", "max"), "claude-code/max");

        let err =
            |n: &str, h: &str, cred_id: &str, cred: &str, machine: Option<&str>, exists: bool| {
                check(n, h, cred_id, cred, machine, None, None, false, exists).unwrap_err()
            };
        assert!(err("Max", "claude", "token", "x", None, false).contains("Name"));
        assert!(err("max", "claude", "token", "x", None, true).contains("exists"));
        assert!(err("max", "vim", "token", "x", None, false).contains("CLI"));
        assert!(err("max", "claude", "token", "", None, false).contains("setup-token"));
        assert!(
            err("max", "claude", "token", "ghp_123456789", None, false).contains("not a Claude")
        );
        assert!(err("max", "pi", "api-key", "has space x", None, false).contains("without spaces"));
        assert!(err("max", "pi", "login-file", "[1]", Some("web"), false).contains("JSON object"));
        assert!(err("max", "pi", "login-file", "{}", Some("web"), false).contains("empty"));
        assert!(err("max", "codex", "login-file", "nope", Some("web"), false).contains("not JSON"));
        assert!(err("max", "pi", "login-file", "{\"a\":1}", None, false).contains("machine"));

        // a login file is stored compact under the CLI's variable and tied to one machine
        let pi = check(
            "p",
            "pi",
            "login-file",
            " {\"anthropic\": {\"type\": \"oauth\"}}\n",
            Some("web"),
            None,
            None,
            false,
            false,
        )
        .unwrap();
        assert_eq!(pi.vars["PI_AUTH_JSON"], r#"{"anthropic":{"type":"oauth"}}"#);
        assert_eq!(pi.machine.as_deref(), Some("web"));
        assert_eq!(pi.credential_summary(), "login file ~/.pi/agent/auth.json");
        assert_eq!(pi.value()["machine"], "web");
        // Pi: login file or OpenCode key (no Claude token option); Codex OpenAI key
        let pi_token = check(
            "p2",
            "pi",
            "api-key",
            "sk-opencode-abcdef0123456789",
            None,
            None,
            None,
            false,
            false,
        )
        .unwrap();
        assert_eq!(
            pi_token.vars["OPENCODE_API_KEY"],
            "sk-opencode-abcdef0123456789"
        );
        let codex = check(
            "c",
            "codex",
            "api-key",
            "sk-openai-12345",
            None,
            None,
            None,
            false,
            false,
        )
        .unwrap();
        assert_eq!(codex.vars["OPENAI_API_KEY"], "sk-openai-12345");
        // editing without a new credential keeps the stored one
        let old = BTreeMap::from([(
            CLAUDE_TOKEN_VAR.to_string(),
            "sk-ant-oat01-abcdef0123456789".to_string(),
        )]);
        let kept = check(
            "max",
            "claude",
            "token",
            "",
            None,
            Some(&old),
            None,
            true,
            true,
        )
        .unwrap();
        assert_eq!(kept.vars, old);
        assert_eq!(kept.credential_summary(), CLAUDE_TOKEN_VAR);
        let replaced = check(
            "max",
            "claude",
            "token",
            "sk-ant-oat01-abcdef0123456789",
            None,
            Some(&old),
            None,
            true,
            true,
        )
        .unwrap();
        assert_eq!(replaced.var_names(), [CLAUDE_TOKEN_VAR]);
        let free = BTreeMap::from([("ANTHROPIC_API_KEY".to_string(), "k".to_string())]);
        assert!(
            check(
                "max",
                "claude",
                "token",
                "",
                None,
                Some(&free),
                None,
                true,
                true,
            )
            .is_err()
        );
    }
}
