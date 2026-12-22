//! User groups page (`/groups`): the user's own groups of Multica users (by email) and a
//! read-only list of the admin-managed `SharedUserGroup`s the user's OIDC groups may use. Own
//! groups are stored in the account's profiles Secret (`@groups` entry, see `crate::secrets`) and
//! offered on the Agents page as `user-<name>`; an agent shared with a group may be invoked in
//! Multica by its members (the account controller applies it, see `controller::agent_sharing`).

use std::collections::BTreeMap;

use askama::Template;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Form, Router};
use kube::ResourceExt;
use kube::api::{Api, ListParams};
use serde::Deserialize;
use serde_json::{Value, json};

use api::Account;
use api::shared_user_group::{self as sug, SharedUserGroup, UserGroup};

use crate::secrets::{
    AGENTS_ENTRY, USER_GROUPS_ENTRY, load_profiles, lock_profiles_write, save_profiles,
};
use crate::session::{Session, User};
use crate::{AppError, AppState, page};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/groups", get(list).post(save))
        .route("/groups/{name}/delete", post(delete))
}

/// Max own groups per account.
const MAX_GROUPS: usize = 50;

// ------------------------------------------------------------------ pure parts

/// Member emails, one per line or separated by commas/spaces; duplicates (case-insensitive)
/// dropped, order kept.
pub fn parse_members(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for m in text.split(|c: char| c == ',' || c == ';' || c.is_whitespace()) {
        let m = m.trim();
        if !m.is_empty() && !out.iter().any(|o| o.eq_ignore_ascii_case(m)) {
            out.push(m.to_string());
        }
    }
    out
}

/// The account's own groups (`@groups` entry), by short name.
pub fn user_groups(stored: &BTreeMap<String, Value>) -> BTreeMap<String, UserGroup> {
    stored
        .get(USER_GROUPS_ENTRY)
        .map(sug::parse_user_map)
        .unwrap_or_default()
}

/// The agents (ids) of the agents map shared with `group`.
pub fn agents_with(stored: &BTreeMap<String, Value>, group: &str) -> Vec<String> {
    stored
        .get(AGENTS_ENTRY)
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .filter(|(_, e)| e["group"].as_str() == Some(group))
        .map(|(id, _)| id.clone())
        .collect()
}

/// A group an agent can be shared with, as the Agents dialog offers it.
#[derive(Clone, Debug, PartialEq)]
pub struct GroupOption {
    /// `user-<name>` or the admin group's name.
    pub name: String,
    pub description: String,
    pub members: usize,
    pub shared: bool,
}

/// The groups the user may share agents with: own groups first, then allowed valid admin groups.
pub fn options(
    stored: &BTreeMap<String, Value>,
    shared: &[SharedUserGroup],
    groups: &[String],
) -> Vec<GroupOption> {
    let own = user_groups(stored).into_iter().map(|(n, g)| GroupOption {
        name: sug::user_name(&n),
        description: g.description,
        members: g.members.len(),
        shared: false,
    });
    let mut admin: Vec<_> = shared
        .iter()
        .filter(|s| sug::allowed(&s.spec, groups) && sug::validate(&s.name_any(), &s.spec).is_ok())
        .map(|s| GroupOption {
            name: s.name_any(),
            description: s.spec.description.clone(),
            members: s.spec.members.len(),
            shared: true,
        })
        .collect();
    admin.sort_by(|a, b| a.name.cmp(&b.name));
    own.chain(admin).collect()
}

/// All `SharedUserGroup`s of the installation.
pub async fn all_shared(st: &AppState) -> Result<Vec<SharedUserGroup>, AppError> {
    Ok(
        Api::<SharedUserGroup>::namespaced(st.0.kube.clone(), &st.0.config.system_namespace)
            .list(&ListParams::default())
            .await
            .map_err(AppError::kube)?
            .items,
    )
}

// ------------------------------------------------------------------ views

