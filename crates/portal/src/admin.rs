//! Admin page: every account (limits, shell on/off), every machine
//! (status, pause, resume, delete), audit log. Admins get no shells or logins in other users'
//! machines: the terminal only ever opens machines of the admin's own account.

use askama::Template;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Form, Router};
use kube::api::{DeleteParams, ListParams, Patch, PatchParams};
use kube::{Api, ResourceExt};
use serde::Deserialize;
use serde_json::{Value, json};

use api::{Account, Machine};
use k8s_openapi::api::core::v1::Node;

use crate::audit::Audit;
use crate::machines::Row;
use crate::session::{Session, User};
use crate::{AppError, AppState, page};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/admin", get(overview))
        .route("/admin/accounts/{name}", post(account_settings))
        .route("/admin/accounts/{name}/block", post(block_account))
        .route("/admin/accounts/{name}/unblock", post(unblock_account))
        .route("/admin/machines/{ns}/{name}/{action}", post(machine_action))
        .route("/admin/prefetch/{action}", post(prefetch_action))
}

pub struct AccountRow {
    pub name: String,
    pub email: String,
    pub machines: usize,
    pub max_machines: String,
    pub shell: String,
    pub ready: String,
    pub blocked: bool,
    pub blocked_reason: String,
    pub force_stop: bool,
}

pub struct MachineRow {
    pub namespace: String,
    pub account: String,
    pub blocked: bool,
    pub row: Row,
    /// Last in-place restore: `Restoring`, `Completed`, … (empty = none).
    pub restore: String,
    /// An in-place restore is running (offer Cancel instead of Restore).
    pub restoring: bool,
}

#[derive(Template)]
#[template(path = "admin.html")]
struct AdminPage {
    csrf: Option<String>,
    user: Session,
    machine_usage: Option<crate::machines::NavUsage>,
    accounts: Vec<AccountRow>,
    machines: Vec<MachineRow>,
    profiles: Vec<crate::profiles::ProfileRow>,
    mcp: Vec<crate::secrets::McpView>,
    nodes: Vec<NodeRow>,
    default_max: u32,
    shell_users: bool,
    prefetch: crate::prefetch::Status,
    /// In-place restores are configured: offer "Restore home…".
    restore_in_place: bool,
}

/// Every machine image in use: the profiles' and the installation default (sorted, unique).
fn machine_images(profiles: &[api::MachineProfile], cfg: &api::Config) -> Vec<String> {
    let mut v: Vec<String> = profiles
        .iter()
        .map(|p| p.spec.image.trim().to_string())
        .chain([cfg.machine_image.clone()])
        .filter(|i| !i.is_empty())
        .collect();
    v.sort();
    v.dedup();
    v
}

fn require_admin(user: &Session) -> Result<(), AppError> {
    if user.admin {
        Ok(())
    } else {
        Err(AppError(StatusCode::FORBIDDEN, "admins only".into()))
    }
}

fn csrf_check(user: &Session, token: &str) -> Result<(), AppError> {
    if user.csrf_ok(token) {
        Ok(())
    } else {
        Err(AppError(StatusCode::FORBIDDEN, "invalid CSRF token".into()))
    }
}

fn shell_label(a: &Account) -> String {
    match a.spec.shell.as_ref().and_then(|s| s.enabled) {
        Some(true) => "on".into(),
        Some(false) => "off".into(),
        None => "default".into(),
    }
}

