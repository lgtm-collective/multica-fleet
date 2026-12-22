//! MCP servers page (`/mcp`): the user's own streamable-HTTP MCP servers (URL plus optional
//! headers; no stdio) and a read-only list of the admin-managed `McpServer`s. Own servers are
//! stored in the account's agent profiles Secret (`@mcp` entry, see `crate::secrets`) and picked
//! in agent profiles as `user-<name>`; the controller resolves them for the machines.

use std::collections::BTreeMap;

use askama::Template;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Form, Router};
use kube::ResourceExt;
use serde::Deserialize;
use serde_json::{Value, json};

use api::mcp::{self, UserMcp};
use api::{Account, McpServer};

use crate::secrets::{
    USER_MCP_ENTRY, all_mcp, is_profile, load_profiles, lock_profiles_write, mcp_of, save_profiles,
    user_servers,
};
use crate::session::{Session, User};
use crate::{AppError, AppState, page};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/mcp", get(list).post(save))
        .route("/mcp/{name}/delete", post(delete))
}

// ------------------------------------------------------------------ pure parts

/// `Name=value` lines (blank lines and `#` comments are skipped).
pub fn parse_headers(text: &str) -> Result<BTreeMap<String, String>, String> {
    let mut out = BTreeMap::new();
    for (i, line) in text.lines().enumerate() {
        let line = line.trim_start();
        if line.trim().is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            return Err(format!("Line {}: write Name=value.", i + 1));
        };
        let k = k.trim();
        if !mcp::valid_header_name(k) {
            return Err(format!("Line {}: {k:?} is not a header name.", i + 1));
        }
        if out
            .insert(k.to_string(), v.trim_end_matches('\r').trim().to_string())
            .is_some()
        {
            return Err(format!("Line {}: {k} is set twice.", i + 1));
        }
    }
    Ok(out)
}

