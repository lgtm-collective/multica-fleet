//! Agent profiles (`/agent-profiles`): named sets of environment variables (tokens, API keys,
//! settings), MCP servers and skill sets, applied to an agent's tasks. An agent picks none, one or
//! several of them on the Agents page (stored in the agents map), and the machine image applies
//! them per task.
//!
//! Storage: one Secret `envp-<account>` in the system namespace (the portal's only Secret
//! namespace), one
//! key `<profile>.json` per profile:
//! `{"description", "vars", "mcpServers": [names], "skillsets": [names]}`. The controller copies it
//! into `fleet-<account>` as `env-profiles` and resolves the MCP server names from the `McpServer`
//! resources the account may use (`api::mcp`), and adds the allowed `SharedSkillset`s. Variables
//! are plain environment variables: their values are shown and edited like any other setting. MCP
//! servers and skill sets cannot be configured here, only picked (personal skill sets from the
//! Skills page are offered as `user-<name>`, shared ones by their plain name; the machine installs
//! their skills into the task's workdir and keeps two profiles referencing the same set from
//! adding its skills twice.

use std::collections::BTreeMap;

use askama::Template;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Form, Router};
use k8s_openapi::ByteString;
use k8s_openapi::api::core::v1::Secret;
use kube::api::{DeleteParams, ListParams, ObjectMeta, Patch, PatchParams};
use kube::{Api, ResourceExt};
use serde::Deserialize;
use serde_json::{Value, json};

use api::mcp::PROFILE_REFS;
use api::{ACCOUNT_LABEL, Account, COPY_AS_ANNOTATION, COPY_LABEL, ENV_PROFILES_SECRET, McpServer};

use crate::account::MANAGER;
use crate::session::{Session, User};
use crate::{AppError, AppState, page};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/agent-profiles", get(profiles_page).post(profile_save))
        .route("/agent-profiles/{name}/delete", post(profile_delete))
}

// ------------------------------------------------------------------ pure parts

/// Profile name: short DNS label.
pub fn valid_name(n: &str) -> bool {
    api::shared_agent_profile::valid_name(n)
}

pub fn valid_var(k: &str) -> bool {
    api::shared_agent_profile::valid_var(k)
}

/// Variables the machine and the profile chain set themselves; shared with the machine image's
/// `agent_profiles.RESERVED` list.
pub fn reserved_var(k: &str) -> bool {
    api::profile::reserved_env(k)
}

/// `KEY=value` lines (blank lines and `#` comments are skipped).
pub fn parse_vars(text: &str) -> Result<BTreeMap<String, String>, String> {
    let mut out = BTreeMap::new();
    for (i, line) in text.lines().enumerate() {
        let line = line.trim_start();
        if line.trim().is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            return Err(format!("Line {}: write {}=value.", i + 1, line.trim()));
        };
        let k = k.trim();
        if !valid_var(k) {
            return Err(format!("Line {}: {k:?} is not a variable name.", i + 1));
        }
        if reserved_var(k) {
            return Err(format!("Line {}: {k} is set by the machine itself.", i + 1));
        }
        let v = v.trim_end_matches('\r');
        if v.len() > 16 * 1024 || v.contains('\0') {
            return Err(format!("Line {}: value of {k} is too long.", i + 1));
        }
        if out.insert(k.to_string(), v.to_string()).is_some() {
            return Err(format!("Line {}: {k} is set twice.", i + 1));
        }
    }
    if out.len() > 200 {
        return Err("At most 200 variables per profile.".into());
    }
    Ok(out)
}