async fn overview(State(st): State<AppState>, User(user): User) -> Result<Response, AppError> {
    require_admin(&user)?;
    let kube = &st.0.kube;
    let mut accounts = Api::<Account>::all(kube.clone())
        .list(&ListParams::default())
        .await
        .map_err(AppError::kube)?
        .items;
    accounts.sort_by_key(|a| a.name_any());
    let mut machines = Api::<Machine>::all(kube.clone())
        .list(&ListParams::default())
        .await
        .map_err(AppError::kube)?
        .items;
    machines.sort_by_key(|m| (m.namespace().unwrap_or_default(), m.name_any()));
    let account_rows = accounts
        .iter()
        .map(|a| {
            let ns = api::account_namespace(&a.name_any());
            AccountRow {
                name: a.name_any(),
                email: a.spec.owner.email.clone().unwrap_or_default(),
                machines: machines
                    .iter()
                    .filter(|m| m.namespace().as_deref() == Some(ns.as_str()))
                    .count(),
                max_machines: a
                    .spec
                    .limits
                    .as_ref()
                    .and_then(|l| l.max_machines)
                    .map(|n| n.to_string())
                    .unwrap_or_default(),
                shell: shell_label(a),
                ready: a
                    .status
                    .as_ref()
                    .and_then(|s| s.conditions.iter().find(|c| c.type_ == "Ready"))
                    .map(|c| c.reason.clone().unwrap_or_else(|| c.status.clone()))
                    .unwrap_or_default(),
                blocked: a.spec.blocked,
                blocked_reason: a.spec.blocked_reason.clone().unwrap_or_default(),
                force_stop: a.spec.force_stop,
            }
        })
        .collect();
    let blocked_accounts: std::collections::HashMap<String, bool> = accounts
        .iter()
        .map(|a| (a.name_any(), a.spec.blocked))
        .collect();
    let shared = crate::profiles::shared(&st).await?;
    let machine_rows = machines
        .iter()
        .map(|m| {
            let ns = m.namespace().unwrap_or_default();
            let account = ns.strip_prefix("fleet-").unwrap_or(&ns).to_string();
            let restore = m.status.as_ref().and_then(|s| s.restore.as_ref());
            MachineRow {
                restore: restore
                    .map(|r| match &r.message {
                        Some(msg) => format!("{}: {msg}", r.phase),
                        None => r.phase.clone(),
                    })
                    .unwrap_or_default(),
                restoring: api::machine::restore_pending(m.spec.restore_request.as_ref(), restore)
                    .is_some(),
                blocked: blocked_accounts.get(&account).copied().unwrap_or(false),
                account,
                namespace: ns,
                row: crate::machines::row(m, &shared, &st.0.config),
            }
        })
        .collect();
    let nodes = Api::<Node>::all(kube.clone())
        .list(&ListParams::default())
        .await
        .map_err(AppError::kube)?
        .items;
    let nodes = capacity(&nodes, &machines, &shared, &st.0.config);
    let prefetch = crate::prefetch::status(
        kube,
        &st.0.config.system_namespace,
        machine_images(&shared, &st.0.config),
    )
    .await;
    let machine_usage = crate::machines::nav_usage(&st, &user).await?;
    Ok(page(AdminPage {
        restore_in_place: st.0.config.backup.in_place_enabled(),
        prefetch,
        csrf: Some(user.csrf.clone()),
        user,
        machine_usage,
        accounts: account_rows,
        machines: machine_rows,
        profiles: shared
            .iter()
            .map(|p| {
                let mut r = crate::profiles::row(p, &st.0.config);
                r.used_by = machines
                    .iter()
                    .filter(|m| m.spec.profile == r.name)
                    .map(|m| {
                        format!(
                            "{}/{}",
                            m.namespace()
                                .unwrap_or_default()
                                .trim_start_matches("fleet-"),
                            m.name_any()
                        )
                    })
                    .collect();
                r
            })
            .collect(),
        mcp: crate::secrets::all_mcp(&st)
            .await?
            .iter()
            .map(crate::secrets::mcp_view)
            .collect(),
        nodes,
        default_max: st.0.config.default_max_machines_per_user,
        shell_users: st.0.config.shell_users,
    })?
    .into_response())
}

#[derive(Deserialize)]
struct AccountForm {
    csrf: String,
    #[serde(default)]
    max_machines: String,
    #[serde(default)]
    shell: String,
}

/// Merge patch of the admin-owned fields (`limits`, `shell`); `null` = installation default.
pub fn admin_patch(max_machines: &str, shell: &str) -> Result<Value, String> {
    let max: Value = match max_machines.trim() {
        "" => Value::Null,
        v => match v.parse::<u32>() {
            Ok(n) if n <= 100 => json!(n),
            _ => return Err("Machine limit: a number from 0 to 100, or empty.".into()),
        },
    };
    let shell: Value = match shell {
        "" | "default" => Value::Null,
        "on" => json!(true),
        "off" => json!(false),
        _ => return Err("Unknown shell setting.".into()),
    };
    Ok(json!({"spec": {
        "limits": {"maxMachines": max},
        "shell": {"enabled": shell},
    }}))
}

