//! Machines page: list with live phase (SSE), create, edit,
//! pause, resume, delete. Writes `Machine` objects only; the controller does the rest. A machine
//! is a name, a display name and a machine profile: CLIs, parallel tasks, CPU/memory and volume
//! sizes come from the profile, and changes that need a restart wait until no task runs.

use std::collections::HashMap;
use std::convert::Infallible;
use std::time::Duration;

use askama::Template;
use axum::extract::{Path, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Form, Router};
use futures_util::Stream;
use k8s_openapi::api::core::v1::{PersistentVolumeClaim, Pod};
use kube::api::{DeleteParams, ListParams, LogParams, Patch, PatchParams};
use kube::{Api, ResourceExt};
use serde::Deserialize;
use serde_json::json;

use api::machine::{RELEASED_ANNOTATION, RELEASED_LABEL, machine_of_pvc};
use api::{Account, Machine, MachineProfile, MachineSpec};

use crate::account::MANAGER;
use crate::session::{Session, User};
use crate::{AppError, AppState, page};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/", get(list))
        .route("/machines/rows", get(rows))
        .route("/machines/stream", get(stream))
        .route("/machines/new", get(new_form).post(create))
        .route("/machines/{name}/edit", get(edit_form).post(update))
        .route("/machines/{name}", get(detail))
        .route("/machines/{name}/running", get(running))
        .route("/machines/{name}/stats", get(stats))
        .route("/machines/{name}/logs", get(logs))
        .route("/machines/{name}/logs/download", get(logs_download))
        .route(
            "/machines/{name}/files",
            post(upload).layer(axum::extract::DefaultBodyLimit::max(2 * 1024 * 1024)),
        )
        .route("/machines/{name}/workspaces", get(workspaces))
        .route("/machines/{name}/workspaces/delete", post(workspace_delete))
        .route("/machines/{name}/maintenance", post(maintenance))
        .route("/machines/{name}/pause", post(pause))
        .route("/machines/{name}/resume", post(resume))
        .route("/machines/{name}/restart", post(restart))
        .route("/machines/{name}/delete", get(delete_confirm).post(delete))
        .route("/machines/{name}/restore", post(restore))
        .route("/volumes/{claim}/delete", post(volume_delete))
}

// ------------------------------------------------------------------ view

/// One table row.
#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    pub name: String,
    pub display_name: String,
    pub profile: String,
    pub phase: String,
    pub node: String,
    pub tasks: String,
    pub resources: String,
    pub pending: Vec<String>,
    pub paused: bool,
    pub problem: Option<String>,
}

/// `4 CPU · 16Gi` of a machine's profile (or a note when the profile is gone).
pub fn resources_of(profile: Option<&MachineProfile>, cfg: &api::Config) -> String {
    match profile {
        Some(p) => {
            let e = api::profile::effective(&p.spec, cfg);
            format!("{} CPU · {}", e.cpu_limit, e.memory_limit)
        }
        None => "profile missing".into(),
    }
}

pub fn row(m: &Machine, profiles: &[MachineProfile], cfg: &api::Config) -> Row {
    let st = m.status.clone().unwrap_or_default();
    let phase = if m.metadata.deletion_timestamp.is_some() {
        "Deleting".to_string()
    } else {
        format!("{:?}", st.phase)
    };
    let profile = profiles.iter().find(|p| p.name_any() == m.spec.profile);
    Row {
        name: m.name_any(),
        display_name: m.spec.display_name.clone(),
        profile: m.spec.profile.clone(),
        phase,
        node: st.node.unwrap_or_default(),
        tasks: st.active_tasks.map(|n| n.to_string()).unwrap_or_default(),
        resources: resources_of(profile, cfg),
        pending: st.pending_changes,
        paused: m.spec.paused,
        problem: st
            .conditions
            .iter()
            .find(|c| {
                c.status == "False"
                    && matches!(
                        c.reason.as_deref(),
                        Some(
                            "DrainFailed"
                                | "ApplyFailed"
                                | "StartTimeout"
                                | "AgentsBound"
                                | "ProfileNotFound"
                                | "ProfileInvalid"
                                | "HandoffPlacement"
                        )
                    )
            })
            .and_then(|c| c.message.clone()),
    }
}

#[derive(Template)]
#[template(path = "_machines_rows.html")]
struct RowsPartial {
    rows: Vec<Row>,
    token: String,
}

#[derive(Template)]
#[template(path = "machines.html")]
struct ListPage {
    csrf: Option<String>,
    user: Session,
    rows: Vec<Row>,
    token: String,
    can_create: bool,
    max_machines: u32,
    used_machines: usize,
    machine_usage: Option<NavUsage>,
    /// Volumes of deleted machines that are kept for a while (R4).
    kept: Vec<Kept>,
}

/// The session's account, or a redirect to onboarding.
async fn account(st: &AppState, user: &Session) -> Result<Result<Account, Response>, AppError> {
    Ok(st
        .0
        .account_of(user)
        .await?
        .ok_or_else(|| Redirect::to("/account").into_response()))
}

fn ns(a: &Account) -> String {
    api::account_namespace(&a.name_any())
}

fn max_machines(a: &Account, cfg: &api::Config) -> u32 {
    a.spec
        .limits
        .as_ref()
        .and_then(|l| l.max_machines)
        .unwrap_or(cfg.default_max_machines_per_user)
}

/// Used and allowed machines, shown in the sidebar's Machines menu.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NavUsage {
    pub used: usize,
    pub max: u32,
}

/// Usage from an already known account and machine count.
pub fn usage_of(a: &Account, used: usize, cfg: &api::Config) -> NavUsage {
    NavUsage {
        used,
        max: max_machines(a, cfg),
    }
}

/// Machine usage of an account (lists its machines).
pub async fn usage_for(st: &AppState, a: &Account) -> Result<NavUsage, AppError> {
    let ms = machines(st, a).await?;
    Ok(usage_of(a, ms.len(), &st.0.config))
}

/// Machine usage of the session's account; `None` when the login has no linked account yet.
pub async fn nav_usage(st: &AppState, user: &Session) -> Result<Option<NavUsage>, AppError> {
    let Some(a) = st.0.account_of(user).await? else {
        return Ok(None);
    };
    Ok(Some(usage_for(st, &a).await?))
}

async fn machines(st: &AppState, a: &Account) -> Result<Vec<Machine>, AppError> {
    let api: Api<Machine> = Api::namespaced(st.0.kube.clone(), &ns(a));
    let mut items = api
        .list(&ListParams::default())
        .await
        .map_err(AppError::kube)?
        .items;
    items.sort_by_key(|m| m.name_any());
    Ok(items)
}

/// A kept volume of a deleted machine.
#[derive(Clone, Debug, PartialEq)]
pub struct Kept {
    pub claim: String,
    pub machine: String,
    pub size: String,
    /// RFC 3339, as recorded by the controller.
    pub released: String,
    /// Empty when the volumes are kept forever.
    pub expires: String,
    pub expired: bool,
}

/// How long volumes of deleted machines are kept (account override, else installation default);
/// `None` = forever.
fn volume_retention(a: &Account, cfg: &api::Config) -> Option<std::time::Duration> {
    let d = a
        .spec
        .retention
        .as_ref()
        .and_then(|r| r.volumes.as_deref())
        .and_then(api::config::parse_duration)
        .unwrap_or(cfg.retention_volumes);
    (!d.is_zero()).then_some(d)
}