/// `KEY=value` lines of a variable map (the form's text).
pub fn vars_text(vars: &BTreeMap<String, String>) -> String {
    vars.iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn env_profiles_secret_name(account: &str) -> String {
    format!("envp-{account}")
}

pub fn env_profiles_secret(
    account: &str,
    profiles: &BTreeMap<String, Value>,
    system_namespace: &str,
) -> Secret {
    Secret {
        metadata: ObjectMeta {
            name: Some(env_profiles_secret_name(account)),
            namespace: Some(system_namespace.into()),
            labels: Some(BTreeMap::from([
                (ACCOUNT_LABEL.into(), account.into()),
                (COPY_LABEL.into(), "true".into()),
                (
                    "fleet.multica-community.github.io/kind".into(),
                    "env-profiles".into(),
                ),
                ("app.kubernetes.io/managed-by".into(), MANAGER.into()),
            ])),
            annotations: Some(BTreeMap::from([(
                COPY_AS_ANNOTATION.into(),
                ENV_PROFILES_SECRET.into(),
            )])),
            ..Default::default()
        },
        type_: Some("Opaque".into()),
        data: Some(
            profiles
                .iter()
                .map(|(n, p)| {
                    let key = if n == AGENTS_ENTRY {
                        api::AGENTS_MAP_KEY.to_string()
                    } else if n == USER_MCP_ENTRY {
                        api::mcp::USER_MCP_KEY.to_string()
                    } else if n == USER_GROUPS_ENTRY {
                        api::shared_user_group::USER_GROUPS_KEY.to_string()
                    } else {
                        format!("{n}.json")
                    };
                    (key, ByteString(p.to_string().into_bytes()))
                })
                .collect(),
        ),
        ..Default::default()
    }
}

pub(crate) fn secret_strings(s: &Secret) -> BTreeMap<String, String> {
    s.data
        .clone()
        .unwrap_or_default()
        .into_iter()
        .map(|(k, v)| (k, String::from_utf8_lossy(&v.0).into_owned()))
        .collect()
}

/// Profiles stored in the agent profiles Secret.
pub fn profiles_of(s: Option<&Secret>) -> BTreeMap<String, Value> {
    let secret = s
        .and_then(|s| s.metadata.name.as_deref())
        .unwrap_or_default();
    s.map(secret_strings)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(k, v)| {
            let name = if k == api::AGENTS_MAP_KEY {
                AGENTS_ENTRY.to_string()
            } else if k == api::mcp::USER_MCP_KEY {
                USER_MCP_ENTRY.to_string()
            } else if k == api::shared_user_group::USER_GROUPS_KEY {
                USER_GROUPS_ENTRY.to_string()
            } else {
                k.strip_suffix(".json")?.to_string()
            };
            match serde_json::from_str(&v) {
                Ok(value) => Some((name, value)),
                Err(e) => {
                    tracing::warn!(secret, key = %k, error = %e, "ignoring stored agent data with invalid JSON");
                    None
                }
            }
        })
        .collect()
}

/// Variables of a stored profile.
pub fn vars_of(p: &Value) -> BTreeMap<String, String> {
    p["vars"]
        .as_object()
        .map(|m| {
            m.iter()
                .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string())))
                .collect()
        })
        .unwrap_or_default()
}

/// MCP server names of a stored profile.
pub fn mcp_of(p: &Value) -> Vec<String> {
    p[PROFILE_REFS]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

/// Skill set names of a stored profile.
pub fn skillsets_of(p: &Value) -> Vec<String> {
    p["skillsets"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|v| {
                    v.as_str()
                        .filter(|n| crate::skills::valid_name(n))
                        .map(String::from)
                })
                .collect()
        })
        .unwrap_or_default()
}

pub fn profile_value(
    description: &str,
    vars: &BTreeMap<String, String>,
    mcp: &[String],
    skillsets: &[String],
) -> Value {
    json!({"description": description.trim(), "vars": vars, PROFILE_REFS: mcp, "skillsets": skillsets})
}

// ------------------------------------------------------------------ MCP servers

/// An MCP server as users see it.
#[derive(Clone, Debug, PartialEq)]
pub struct McpView {
    pub name: String,
    pub description: String,
    pub kind: String,
    /// `${VAR}` the agent's profiles must provide.
    pub needs: Vec<String>,
    /// Restricted to groups (shown to admins).
    pub groups: Vec<String>,
    /// `Err(reason)` for admins; users only see valid ones.
    pub valid: Result<(), String>,
}