pub fn headers_text(h: &BTreeMap<String, String>) -> String {
    h.iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn encode(servers: &BTreeMap<String, UserMcp>) -> Value {
    json!(servers)
}

// ------------------------------------------------------------------ views

/// One of the user's servers.
#[derive(Clone, Debug, Default)]
pub struct UserView {
    /// Short name as typed.
    pub name: String,
    /// `user-<name>`, as agent profiles list it.
    pub full: String,
    pub url: String,
    pub headers_text: String,
    pub header_names: Vec<String>,
    /// Agent profiles using it.
    pub used_by: Vec<String>,
}

/// An admin-managed server (read-only).
#[derive(Clone, Debug)]
pub struct SystemView {
    pub name: String,
    pub description: String,
    pub kind: String,
    /// Groups it is restricted to (empty: everyone).
    pub groups: Vec<String>,
    /// The viewer's groups allow it, and it is valid.
    pub available: bool,
    pub valid: Result<(), String>,
}

pub fn system_views(all: &[McpServer], groups: &[String], admin: bool) -> Vec<SystemView> {
    all.iter()
        .filter_map(|s| {
            let name = s.name_any();
            let valid = mcp::validate(&name, &s.spec);
            let available = mcp::allowed(&s.spec, groups) && valid.is_ok();
            // Others only see what they may use; admins see everything with its status.
            (admin || available).then(|| SystemView {
                description: s.spec.description.clone(),
                kind: mcp::kind(&s.spec).to_string(),
                groups: s.spec.groups.clone(),
                available,
                valid,
                name,
            })
        })
        .collect()
}

fn user_views(stored: &BTreeMap<String, Value>) -> Vec<UserView> {
    user_servers(stored)
        .into_iter()
        .map(|(name, m)| {
            let full = mcp::user_name(&name);
            UserView {
                used_by: stored
                    .iter()
                    .filter(|(n, p)| is_profile(n) && mcp_of(p).contains(&full))
                    .map(|(n, _)| n.clone())
                    .collect(),
                headers_text: headers_text(&m.headers),
                header_names: m.headers.keys().cloned().collect(),
                url: m.url,
                full,
                name,
            }
        })
        .collect()
}

#[derive(Template)]
#[template(path = "mcp.html")]
struct McpPage {
    csrf: Option<String>,
    user: Session,
    machine_usage: Option<crate::machines::NavUsage>,
    servers: Vec<UserView>,
    system: Vec<SystemView>,
    /// The form to show again after an error (its dialog opens on load).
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
    let system = system_views(&all_mcp(st).await?, &user.groups, user.admin);
    let machine_usage = crate::machines::nav_usage(st, &user).await?;
    Ok((
        status,
        page(McpPage {
            csrf: Some(user.csrf.clone()),
            user: user.clone(),
            machine_usage,
            servers: user_views(&stored),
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
    /// Set when an existing server is edited (its name cannot change).
    #[serde(default)]
    editing: String,
    #[serde(default)]
    url: String,
    #[serde(default)]
    headers: String,
}

/// Max servers per account.
const MAX_SERVERS: usize = 50;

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
    let mut servers = user_servers(&stored);
    let result = parse_headers(&f.headers).and_then(|headers| {
        let m = UserMcp {
            url: f.url.trim().to_string(),
            headers,
        };
        mcp::validate_user(&name, &m)?;
        if editing && !servers.contains_key(&name) {
            Err(format!(
                "The server {name} no longer exists; reload the page."
            ))
        } else if !editing && servers.contains_key(&name) {
            Err(format!(
                "A server named {name} exists already; edit it instead."
            ))
        } else if !editing && servers.len() >= MAX_SERVERS {
            Err(format!("At most {MAX_SERVERS} servers."))
        } else {
            Ok(m)
        }
    });
    let m = match result {
        Ok(m) => m,
        Err(e) => {
            let form = UserView {
                name: f.name.clone(),
                url: f.url.clone(),
                headers_text: f.headers.clone(),
                ..Default::default()
            };
            return render(&st, user, &acc, form, editing, Some(e)).await;
        }
    };
    let header_names: Vec<String> = m.headers.keys().cloned().collect();
    servers.insert(name.clone(), m);
    stored.insert(USER_MCP_ENTRY.into(), encode(&servers));
    save_profiles(&st, &acc, &stored).await?;
    st.0.audit
        .record(crate::audit::Audit::event(
            &user,
            "user-mcp.save",
            &format!("{acc}/{name}"),
            format!("headers {}", header_names.join(",")),
        ))
        .await;
    Ok(Redirect::to("/mcp").into_response())
}

#[derive(Deserialize)]
struct CsrfOnly {
    csrf: String,
}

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
    let mut servers = user_servers(&stored);
    if servers.remove(&name).is_some() {
        if servers.is_empty() {
            stored.remove(USER_MCP_ENTRY);
        } else {
            stored.insert(USER_MCP_ENTRY.into(), encode(&servers));
        }
        // agent profiles stop naming the deleted server
        let full = mcp::user_name(&name);
        for (n, p) in stored.iter_mut().filter(|(n, _)| is_profile(n)) {
            let _ = n;
            if let Some(a) = p[mcp::PROFILE_REFS].as_array_mut() {
                a.retain(|v| v.as_str() != Some(full.as_str()));
            }
        }
        save_profiles(&st, &acc, &stored).await?;
        st.0.audit
            .record(crate::audit::Audit::event(
                &user,
                "user-mcp.delete",
                &format!("{acc}/{name}"),
                "",
            ))
            .await;
    }
    Ok(Redirect::to("/mcp").into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headers_roundtrip_and_errors() {
        let h = parse_headers("# c\nAuthorization = Bearer a=b\nX-Key=${K}\n\n").unwrap();
        assert_eq!(h["Authorization"], "Bearer a=b");
        assert_eq!(parse_headers(&headers_text(&h)).unwrap(), h);
        assert!(parse_headers("novalue").unwrap_err().contains("Name=value"));
        assert!(parse_headers("Bad Name=1").is_err());
        assert!(parse_headers("A=1\nA=2").unwrap_err().contains("twice"));
    }

    #[test]
    fn system_list_hides_unavailable_from_users() {
        let s = |n: &str, y: &str| McpServer::new(n, serde_yaml::from_str(y).unwrap());
        let all = [
            s("open", "url: https://x"),
            s("dev", "command: d\ngroups: [dev]"),
            s("broken", "args: [x]"),
        ];
        let names = |g: &[String], admin| -> Vec<(String, bool)> {
            system_views(&all, g, admin)
                .into_iter()
                .map(|v| (v.name, v.available))
                .collect()
        };
        assert_eq!(names(&[], false), [("open".to_string(), true)]);
        assert_eq!(names(&["dev".into()], false).len(), 2);
        let admin = names(&[], true);
        assert_eq!(admin.len(), 3);
        assert!(!admin[1].1 && !admin[2].1);
    }
}