/// One of the user's groups.
#[derive(Clone, Debug, Default)]
pub struct UserView {
    pub name: String,
    /// `user-<name>`, as the Agents page lists it.
    pub full: String,
    pub description: String,
    pub members: Vec<String>,
    pub members_text: String,
    /// Agents (ids) shared with it.
    pub agents: usize,
}

/// An admin-managed group (read-only).
#[derive(Clone, Debug)]
pub struct SystemView {
    pub name: String,
    pub description: String,
    pub members: Vec<String>,
    pub groups: Vec<String>,
    pub available: bool,
    pub valid: Result<(), String>,
}

pub fn system_views(all: &[SharedUserGroup], groups: &[String], admin: bool) -> Vec<SystemView> {
    let mut out: Vec<_> = all
        .iter()
        .filter_map(|s| {
            let name = s.name_any();
            let valid = sug::validate(&name, &s.spec);
            let available = sug::allowed(&s.spec, groups) && valid.is_ok();
            (admin || available).then(|| SystemView {
                description: s.spec.description.clone(),
                members: s.spec.members.clone(),
                groups: s.spec.groups.clone(),
                available,
                valid,
                name,
            })
        })
        .collect();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

fn user_views(stored: &BTreeMap<String, Value>) -> Vec<UserView> {
    user_groups(stored)
        .into_iter()
        .map(|(name, g)| {
            let full = sug::user_name(&name);
            UserView {
                agents: agents_with(stored, &full).len(),
                members_text: g.members.join("\n"),
                members: g.members,
                description: g.description,
                full,
                name,
            }
        })
        .collect()
}

#[derive(Template)]
#[template(path = "groups.html")]
struct GroupsPage {
    csrf: Option<String>,
    user: Session,
    machine_usage: Option<crate::machines::NavUsage>,
    groups: Vec<UserView>,
    system: Vec<SystemView>,
    form: UserView,
    editing: bool,
    error: Option<String>,
}

async fn account(st: &AppState, user: &Session) -> Result<Result<Account, Response>, AppError> {
    Ok(st
        .0
        .account_of(user)
        .await?
        .ok_or_else(|| Redirect::to("/account").into_response()))
}

async fn render(
    st: &AppState,
    user: Session,
    acc: &str,
    form: UserView,
    editing: bool,
    error: Option<String>,
) -> Result<Response, AppError> {
    let status = if error.is_some() {
        StatusCode::UNPROCESSABLE_ENTITY
    } else {
        StatusCode::OK
    };
    let stored = load_profiles(st, acc).await?;
    let system = system_views(&all_shared(st).await?, &user.groups, user.admin);
    let machine_usage = crate::machines::nav_usage(st, &user).await?;
    Ok((
        status,
        page(GroupsPage {
            csrf: Some(user.csrf.clone()),
            user: user.clone(),
            machine_usage,
            groups: user_views(&stored),
            system,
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
    render(&st, user, &a.name_any(), UserView::default(), false, None).await
}

// ------------------------------------------------------------------ handlers

#[derive(Deserialize)]
struct SaveForm {
    csrf: String,
    name: String,
    #[serde(default)]
    editing: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    members: String,
}

async fn save(
    State(st): State<AppState>,
    User(user): User,
    Form(f): Form<SaveForm>,
) -> Result<Response, AppError> {
    crate::secrets::csrf_check(&user, &f.csrf)?;
    let a = match account(&st, &user).await? {
        Ok(a) => a,
        Err(r) => return Ok(r),
    };
    let acc = a.name_any();
    let name = f.name.trim().to_string();
    let editing = !f.editing.is_empty();
    let _guard = lock_profiles_write().await;
    let mut stored = load_profiles(&st, &acc).await?;
    let mut groups = user_groups(&stored);
    let g = UserGroup {
        description: f.description.trim().to_string(),
        members: parse_members(&f.members),
    };
    let result = sug::validate_user(&name, &g).and_then(|()| {
        if editing && !groups.contains_key(&name) {
            Err(format!(
                "The group {name} no longer exists; reload the page."
            ))
        } else if !editing && groups.contains_key(&name) {
            Err(format!(
                "A group named {name} exists already; edit it instead."
            ))
        } else if !editing && groups.len() >= MAX_GROUPS {
            Err(format!("At most {MAX_GROUPS} groups."))
        } else {
            Ok(())
        }
    });
    if let Err(e) = result {
        let form = UserView {
            name: f.name.clone(),
            description: f.description.clone(),
            members_text: f.members.clone(),
            ..Default::default()
        };
        return render(&st, user, &acc, form, editing, Some(e)).await;
    }
    let count = g.members.len();
    groups.insert(name.clone(), g);
    stored.insert(USER_GROUPS_ENTRY.into(), json!(groups));
    save_profiles(&st, &acc, &stored).await?;
    st.0.audit
        .record(crate::audit::Audit::event(
            &user,
            "user-group.save",
            &format!("{acc}/{name}"),
            format!("{count} members"),
        ))
        .await;
    Ok(Redirect::to("/groups").into_response())
}

#[derive(Deserialize)]
struct CsrfOnly {
    csrf: String,
}

/// Deletes an own group; agents shared with it stay assigned until edited and are made private
/// by the controller (a group that does not exist shares with nobody).
async fn delete(
    State(st): State<AppState>,
    User(user): User,
    Path(name): Path<String>,
    Form(f): Form<CsrfOnly>,
) -> Result<Response, AppError> {
    crate::secrets::csrf_check(&user, &f.csrf)?;
    let a = match account(&st, &user).await? {
        Ok(a) => a,
        Err(r) => return Ok(r),
    };
    let acc = a.name_any();
    let _guard = lock_profiles_write().await;
    let mut stored = load_profiles(&st, &acc).await?;
    let mut groups = user_groups(&stored);
    if groups.remove(&name).is_some() {
        if groups.is_empty() {
            stored.remove(USER_GROUPS_ENTRY);
        } else {
            stored.insert(USER_GROUPS_ENTRY.into(), json!(groups));
        }
        save_profiles(&st, &acc, &stored).await?;
        st.0.audit
            .record(crate::audit::Audit::event(
                &user,
                "user-group.delete",
                &format!("{acc}/{name}"),
                "",
            ))
            .await;
    }
    Ok(Redirect::to("/groups").into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_members_and_lists_options() {
        assert_eq!(
            parse_members("a@x.io\nB@x.io, b@X.io; c@x.io  \n\n"),
            ["a@x.io", "B@x.io", "c@x.io"]
        );
        let stored = BTreeMap::from([
            (
                USER_GROUPS_ENTRY.to_string(),
                json!({"team": {"description": "Mine", "members": ["a@x.io"]}}),
            ),
            (
                AGENTS_ENTRY.to_string(),
                json!({"ag1": {"group": "user-team"}, "ag2": {"group": "ops"}}),
            ),
        ]);
        let s = |n: &str, y: &str| SharedUserGroup::new(n, serde_yaml::from_str(y).unwrap());
        let shared = [
            s("ops", "groups: [ops]\nmembers: [o@x.io, p@x.io]"),
            s("all", "members: [q@x.io]"),
            s("broken", "members: [nope]"),
        ];
        let names: Vec<_> = options(&stored, &shared, &["ops".into()])
            .into_iter()
            .map(|o| (o.name, o.members, o.shared))
            .collect();
        assert_eq!(
            names,
            [
                ("user-team".to_string(), 1, false),
                ("all".to_string(), 1, true),
                ("ops".to_string(), 2, true)
            ]
        );
        assert_eq!(options(&stored, &shared, &[]).len(), 2);
        assert_eq!(agents_with(&stored, "user-team"), ["ag1"]);
        let views = user_views(&stored);
        assert_eq!((views[0].full.as_str(), views[0].agents), ("user-team", 1));
        let admin = system_views(&shared, &[], true);
        assert_eq!(admin.len(), 3);
        assert!(
            system_views(&shared, &[], false)
                .iter()
                .all(|v| v.available)
        );
    }
}