pub fn mcp_view(s: &McpServer) -> McpView {
    let name = s.name_any();
    McpView {
        valid: api::mcp::validate(&name, &s.spec),
        description: s.spec.description.clone(),
        kind: api::mcp::kind(&s.spec).to_string(),
        needs: api::mcp::placeholders(&s.spec),
        groups: s.spec.groups.clone(),
        name,
    }
}

/// The account's own MCP servers (`@mcp` entry of the stored profiles), by short name.
pub fn user_servers(stored: &BTreeMap<String, Value>) -> BTreeMap<String, api::mcp::UserMcp> {
    stored
        .get(USER_MCP_ENTRY)
        .map(api::mcp::parse_user_map)
        .unwrap_or_default()
}

/// The account's own servers as profile forms offer them, named `user-<name>`.
pub fn user_views(stored: &BTreeMap<String, Value>) -> Vec<McpView> {
    user_servers(stored)
        .into_iter()
        .map(|(n, m)| McpView {
            name: api::mcp::user_name(&n),
            description: "your own server".into(),
            kind: "http".into(),
            needs: api::mcp::user_placeholders(&m),
            groups: vec![],
            valid: Ok(()),
        })
        .collect()
}

/// All `McpServer`s in the system namespace (sorted).
pub async fn all_mcp(st: &AppState) -> Result<Vec<McpServer>, AppError> {
    let mut items = Api::<McpServer>::namespaced(st.0.kube.clone(), &st.0.config.system_namespace)
        .list(&ListParams::default())
        .await
        .map_err(AppError::kube)?
        .items;
    items.sort_by_key(|s| s.name_any());
    Ok(items)
}

/// The MCP servers this login may pick: in one of its groups, and valid.
pub fn visible_mcp(all: &[McpServer], groups: &[String]) -> Vec<McpView> {
    all.iter()
        .filter(|s| api::mcp::allowed(&s.spec, groups))
        .map(mcp_view)
        .filter(|v| v.valid.is_ok())
        .collect()
}

// ------------------------------------------------------------------ handlers

async fn account(st: &AppState, user: &Session) -> Result<Result<Account, Response>, AppError> {
    Ok(st
        .0
        .account_of(user)
        .await?
        .ok_or_else(|| Redirect::to("/account").into_response()))
}

pub(crate) fn api_(st: &AppState) -> Api<Secret> {
    Api::namespaced(st.0.kube.clone(), &st.0.config.system_namespace)
}

pub(crate) fn ssa() -> PatchParams {
    PatchParams::apply(MANAGER).force()
}

pub(crate) fn csrf_check(user: &Session, token: &str) -> Result<(), AppError> {
    if user.csrf_ok(token) {
        Ok(())
    } else {
        Err(AppError(StatusCode::FORBIDDEN, "invalid CSRF token".into()))
    }
}

/// Prefix of the entries that hold subscriptions (`crate::subscriptions`) in the same Secret. Agent
/// profile names cannot contain `_`, so the two never collide.
pub const SUBSCRIPTION_PREFIX: &str = "sub_";

/// `true` for a stored agent profile, `false` for a subscription entry.
pub fn is_profile(name: &str) -> bool {
    !name.starts_with(SUBSCRIPTION_PREFIX)
        && name != AGENTS_ENTRY
        && name != USER_MCP_ENTRY
        && name != USER_GROUPS_ENTRY
}

/// The entry under which [`load_profiles`] returns the account's own MCP servers
/// (`api::mcp::USER_MCP_KEY`, see `crate::user_mcp`). Not a valid profile or subscription name.
pub const USER_MCP_ENTRY: &str = "@mcp";

/// The entry under which [`load_profiles`] returns the account's own user groups
/// (`api::shared_user_group::USER_GROUPS_KEY`, see `crate::groups`).
pub const USER_GROUPS_ENTRY: &str = "@groups";