async fn account_settings(
    State(st): State<AppState>,
    User(user): User,
    Path(name): Path<String>,
    Form(f): Form<AccountForm>,
) -> Result<Response, AppError> {
    require_admin(&user)?;
    csrf_check(&user, &f.csrf)?;
    let patch = admin_patch(&f.max_machines, &f.shell)
        .map_err(|e| AppError(StatusCode::UNPROCESSABLE_ENTITY, e))?;
    Api::<Account>::all(st.0.kube.clone())
        .patch(&name, &PatchParams::default(), &Patch::Merge(&patch))
        .await
        .map_err(AppError::kube)?;
    st.0.audit
        .record(Audit::event(
            &user,
            "admin.account",
            &name,
            format!("maxMachines={} shell={}", f.max_machines.trim(), f.shell),
        ))
        .await;
    Ok(Redirect::to("/admin").into_response())
}

#[derive(Deserialize)]
struct BlockForm {
    csrf: String,
}

/// Finds an account by name through the list route (same path as `account::find`).
async fn account_named(st: &AppState, name: &str) -> Result<Option<Account>, AppError> {
    Ok(Api::<Account>::all(st.0.kube.clone())
        .list(&ListParams::default())
        .await
        .map_err(AppError::kube)?
        .items
        .into_iter()
        .find(|a| a.name_any() == name))
}

async fn block_account(
    State(st): State<AppState>,
    User(user): User,
    Path(name): Path<String>,
    Form(f): Form<BlockForm>,
) -> Result<Response, AppError> {
    require_admin(&user)?;
    csrf_check(&user, &f.csrf)?;
    let Some(target) = account_named(&st, &name).await? else {
        return Err(AppError(StatusCode::NOT_FOUND, "unknown account".into()));
    };
    // An admin cannot block the account they are logged in as (another admin must do it).
    if let Some(mine) = st.0.account_of(&user).await?
        && mine.name_any() == target.name_any()
    {
        return Err(AppError(
            StatusCode::UNPROCESSABLE_ENTITY,
            "You cannot block your own account; ask another admin.".into(),
        ));
    }
    let reason = if target.spec.blocked {
        target.spec.blocked_reason.clone()
    } else {
        None
    };
    let patch = json!({"spec": {
        "blocked": true,
        "blockedReason": reason,
        "forceStop": true,
    }});
    Api::<Account>::all(st.0.kube.clone())
        .patch(
            &target.name_any(),
            &PatchParams::default(),
            &Patch::Merge(&patch),
        )
        .await
        .map_err(AppError::kube)?;
    // Also set each machine's own `paused` so they stay stopped after unblock; the controller
    // enforces `account.spec.blocked` on its own, so a partial failure here still stops them.
    let ns = api::account_namespace(&target.name_any());
    let machines = Api::<Machine>::namespaced(st.0.kube.clone(), &ns);
    let items = match machines.list(&ListParams::default()).await {
        Ok(l) => l.items,
        Err(kube::Error::Api(e)) if e.code == 404 => vec![],
        Err(e) => return Err(AppError::kube(e)),
    };
    for m in items.iter().filter(|m| !m.spec.paused) {
        machines
            .patch(
                &m.name_any(),
                &PatchParams::default(),
                &Patch::Merge(json!({"spec": {"paused": true}})),
            )
            .await
            .map_err(AppError::kube)?;
    }
    st.0.audit
        .record(Audit::event(
            &user,
            "admin.account.block",
            &target.name_any(),
            format!("{}{}", reason.clone().unwrap_or_default(), " [force stop]")
                .trim()
                .to_string(),
        ))
        .await;
    Ok(Redirect::to("/admin").into_response())
}

async fn unblock_account(
    State(st): State<AppState>,
    User(user): User,
    Path(name): Path<String>,
    Form(f): Form<CsrfOnly>,
) -> Result<Response, AppError> {
    require_admin(&user)?;
    csrf_check(&user, &f.csrf)?;
    let Some(target) = account_named(&st, &name).await? else {
        return Err(AppError(StatusCode::NOT_FOUND, "unknown account".into()));
    };
    let patch = json!({"spec": {
        "blocked": false,
        "blockedReason": null,
        "forceStop": false,
    }});
    Api::<Account>::all(st.0.kube.clone())
        .patch(
            &target.name_any(),
            &PatchParams::default(),
            &Patch::Merge(&patch),
        )
        .await
        .map_err(AppError::kube)?;
    st.0.audit
        .record(Audit::event(
            &user,
            "admin.account.unblock",
            &target.name_any(),
            "",
        ))
        .await;
    Ok(Redirect::to("/admin").into_response())
}