fn rfc3339(d: time::OffsetDateTime) -> String {
    d.format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default()
}

/// Kept volumes: PVCs the controller released on machine deletion, excluding volumes of a live
/// machine recreated under the same name (the controller clears its marker on apply).
async fn kept_volumes(
    st: &AppState,
    a: &Account,
    machines: &[Machine],
) -> Result<Vec<Kept>, AppError> {
    let items = match Api::<PersistentVolumeClaim>::namespaced(st.0.kube.clone(), &ns(a))
        .list(&ListParams::default().labels(&format!("{RELEASED_LABEL}=true")))
        .await
    {
        Ok(l) => l.items,
        Err(kube::Error::Api(e)) if e.code == 404 => vec![],
        Err(e) => return Err(AppError::kube(e)),
    };
    let retention = volume_retention(a, &st.0.config);
    let live: Vec<String> = machines.iter().map(|m| m.name_any()).collect();
    let mut out: Vec<Kept> = items
        .iter()
        .filter(|pvc| {
            let claim = pvc.name_any();
            !machine_of_pvc(&claim).is_some_and(|m| live.iter().any(|n| n == m))
        })
        .map(|pvc| {
            let claim = pvc.name_any();
            let released = pvc
                .annotations()
                .get(RELEASED_ANNOTATION)
                .cloned()
                .unwrap_or_default();
            let t = time::OffsetDateTime::parse(
                &released,
                &time::format_description::well_known::Rfc3339,
            )
            .ok();
            let expires = match (t, retention) {
                (Some(t), Some(d)) => {
                    let e = t + time::Duration::seconds(d.as_secs() as i64);
                    rfc3339(e)
                }
                _ => String::new(),
            };
            let expired = match (t, retention) {
                (Some(t), Some(d)) => {
                    t + time::Duration::seconds(d.as_secs() as i64)
                        <= time::OffsetDateTime::now_utc()
                }
                _ => false,
            };
            Kept {
                machine: machine_of_pvc(&claim).unwrap_or_default().to_string(),
                claim,
                size: pvc
                    .spec
                    .as_ref()
                    .and_then(|s| s.resources.as_ref())
                    .and_then(|r| r.requests.as_ref())
                    .and_then(|r| r.get("storage"))
                    .map(|q| q.0.clone())
                    .unwrap_or_default(),
                released,
                expires,
                expired,
            }
        })
        .collect();
    out.sort_by(|a, b| a.claim.cmp(&b.claim));
    Ok(out)
}

async fn list(State(st): State<AppState>, User(user): User) -> Result<Response, AppError> {
    let a = match account(&st, &user).await? {
        Ok(a) => a,
        Err(r) => return Ok(r),
    };
    let ms = machines(&st, &a).await?;
    let profiles = crate::profiles::shared(&st).await?;
    let max = max_machines(&a, &st.0.config);
    let machine_usage = usage_of(&a, ms.len(), &st.0.config);
    Ok(page(ListPage {
        csrf: Some(user.csrf.clone()),
        rows: ms.iter().map(|m| row(m, &profiles, &st.0.config)).collect(),
        token: user.csrf.clone(),
        can_create: (ms.len() as u32) < max,
        max_machines: max,
        used_machines: ms.len(),
        machine_usage: Some(machine_usage),
        kept: kept_volumes(&st, &a, &ms).await?,
        user,
    })?
    .into_response())
}

async fn render_rows(st: &AppState, user: &Session, a: &Account) -> Result<String, AppError> {
    let ms = machines(st, a).await?;
    let profiles = crate::profiles::shared(st).await?;
    Ok(RowsPartial {
        rows: ms.iter().map(|m| row(m, &profiles, &st.0.config)).collect(),
        token: user.csrf.clone(),
    }
    .render()?)
}

/// Table body only (fallback for clients without SSE, and tests).
async fn rows(State(st): State<AppState>, User(user): User) -> Result<Response, AppError> {
    let a = match account(&st, &user).await? {
        Ok(a) => a,
        Err(r) => return Ok(r),
    };
    Ok(Html(render_rows(&st, &user, &a).await?).into_response())
}

/// Live table: sends the rows whenever they change (polls the API every 3 s).
async fn stream(
    State(st): State<AppState>,
    User(user): User,
) -> Result<Sse<impl Stream<Item = Result<Event, Infallible>>>, Response> {
    let a = match account(&st, &user).await {
        Ok(Ok(a)) => a,
        Ok(Err(r)) => return Err(r),
        Err(e) => return Err(e.into_response()),
    };
    let s = futures_util::stream::unfold(
        (st, user, a, String::new()),
        |(st, user, a, last)| async move {
            loop {
                if let Ok(html) = render_rows(&st, &user, &a).await
                    && html != last
                {
                    let ev = Event::default().event("machines").data(html.clone());
                    return Some((Ok(ev), (st, user, a, html)));
                }
                tokio::time::sleep(Duration::from_secs(3)).await;
            }
        },
    );
    Ok(Sse::new(s).keep_alive(KeepAlive::default()))
}

// ------------------------------------------------------------------ form

#[derive(Clone, Debug, Default, Deserialize)]
pub struct MachineForm {
    pub csrf: String,
    #[serde(default)]
    pub name: String,
    pub profile: String,
    /// New machines with restore on create: `self`, `none` or another machine's name.
    #[serde(default)]
    pub restore_from: String,
}

impl MachineForm {
    fn from_machine(m: &Machine) -> Self {
        Self {
            csrf: String::new(),
            name: m.name_any(),
            profile: m.spec.profile.clone(),
            restore_from: m.spec.restore_from.clone().unwrap_or_default(),
        }
    }
}