/// The entry under which [`load_profiles`] returns the agents map (`api::AGENTS_MAP_KEY`): which
/// subscription and profiles each agent uses. Not a valid profile or subscription name.
pub const AGENTS_ENTRY: &str = "@agents";

/// Everything stored in the account's agent profiles Secret: agent profiles and subscriptions
/// (`sub_<cli>_<name>`). Save it back whole with [`save_profiles`].
pub async fn load_profiles(st: &AppState, acc: &str) -> Result<BTreeMap<String, Value>, AppError> {
    let s = api_(st)
        .get_opt(&env_profiles_secret_name(acc))
        .await
        .map_err(AppError::kube)?;
    Ok(profiles_of(s.as_ref()))
}

/// Serializes read-modify-write updates of the profiles Secret inside this portal process. The
/// portal runs as a single replica (see the chart), so this prevents concurrent requests
/// (profiles, subscriptions, agent assignments) from overwriting each other's changes.
static PROFILES_WRITE_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub(crate) async fn lock_profiles_write() -> tokio::sync::MutexGuard<'static, ()> {
    PROFILES_WRITE_LOCK.lock().await
}

pub(crate) async fn save_profiles(
    st: &AppState,
    acc: &str,
    profiles: &BTreeMap<String, Value>,
) -> Result<(), AppError> {
    let api = api_(st);
    if profiles.is_empty() {
        match api
            .delete(&env_profiles_secret_name(acc), &DeleteParams::default())
            .await
        {
            Ok(_) => Ok(()),
            Err(kube::Error::Api(e)) if e.code == 404 => Ok(()),
            Err(e) => Err(AppError::kube(e)),
        }
    } else {
        api.patch(
            &env_profiles_secret_name(acc),
            &ssa(),
            &Patch::Apply(&env_profiles_secret(
                acc,
                profiles,
                &st.0.config.system_namespace,
            )),
        )
        .await
        .map(|_| ())
        .map_err(AppError::kube)
    }
}

/// One profile on the page.
#[derive(Clone, Debug, Default)]
pub struct ProfileView {
    pub name: String,
    pub description: String,
    pub var_names: Vec<String>,
    /// Textarea content: `KEY=value` lines.
    pub vars_text: String,
    pub mcp: Vec<String>,
    /// MCP servers this profile names that the user can no longer use.
    pub mcp_gone: Vec<String>,
    /// Variables the profile's MCP servers need that it does not set itself.
    pub mcp_needs: Vec<String>,
    /// Skill sets picked by this profile.
    pub skillsets: Vec<String>,
    /// Skill sets this profile names that the user can no longer use.
    pub skillsets_gone: Vec<String>,
}

impl ProfileView {
    pub fn has_mcp(&self, name: &str) -> bool {
        self.mcp.iter().any(|m| m == name)
    }
    pub fn has_skillset(&self, name: &str) -> bool {
        self.skillsets.iter().any(|s| s == name)
    }
}

fn personal_skillsets(st: &AppState, acc: &str) -> Vec<String> {
    match crate::skills::Store::new(&st.0.config.portal_skills_dir, acc) {
        Ok(s) => s
            .list()
            .into_iter()
            .map(|x| api::shared_skillset::user_name(&x.name))
            .collect(),
        Err(e) => {
            tracing::warn!(account = %acc, error = %e, "opening personal skill sets failed");
            vec![]
        }
    }
}

fn view(name: &str, p: &Value, visible: &[McpView], available_skillsets: &[String]) -> ProfileView {
    let vars = vars_of(p);
    let mcp = mcp_of(p);
    let mut skillsets: Vec<String> = Vec::new();
    for stored in skillsets_of(p) {
        if !skillsets.contains(&stored) {
            skillsets.push(stored);
        }
    }
    let skillsets_gone = skillsets
        .iter()
        .filter(|k| !available_skillsets.contains(k))
        .cloned()
        .collect();
    let mut needs: Vec<String> = visible
        .iter()
        .filter(|v| mcp.contains(&v.name))
        .flat_map(|v| v.needs.clone())
        .filter(|n| !vars.contains_key(n))
        .collect();
    needs.sort();
    needs.dedup();
    ProfileView {
        name: name.into(),
        description: p["description"].as_str().unwrap_or_default().into(),
        vars_text: vars_text(&vars),
        var_names: vars.keys().cloned().collect(),
        mcp_gone: mcp
            .iter()
            .filter(|m| !visible.iter().any(|v| &v.name == *m))
            .cloned()
            .collect(),
        mcp,
        mcp_needs: needs,
        skillsets,
        skillsets_gone,
    }
}