#[derive(Deserialize)]
struct CsrfOnly {
    csrf: String,
}

/// Admin machine actions; `as_of` / `from` only for `restore`.
#[derive(Deserialize)]
struct MachineActionForm {
    csrf: String,
    #[serde(default)]
    as_of: String,
    #[serde(default)]
    from: String,
}

#[derive(Deserialize)]
struct PrefetchForm {
    csrf: String,
    /// One image to act on; empty = all images in use.
    #[serde(default)]
    image: String,
}

/// Starts (again) or removes the machine image prefetch DaemonSet.
async fn prefetch_action(
    State(st): State<AppState>,
    User(user): User,
    Path(action): Path<String>,
    Form(f): Form<PrefetchForm>,
) -> Result<Response, AppError> {
    require_admin(&user)?;
    csrf_check(&user, &f.csrf)?;
    let kube = &st.0.kube;
    let one = Some(f.image.trim()).filter(|i| !i.is_empty());
    let detail = match action.as_str() {
        "start" => {
            let only = one.is_some();
            let mut images = machine_images(&crate::profiles::shared(&st).await?, &st.0.config);
            if let Some(i) = &one {
                if !images.iter().any(|x| x == i) {
                    return Err(AppError(StatusCode::BAD_REQUEST, "unknown image".into()));
                }
                images = vec![i.to_string()];
            }
            let stamp = time::OffsetDateTime::now_utc()
                .format(&time::format_description::well_known::Rfc3339)
                .unwrap_or_default();
            crate::prefetch::start(kube, &st.0.config.system_namespace, &images, &stamp, !only)
                .await
                .map_err(AppError::kube)?;
            images.join(",")
        }
        "stop" => {
            crate::prefetch::stop(kube, &st.0.config.system_namespace, one)
                .await
                .map_err(AppError::kube)?;
            one.unwrap_or_default().to_string()
        }
        _ => return Err(AppError(StatusCode::NOT_FOUND, "unknown action".into())),
    };
    st.0.audit
        .record(Audit::event(
            &user,
            &format!("admin.prefetch.{action}"),
            crate::prefetch::NAME,
            detail,
        ))
        .await;
    Ok(Redirect::to("/admin#images").into_response())
}

async fn machine_action(
    State(st): State<AppState>,
    User(user): User,
    Path((ns, name, action)): Path<(String, String, String)>,
    Form(f): Form<MachineActionForm>,
) -> Result<Response, AppError> {
    require_admin(&user)?;
    csrf_check(&user, &f.csrf)?;
    if !ns.starts_with("fleet-") || ns == st.0.config.system_namespace {
        return Err(AppError(
            StatusCode::BAD_REQUEST,
            "not a fleet namespace".into(),
        ));
    }
    if action == "resume" {
        let account = ns.strip_prefix("fleet-").unwrap_or_default().to_string();
        if account_named(&st, &account)
            .await?
            .is_some_and(|a| a.spec.blocked)
        {
            return Err(AppError(
                StatusCode::UNPROCESSABLE_ENTITY,
                "This account is blocked; unblock it before resuming machines.".into(),
            ));
        }
    }
    let api = Api::<Machine>::namespaced(st.0.kube.clone(), &ns);
    let res = match action.as_str() {
        "pause" | "resume" => api
            .patch(
                &name,
                &PatchParams::default(),
                &Patch::Merge(json!({"spec": {"paused": action == "pause"}})),
            )
            .await
            .map(|_| ()),
        "delete" => api
            .delete(&name, &DeleteParams::default())
            .await
            .map(|_| ()),
        "restore" | "restore-cancel" if st.0.config.backup.in_place_enabled() => {
            let request = if action == "restore" {
                Some(restore_request(
                    &f.as_of,
                    &f.from,
                    time::OffsetDateTime::now_utc(),
                )?)
            } else {
                None
            };
            api.patch(
                &name,
                &PatchParams::default(),
                &Patch::Merge(json!({"spec": {"restoreRequest": request}})),
            )
            .await
            .map(|_| ())
        }
        _ => return Err(AppError(StatusCode::NOT_FOUND, "unknown action".into())),
    };
    res.map_err(AppError::kube)?;
    st.0.audit
        .record(Audit::event(
            &user,
            &format!("admin.machine.{action}"),
            &format!("{ns}/{name}"),
            "",
        ))
        .await;
    Ok(Redirect::to("/admin").into_response())
}