/// Machine name: DNS label, short enough for `<name>-docker` PVCs and `<name>-0` pods.
pub fn valid_name(n: &str) -> bool {
    (1..=30).contains(&n.len())
        && n.starts_with(|c: char| c.is_ascii_lowercase())
        && !n.ends_with('-')
        && n.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Kubernetes quantity like `2`, `500m`, `16Gi`.
pub fn valid_quantity(q: &str) -> bool {
    api::config::parse_quantity(q).is_some()
}

/// Checks the form and builds the spec. `current` keeps fields this form does not edit (paused,
/// display name). A new machine's display name — its runtime name in Multica — is its name: one
/// field for both. `profiles` = names the user may pick.
pub fn spec_from_form(
    f: &MachineForm,
    current: Option<&MachineSpec>,
    profiles: &[String],
    restore: bool,
) -> Result<MachineSpec, String> {
    if !profiles.iter().any(|p| p == f.profile.trim()) {
        return Err("Pick one of the listed machine profiles.".into());
    }
    let mut spec = current.cloned().unwrap_or_default();
    if current.is_none() || spec.display_name.is_empty() {
        spec.display_name = f.name.trim().to_string();
    }
    // Only a new machine picks its restore source; the controller reads it once, when it creates
    // the volumes.
    if current.is_none() && restore {
        let from = f.restore_from.trim();
        let from = if from.is_empty() || from == f.name.trim() {
            api::backup::RESTORE_SELF
        } else {
            from
        };
        if from != api::backup::RESTORE_SELF
            && from != api::backup::RESTORE_NONE
            && !valid_name(from)
        {
            return Err("Restore home from: this machine, none, or a machine name.".into());
        }
        spec.restore_from = Some(from.to_string());
    }
    spec.profile = f.profile.trim().to_string();
    Ok(spec)
}

/// A machine profile as the form offers it.
pub struct ProfileChoice {
    pub name: String,
    pub description: String,
    /// `4 CPU · 16Gi · 100Gi data · Docker`.
    pub summary: String,
}

pub fn choice(p: &MachineProfile, cfg: &api::Config) -> ProfileChoice {
    let e = api::profile::effective(&p.spec, cfg);
    let storage = match cfg.storage_layout {
        api::config::StorageLayout::Single => {
            format!("{} single disk", e.single_disk_size(p.spec.docker.enabled))
        }
        api::config::StorageLayout::Split | api::config::StorageLayout::HomeData => format!(
            "{} data",
            e.data_pvc_size(cfg.storage_layout, p.spec.docker.enabled)
        ),
    };
    let mut summary = format!(
        "{} CPU · {} · {} · {} parallel tasks",
        e.cpu_limit, e.memory_limit, storage, e.max_concurrent_tasks
    );
    if p.spec.docker.enabled {
        summary.push_str(" · Docker");
    }
    if !e.clis.is_empty() {
        summary.push_str(&format!(" · {}", e.clis.join(", ")));
    }
    ProfileChoice {
        name: p.name_any(),
        description: p.spec.description.clone(),
        summary,
    }
}

#[derive(Template)]
#[template(path = "machine_form.html")]
struct FormPage {
    csrf: Option<String>,
    user: Session,
    machine_usage: Option<NavUsage>,
    form: MachineForm,
    profiles: Vec<ProfileChoice>,
    editing: bool,
    error: Option<String>,
    /// Restore on create is configured: show the restore choice (new machines only).
    restore: bool,
    /// Machine names to offer as a restore source (other machines, kept volumes).
    restore_choices: Vec<String>,
}

/// Profiles a machine may use: the declarative ones in the system namespace.
async fn profiles(st: &AppState) -> Result<Vec<MachineProfile>, AppError> {
    crate::profiles::shared(st).await
}

fn names(profiles: &[MachineProfile]) -> Vec<String> {
    profiles.iter().map(|p| p.name_any()).collect()
}

async fn form_page(
    st: &AppState,
    user: Session,
    form: MachineForm,
    profiles: &[MachineProfile],
    editing: bool,
    error: Option<String>,
) -> Result<Html<String>, AppError> {
    let machine_usage = nav_usage(st, &user).await?;
    let restore = !editing && st.0.config.backup.restore_enabled();
    let restore_choices = if restore {
        restore_choices(st, &user).await?
    } else {
        vec![]
    };
    page(FormPage {
        restore,
        restore_choices,
        csrf: Some(user.csrf.clone()),
        user,
        machine_usage,
        profiles: profiles.iter().map(|p| choice(p, &st.0.config)).collect(),
        editing,
        error,
        form,
    })
}

/// Restore sources the form offers: the account's machines and the machines of kept volumes (the
/// field also accepts any other name, e.g. a machine whose volumes are gone but whose backup is not).
async fn restore_choices(st: &AppState, user: &Session) -> Result<Vec<String>, AppError> {
    let Ok(a) = account(st, user).await? else {
        return Ok(vec![]);
    };
    let live = machines(st, &a).await?;
    let mut out: Vec<String> = live.iter().map(|m| m.name_any()).collect();
    out.extend(
        kept_volumes(st, &a, &live)
            .await?
            .into_iter()
            .map(|k| k.machine),
    );
    out.sort();
    out.dedup();
    Ok(out)
}

async fn new_form(State(st): State<AppState>, User(user): User) -> Result<Response, AppError> {
    if let Err(r) = account(&st, &user).await? {
        return Ok(r);
    }
    let profiles = profiles(&st).await?;
    let form = MachineForm {
        profile: profiles
            .first()
            .map(|p| p.name_any())
            .unwrap_or_else(|| "default".into()),
        ..Default::default()
    };
    Ok(form_page(&st, user, form, &profiles, false, None)
        .await?
        .into_response())
}

fn csrf_check(user: &Session, token: &str) -> Result<(), AppError> {
    if user.csrf_ok(token) {
        Ok(())
    } else {
        Err(AppError(StatusCode::FORBIDDEN, "invalid CSRF token".into()))
    }
}

fn ssa() -> PatchParams {
    PatchParams::apply(MANAGER).force()
}

async fn create(
    State(st): State<AppState>,
    User(user): User,
    Form(f): Form<MachineForm>,
) -> Result<Response, AppError> {
    csrf_check(&user, &f.csrf)?;
    let a = match account(&st, &user).await? {
        Ok(a) => a,
        Err(r) => return Ok(r),
    };
    let profiles = profiles(&st).await?;
    let existing = machines(&st, &a).await?;
    let name = f.name.trim().to_string();
    let error = if !valid_name(&name) {
        Some(
            "Name: lowercase letters, digits and -, starting with a letter, at most 30."
                .to_string(),
        )
    } else if existing.iter().any(|m| m.name_any() == name) {
        Some(format!("A machine named {name} exists already."))
    } else if existing.len() as u32 >= max_machines(&a, &st.0.config) {
        Some("You have reached your machine limit.".to_string())
    } else {
        None
    };
    let spec = match error.map(Err).unwrap_or_else(|| {
        spec_from_form(
            &f,
            None,
            &names(&profiles),
            st.0.config.backup.restore_enabled(),
        )
    }) {
        Ok(s) => s,
        Err(e) => {
            return Ok((
                StatusCode::UNPROCESSABLE_ENTITY,
                form_page(&st, user, f, &profiles, false, Some(e)).await?,
            )
                .into_response());
        }
    };
    let m = Machine::new(&name, spec);
    Api::<Machine>::namespaced(st.0.kube.clone(), &ns(&a))
        .patch(&name, &ssa(), &Patch::Apply(&m))
        .await
        .map_err(AppError::kube)?;
    audit(&st, &user, "machine.create", &a, &name, "").await;
    Ok(Redirect::to("/").into_response())
}

async fn get_machine(st: &AppState, a: &Account, name: &str) -> Result<Option<Machine>, AppError> {
    Api::<Machine>::namespaced(st.0.kube.clone(), &ns(a))
        .get_opt(name)
        .await
        .map_err(AppError::kube)
}

fn not_found() -> AppError {
    AppError(StatusCode::NOT_FOUND, "no such machine".into())
}

async fn edit_form(
    State(st): State<AppState>,
    User(user): User,
    Path(name): Path<String>,
) -> Result<Response, AppError> {
    let a = match account(&st, &user).await? {
        Ok(a) => a,
        Err(r) => return Ok(r),
    };
    let m = get_machine(&st, &a, &name).await?.ok_or_else(not_found)?;
    let profiles = profiles(&st).await?;
    Ok(form_page(
        &st,
        user,
        MachineForm::from_machine(&m),
        &profiles,
        true,
        None,
    )
    .await?
    .into_response())
}

async fn update(
    State(st): State<AppState>,
    User(user): User,
    Path(name): Path<String>,
    Form(mut f): Form<MachineForm>,
) -> Result<Response, AppError> {
    csrf_check(&user, &f.csrf)?;
    let a = match account(&st, &user).await? {
        Ok(a) => a,
        Err(r) => return Ok(r),
    };
    let m = get_machine(&st, &a, &name).await?.ok_or_else(not_found)?;
    let profiles = profiles(&st).await?;
    f.name = name.clone();
    let spec = match spec_from_form(&f, Some(&m.spec), &names(&profiles), false) {
        Ok(s) => s,
        Err(e) => {
            return Ok((
                StatusCode::UNPROCESSABLE_ENTITY,
                form_page(&st, user, f, &profiles, true, Some(e)).await?,
            )
                .into_response());
        }
    };
    let new = Machine::new(&name, spec);
    Api::<Machine>::namespaced(st.0.kube.clone(), &ns(&a))
        .patch(&name, &ssa(), &Patch::Apply(&new))
        .await
        .map_err(AppError::kube)?;
    audit(&st, &user, "machine.update", &a, &name, "").await;
    Ok(Redirect::to("/").into_response())
}

#[derive(Deserialize)]
struct CsrfOnly {
    csrf: String,
}

/// Small actions are merge patches: they must not take over the form's fields.
async fn audit(
    st: &AppState,
    user: &Session,
    action: &str,
    a: &Account,
    machine: &str,
    detail: &str,
) {
    st.0.audit
        .record(crate::audit::Audit::event(
            user,
            action,
            &format!("{}/{machine}", ns(a)),
            detail,
        ))
        .await;
}

async fn action(
    st: &AppState,
    user: &Session,
    name: &str,
    csrf: &str,
    what: &str,
    body: serde_json::Value,
) -> Result<Response, AppError> {
    csrf_check(user, csrf)?;
    let a = match account(st, user).await? {
        Ok(a) => a,
        Err(r) => return Ok(r),
    };
    get_machine(st, &a, name).await?.ok_or_else(not_found)?;
    Api::<Machine>::namespaced(st.0.kube.clone(), &ns(&a))
        .patch(name, &PatchParams::default(), &Patch::Merge(&body))
        .await
        .map_err(AppError::kube)?;
    audit(st, user, what, &a, name, "").await;
    Ok(Redirect::to("/").into_response())
}

async fn pause(
    State(st): State<AppState>,
    User(user): User,
    Path(name): Path<String>,
    Form(f): Form<CsrfOnly>,
) -> Result<Response, AppError> {
    action(
        &st,
        &user,
        &name,
        &f.csrf,
        "machine.pause",
        json!({"spec": {"paused": true}}),
    )
    .await
}

async fn resume(
    State(st): State<AppState>,
    User(user): User,
    Path(name): Path<String>,
    Form(f): Form<CsrfOnly>,
) -> Result<Response, AppError> {
    action(
        &st,
        &user,
        &name,
        &f.csrf,
        "machine.resume",
        json!({"spec": {"paused": false}}),
    )
    .await
}

/// Restarts a running machine: a new `spec.restartRequest` makes the controller drain the daemon
/// and replace the pod right away (running tasks get the drain grace period).
async fn restart(
    State(st): State<AppState>,
    User(user): User,
    Path(name): Path<String>,
    Form(f): Form<CsrfOnly>,
) -> Result<Response, AppError> {
    let now = time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default();
    action(
        &st,
        &user,
        &name,
        &f.csrf,
        "machine.restart",
        json!({"spec": {"restartRequest": now}}),
    )
    .await
}

#[derive(Template)]
#[template(path = "machine_delete.html")]
struct DeletePage {
    csrf: Option<String>,
    user: Session,
    machine_usage: Option<NavUsage>,
    name: String,
    keep_volumes: bool,
}

async fn delete_confirm(
    State(st): State<AppState>,
    User(user): User,
    Path(name): Path<String>,
) -> Result<Response, AppError> {
    let a = match account(&st, &user).await? {
        Ok(a) => a,
        Err(r) => return Ok(r),
    };
    get_machine(&st, &a, &name).await?.ok_or_else(not_found)?;
    let machine_usage = Some(usage_for(&st, &a).await?);
    Ok(page(DeletePage {
        csrf: Some(user.csrf.clone()),
        user,
        machine_usage,
        name,
        keep_volumes: st.0.config.storage_reclaim_policy == api::config::ReclaimPolicy::Retain,
    })?
    .into_response())
}

async fn delete(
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
    get_machine(&st, &a, &name).await?.ok_or_else(not_found)?;
    Api::<Machine>::namespaced(st.0.kube.clone(), &ns(&a))
        .delete(&name, &DeleteParams::default())
        .await
        .map_err(AppError::kube)?;
    audit(&st, &user, "machine.delete", &a, &name, "").await;
    Ok(Redirect::to("/").into_response())
}

/// Cancels a deletion that is stuck (typically: Multica refuses to delete the runtimes while
/// agents are bound to them). Kubernetes cannot clear a deletion timestamp, so the machine object
/// is let go without the controller's cleanup (the StatefulSet may be gone, but its volume is only
/// released by that cleanup) and created again with the same name and spec; the new
/// StatefulSet picks the kept volume up again and the daemon registers its runtimes again.
async fn restore(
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
    let machine = get_machine(&st, &a, &name).await?.ok_or_else(not_found)?;
    if machine.metadata.deletion_timestamp.is_none() {
        return Ok(Redirect::to(&format!("/machines/{name}")).into_response());
    }
    let api = Api::<Machine>::namespaced(st.0.kube.clone(), &ns(&a));
    api.patch(
        &name,
        &PatchParams::default(),
        &Patch::Merge(&json!({"metadata": {"finalizers": null}})),
    )
    .await
    .map_err(AppError::kube)?;
    let mut gone = false;
    for _ in 0..30 {
        if api.get_opt(&name).await.map_err(AppError::kube)?.is_none() {
            gone = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    if !gone {
        return Err(AppError(
            StatusCode::CONFLICT,
            "the machine is still being removed; try again in a moment".into(),
        ));
    }
    api.patch(
        &name,
        &ssa(),
        &Patch::Apply(&Machine::new(&name, machine.spec.clone())),
    )
    .await
    .map_err(AppError::kube)?;
    audit(&st, &user, "machine.restore", &a, &name, "").await;
    Ok(Redirect::to(&format!("/machines/{name}")).into_response())
}

/// Deletes one kept volume of a deleted machine ("delete now"); the retention sweep would do it
/// later anyway.
async fn volume_delete(
    State(st): State<AppState>,
    User(user): User,
    Path(claim): Path<String>,
    Form(f): Form<CsrfOnly>,
) -> Result<Response, AppError> {
    csrf_check(&user, &f.csrf)?;
    let a = match account(&st, &user).await? {
        Ok(a) => a,
        Err(r) => return Ok(r),
    };
    let Some(machine) = api::machine::machine_of_pvc(&claim) else {
        return Err(not_found());
    };
    if Api::<Machine>::namespaced(st.0.kube.clone(), &ns(&a))
        .get_opt(machine)
        .await
        .map_err(AppError::kube)?
        .is_some()
    {
        return Err(AppError(
            StatusCode::CONFLICT,
            "The machine still exists; delete it first.".into(),
        ));
    }
    let api = Api::<PersistentVolumeClaim>::namespaced(st.0.kube.clone(), &ns(&a));
    let pvc = api.get_opt(&claim).await.map_err(AppError::kube)?;
    let Some(_pvc) = pvc.filter(|p| {
        p.annotations().contains_key(RELEASED_ANNOTATION)
            && p.labels().get(RELEASED_LABEL).map(String::as_str) == Some("true")
    }) else {
        return Err(not_found());
    };
    api.delete(&claim, &DeleteParams::default())
        .await
        .map_err(AppError::kube)?;
    st.0.audit
        .record(crate::audit::Audit::event(
            &user,
            "volume.delete",
            &format!("{}/{claim}", ns(&a)),
            "",
        ))
        .await;
    Ok(Redirect::to("/").into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> api::Config {
        api::Config::from_vars([("FLEET_MULTICA_SERVER_URL", "http://m")]).unwrap()
    }

    fn form() -> MachineForm {
        MachineForm {
            csrf: "x".into(),
            name: "web".into(),
            profile: "default".into(),
            restore_from: String::new(),
        }
    }

    #[test]
    fn spec_from_form_restore_source() {
        let p = ["default".to_string()];
        let with = |from: &str| MachineForm {
            restore_from: from.into(),
            ..form()
        };
        let from = |f: MachineForm, restore: bool| {
            spec_from_form(&f, None, &p, restore).map(|s| s.restore_from)
        };
        assert_eq!(from(with(""), true), Ok(Some("self".into())));
        assert_eq!(from(with("web"), true), Ok(Some("self".into())));
        assert_eq!(from(with("none"), true), Ok(Some("none".into())));
        assert_eq!(from(with("old"), true), Ok(Some("old".into())));
        assert!(from(with("Bad_Name"), true).is_err());
        assert_eq!(from(with("old"), false), Ok(None), "restore off: not set");
        let cur = MachineSpec {
            restore_from: Some("old".into()),
            ..Default::default()
        };
        let s = spec_from_form(&with("none"), Some(&cur), &p, true).unwrap();
        assert_eq!(s.restore_from.as_deref(), Some("old"), "kept when editing");
    }

    #[test]
    fn names_and_quantities() {
        assert!(valid_name("web-1"));
        for bad in ["", "1web", "web-", "Web", "a_b", &"a".repeat(31)] {
            assert!(!valid_name(bad), "{bad}");
        }
        for ok in ["2", "500m", "16Gi", "1.5", "100G"] {
            assert!(valid_quantity(ok), "{ok}");
        }
        for bad in ["", "Gi", "0", "-1", "16gb", "1e3", "x"] {
            assert!(!valid_quantity(bad), "{bad}");
        }
    }

    #[test]
    fn retention_zero_is_forever() {
        let account = |retention: &str| -> Account {
            serde_yaml::from_str(&format!(
                r#"
apiVersion: fleet.multica-community.github.io/v1alpha1
kind: Account
metadata: {{name: alice}}
spec:
  owner: {{issuer: i, subject: s}}
  multica: {{userID: u, keySecretRef: {{namespace: fleet-system, name: k}}}}
  retention: {retention}
"#
            ))
            .unwrap()
        };
        let cfg = cfg();
        assert_eq!(volume_retention(&account("{volumes: '0'}"), &cfg), None);
        assert_eq!(
            volume_retention(&account("{volumes: 3d}"), &cfg),
            Some(std::time::Duration::from_secs(3 * 86_400))
        );
        assert_eq!(
            volume_retention(&account("{}"), &cfg),
            Some(cfg.retention_volumes)
        );
    }

    #[test]
    fn spec_from_form_checks_and_keeps_pause() {
        let p = ["default".to_string()];
        let cur = MachineSpec {
            paused: true,
            ..Default::default()
        };
        let s = spec_from_form(&form(), None, &p, false).unwrap();
        assert_eq!(
            s.display_name, "web",
            "a new machine's runtime name is its name"
        );
        let cur = MachineSpec {
            display_name: "Web box".into(),
            ..cur
        };
        let s = spec_from_form(&form(), Some(&cur), &p, true).unwrap();
        assert_eq!(s.display_name, "Web box", "kept when editing");
        assert_eq!(s.profile, "default");
        assert!(s.paused);
        let err = |f: MachineForm| spec_from_form(&f, None, &p, false).unwrap_err();
        assert!(
            err(MachineForm {
                profile: "other".into(),
                ..form()
            })
            .contains("profile")
        );
    }

    #[test]
    fn rows() {
        let mut m = Machine::new(
            "web",
            MachineSpec {
                display_name: "Web".into(),
                profile: "default".into(),
                ..Default::default()
            },
        );
        m.status = Some(api::MachineStatus {
            phase: api::MachinePhase::UpdatePending,
            active_tasks: Some(2),
            pending_changes: vec!["image".into()],
            ..Default::default()
        });
        let r = row(&m, &[], &cfg());
        assert_eq!(r.resources, "profile missing");
        let p = MachineProfile::new(
            "default",
            serde_yaml::from_str("image: i\nresources: {cpuLimit: '4'}\nmaxConcurrentTasks: 2")
                .unwrap(),
        );
        let r = row(&m, std::slice::from_ref(&p), &cfg());
        assert_eq!(r.phase, "UpdatePending");
        assert_eq!(r.tasks, "2");
        assert_eq!(r.resources, "4 CPU · 16Gi");
        let c = choice(&p, &cfg());
        assert!(
            c.summary
                .starts_with("4 CPU · 16Gi · 100Gi data · 2 parallel tasks · Docker"),
            "{}",
            c.summary
        );
        assert_eq!(r.pending, ["image"]);
    }
}

// ------------------------------------------------------------------ machine page

/// A runtime of the machine as Multica reports it.
#[derive(Clone, Debug, PartialEq)]
pub struct RuntimeView {
    pub name: String,
    pub provider: String,
    pub online: bool,
    pub status: String,
}

#[derive(Template)]
#[template(path = "machine.html")]
struct DetailPage {
    csrf: Option<String>,
    user: Session,
    machine_usage: Option<NavUsage>,
    row: Row,
    image: String,
    profile: Option<ProfileChoice>,
    status: Result<crate::agent::AgentStatus, String>,
    disk: Result<Vec<crate::agent::DiskUsage>, String>,
    notice: Option<String>,
    error: Option<String>,
    shell: bool,
    online: bool,
    /// Backup state of the volumes (`status.backups`); empty without backups.
    backups: Vec<api::machine::VolumeBackup>,
}

fn machine_online(m: &Machine) -> bool {
    m.status
        .as_ref()
        .is_some_and(|s| s.phase != api::MachinePhase::Paused)
        && m.metadata.deletion_timestamp.is_none()
}

/// The machine's runtimes with name, CLI and status from Multica (one call per workspace).
pub(crate) async fn runtime_views(
    st: &AppState,
    a: &Account,
    m: &Machine,
) -> (Vec<RuntimeView>, Option<String>) {
    let refs = m.status.clone().unwrap_or_default().runtimes;
    if refs.is_empty() {
        return (vec![], None);
    }
    let fallback = || -> Vec<RuntimeView> {
        refs.iter()
            .map(|r| RuntimeView {
                name: if r.provider.is_empty() {
                    "runtime".into()
                } else {
                    r.provider.clone()
                },
                provider: r.provider.clone(),
                online: false,
                status: "unknown".into(),
            })
            .collect()
    };
    let c = match crate::agents::client(st, a).await {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(machine = %m.name_any(), status = e.0.as_u16(), error = %e.1, "building Multica client for runtime view failed");
            return (fallback(), Some(e.1));
        }
    };
    let mut workspaces: Vec<&str> = refs.iter().map(|r| r.workspace_id.as_str()).collect();
    workspaces.sort();
    workspaces.dedup();
    let mut out = vec![];
    for ws in workspaces {
        match c.my_runtimes(ws).await {
            Ok(list) => out.extend(
                list.into_iter()
                    .filter(|r| refs.iter().any(|x| x.id == r.id))
                    .map(|r| RuntimeView {
                        name: r.custom_name.unwrap_or(r.name),
                        provider: r.provider,
                        online: r.status == "online",
                        status: r.status,
                    }),
            ),
            Err(e) => {
                tracing::warn!(machine = %m.name_any(), ws, error = %e, "listing Multica runtimes failed");
                return (
                    fallback(),
                    Some(format!("Multica did not answer ({})", e.reason())),
                );
            }
        }
    }
    out.sort_by(|a, b| a.provider.cmp(&b.provider));
    (out, None)
}

async fn detail_page(
    st: &AppState,
    user: Session,
    a: &Account,
    m: &Machine,
    notice: Option<String>,
    error: Option<String>,
) -> Result<Html<String>, AppError> {
    let namespace = ns(a);
    let name = m.name_any();
    let online = machine_online(m);
    let ((status, disk), profiles) = tokio::join!(
        async {
            if online {
                tokio::join!(
                    st.0.agent_status(&namespace, &name),
                    st.0.agent_disk(&namespace, &name)
                )
            } else {
                (
                    Err("machine is not running".into()),
                    Err("machine is not running".into()),
                )
            }
        },
        crate::profiles::shared(st),
    );
    let profiles = profiles?;
    let ms = m.status.clone().unwrap_or_default();
    let machine_usage = Some(usage_for(st, a).await?);
    page(DetailPage {
        csrf: Some(user.csrf.clone()),
        machine_usage,
        shell: crate::terminal::shell_allowed(a, &user, &st.0.config),
        user,
        row: row(m, &profiles, &st.0.config),
        profile: profiles
            .iter()
            .find(|p| p.name_any() == m.spec.profile)
            .map(|p| choice(p, &st.0.config)),
        image: ms.image.unwrap_or_default(),
        status,
        disk,
        notice,
        error,
        online,
        backups: m
            .status
            .as_ref()
            .map(|s| s.backups.clone())
            .unwrap_or_default(),
    })
}

/// One running task as the machine page shows it.
pub struct RunningView {
    pub cli: String,
    pub model: String,
    pub agent: String,
    /// Link to the agent's Activity tab; empty when the agent is unknown.
    pub href: String,
    /// `HOME-22 · Title`, or the issue id when Multica does not know it.
    pub issue: String,
    pub running: String,
    pub cpu: String,
    pub memory: String,
    pub children: String,
    pub context: Option<crate::context::ContextView>,
}

#[derive(Template)]
#[template(path = "_machine_running.html")]
struct RunningPartial {
    tasks: Vec<RunningView>,
    error: Option<String>,
}

/// What runs on the machine right now (reloaded by the page every few seconds): agent CLIs from
/// fleet-agent, named with the agent and issue from Multica.
async fn running(
    State(st): State<AppState>,
    User(user): User,
    Path(name): Path<String>,
) -> Result<Response, AppError> {
    let a = match account(&st, &user).await? {
        Ok(a) => a,
        Err(r) => return Ok(r),
    };
    let m = get_machine(&st, &a, &name).await?.ok_or_else(not_found)?;
    if !machine_online(&m) {
        return Ok(Html(
            RunningPartial {
                tasks: vec![],
                error: Some("The machine is not running.".into()),
            }
            .render()?,
        )
        .into_response());
    }
    let (namespace, account_name) = (ns(&a), a.name_any());
    let (found, stored) = tokio::join!(
        st.0.agent_tasks(&namespace, &name),
        crate::secrets::load_profiles(&st, &account_name)
    );
    let stored = stored.unwrap_or_default();
    let default_threshold = st.0.config.handoff_direct_max_tokens;
    let (raw, error) = match found {
        Ok(t) => (t.tasks, t.error),
        Err(e) => (vec![], Some(e)),
    };
    // agent names and issues from Multica (best effort)
    let mut agents: HashMap<String, String> = HashMap::new();
    let mut issues: HashMap<String, String> = HashMap::new();
    if !raw.is_empty()
        && let Ok(c) = crate::agents::client(&st, &a).await
    {
        let mut workspaces: Vec<&str> = raw
            .iter()
            .map(|t| t.workspace_id.as_str())
            .filter(|w| !w.is_empty())
            .collect();
        workspaces.sort();
        workspaces.dedup();
        for ws in workspaces {
            if let Ok(list) = c.agents(ws).await {
                agents.extend(list.into_iter().map(|ag| (ag.id, ag.name)));
            }
        }
        for t in raw.iter().filter(|t| !t.agent_id.is_empty()) {
            if let Ok(runs) = c.agent_tasks(&t.workspace_id, &t.agent_id, 20).await
                && let Some(run) = runs.iter().find(|r| r.id == t.task_id)
                && !run.issue_identifier.is_empty()
            {
                issues.insert(
                    t.task_id.clone(),
                    format!("{} · {}", run.issue_identifier, run.issue_title),
                );
            }
        }
    }
    let tasks = raw
        .iter()
        .map(|t| RunningView {
            cli: t.cli.clone(),
            model: t.model.clone(),
            agent: agents.get(&t.agent_id).cloned().unwrap_or_default(),
            href: if t.agent_id.is_empty() || t.workspace_id.is_empty() {
                String::new()
            } else {
                format!("/agents/{}?ws={}#activity", t.agent_id, t.workspace_id)
            },
            issue: issues
                .get(&t.task_id)
                .cloned()
                .unwrap_or_else(|| t.issue_id.chars().take(8).collect()),
            running: crate::usage::duration(t.running_seconds),
            cpu: format!("{:.0}%", t.cpu),
            memory: crate::agent::human(&t.rss),
            children: t.children.join(", "),
            context: crate::context::of_task(
                t,
                crate::context::threshold_of(&stored, &t.agent_id, default_threshold),
            ),
        })
        .collect();
    Ok(Html(RunningPartial { tasks, error }.render()?).into_response())
}

#[derive(Template)]
#[template(path = "_machine_stats.html")]
struct StatsPartial {
    tiles: Vec<crate::machine_stats::Tile>,
    window: String,
    error: Option<String>,
}

/// Usage charts of the machine (reloaded by the page every few seconds, HOME-43).
async fn stats(
    State(st): State<AppState>,
    User(user): User,
    Path(name): Path<String>,
) -> Result<Response, AppError> {
    let a = match account(&st, &user).await? {
        Ok(a) => a,
        Err(r) => return Ok(r),
    };
    let m = get_machine(&st, &a, &name).await?.ok_or_else(not_found)?;
    let (stats, error) = if !machine_online(&m) {
        (None, Some("The machine is not running.".to_string()))
    } else {
        match st.0.agent_stats(&ns(&a), &name).await {
            Ok(s) if s.history.is_empty() => {
                (Some(s), Some("Collecting the first samples…".to_string()))
            }
            Ok(s) => (Some(s), None),
            Err(e) if e.contains("404") => {
                tracing::warn!(machine = %name, error = %e, "machine stats endpoint not available");
                (
                    None,
                    Some(
                        "Usage charts need a newer machine image; they appear after the next update."
                            .into(),
                    ),
                )
            }
            Err(e) => {
                tracing::warn!(machine = %name, error = %e, "reading machine stats failed");
                (None, Some(e))
            }
        }
    };
    let stats = stats.unwrap_or_default();
    let window = if stats.history.is_empty() {
        String::new()
    } else {
        crate::machine_stats::window(&stats)
    };
    Ok(Html(
        StatsPartial {
            tiles: crate::machine_stats::tiles(&stats),
            window,
            error,
        }
        .render()?,
    )
    .into_response())
}

async fn detail(
    State(st): State<AppState>,
    User(user): User,
    Path(name): Path<String>,
) -> Result<Response, AppError> {
    let a = match account(&st, &user).await? {
        Ok(a) => a,
        Err(r) => return Ok(r),
    };
    let m = get_machine(&st, &a, &name).await?.ok_or_else(not_found)?;
    Ok(detail_page(&st, user, &a, &m, None, None)
        .await?
        .into_response())
}

/// Upload into the agent's home (e.g. a CLI credentials file); forwarded to fleet-agent.
async fn upload(
    State(st): State<AppState>,
    User(user): User,
    Path(name): Path<String>,
    mut form: axum::extract::Multipart,
) -> Result<Response, AppError> {
    let (mut csrf, mut path, mut data) = (String::new(), String::new(), None);
    while let Ok(Some(field)) = form.next_field().await {
        match field.name() {
            Some("csrf") => csrf = field.text().await.unwrap_or_default(),
            Some("path") => path = field.text().await.unwrap_or_default(),
            Some("file") => {
                let file_name = field.file_name().map(String::from);
                let bytes = field.bytes().await.map_err(|_| {
                    AppError(
                        StatusCode::PAYLOAD_TOO_LARGE,
                        "file too large (max 1 MiB)".into(),
                    )
                })?;
                data = Some((file_name, bytes.to_vec()));
            }
            _ => {}
        }
    }
    csrf_check(&user, &csrf)?;
    let a = match account(&st, &user).await? {
        Ok(a) => a,
        Err(r) => return Ok(r),
    };
    let m = get_machine(&st, &a, &name).await?.ok_or_else(not_found)?;
    let Some((file_name, bytes)) = data else {
        return Ok(
            detail_page(&st, user, &a, &m, None, Some("Choose a file.".into()))
                .await?
                .into_response(),
        );
    };
    let path = match path.trim() {
        "" => file_name.unwrap_or_default(),
        p => p.to_string(),
    };
    let result = if bytes.len() > 1024 * 1024 {
        Err("file too large (max 1 MiB)".to_string())
    } else {
        st.0.agent_upload(&ns(&a), &name, &path, bytes).await
    };
    let outcome = if result.is_ok() {
        path.clone()
    } else {
        format!("{path} (failed)")
    };
    audit(&st, &user, "machine.upload", &a, &name, &outcome).await;
    let (notice, error) = match result {
        Ok(()) => (Some(format!("Saved ~/{path}.")), None),
        Err(e) => (None, Some(format!("Upload failed: {e}"))),
    };
    let status = if error.is_some() {
        StatusCode::UNPROCESSABLE_ENTITY
    } else {
        StatusCode::OK
    };
    Ok((status, detail_page(&st, user, &a, &m, notice, error).await?).into_response())
}

// ------------------------------------------------------------ logs

/// Container whose stdout/stderr is the machine pod's log: entrypoint, `fleet-agent` and the
/// daemon (its `daemon.log`/`daemon.err.log` are followed into the container output).
const LOG_CONTAINER: &str = "machine";

#[derive(Template)]
#[template(path = "_machine_logs.html")]
struct LogsPartial {
    machine: String,
    log: String,
    error: Option<String>,
    tail_lines: u32,
}

/// Reads the log of the machine's pod (`<machine>-0`, container `machine`). Errors are logged with
/// the pod/namespace and mapped to a user-facing requirement (no pod = 404, other failure = 503).
async fn read_log(
    st: &AppState,
    a: &Account,
    machine: &str,
    tail_lines: Option<i64>,
) -> Result<String, (StatusCode, String)> {
    let namespace = ns(a);
    let pod = format!("{machine}-0");
    let api: Api<Pod> = Api::namespaced(st.0.kube.clone(), &namespace);
    let params = LogParams {
        container: Some(LOG_CONTAINER.into()),
        tail_lines,
        ..Default::default()
    };
    match api.logs(&pod, &params).await {
        Ok(log) => Ok(log),
        Err(kube::Error::Api(e)) if e.code == 404 => {
            tracing::debug!(machine, %namespace, %pod, error = %e, "machine pod log not available");
            Err((
                StatusCode::NOT_FOUND,
                "This machine has no running pod right now (it may be paused, stopped or restarting)."
                    .into(),
            ))
        }
        Err(e) => {
            tracing::warn!(machine, %namespace, %pod, tail_lines = ?tail_lines, error = %e, "reading machine pod log failed");
            Err((
                StatusCode::SERVICE_UNAVAILABLE,
                "Could not read the machine log right now; please try again.".into(),
            ))
        }
    }
}

/// `GET /machines/{name}/logs`: log tab content (the tail, refreshed by its button).
async fn logs(
    State(st): State<AppState>,
    User(user): User,
    Path(name): Path<String>,
) -> Result<Response, AppError> {
    let a = match account(&st, &user).await? {
        Ok(a) => a,
        Err(r) => return Ok(r),
    };
    get_machine(&st, &a, &name).await?.ok_or_else(not_found)?;
    let lines = st.0.config.portal_machine_log_lines;
    let (log, error) = match read_log(&st, &a, &name, Some(i64::from(lines))).await {
        Ok(log) => (log, None),
        Err((_, message)) => (String::new(), Some(message)),
    };
    Ok(Html(
        LogsPartial {
            machine: name,
            log,
            error,
            tail_lines: lines,
        }
        .render()?,
    )
    .into_response())
}

/// `GET /machines/{name}/logs/download`: the full current pod log as a text attachment.
async fn logs_download(
    State(st): State<AppState>,
    User(user): User,
    Path(name): Path<String>,
) -> Result<Response, AppError> {
    let a = match account(&st, &user).await? {
        Ok(a) => a,
        Err(r) => return Ok(r),
    };
    get_machine(&st, &a, &name).await?.ok_or_else(not_found)?;
    let log = read_log(&st, &a, &name, None)
        .await
        .map_err(|(status, message)| AppError(status, message))?;
    audit(&st, &user, "machine.logs.download", &a, &name, "").await;
    let disposition = HeaderValue::from_str(&format!("attachment; filename=\"{name}.log\""))
        .map_err(|_| AppError(StatusCode::BAD_REQUEST, "invalid machine name".into()))?;
    Ok((
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/plain; charset=utf-8"),
            ),
            (header::CONTENT_DISPOSITION, disposition),
            (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
        ],
        log,
    )
        .into_response())
}

// ------------------------------------------------------------ workspaces

#[derive(Template)]
#[template(path = "_machine_workspaces.html")]
struct WorkspacesPartial {
    user: Session,
    name: String,
    workspaces: Vec<crate::agent::WorkspaceData>,
    total: String,
    task_count: usize,
    /// Task directories something is using right now.
    in_use_count: usize,
    error: Option<String>,
}

/// Workspace data of the machine (lazy-loaded by the Workspaces tab: scanning can take seconds).
async fn workspaces(
    State(st): State<AppState>,
    User(user): User,
    Path(name): Path<String>,
) -> Result<Response, AppError> {
    let a = match account(&st, &user).await? {
        Ok(a) => a,
        Err(r) => return Ok(r),
    };
    let m = get_machine(&st, &a, &name).await?.ok_or_else(not_found)?;
    let (workspaces, error) = if machine_online(&m) {
        match st.0.agent_workspaces(&ns(&a), &name).await {
            Ok(w) => (w.workspaces, None),
            Err(e) => (vec![], Some(e)),
        }
    } else {
        (vec![], Some("The machine is not running.".into()))
    };
    let total = crate::agent::human(&workspaces.iter().map(|w| w.size_bytes).sum());
    let task_count = workspaces.iter().map(|w| w.tasks.len()).sum();
    let in_use_count = workspaces
        .iter()
        .flat_map(|w| &w.tasks)
        .filter(|t| t.in_use)
        .count();
    Ok(Html(
        WorkspacesPartial {
            user,
            name,
            workspaces,
            total,
            task_count,
            in_use_count,
            error,
        }
        .render()?,
    )
    .into_response())
}

#[derive(Deserialize)]
struct WorkspaceDeleteForm {
    csrf: String,
    /// Workspace directory; with `task` one task directory of it. Empty with `older_than_days`
    /// set = every idle task directory unused for that many days.
    #[serde(default)]
    dir: String,
    #[serde(default)]
    task: String,
    #[serde(default)]
    older_than_days: Option<u32>,
}

async fn workspace_delete(
    State(st): State<AppState>,
    User(user): User,
    Path(name): Path<String>,
    Form(f): Form<WorkspaceDeleteForm>,
) -> Result<Response, AppError> {
    csrf_check(&user, &f.csrf)?;
    let a = match account(&st, &user).await? {
        Ok(a) => a,
        Err(r) => return Ok(r),
    };
    let m = get_machine(&st, &a, &name).await?.ok_or_else(not_found)?;
    let namespace = ns(&a);
    // what to delete: confirmation is the directory name itself (the user confirmed in the dialog)
    let items: Result<Vec<serde_json::Value>, String> = if !f.dir.is_empty() {
        Ok(vec![if f.task.is_empty() {
            json!({"dir": f.dir, "confirm": f.dir})
        } else {
            json!({"dir": f.dir, "task": f.task, "confirm": f.task})
        }])
    } else if let Some(days) = f.older_than_days {
        let min_age = f64::from(days) * 86400.0;
        st.0.agent_workspaces(&namespace, &name).await.map(|w| {
            w.workspaces
                .iter()
                .flat_map(|ws| {
                    ws.tasks
                        .iter()
                        .filter(|t| {
                            t.deletable && t.last_activity_seconds.is_some_and(|s| s >= min_age)
                        })
                        .map(|t| json!({"dir": ws.dir, "task": t.name, "confirm": t.name}))
                })
                .collect()
        })
    } else {
        Err("Nothing selected.".into())
    };
    let result = match items {
        Ok(items) if items.is_empty() => Ok(None),
        Ok(items) => {
            st.0.agent_post::<crate::agent::DeleteOutcome>(
                &namespace,
                &name,
                "/v1/workspaces/delete",
                &json!({"items": items}),
                Duration::from_secs(330),
            )
            .await
            .map(Some)
        }
        Err(e) => Err(e),
    };
    let (notice, error) = match &result {
        Ok(None) => (Some("Nothing to delete.".to_string()), None),
        Ok(Some(o)) => {
            let freed: u64 = o
                .deleted
                .iter()
                .filter_map(|d| d["size_bytes"].as_u64())
                .sum();
            let mut msg = format!(
                "Deleted {} director{} ({}).",
                o.deleted.len(),
                if o.deleted.len() == 1 { "y" } else { "ies" },
                crate::agent::human(&freed)
            );
            if !o.skipped.is_empty() || !o.failed.is_empty() {
                let why: Vec<String> = o
                    .skipped
                    .iter()
                    .chain(&o.failed)
                    .filter_map(|e| e["error"].as_str().map(String::from))
                    .collect();
                msg.push_str(&format!(" Not deleted: {}.", why.join("; ")));
            }
            (Some(msg), None)
        }
        Err(e) => (None, Some(format!("Delete failed: {e}"))),
    };
    let detail = if !f.dir.is_empty() {
        format!("{}/{}", f.dir, f.task)
    } else {
        format!("older than {} days", f.older_than_days.unwrap_or_default())
    };
    audit(
        &st,
        &user,
        "machine.workspace_delete",
        &a,
        &name,
        &format!("{detail}{}", if error.is_some() { " (failed)" } else { "" }),
    )
    .await;
    Ok(detail_page(&st, user, &a, &m, notice, error)
        .await?
        .into_response())
}

#[derive(Deserialize)]
struct MaintenanceForm {
    csrf: String,
    action: String,
    #[serde(default)]
    older_than: Option<u32>,
    #[serde(default)]
    all_images: Option<String>,
    #[serde(default)]
    volumes: Option<String>,
}

/// Docker prune / Nix garbage collection on the machine.
async fn maintenance(
    State(st): State<AppState>,
    User(user): User,
    Path(name): Path<String>,
    Form(f): Form<MaintenanceForm>,
) -> Result<Response, AppError> {
    csrf_check(&user, &f.csrf)?;
    let a = match account(&st, &user).await? {
        Ok(a) => a,
        Err(r) => return Ok(r),
    };
    let m = get_machine(&st, &a, &name).await?.ok_or_else(not_found)?;
    let older = f.older_than.unwrap_or(0).min(100_000);
    let (body, label) = match f.action.as_str() {
        "docker-prune" => (
            json!({"action": "docker-prune", "older_than_hours": older,
                "all_images": f.all_images.is_some(), "volumes": f.volumes.is_some()}),
            "Docker prune",
        ),
        "nix-gc" => (
            json!({"action": "nix-gc", "older_than_days": older}),
            "Nix garbage collection",
        ),
        _ => return Err(AppError(StatusCode::BAD_REQUEST, "unknown action".into())),
    };
    let result =
        st.0.agent_post::<serde_json::Value>(
            &ns(&a),
            &name,
            "/v1/maintenance",
            &body,
            Duration::from_secs(930),
        )
        .await;
    let (notice, error) = match &result {
        Ok(v) if v["ok"].as_bool() == Some(true) => {
            let out = v["output"].as_str().unwrap_or_default();
            let last = out
                .lines()
                .rev()
                .find(|l| !l.trim().is_empty())
                .unwrap_or("done");
            (Some(format!("{label}: {last}")), None)
        }
        Ok(v) => (
            None,
            Some(format!(
                "{label} failed: {}",
                v["error"].as_str().unwrap_or("unknown error")
            )),
        ),
        Err(e) => (None, Some(format!("{label} failed: {e}"))),
    };
    audit(
        &st,
        &user,
        "machine.maintenance",
        &a,
        &name,
        &format!(
            "{} {}",
            f.action,
            if error.is_some() { "(failed)" } else { "" }
        ),
    )
    .await;
    Ok(detail_page(&st, user, &a, &m, notice, error)
        .await?
        .into_response())
}