#[derive(Template)]
#[template(path = "agent_profiles.html")]
struct ProfilesPage {
    csrf: Option<String>,
    user: Session,
    machine_usage: Option<crate::machines::NavUsage>,
    profiles: Vec<ProfileView>,
    mcp: Vec<McpView>,
    /// The admins' shared agent profiles (all of them for admins).
    shared: Vec<crate::shared_agent_profiles::SharedProfileView>,
    /// The account's skill sets (names) the profiles may pick.
    skillsets: Vec<String>,
    /// The form to show again after an error (its dialog opens on load).
    form: ProfileView,
    /// `true`: the failed form edited an existing profile.
    editing: bool,
    error: Option<String>,
    notice: Option<String>,
}

struct Shown {
    form: ProfileView,
    editing: bool,
    error: Option<String>,
    notice: Option<String>,
}

async fn render(
    st: &AppState,
    user: Session,
    a: &Account,
    shown: Shown,
) -> Result<Response, AppError> {
    let status = if shown.error.is_some() {
        StatusCode::UNPROCESSABLE_ENTITY
    } else {
        StatusCode::OK
    };
    let acc = a.name_any();
    let stored = load_profiles(st, &acc).await?;
    let mut mcp = visible_mcp(&all_mcp(st).await?, &user.groups);
    mcp.extend(user_views(&stored));
    let shared_all = crate::shared_skillsets::all(st).await?;
    let mut skillsets = personal_skillsets(st, &acc);
    skillsets.extend(crate::shared_skillsets::allowed_names(
        &shared_all,
        &user.groups,
    ));
    skillsets.sort();
    skillsets.dedup();
    let profiles = stored
        .iter()
        .filter(|(n, _)| is_profile(n))
        .map(|(n, p)| view(n, p, &mcp, &skillsets))
        .collect();
    let shared = crate::shared_agent_profiles::system_views(
        &crate::shared_agent_profiles::all(st).await?,
        &user.groups,
        user.admin,
    );
    let machine_usage = Some(crate::machines::usage_for(st, a).await?);
    Ok((
        status,
        page(ProfilesPage {
            csrf: Some(user.csrf.clone()),
            user,
            machine_usage,
            profiles,
            mcp,
            shared,
            skillsets,
            form: shown.form,
            editing: shown.editing,
            error: shown.error,
            notice: shown.notice,
        })?,
    )
        .into_response())
}

fn plain() -> Shown {
    Shown {
        form: ProfileView::default(),
        editing: false,
        error: None,
        notice: None,
    }
}

async fn profiles_page(State(st): State<AppState>, User(user): User) -> Result<Response, AppError> {
    let a = match account(&st, &user).await? {
        Ok(a) => a,
        Err(r) => return Ok(r),
    };
    render(&st, user, &a, plain()).await
}

#[derive(Deserialize)]
struct ProfileForm {
    csrf: String,
    name: String,
    /// Set when an existing profile is edited (its name cannot change).
    #[serde(default)]
    editing: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    vars: String,
    /// Checkboxes `mcp:<server>`.
    #[serde(flatten)]
    extra: BTreeMap<String, String>,
}