/// An in-place restore request from the admin form: `as_of` RFC 3339 (or `YYYY-MM-DDTHH:MM` from a
/// datetime input, taken as UTC), `from` empty/`self` or a machine name.
pub fn restore_request(
    as_of: &str,
    from: &str,
    now: time::OffsetDateTime,
) -> Result<api::machine::RestoreRequest, AppError> {
    let bad = |m: &str| AppError(StatusCode::UNPROCESSABLE_ENTITY, m.into());
    let as_of = as_of.trim();
    let as_of = if as_of.is_empty() {
        None
    } else {
        let rfc = time::format_description::well_known::Rfc3339;
        let t = time::OffsetDateTime::parse(as_of, &rfc)
            .or_else(|_| time::OffsetDateTime::parse(&format!("{as_of}:00Z"), &rfc))
            .map_err(|_| bad("Restore as of: an RFC 3339 time, e.g. 2026-12-18T06:00:00Z."))?;
        Some(t.format(&rfc).unwrap_or_default())
    };
    let from = from.trim();
    if !from.is_empty()
        && from != api::backup::RESTORE_SELF
        && !api::backup::valid_machine_name(from)
    {
        return Err(bad("Restore from: self or a machine name."));
    }
    Ok(api::machine::RestoreRequest {
        id: format!("r-{}", now.unix_timestamp()),
        as_of,
        from: (!from.is_empty() && from != api::backup::RESTORE_SELF).then(|| from.to_string()),
    })
}

// ------------------------------------------------------------------ capacity

/// CPU quantity in millicores (`500m`, `2`, `1.5`).
pub fn cpu_millis(q: &str) -> Option<u64> {
    let q = q.trim();
    match q.strip_suffix('m') {
        Some(m) => m.parse().ok(),
        None => q.parse::<f64>().ok().map(|c| (c * 1000.0).round() as u64),
    }
}

/// Memory quantity in bytes (`16Gi`, `512Mi`, `1G`, `1000`).
pub fn mem_bytes(q: &str) -> Option<u64> {
    let q = q.trim();
    let split = q.find(|c: char| c.is_ascii_alphabetic()).unwrap_or(q.len());
    let (n, unit) = q.split_at(split);
    let n: f64 = n.parse().ok()?;
    let mul: f64 = match unit {
        "" => 1.0,
        "k" => 1e3,
        "M" => 1e6,
        "G" => 1e9,
        "T" => 1e12,
        "Ki" => 1024.0,
        "Mi" => 1024f64.powi(2),
        "Gi" => 1024f64.powi(3),
        "Ti" => 1024f64.powi(4),
        _ => return None,
    };
    Some((n * mul).round() as u64)
}

pub struct NodeRow {
    pub name: String,
    pub machines: usize,
    pub cpu: String,
    pub memory: String,
}

fn gib(b: u64) -> String {
    format!("{:.0} GiB", b as f64 / 1024f64.powi(3))
}

