//! Machine profiles page (read-only). Profiles are declarative: admins manage `MachineProfile`
//! resources in the system namespace (`FLEET_SYSTEM_NAMESPACE`) with kubectl / GitOps; every
//! account may use every profile. The
//! portal never writes them; it lists them with their settings, validation result and usage.

use std::collections::BTreeMap;

use askama::Template;
use axum::Router;
use axum::extract::State;
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::get;
use kube::api::ListParams;
use kube::{Api, ResourceExt};

use api::{Account, Machine, MachineProfile};

use crate::session::{Session, User};
use crate::{AppError, AppState, page};

pub fn routes() -> Router<AppState> {
    Router::new().route("/profiles", get(list))
}

/// A machine on a profile and the runtimes Multica knows for it.
#[derive(Clone, Debug, PartialEq)]
pub struct ProfileMachine {
    pub name: String,
    pub runtimes: Vec<crate::machines::RuntimeView>,
    pub note: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ProfileRow {
    pub name: String,
    pub description: String,
    pub image: String,
    pub runtime_class: String,
    pub docker: bool,
    /// Names of `spec.egress` presets; empty = allow all egress.
    pub egress: Vec<String>,
    pub env: Vec<String>,
    /// CLIs offered to the daemon; empty = all of the image.
    pub clis: Vec<String>,
    pub max_concurrent_tasks: u32,
    /// Automatic workspace cleanup at task start below this free share of the disk (percent).
    pub min_free_disk_percent: u32,
    /// Automatic Docker prune of data unused for this many days (0 = off).
    pub docker_prune_unused_days: u32,
    /// `2 / 8 CPU · 4Gi / 16Gi` (request / limit).
    pub resources: String,
    /// `home 5Gi · data 100Gi · docker 50Gi`.
    pub storage: String,
    /// `key=value` node selector terms and toleration count, for admins.
    pub placement: Vec<String>,
    /// `Err(reason)` when machines cannot use the profile.
    pub valid: Result<(), String>,
    /// Machines of the viewer's account that use it.
    pub used_by: Vec<String>,
    /// The account's machines on this profile with their Multica runtimes (profiles page only).
    pub machines: Vec<ProfileMachine>,
}

pub fn row(p: &MachineProfile, cfg: &api::Config) -> ProfileRow {
    let s = &p.spec;
    let mut placement: Vec<String> = s
        .node_selector
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect();
    if !s.tolerations.is_empty() {
        placement.push(format!("{} toleration(s)", s.tolerations.len()));
    }
    let e = api::profile::effective(s, cfg);
    ProfileRow {
        clis: e.clis.clone(),
        max_concurrent_tasks: e.max_concurrent_tasks,
        min_free_disk_percent: e.min_free_disk_percent,
        docker_prune_unused_days: e.docker_prune_unused_days,
        resources: format!(
            "{} / {} CPU · {} / {} memory (request / limit)",
            e.cpu_request, e.cpu_limit, e.memory_request, e.memory_limit
        ),
        storage: match cfg.storage_layout {
            api::config::StorageLayout::Single => {
                format!("single disk {}", e.single_disk_size(s.docker.enabled))
            }
            api::config::StorageLayout::Split if s.docker.enabled => format!(
                "home {} · data {} · docker {}",
                e.home_size, e.data_size, e.docker_size
            ),
            api::config::StorageLayout::Split => {
                format!("home {} · data {}", e.home_size, e.data_size)
            }
            api::config::StorageLayout::HomeData if s.docker.enabled => format!(
                "home {} · data {} (incl. docker {})",
                e.home_size,
                e.data_pvc_size(cfg.storage_layout, true),
                e.docker_size
            ),
            api::config::StorageLayout::HomeData => {
                format!("home {} · data {}", e.home_size, e.data_size)
            }
        },
        name: p.name_any(),
        description: s.description.clone(),
        image: s.image.clone(),
        runtime_class: api::profile::runtime_class(s, cfg),
        docker: s.docker.enabled,
        egress: s.egress.iter().map(|p| p.name.clone()).collect(),
        env: s.env.keys().cloned().collect(),
        placement,
        valid: api::profile::validate(s, cfg),
        used_by: vec![],
        machines: vec![],
    }
}

/// All profiles (sorted), as machine forms offer them.
pub async fn shared(st: &AppState) -> Result<Vec<MachineProfile>, AppError> {
    let mut items =
        Api::<MachineProfile>::namespaced(st.0.kube.clone(), &st.0.config.system_namespace)
            .list(&ListParams::default())
            .await
            .map_err(AppError::kube)?
            .items;
    items.sort_by_key(|p| p.name_any());
    Ok(items)
}

#[derive(Template)]
#[template(path = "profiles.html")]
struct ListPage {
    csrf: Option<String>,
    user: Session,
    machine_usage: Option<crate::machines::NavUsage>,
    profiles: Vec<ProfileRow>,
}

async fn account(st: &AppState, user: &Session) -> Result<Result<Account, Response>, AppError> {
    Ok(st
        .0
        .account_of(user)
        .await?
        .ok_or_else(|| Redirect::to("/account").into_response()))
}

async fn list(State(st): State<AppState>, User(user): User) -> Result<Response, AppError> {
    let a = match account(&st, &user).await? {
        Ok(a) => a,
        Err(r) => return Ok(r),
    };
    let ns = api::account_namespace(&a.name_any());
    let machines = Api::<Machine>::namespaced(st.0.kube.clone(), &ns)
        .list(&ListParams::default())
        .await
        .map_err(AppError::kube)?
        .items;
    let views = futures_util::future::join_all(
        machines
            .iter()
            .map(|m| crate::machines::runtime_views(&st, &a, m)),
    )
    .await;
    let mut used: BTreeMap<String, Vec<ProfileMachine>> = BTreeMap::new();
    for (m, (runtimes, note)) in machines.iter().zip(views) {
        used.entry(m.spec.profile.clone())
            .or_default()
            .push(ProfileMachine {
                name: m.name_any(),
                runtimes,
                note,
            });
    }
    let profiles = shared(&st)
        .await?
        .iter()
        .map(|p| {
            let mut r = row(p, &st.0.config);
            r.machines = used.remove(&r.name).unwrap_or_default();
            r.used_by = r.machines.iter().map(|m| m.name.clone()).collect();
            r
        })
        .collect();
    let machine_usage = Some(crate::machines::usage_of(&a, machines.len(), &st.0.config));
    Ok(page(ListPage {
        csrf: Some(user.csrf.clone()),
        user,
        machine_usage,
        profiles,
    })?
    .into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> api::Config {
        api::Config::from_vars([("FLEET_MULTICA_SERVER_URL", "http://m")]).unwrap()
    }

    fn profile(yaml: &str) -> MachineProfile {
        let mut p = MachineProfile::new("p", serde_yaml::from_str(yaml).unwrap());
        p.metadata.namespace = Some(api::SYSTEM_NAMESPACE.into());
        p
    }

    #[test]
    fn rows_show_settings_and_validity() {
        let r = row(
            &profile(
                "image: img:1\ndescription: GPU box\nenv: {A: b}\negress: [{name: gateway}, {name: git}]\nnodeSelector: {gpu: 'true'}\ntolerations: [{key: gpu}]",
            ),
            &cfg(),
        );
        assert_eq!(r.description, "GPU box");
        assert_eq!(r.runtime_class, "kata-qemu");
        assert_eq!(r.env, ["A"]);
        assert_eq!(r.max_concurrent_tasks, 4);
        assert_eq!(r.min_free_disk_percent, 25);
        assert!(r.storage.contains("data 100Gi"), "{}", r.storage);
        assert_eq!(r.placement, ["gpu=true", "1 toleration(s)"]);
        assert_eq!(r.egress, ["gateway", "git"]);
        assert!(r.valid.is_ok());
        let bad = row(&profile("image: img:1\nruntimeClassName: runc"), &cfg());
        assert!(bad.valid.unwrap_err().contains("Kata"));
        let single = api::Config::from_vars([
            ("FLEET_MULTICA_SERVER_URL", "http://m"),
            ("FLEET_STORAGE_LAYOUT", "single"),
        ])
        .unwrap();
        let r = row(&profile("image: img:1"), &single);
        assert_eq!(r.storage, "single disk 155Gi");
    }
}