async fn profile_save(
    State(st): State<AppState>,
    User(user): User,
    Form(f): Form<ProfileForm>,
) -> Result<Response, AppError> {
    csrf_check(&user, &f.csrf)?;
    let a = match account(&st, &user).await? {
        Ok(a) => a,
        Err(r) => return Ok(r),
    };
    let acc = a.name_any();
    let name = f.name.trim().to_string();
    let editing = !f.editing.is_empty();
    let chosen: Vec<String> = f
        .extra
        .keys()
        .filter_map(|k| k.strip_prefix("mcp:"))
        .map(String::from)
        .collect();
    let _guard = lock_profiles_write().await;
    let mut profiles = load_profiles(&st, &acc).await?;
    let mut visible = visible_mcp(&all_mcp(&st).await?, &user.groups);
    visible.extend(user_views(&profiles));
    let shared_all = crate::shared_skillsets::all(&st).await?;
    let mut available_skillsets = personal_skillsets(&st, &acc);
    available_skillsets.extend(crate::shared_skillsets::allowed_names(
        &shared_all,
        &user.groups,
    ));
    available_skillsets.sort();
    available_skillsets.dedup();
    let chosen_skillsets: Vec<String> = available_skillsets
        .iter()
        .filter(|n| f.extra.contains_key(&format!("skillset:{n}")))
        .cloned()
        .collect();
    let unknown_skillset = f
        .extra
        .keys()
        .filter_map(|k| k.strip_prefix("skillset:"))
        .find(|k| !available_skillsets.iter().any(|n| n == k));
    let result = if !valid_name(&name) {
        Err("Name: lowercase letters, digits and -, at most 30.".to_string())
    } else if let Some(bad) = chosen
        .iter()
        .find(|c| !visible.iter().any(|v| &v.name == *c))
    {
        Err(format!("MCP server {bad} is not available to you."))
    } else if let Some(bad) = unknown_skillset {
        Err(format!("Skill set {bad} is not available to you."))
    } else if editing && !profiles.contains_key(&name) {
        Err(format!(
            "The profile named {name} no longer exists; reload the page."
        ))
    } else if !editing && profiles.contains_key(&name) {
        Err(format!(
            "A profile named {name} exists already; edit it instead."
        ))
    } else {
        parse_vars(&f.vars)
    };
    let vars = match result {
        Ok(v) => v,
        Err(e) => {
            let form = ProfileView {
                name: f.name.clone(),
                description: f.description.clone(),
                vars_text: f.vars.clone(),
                mcp: chosen,
                skillsets: chosen_skillsets,
                ..Default::default()
            };
            let shown = Shown {
                form,
                editing,
                error: Some(e),
                notice: None,
            };
            return render(&st, user, &a, shown).await;
        }
    };
    profiles.insert(
        name.clone(),
        profile_value(&f.description, &vars, &chosen, &chosen_skillsets),
    );
    save_profiles(&st, &acc, &profiles).await?;
    let keys: Vec<_> = vars.keys().cloned().collect();
    st.0.audit
        .record(crate::audit::Audit::event(
            &user,
            "agent-profile.save",
            &format!("{acc}/{name}"),
            format!(
                "vars {} mcp {} skills {}",
                keys.join(","),
                chosen.join(","),
                chosen_skillsets.join(",")
            ),
        ))
        .await;
    Ok(Redirect::to("/agent-profiles").into_response())
}

#[derive(Deserialize)]
struct CsrfOnly {
    csrf: String,
}