/// Per node: machines on it and their requests vs. the node's allocatable resources.
pub fn capacity(
    nodes: &[Node],
    machines: &[Machine],
    profiles: &[api::MachineProfile],
    cfg: &api::Config,
) -> Vec<NodeRow> {
    let mut rows: Vec<NodeRow> = nodes
        .iter()
        .map(|n| {
            let name = n.name_any();
            let alloc = n
                .status
                .as_ref()
                .and_then(|s| s.allocatable.clone())
                .unwrap_or_default();
            let on: Vec<&Machine> = machines
                .iter()
                .filter(|m| {
                    m.status.as_ref().and_then(|s| s.node.as_deref()) == Some(name.as_str())
                })
                .collect();
            let (mut cpu, mut mem) = (0u64, 0u64);
            for m in &on {
                let spec = profiles
                    .iter()
                    .find(|p| p.metadata.name.as_deref() == Some(m.spec.profile.as_str()))
                    .map(|p| p.spec.clone())
                    .unwrap_or_default();
                let e = api::profile::effective(&spec, cfg);
                cpu += cpu_millis(&e.cpu_request).unwrap_or(0);
                mem += mem_bytes(&e.memory_request).unwrap_or(0);
            }
            let a_cpu = alloc.get("cpu").and_then(|q| cpu_millis(&q.0)).unwrap_or(0);
            let a_mem = alloc
                .get("memory")
                .and_then(|q| mem_bytes(&q.0))
                .unwrap_or(0);
            NodeRow {
                name,
                machines: on.len(),
                cpu: format!("{:.1} / {:.1}", cpu as f64 / 1000.0, a_cpu as f64 / 1000.0),
                memory: format!("{} / {}", gib(mem), gib(a_mem)),
            }
        })
        .collect();
    rows.sort_by(|a, b| a.name.cmp(&b.name));
    rows
}

// ------------------------------------------------------------------ shared profiles

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restore_requests() {
        let now = time::OffsetDateTime::from_unix_timestamp(1_766_124_000).unwrap();
        let r = restore_request("", "self", now).ok().unwrap();
        assert_eq!(r.id, "r-1766124000");
        assert_eq!((r.as_of, r.from), (None, None));
        let r = restore_request("2026-12-18T06:00", "old", now)
            .ok()
            .unwrap();
        assert_eq!(r.as_of.as_deref(), Some("2026-12-18T06:00:00Z"));
        assert_eq!(r.from.as_deref(), Some("old"));
        assert!(restore_request("yesterday", "", now).is_err());
        assert!(restore_request("", "Bad_Name", now).is_err());
    }

    #[test]
    fn patches() {
        assert_eq!(
            admin_patch("5", "on").unwrap(),
            json!({"spec": {"limits": {"maxMachines": 5}, "shell": {"enabled": true}}})
        );
        assert_eq!(
            admin_patch("", "default").unwrap(),
            json!({"spec": {"limits": {"maxMachines": null}, "shell": {"enabled": null}}})
        );
        assert!(admin_patch("x", "on").is_err());
        assert!(admin_patch("1", "maybe").is_err());
    }

    #[test]
    fn quantities() {
        assert_eq!(cpu_millis("500m"), Some(500));
        assert_eq!(cpu_millis("2"), Some(2000));
        assert_eq!(cpu_millis("1.5"), Some(1500));
        assert_eq!(mem_bytes("16Gi"), Some(16 * 1024u64.pow(3)));
        assert_eq!(mem_bytes("1G"), Some(1_000_000_000));
        assert_eq!(mem_bytes("64Mi"), Some(64 * 1024 * 1024));
        assert_eq!(mem_bytes("lots"), None);
    }

    #[test]
    fn capacity_sums_requests() {
        let cfg = api::Config::from_vars([("FLEET_MULTICA_SERVER_URL", "http://m")]).unwrap();
        let node: Node = serde_json::from_value(json!({
            "metadata": {"name": "n1"},
            "status": {"allocatable": {"cpu": "16", "memory": "64Gi"}}
        }))
        .unwrap();
        let m = |node: &str, profile: &str| -> Machine {
            serde_json::from_value(json!({
                "apiVersion": "fleet.multica-community.github.io/v1alpha1", "kind": "Machine",
                "metadata": {"name": "m"},
                "spec": {"displayName": "m", "profile": profile},
                "status": {"node": node}
            }))
            .unwrap()
        };
        let big = api::MachineProfile::new(
            "big",
            serde_json::from_value(json!({"image": "i", "resources": {"cpuRequest": "2"}}))
                .unwrap(),
        );
        let rows = capacity(
            &[node],
            &[m("n1", "big"), m("n1", "default"), m("n2", "default")],
            &[big],
            &cfg,
        );
        assert_eq!(rows[0].machines, 2);
        assert_eq!(rows[0].cpu, "3.0 / 16.0"); // 2 + default request 1
        assert_eq!(rows[0].memory, "8 GiB / 64 GiB"); // 2 × default 4Gi
    }
}