async fn profile_delete(
    State(st): State<AppState>,
    User(user): User,
    Path(name): Path<String>,
    Form(f): Form<CsrfOnly>,
) -> Result<Response, AppError> {
    csrf_check(&user, &f.csrf)?;
    let a = match account(&st, &user).await? {
        Ok(a) => a,
        Err(r) => return Ok(r),
    };
    let acc = a.name_any();
    let _guard = lock_profiles_write().await;
    let mut profiles = load_profiles(&st, &acc).await?;
    if valid_name(&name) && profiles.remove(&name).is_some() {
        save_profiles(&st, &acc, &profiles).await?;
        st.0.audit
            .record(crate::audit::Audit::event(
                &user,
                "agent-profile.delete",
                &format!("{acc}/{name}"),
                "",
            ))
            .await;
    }
    Ok(Redirect::to("/agent-profiles").into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vars() {
        let v = parse_vars("# c\nGH_TOKEN=\nOPENAI_API_KEY = sk-1=2 \r\n\n").unwrap();
        assert_eq!(v["GH_TOKEN"], "");
        assert_eq!(v["OPENAI_API_KEY"], " sk-1=2 ");
        assert_eq!(parse_vars(&vars_text(&v)).unwrap(), v);
        assert!(parse_vars("NEW").unwrap_err().contains("NEW=value"));
        assert!(parse_vars("A=1\nA=2").unwrap_err().contains("twice"));
        assert!(parse_vars("1X=a").is_err());
        for reserved in [
            "MULTICA_TOKEN=x",
            "USER=x",
            "DIND_MODE=x",
            "_=x",
            "FLEET_HANDOFF_DIRECT_MAX_TOKENS=1",
            "PATH=/x",
            "AGENT_SANDBOX_X=1",
        ] {
            assert!(
                parse_vars(reserved).unwrap_err().contains("machine itself"),
                "{reserved}"
            );
        }
    }

    #[test]
    fn secret_and_views() {
        let vars = BTreeMap::from([("GH_TOKEN".to_string(), "t".to_string())]);
        let p = profile_value(
            " Gitea ",
            &vars,
            &["gitea".into(), "gone".into()],
            &["user-ops".into()],
        );
        assert_eq!(p["description"], "Gitea");
        assert_eq!(skillsets_of(&p), ["user-ops"]);
        let all = BTreeMap::from([("gitea".to_string(), p)]);
        let s = env_profiles_secret("alice-1", &all, "agents-system");
        assert_eq!(s.metadata.name.as_deref(), Some("envp-alice-1"));
        assert_eq!(s.metadata.namespace.as_deref(), Some("agents-system"));
        assert_eq!(
            s.metadata.annotations.as_ref().unwrap()[COPY_AS_ANNOTATION],
            "env-profiles"
        );
        let back = profiles_of(Some(&s));
        assert_eq!(vars_of(&back["gitea"])["GH_TOKEN"], "t");
        // the agents map is its own key, read back under AGENTS_ENTRY, never a profile
        let mut with_map = all.clone();
        with_map.insert(
            AGENTS_ENTRY.into(),
            json!({"ag-1": {"profiles": ["gitea"]}}),
        );
        let s2 = env_profiles_secret("alice-1", &with_map, "fleet-system");
        assert!(s2.data.as_ref().unwrap().contains_key(api::AGENTS_MAP_KEY));
        assert_eq!(profiles_of(Some(&s2)), with_map);
        assert!(!is_profile(AGENTS_ENTRY) && !is_profile("sub_x") && is_profile("gitea"));
        let server = McpServer::new(
            "gitea",
            serde_yaml::from_str("command: g\nenv: {T: '${GITEA_TOKEN}', U: '${GH_TOKEN}'}")
                .unwrap(),
        );
        let visible = visible_mcp(&[server], &[]);
        let v = view("gitea", &back["gitea"], &visible, &["user-ops".into()]);
        assert_eq!(v.vars_text, "GH_TOKEN=t"); // values are shown
        assert_eq!(v.mcp_gone, ["gone"]);
        assert_eq!(v.mcp_needs, ["GITEA_TOKEN"]);
        assert_eq!(v.skillsets, ["user-ops"]);
    }

    #[test]
    fn visibility_by_group() {
        let s = |n: &str, y: &str| McpServer::new(n, serde_yaml::from_str(y).unwrap());
        let all = [
            s("open", "url: https://x"),
            s("dev", "command: d\ngroups: [dev]"),
            s("broken", "args: [x]"),
        ];
        let names = |g: &[String]| -> Vec<String> {
            visible_mcp(&all, g).into_iter().map(|v| v.name).collect()
        };
        assert_eq!(names(&[]), ["open"]);
        assert_eq!(names(&["dev".into()]), ["open", "dev"]);
    }
}
