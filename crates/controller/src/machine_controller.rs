//! Reconcile loop of `Machine`: updates/restarts and pausing.
//!
//! Each round gathers an [`Observed`] (StatefulSet, pod, fleet-agent `/v1/status`, updates running
//! elsewhere), asks [`decide`] what to do, drains through fleet-agent, applies the StatefulSet and
//! writes the status. Deletion (finalizer, see [`cleanup_step`]): drain, delete the StatefulSet,
//! wait for the pod to be gone, delete the machine's runtimes in Multica with the account's key
//! (the recorded `status.runtimes` plus every runtime Multica lists with the machine's device name).

use std::sync::Arc;
use std::time::Duration;

use api::machine::{OverheadRecreate, RuntimeRef};
use api::{
    Account, Condition, MACHINE_LABEL, Machine, MachinePhase, MachineProfile, MachineProfileSpec,
    MachineStatus,
};
use futures::StreamExt;
use k8s_openapi::api::apps::v1::StatefulSet;
use k8s_openapi::api::core::v1::{Container, PersistentVolumeClaim, Pod, Secret, Service};
use k8s_openapi::api::networking::v1::NetworkPolicy;
use k8s_openapi::api::node::v1::RuntimeClass;
use k8s_openapi::apimachinery::pkg::api::resource::Quantity;
use k8s_openapi::jiff::Timestamp;
use kube::api::{Api, DeleteParams, ListParams, Patch, PatchParams, PostParams, Preconditions};
use kube::runtime::WatchStreamExt;
use kube::runtime::controller::{Action, Controller};
use kube::runtime::finalizer::{Event, finalizer};
use kube::runtime::watcher;
use kube::{Resource, ResourceExt};
use serde_json::{Value, json};
use tracing::{info, warn};

use crate::Ctx;
use crate::account::{KEY_SECRET, MANAGER};
use crate::machine::{
    HASH_ANNOTATION, RELEASED_ANNOTATION, RELEASED_LABEL, RESTART_ANNOTATION, agent_secret_name,
    agent_token_secret, data_mode_mismatch, desired_keeping, device_name, egress_name,
    machine_of_pvc, pvc_name, validate_profile,
};
use crate::machine_state::{Observed, Plan, Wanted, decide};
use crate::metrics::{MachineMetrics, unix_of};
use crate::overhead::QuotaOverhead;

/// Name of the machine's container in the pod template.
const MAIN_CONTAINER: &str = "machine";

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("kubernetes: {0}")]
    Kube(#[from] kube::Error),
    #[error("token: {0}")]
    Token(#[from] std::io::Error),
    #[error("finalizer: {0}")]
    Finalizer(#[source] Box<kube::runtime::finalizer::Error<Error>>),
    /// A step of the deletion is not done yet. It must be an error: kube-runtime removes the
    /// finalizer as soon as the cleanup closure returns `Ok`, whatever `Action` it carries
    /// (cluster test R3).
    #[error("cleanup pending: {0}")]
    CleanupPending(String),
}

/// The cleanup asked to run again later (not a failure: no warning, shorter requeue).
pub fn cleanup_pending_duration(e: &Error) -> Option<Duration> {
    let inner = match e {
        Error::CleanupPending(_) => return Some(Duration::from_secs(10)),
        Error::Finalizer(f) => f.as_ref(), // kube-runtime wraps the closure's error
        _ => return None,
    };
    match inner {
        kube::runtime::finalizer::Error::ApplyFailed(e)
        | kube::runtime::finalizer::Error::CleanupFailed(e) => match e {
            Error::CleanupPending(_) => Some(Duration::from_secs(10)),
            _ => None,
        },
        _ => None,
    }
}

pub const FINALIZER: &str = "fleet.multica-community.github.io/machine";

pub async fn run(ctx: Arc<Ctx>) {
    let client = ctx.client.clone();
    let metrics = ctx.metrics.clone();
    metrics.machines_loop.start();
    let owned = watcher::Config::default().labels(MACHINE_LABEL);
    Controller::new(
        Api::<Machine>::all(client.clone()),
        watcher::Config::default(),
    )
    .owns(Api::<StatefulSet>::all(client.clone()), owned)
    // blocking/unblocking an account changes how its machines are reconciled (effective pause
    // and force stop); account writes are rare, so reconcile all machines when one changes
    .reconcile_all_on(
        watcher(Api::<Account>::all(client), watcher::Config::default())
            .touched_objects()
            .filter_map(|r| async move { r.ok().map(|_| ()) }),
    )
    // a changed RuntimeClass overhead never reaches existing pods: recreate idle ones (HOME-124);
    // backoff: a missing RBAC rule must not turn the watch into a busy loop
    .reconcile_all_on(
        watcher(
            Api::<RuntimeClass>::all(ctx.client.clone()),
            watcher::Config::default(),
        )
        .default_backoff()
        .touched_objects()
        .filter_map(|r| async move { r.ok().map(|_| ()) }),
    )
    .with_config(crate::controller_config())
    .shutdown_on_signal()
    .run(reconcile, error_policy, ctx)
    .for_each(|res| {
        let metrics = metrics.clone();
        async move {
            let l = &metrics.machines_loop;
            match res {
                Ok((obj, _)) => {
                    l.reconciled(true);
                    info!(machine = %obj.name, ns = ?obj.namespace, "reconciled")
                }
                // a queued reconcile for a machine that is already gone (e.g. after its deletion)
                Err(kube::runtime::controller::Error::ObjectNotFound(obj)) => {
                    l.reconciled(true);
                    metrics.remove_machine(obj.namespace.as_deref().unwrap_or_default(), &obj.name);
                    tracing::debug!(machine = %obj.name, ns = ?obj.namespace, "gone, skipped")
                }
                Err(kube::runtime::controller::Error::ReconcilerFailed(e, obj))
                    if cleanup_pending_duration(&e).is_some() =>
                {
                    l.reconciled(true);
                    tracing::debug!(%obj, "deletion in progress")
                }
                Err(e) => {
                    l.reconciled(false);
                    warn!("machine reconcile failed: {e}")
                }
            }
        }
    })
    .await;
    metrics.machines_loop.stop();
}

fn error_policy(machine: Arc<Machine>, err: &Error, _: Arc<Ctx>) -> Action {
    let name = machine.name_any();
    let ns = machine.namespace().unwrap_or_default();
    if let Some(d) = cleanup_pending_duration(err) {
        tracing::debug!(machine = %name, %ns, error = %err, "machine cleanup pending");
        return Action::requeue(d);
    }
    warn!(machine = %name, %ns, error = %err, "machine reconcile failed");
    Action::requeue(Duration::from_secs(30))
}

fn ssa() -> PatchParams {
    PatchParams::apply(MANAGER).force()
}

/// Account of a machine namespace `fleet-<account>`.
pub fn account_of_namespace(ns: &str) -> Option<&str> {
    ns.strip_prefix("fleet-").filter(|a| !a.is_empty())
}

/// What fleet-agent's `/v1/status` reported.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AgentStatus {
    pub daemon_reachable: bool,
    pub active_tasks: Option<i64>,
    pub runtimes: Vec<RuntimeRef>,
}

/// Parses fleet-agent's `/v1/status` (daemon `/health` under `daemon`).
pub fn parse_agent_status(v: &Value) -> AgentStatus {
    let runtimes = v["daemon"]["workspaces"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|ws| {
            let ws_id = ws["id"].as_str().unwrap_or_default().to_string();
            ws["runtimes"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(move |id| RuntimeRef {
                    id: id.into(),
                    workspace_id: ws_id.clone(),
                    ..Default::default()
                })
        })
        .collect();
    AgentStatus {
        daemon_reachable: v["daemon_reachable"].as_bool().unwrap_or(false),
        active_tasks: v["active_task_count"].as_i64(),
        runtimes,
    }
}

/// Another update may start: fewer than `max` other machines are draining or restarting.
pub fn update_slot_free(all: &[Machine], me: &Machine, max: u32) -> bool {
    let busy = all
        .iter()
        .filter(|m| m.namespace() != me.namespace() || m.name_any() != me.name_any())
        .filter(|m| {
            m.status.as_ref().is_some_and(|s| {
                matches!(s.phase, MachinePhase::Draining | MachinePhase::Restarting)
            })
        })
        .count();
    busy < max as usize
}

fn duration_since(t: Timestamp, now: Timestamp) -> Duration {
    let ms = now.as_millisecond().saturating_sub(t.as_millisecond());
    Duration::from_millis(ms.max(0) as u64)
}

/// Builds the decision input from what the API server and fleet-agent returned.
pub fn observe(
    sts: Option<&StatefulSet>,
    pod: Option<&Pod>,
    agent: &AgentStatus,
    prev: &MachineStatus,
    slot_free: bool,
    now: Timestamp,
) -> Observed {
    let Some(sts) = sts else {
        return Observed {
            update_slot_free: slot_free,
            ..Default::default()
        };
    };
    let ready = sts
        .status
        .as_ref()
        .and_then(|s| s.ready_replicas)
        .unwrap_or(0);
    let starting_for = pod
        .filter(|_| ready == 0)
        .and_then(|p| p.metadata.creation_timestamp.as_ref())
        .map(|t| duration_since(t.0, now));
    Observed {
        exists: true,
        running_hash: sts
            .spec
            .as_ref()
            .and_then(|s| s.template.metadata.as_ref())
            .and_then(|m| m.annotations.as_ref())
            .and_then(|a| a.get(HASH_ANNOTATION))
            .cloned(),
        running_restart: sts
            .spec
            .as_ref()
            .and_then(|s| s.template.metadata.as_ref())
            .and_then(|m| m.annotations.as_ref())
            .and_then(|a| a.get(RESTART_ANNOTATION))
            .cloned(),
        replicas: sts.spec.as_ref().and_then(|s| s.replicas).unwrap_or(1),
        ready,
        daemon_reachable: agent.daemon_reachable,
        active_tasks: agent.active_tasks,
        // Drain and apply happen in the same round, so a later round never owes a drain.
        drain_requested: false,
        waiting_for: prev
            .update_waiting_since
            .as_deref()
            .and_then(|s| s.parse::<Timestamp>().ok())
            .map(|t| duration_since(t, now)),
        starting_for,
        update_slot_free: slot_free,
        // set by the caller (RuntimeClass and quota)
        overhead_outdated: false,
        overhead_quota_ready: false,
    }
}

/// Phase shown to users. A drained pod keeps terminating (grace period = drain timeout) and its
/// replacement starts afterwards; both count against the parallel update limit.
pub fn shown_phase(plan: MachinePhase, prev: MachinePhase, pod_terminating: bool) -> MachinePhase {
    use MachinePhase::*;
    match plan {
        Online | Starting if pod_terminating => Draining,
        Starting if matches!(prev, Draining | Restarting) => Restarting,
        p => p,
    }
}

fn main_container(sts: &StatefulSet) -> Option<&Container> {
    sts.spec
        .as_ref()?
        .template
        .spec
        .as_ref()?
        .containers
        .iter()
        .find(|c| c.name == MAIN_CONTAINER)
}

/// What a pending restart would change, for `status.pendingChanges`. Compares only fields the
/// API server does not default, so a running StatefulSet does not show phantom changes.
pub fn pending_changes(current: &StatefulSet, wanted: &StatefulSet) -> Vec<String> {
    let mut out = Vec::new();
    let (c, w) = (main_container(current), main_container(wanted));
    if c.and_then(|c| c.image.as_ref()) != w.and_then(|w| w.image.as_ref()) {
        out.push("image".to_string());
    }
    if c.and_then(|c| c.resources.as_ref()) != w.and_then(|w| w.resources.as_ref()) {
        out.push("resources".to_string());
    }
    let plain_env = |c: Option<&Container>| -> Vec<(String, Option<String>)> {
        c.and_then(|c| c.env.as_ref())
            .into_iter()
            .flatten()
            .map(|e| (e.name.clone(), e.value.clone()))
            .collect()
    };
    if plain_env(c) != plain_env(w) || c.map(|c| &c.env_from) != w.map(|w| &w.env_from) {
        out.push("env".to_string());
    }
    let pod = |s: &StatefulSet| {
        s.spec
            .as_ref()
            .and_then(|s| s.template.spec.as_ref())
            .map(|p| {
                (
                    p.runtime_class_name.clone(),
                    p.node_selector.clone(),
                    p.tolerations.clone(),
                )
            })
    };
    if pod(current) != pod(wanted) {
        out.push("profile".to_string());
    }
    let restart = |s: &StatefulSet| {
        s.spec
            .as_ref()
            .and_then(|s| s.template.metadata.as_ref())
            .and_then(|m| m.annotations.as_ref())
            .and_then(|a| a.get(RESTART_ANNOTATION).cloned())
    };
    if restart(current) != restart(wanted) {
        out.push("restart".to_string());
    }
    if out.is_empty() {
        out.push("podTemplate".to_string());
    }
    out
}

/// The machine's profile: profiles are declarative, admin-managed resources in the system
/// namespace only.
/// The pod's overhead compared with its RuntimeClass (fixed at pod creation, see
/// [`crate::overhead`]).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct OverheadCheck {
    /// RuntimeClass of the pod.
    pub runtime_class: String,
    /// `(pod, RuntimeClass)` overhead, formatted, when they differ.
    pub drift: Option<(String, String)>,
    /// The controller already deleted a pod for this overhead and the current pod still differs:
    /// do not delete again (no loop when Kubernetes does not apply the value).
    pub not_applied: bool,
    /// The pod has the RuntimeClass's overhead: a recorded recreation is done.
    pub current: bool,
}

/// `rc` is the pod's RuntimeClass (`None`: missing or unreadable, then nothing happens).
pub fn overhead_check(
    pod: Option<&Pod>,
    rc: Option<&RuntimeClass>,
    prev: Option<&OverheadRecreate>,
) -> OverheadCheck {
    let Some(pod) = pod.filter(|p| p.metadata.deletion_timestamp.is_none()) else {
        return OverheadCheck::default();
    };
    let spec = pod.spec.as_ref();
    let runtime_class = spec
        .and_then(|s| s.runtime_class_name.clone())
        .unwrap_or_default();
    let Some(rc) = rc.filter(|_| !runtime_class.is_empty()) else {
        return OverheadCheck {
            runtime_class,
            ..Default::default()
        };
    };
    let have = spec.and_then(|s| s.overhead.clone()).unwrap_or_default();
    let drift = crate::overhead::drift(&have, Some(rc));
    let uid = pod.metadata.uid.as_deref().unwrap_or_default();
    let not_applied = drift
        .as_ref()
        .is_some_and(|(_, want)| prev.is_some_and(|r| r.pod_uid == uid || &r.overhead == want));
    OverheadCheck {
        runtime_class,
        current: drift.is_none(),
        drift,
        not_applied,
    }
}

/// The quota `hard` already holds `required` (a missing quota or entry limits nothing).
pub fn quota_covers(
    hard: Option<&std::collections::BTreeMap<String, Quantity>>,
    required: &[(String, Quantity)],
) -> bool {
    let q = |v: &Quantity| api::config::parse_quantity(&v.0).unwrap_or(0.0);
    required.iter().all(|(k, need)| {
        hard.and_then(|h| h.get(k))
            .is_none_or(|have| q(have) + 0.5 >= q(need))
    })
}

/// Condition `PodOverhead` while the pod's overhead differs from its RuntimeClass.
pub fn overhead_condition(
    c: &OverheadCheck,
    deleted: bool,
    quota_ready: bool,
) -> Option<Condition> {
    let (have, want) = c.drift.as_ref()?;
    let what = format!(
        "pod overhead {have} differs from RuntimeClass {} ({want})",
        c.runtime_class
    );
    let (reason, msg) = if c.not_applied {
        (
            "NotApplied",
            format!(
                "{what}, although the controller already recreated the pod for it; not recreated \
                 again: check the RuntimeClass and admission webhooks"
            ),
        )
    } else if deleted {
        (
            "Recreating",
            format!("{what}: pod deleted, the StatefulSet recreates it"),
        )
    } else if !quota_ready {
        (
            "WaitingForQuota",
            format!("{what}: waiting for the account quota to reserve the new overhead"),
        )
    } else {
        (
            "Outdated",
            format!("{what}: the pod is recreated as soon as no task runs"),
        )
    };
    Some(Condition::new("PodOverhead", false, reason, msg))
}

async fn load_profile(ctx: &Ctx, name: &str) -> Result<Option<MachineProfileSpec>, Error> {
    Ok(
        Api::<MachineProfile>::namespaced(ctx.client.clone(), &ctx.config.system_namespace)
            .get_opt(name)
            .await?
            .map(|p| p.spec),
    )
}

/// The fleet-agent token; the Secret is created once with a random token.
/// Token Secret mounted into the pod; kept equal to the token derived from the installation key.
async fn agent_token(ctx: &Ctx, machine: &Machine, ns: &str) -> Result<String, Error> {
    let api = Api::<Secret>::namespaced(ctx.client.clone(), ns);
    let name = agent_secret_name(&machine.name_any());
    let token = api::agent_token(&ctx.agent_key, ns, &machine.name_any());
    match api.get_opt(&name).await? {
        Some(s) if secret_field(s.clone(), "token").as_deref() == Some(token.as_str()) => {}
        Some(_) => {
            // Installation key rotated: update the Secret; fleet-agent reads the mounted file on
            // every request, so running machines pick up the new token without a pod restart.
            api.patch(
                &name,
                &ssa(),
                &Patch::Apply(&agent_token_secret(machine, &token)),
            )
            .await?;
        }
        None => {
            api.create(&PostParams::default(), &agent_token_secret(machine, &token))
                .await?;
        }
    }
    Ok(token)
}

fn secret_field(secret: Secret, key: &str) -> Option<String> {
    secret
        .data
        .and_then(|mut d| d.remove(key))
        .map(|b| String::from_utf8_lossy(&b.0).into_owned())
}

fn agent_url(machine: &str, ns: &str) -> String {
    api::agent_url(ns, machine)
}

async fn agent_status(ctx: &Ctx, url: &str, token: &str) -> AgentStatus {
    let res = async {
        ctx.http
            .get(format!("{url}/v1/status"))
            .bearer_auth(token)
            .send()
            .await?
            .error_for_status()?
            .json::<Value>()
            .await
    }
    .await;
    match res {
        Ok(v) => parse_agent_status(&v),
        Err(e) => {
            tracing::warn!(url, error = %e, "fleet-agent status request failed");
            AgentStatus::default()
        }
    }
}

async fn agent_drain(ctx: &Ctx, url: &str, token: &str) -> Result<(), String> {
    let r = ctx
        .http
        .post(format!("{url}/v1/drain"))
        .bearer_auth(token)
        .send()
        .await
        .map_err(|e| e.to_string())?;
    r.error_for_status().map(|_| ()).map_err(|e| e.to_string())
}

/// Server-side applies the machine's PVCs; failures become the `StorageApplied` condition instead of
/// stopping the reconcile (the pod keeps its current volumes).
/// Requested size of a claim.
fn requested(
    pvc: &PersistentVolumeClaim,
) -> Option<&k8s_openapi::apimachinery::pkg::api::resource::Quantity> {
    pvc.spec
        .as_ref()?
        .resources
        .as_ref()?
        .requests
        .as_ref()?
        .get("storage")
}

/// Volumes only grow: when the profile asks for less than an existing claim has, the claim keeps
/// its size (Kubernetes refuses to shrink a PVC anyway).
pub fn keep_larger(
    mut wanted: PersistentVolumeClaim,
    existing: Option<&PersistentVolumeClaim>,
) -> PersistentVolumeClaim {
    let size = |q: &k8s_openapi::apimachinery::pkg::api::resource::Quantity| {
        api::config::parse_quantity(&q.0)
    };
    if let (Some(have), Some(want)) = (existing.and_then(requested), requested(&wanted).cloned())
        && size(have).zip(size(&want)).is_some_and(|(h, w)| h > w)
        && let Some(r) = wanted
            .spec
            .as_mut()
            .and_then(|s| s.resources.as_mut())
            .and_then(|r| r.requests.as_mut())
    {
        r.insert("storage".into(), have.clone());
    }
    wanted
}

/// A volume's `dataSource` / `dataSourceRef` are immutable and set only on create: keep what the
/// existing claim has, so server-side apply never tries to drop them.
pub fn keep_data_source(
    mut wanted: PersistentVolumeClaim,
    existing: Option<&PersistentVolumeClaim>,
) -> PersistentVolumeClaim {
    let have = existing.and_then(|e| e.spec.as_ref());
    if let Some(spec) = wanted.spec.as_mut() {
        spec.data_source = have.and_then(|h| h.data_source.clone());
        spec.data_source_ref = have.and_then(|h| h.data_source_ref.clone());
    }
    wanted
}

async fn apply_volumes(
    ctx: &Ctx,
    ns: &str,
    account: &str,
    machine_obj: &Machine,
    pvcs: &[PersistentVolumeClaim],
) -> (Condition, Vec<api::machine::VolumeBackup>) {
    let machine_name = machine_obj.name_any();
    let machine = machine_name.as_str();
    let mut backups = vec![];
    let api = Api::<PersistentVolumeClaim>::namespaced(ctx.client.clone(), ns);
    let mut errors = vec![];
    // restic credentials (`FLEET_BACKUP_SECRET_REF`), read once per round
    let backup_source = if ctx.config.backup.restic() && ctx.config.backup.enabled() {
        match crate::backup::source_secret(ctx).await {
            Ok(s) => s,
            Err(e) => {
                warn!(%ns, error = %e, "reading backup secret failed");
                errors.push(e);
                None
            }
        }
    } else {
        None
    };
    for pvc in pvcs {
        let name = pvc.name_any();
        let volume = name
            .strip_prefix(machine)
            .and_then(|v| v.strip_prefix('-'))
            .unwrap_or_default()
            .to_string();
        let existing = match api.get_opt(&name).await {
            Ok(e) => e,
            Err(e) => {
                warn!(pvc = %name, %ns, error = %e, "reading volume failed");
                errors.push(format!("{name}: {e}"));
                continue;
            }
        };
        let released = existing.as_ref().is_some_and(|p| {
            p.annotations().contains_key(RELEASED_ANNOTATION)
                || p.labels().get(RELEASED_LABEL).map(String::as_str) == Some("true")
        });
        let mut pvc = keep_data_source(
            keep_larger(pvc.clone(), existing.as_ref()),
            existing.as_ref(),
        );
        if existing.is_none() && ctx.config.backup.selects(&volume) {
            let size = requested(&pvc).map(|q| q.0.clone()).unwrap_or_default();
            let class = pvc
                .spec
                .as_ref()
                .and_then(|s| s.storage_class_name.clone())
                .unwrap_or_default();
            let secret_name = api::backup::restic_secret(&name);
            let vars = api::backup::BackupVars {
                namespace: ns,
                pvc: &name,
                machine,
                account,
                volume: &volume,
                size: &size,
                source_machine: machine,
                restic_secret: &secret_name,
                storage_class: &class,
                request: "",
                restore_as_of: "",
            };
            match crate::backup::prepare_restore(ctx, machine_obj, vars, backup_source.as_ref())
                .await
            {
                Ok(r) => {
                    if let Some(spec) = pvc.spec.as_mut() {
                        spec.data_source_ref = r;
                    }
                }
                Err(e) => {
                    warn!(pvc = %name, %ns, error = %e, "preparing restore failed; volume not created");
                    errors.push(format!("{name}: {e} (volume not created)"));
                    continue;
                }
            }
        }
        let pvc = &pvc;
        let applied = match api.patch(&name, &ssa(), &Patch::Apply(pvc)).await {
            Ok(p) => p,
            Err(e) => {
                warn!(pvc = %name, %ns, error = %e, "applying volume failed");
                errors.push(format!("{name}: {e}"));
                continue;
            }
        };
        if ctx.config.backup.selects(&volume) {
            let size = requested(&applied).map(|q| q.0.clone()).unwrap_or_default();
            let class = applied
                .spec
                .as_ref()
                .and_then(|s| s.storage_class_name.clone())
                .unwrap_or_default();
            let secret_name = api::backup::restic_secret(&name);
            let vars = api::backup::BackupVars {
                namespace: ns,
                pvc: &name,
                machine,
                account,
                volume: &volume,
                size: &size,
                source_machine: machine,
                restic_secret: &secret_name,
                storage_class: &class,
                request: "",
                restore_as_of: "",
            };
            if let Some(src) = backup_source.as_ref()
                && let Some(repo) = ctx.config.backup.repository_for(&vars)
            {
                let secret = crate::backup::restic_secret(
                    src,
                    &secret_name,
                    ns,
                    &name,
                    &repo,
                    crate::backup::pvc_owner(&applied),
                );
                if let Err(e) = crate::backup::apply_secret(ctx, &secret).await {
                    warn!(pvc = %name, %ns, error = %e, "applying restic secret failed");
                    errors.push(e);
                }
            }
            let (state, errs) = crate::backup::apply_objects(ctx, &applied, &vars).await;
            errors.extend(errs);
            let restored = applied
                .spec
                .as_ref()
                .is_some_and(|s| s.data_source_ref.is_some());
            let restored_from = restored
                .then(|| {
                    ctx.config
                        .backup
                        .restore_source(machine, machine_obj.spec.restore_from.as_deref())
                        .ok()
                        .flatten()
                })
                .flatten();
            if let Some(mut b) = state.or_else(|| {
                restored_from.is_some().then(|| api::machine::VolumeBackup {
                    volume: volume.clone(),
                    ..Default::default()
                })
            }) {
                b.restored_from = restored_from;
                backups.push(b);
            }
        }
        if released {
            // A recreated machine reuses the kept PVC: it is in use again, not a kept volume.
            let clear = json!({"metadata": {
                "annotations": {RELEASED_ANNOTATION: null},
                "labels": {RELEASED_LABEL: null},
            }});
            if let Err(e) = api
                .patch(&name, &PatchParams::default(), &Patch::Merge(&clear))
                .await
            {
                warn!(pvc = %name, %ns, error = %e, "clearing released marker failed");
                errors.push(format!("{name}: clearing release marker: {e}"));
            }
        }
    }
    (storage_condition(&errors), backups)
}

fn storage_condition(errors: &[String]) -> Condition {
    if errors.is_empty() {
        Condition::new("StorageApplied", true, "Applied", "volumes match the spec")
    } else {
        Condition::new("StorageApplied", false, "ApplyFailed", errors.join("; "))
    }
}

async fn write_status(ctx: &Ctx, machine: &Machine, status: &MachineStatus) -> Result<(), Error> {
    ctx.metrics.set_machine(
        &machine.namespace().unwrap_or_default(),
        &machine.name_any(),
        machine_metrics(machine, status),
    );
    let body = json!({
        "apiVersion": "fleet.multica-community.github.io/v1alpha1",
        "kind": "Machine",
        "status": status,
    });
    Api::<Machine>::namespaced(ctx.client.clone(), &machine.namespace().unwrap_or_default())
        .patch_status(&machine.name_any(), &ssa(), &Patch::Apply(body))
        .await?;
    Ok(())
}

/// What `/metrics` shows of a machine.
pub fn machine_metrics(machine: &Machine, status: &MachineStatus) -> MachineMetrics {
    MachineMetrics {
        phase: status.phase,
        active_tasks: status.active_tasks,
        update_waiting_since: status.update_waiting_since.as_deref().and_then(unix_of),
        deleting_since: machine
            .metadata
            .deletion_timestamp
            .as_ref()
            .and_then(|t| u64::try_from(t.0.as_second()).ok()),
        backups: status
            .backups
            .iter()
            .filter_map(|b| Some((b.volume.clone(), unix_of(b.last_sync_time.as_deref()?)?)))
            .collect(),
    }
}

/// Keeps the running machine as is and reports why the spec cannot be applied.
async fn not_ready(
    ctx: &Ctx,
    machine: &Machine,
    prev: &MachineStatus,
    reason: &str,
    message: String,
) -> Result<Action, Error> {
    warn!(
        machine = %machine.name_any(),
        ns = %machine.namespace().unwrap_or_default(),
        %reason,
        %message,
        "machine not ready"
    );
    let status = MachineStatus {
        conditions: vec![Condition::new("Ready", false, reason, message)],
        observed_generation: machine.meta().generation,
        ..prev.clone()
    };
    write_status(ctx, machine, &status).await?;
    Ok(Action::requeue(Duration::from_secs(60)))
}

async fn reconcile(machine: Arc<Machine>, ctx: Arc<Ctx>) -> Result<Action, Error> {
    let api =
        Api::<Machine>::namespaced(ctx.client.clone(), &machine.namespace().unwrap_or_default());
    let res = finalizer(&api, FINALIZER, machine, |event| async {
        match event {
            Event::Apply(m) => apply(m, &ctx).await,
            Event::Cleanup(m) => {
                let (ns, name) = (m.namespace().unwrap_or_default(), m.name_any());
                let mut status = m.status.clone().unwrap_or_default();
                status.phase = MachinePhase::Draining;
                ctx.metrics
                    .set_machine(&ns, &name, machine_metrics(&m, &status));
                let r = cleanup(&m, &ctx).await;
                if r.is_ok() {
                    ctx.metrics.remove_machine(&ns, &name);
                }
                r
            }
        }
    })
    .await;
    match res {
        Err(e) if finalizer_already_gone(&e) => Ok(Action::await_change()),
        r => r.map_err(|e| Error::Finalizer(Box::new(e))),
    }
}

/// A second reconcile ran the cleanup after the first one had already removed the finalizer and
/// the object is gone: the removal's `404` means the job is done.
fn finalizer_already_gone(e: &kube::runtime::finalizer::Error<Error>) -> bool {
    use kube::runtime::finalizer::Error as F;
    matches!(e, F::RemoveFinalizer(kube::Error::Api(s)) | F::AddFinalizer(kube::Error::Api(s)) if s.code == 404)
}

async fn apply(machine: Arc<Machine>, ctx: &Ctx) -> Result<Action, Error> {
    let name = machine.name_any();
    let ns = machine.namespace().unwrap_or_default();
    let prev = machine.status.clone().unwrap_or_default();
    let cfg = &ctx.config;

    let Some(account_name) = account_of_namespace(&ns) else {
        return not_ready(
            ctx,
            &machine,
            &prev,
            "WrongNamespace",
            "machines live in fleet-<account>".into(),
        )
        .await;
    };
    let Some(account) = Api::<Account>::all(ctx.client.clone())
        .get_opt(account_name)
        .await?
    else {
        let msg = format!("Account {account_name} not found");
        return not_ready(ctx, &machine, &prev, "AccountNotFound", msg).await;
    };
    let Some(profile) = load_profile(ctx, &machine.spec.profile).await? else {
        let msg = format!(
            "MachineProfile {} not found in {}",
            machine.spec.profile, cfg.system_namespace
        );
        return not_ready(ctx, &machine, &prev, "ProfileNotFound", msg).await;
    };
    if let Err(msg) = validate_profile(&profile, cfg) {
        return not_ready(ctx, &machine, &prev, "ProfileInvalid", msg).await;
    }

    let token = agent_token(ctx, &machine, &ns).await?;
    // An in-place restore (`spec.restoreRequest`) keeps the machine stopped until it completed.
    let in_place = cfg
        .backup
        .in_place_enabled()
        .then(|| {
            api::machine::restore_pending(
                machine.spec.restore_request.as_ref(),
                prev.restore.as_ref(),
            )
        })
        .flatten()
        .cloned();
    let stopped_for_restore;
    let machine_for_pod: &Machine = if in_place.is_some() {
        let mut m = (*machine).clone();
        m.spec.paused = true;
        stopped_for_restore = m;
        &stopped_for_restore
    } else {
        &machine
    };
    // volumeMode is immutable: an existing data volume keeps its mode, a mismatch is a condition.
    let existing_data_mode = Api::<PersistentVolumeClaim>::namespaced(ctx.client.clone(), &ns)
        .get_opt(&pvc_name(&name, "data"))
        .await?
        .map(|p| {
            api::machine::DataVolumeMode::of_volume_mode(
                p.spec.as_ref().and_then(|s| s.volume_mode.as_deref()),
            )
        });
    let data_mode_condition = existing_data_mode
        .and_then(|m| data_mode_mismatch(&profile, cfg, m))
        .map(|msg| Condition::new("DataVolumeMode", false, "ModeMismatch", msg));
    let objs = desired_keeping(machine_for_pod, &profile, &account, cfg, existing_data_mode);
    let sts_api = Api::<StatefulSet>::namespaced(ctx.client.clone(), &ns);
    let current = sts_api.get_opt(&name).await?;
    let pod = Api::<Pod>::namespaced(ctx.client.clone(), &ns)
        .get_opt(&format!("{name}-0"))
        .await?;
    let url = agent_url(&name, &ns);
    let agent = match &pod {
        Some(_) => agent_status(ctx, &url, &token).await,
        None => AgentStatus::default(),
    };
    let all = Api::<Machine>::all(ctx.client.clone())
        .list(&ListParams::default())
        .await?
        .items;
    let slot_free = update_slot_free(&all, &machine, cfg.machine_max_parallel_updates);
    let now = Timestamp::now();
    // The pod's overhead is fixed at creation: compare it with its RuntimeClass (HOME-124).
    let pod_class = pod
        .as_ref()
        .filter(|p| p.metadata.deletion_timestamp.is_none())
        .and_then(|p| p.spec.as_ref())
        .and_then(|s| s.runtime_class_name.clone());
    let rc = match &pod_class {
        Some(c) => crate::overhead::runtime_class(&ctx.client, c).await,
        None => None,
    };
    let overhead = overhead_check(pod.as_ref(), rc.as_ref(), prev.overhead_recreate.as_ref());
    let overhead_outdated = overhead.drift.is_some() && !overhead.not_applied;
    // The new pod must fit the quota: the account controller raises it first.
    let overhead_quota_ready = match (&rc, overhead_outdated) {
        (Some(rc), true) => {
            let required = crate::account::quota_limits(&account, cfg, QuotaOverhead::of([rc]));
            let quota = Api::<k8s_openapi::api::core::v1::ResourceQuota>::namespaced(
                ctx.client.clone(),
                &ns,
            )
            .get_opt("fleet")
            .await?;
            quota_covers(
                quota
                    .as_ref()
                    .and_then(|q| q.spec.as_ref())
                    .and_then(|s| s.hard.as_ref()),
                &required,
            )
        }
        _ => false,
    };
    let mut observed = observe(
        current.as_ref(),
        pod.as_ref(),
        &agent,
        &prev,
        slot_free,
        now,
    );
    observed.overhead_outdated = overhead_outdated;
    observed.overhead_quota_ready = overhead_quota_ready;
    let force_stop = account.spec.blocked && account.spec.force_stop;
    let wanted = Wanted {
        hash: objs.hash.clone(),
        restart: machine_for_pod.spec.restart_request.clone(),
        paused: machine_for_pod.spec.paused || account.spec.blocked,
        force_stop,
        update_wait: cfg.machine_update_wait,
        start_timeout: cfg.machine_start_timeout,
    };
    let plan: Plan = decide(&observed, &wanted);

    // The Service never restarts anything: keep it current every round.
    Api::<Service>::namespaced(ctx.client.clone(), &ns)
        .patch(&name, &ssa(), &Patch::Apply(&objs.service))
        .await?;

    // Egress is part of the network policy of the namespace, not of the pod template: apply it every
    // round so an existing machine gets it without a restart.
    Api::<NetworkPolicy>::namespaced(ctx.client.clone(), &ns)
        .patch(&egress_name(&name), &ssa(), &Patch::Apply(&objs.egress))
        .await?;

    // Volumes are applied every round too: growing a PVC needs no restart (the storage class must
    // allow expansion). Shrinking or changing the class is refused by Kubernetes → condition.
    let (storage, backups) = apply_volumes(ctx, &ns, account_name, &machine, &objs.pvcs).await;

    let mut drain_error = None;
    if plan.drain {
        if let Err(e) = agent_drain(ctx, &url, &token).await {
            warn!(machine = %name, %ns, %url, error = %e, "drain request failed");
            drain_error = Some(e);
        } else {
            info!(machine = %name, %ns, "drain requested");
        }
    }
    // Never replace a pod with running tasks whose daemon did not accept the drain.
    let applied = plan.apply && drain_error.is_none();
    if applied {
        sts_api
            .patch(&name, &ssa(), &Patch::Apply(&objs.statefulset))
            .await?;
    }
    // Force stop (blocked account with forceStop): after scaling the StatefulSet to 0, delete the
    // pod with grace period 0 instead of waiting `machine_drain_timeout`. The StatefulSet stays at
    // 0 replicas, so it is not recreated.
    if force_stop && pod.is_some() {
        match Api::<Pod>::namespaced(ctx.client.clone(), &ns)
            .delete(
                &format!("{name}-0"),
                &DeleteParams {
                    grace_period_seconds: Some(0),
                    ..Default::default()
                },
            )
            .await
        {
            Ok(_) => {}
            Err(kube::Error::Api(e)) if e.code == 404 => {}
            Err(e) => return Err(e.into()),
        }
    }

    // Outdated pod overhead on an idle machine: delete the pod (exactly this one, by UID) so the
    // StatefulSet creates it again with the RuntimeClass's overhead; the PVCs stay.
    let mut overhead_recreate = if overhead.current {
        None
    } else {
        prev.overhead_recreate.clone()
    };
    let mut overhead_deleted = false;
    if plan.delete_pod
        && let (Some(p), Some((have, want))) = (&pod, &overhead.drift)
    {
        let uid = p.metadata.uid.clone().unwrap_or_default();
        let dp = DeleteParams {
            preconditions: Some(Preconditions {
                uid: Some(uid.clone()),
                resource_version: None,
            }),
            ..Default::default()
        };
        match Api::<Pod>::namespaced(ctx.client.clone(), &ns)
            .delete(&format!("{name}-0"), &dp)
            .await
        {
            Ok(_) => {
                info!(machine = %name, %ns, pod_overhead = %have, runtime_class_overhead = %want,
                    "idle machine: pod deleted to apply the RuntimeClass overhead");
                overhead_deleted = true;
                overhead_recreate = Some(OverheadRecreate {
                    pod_uid: uid,
                    overhead: want.clone(),
                });
            }
            // gone or already replaced: the next round looks at the new pod
            Err(kube::Error::Api(e)) if e.code == 404 || e.code == 409 => {}
            Err(e) => return Err(e.into()),
        }
    }
    let overhead_cond = overhead_condition(&overhead, overhead_deleted, overhead_quota_ready);

    let volumes = crate::backup::selected_volumes(ctx, &name, &objs.pvcs);
    let restore = match &in_place {
        Some(req) => Some(
            crate::backup::restore_in_place(
                ctx,
                &machine,
                account_name,
                req,
                pod.is_none(),
                &volumes,
                prev.restore.as_ref(),
            )
            .await,
        ),
        None => match prev.restore.clone() {
            // the request was removed while it ran: cancelled
            Some(mut r) if r.running() => {
                crate::backup::delete_in_place(ctx, &machine, account_name, &volumes).await;
                r.phase = api::machine::RESTORE_CANCELLED.into();
                r.finished_at = Some(Timestamp::now().to_string());
                Some(r)
            }
            other => other,
        },
    };

    let waiting_pending = plan.pending && !applied;
    let pod_terminating = pod
        .as_ref()
        .is_some_and(|p| p.metadata.deletion_timestamp.is_some());
    let phase = shown_phase(plan.phase, prev.phase, pod_terminating);
    let running_image = if applied {
        Some(&objs.statefulset)
    } else {
        current.as_ref()
    }
    .and_then(main_container)
    .and_then(|c| c.image.clone());
    let placement = (cfg.handoff_mode == api::HandoffMode::Rwo)
        .then(|| pod.as_ref().and_then(unschedulable))
        .flatten()
        .map(|msg| handoff_placement_message(&msg, &account_nodes(&all, &ns, &name)));
    let ready = match (&drain_error, phase) {
        (Some(e), _) => Condition::new("Ready", false, "DrainFailed", e.clone()),
        (None, _) if placement.is_some() => Condition::new(
            "Ready",
            false,
            "HandoffPlacement",
            placement.clone().unwrap_or_default(),
        ),
        (None, _) if account.spec.blocked => Condition::new(
            "Ready",
            false,
            "AccountBlocked",
            account
                .spec
                .blocked_reason
                .clone()
                .filter(|r| !r.trim().is_empty())
                .map(|r| format!("account blocked: {r}"))
                .unwrap_or_else(|| "account blocked".into()),
        ),
        (None, MachinePhase::Online) => Condition::new("Ready", true, "Online", "daemon online"),
        (None, MachinePhase::Failed) => Condition::new(
            "Ready",
            false,
            "StartTimeout",
            format!(
                "not ready after {}",
                api::config::go_duration(cfg.machine_start_timeout)
            ),
        ),
        (None, p) => Condition::new("Ready", false, &format!("{p:?}"), format!("{p:?}")),
    };
    let status = MachineStatus {
        phase,
        node: pod
            .as_ref()
            .and_then(|p| p.spec.as_ref())
            .and_then(|s| s.node_name.clone()),
        image: running_image,
        // Keep the last known runtimes while the daemon is down: deletion needs them (S7c).
        runtimes: if agent.daemon_reachable {
            agent.runtimes.clone()
        } else {
            prev.runtimes.clone()
        },
        active_tasks: agent
            .active_tasks
            .map(|n| n.clamp(0, u32::MAX as i64) as u32),
        pending_changes: match (&current, waiting_pending) {
            // only the overhead differs (the template is current)
            (Some(_), true)
                if overhead_outdated
                    && observed.running_hash.as_deref() == Some(objs.hash.as_str()) =>
            {
                vec!["podOverhead".into()]
            }
            (Some(cur), true) => pending_changes(cur, &objs.statefulset),
            _ => vec![],
        },
        applied_hash: if applied {
            Some(objs.hash.clone())
        } else {
            observed.running_hash.clone()
        },
        update_waiting_since: if plan.start_waiting {
            Some(now.to_string())
        } else if waiting_pending {
            prev.update_waiting_since.clone()
        } else {
            None
        },
        conditions: {
            let mut c = vec![ready, storage];
            c.extend(data_mode_condition);
            c.extend(overhead_cond);
            if let Some(r) = restore.as_ref().filter(|r| r.running()) {
                c.push(Condition::new(
                    "Restore",
                    false,
                    &r.phase,
                    r.message.clone().unwrap_or_else(|| r.phase.clone()),
                ));
            }
            c
        },
        observed_generation: machine.meta().generation,
        backups,
        restore,
        overhead_recreate,
    };
    write_status(ctx, &machine, &status).await?;

    let secs = match phase {
        MachinePhase::Online | MachinePhase::Paused | MachinePhase::Failed => 60,
        MachinePhase::UpdatePending => 30,
        _ => 10,
    };
    Ok(Action::requeue(Duration::from_secs(secs)))
}

/// Marks the volumes of a deleted machine as released (`Retain` policy): the account's retention
/// sweep deletes them after the retention, and the portal lists them as kept volumes (R4).
async fn release_volumes(ctx: &Ctx, ns: &str, machine: &str) -> Result<(), Error> {
    if ctx.config.storage_reclaim_policy != api::config::ReclaimPolicy::Retain {
        // ownerReferences take the volumes with the Machine; their repositories may go too
        let account = account_of_namespace(ns).unwrap_or_default();
        for volume in crate::machine::VOLUMES {
            crate::backup::start_forget(ctx, ns, account, machine, volume).await;
        }
        return Ok(());
    }
    let now = Timestamp::now().to_string();
    let api = Api::<PersistentVolumeClaim>::namespaced(ctx.client.clone(), ns);
    for volume in crate::machine::VOLUMES {
        let name = pvc_name(machine, volume);
        let Some(pvc) = api.get_opt(&name).await.map_err(|e| {
            warn!(pvc = %name, %ns, error = %e, "reading volume for release failed");
            Error::from(e)
        })?
        else {
            continue;
        };
        if pvc.annotations().contains_key(RELEASED_ANNOTATION) {
            continue;
        }
        let body = json!({"metadata": {
            "annotations": {RELEASED_ANNOTATION: now},
            "labels": {RELEASED_LABEL: "true"},
        }});
        api.patch(&name, &PatchParams::default(), &Patch::Merge(&body))
            .await
            .map_err(|e| {
                warn!(pvc = %name, %ns, error = %e, "marking volume released failed");
                Error::from(e)
            })?;
        info!(pvc = %name, %ns, "volume kept, release time recorded");
    }
    Ok(())
}

/// Deletes kept volumes of deleted machines whose retention has expired (R4). Runs with every
/// Account reconcile (at least every 10 min).
pub(crate) fn volume_retention(account: &Account, default: Duration) -> Duration {
    account
        .spec
        .retention
        .as_ref()
        .and_then(|r| r.volumes.as_deref())
        .and_then(api::config::parse_duration)
        .unwrap_or(default)
}

pub async fn sweep_volumes(account: &Account, ctx: &Ctx, ns: &str) -> Result<(), kube::Error> {
    let retention = volume_retention(account, ctx.config.retention_volumes);
    if retention.is_zero() {
        return Ok(()); // keep forever
    }
    let api = Api::<PersistentVolumeClaim>::namespaced(ctx.client.clone(), ns);
    let kept = match api
        .list(&ListParams::default().labels(&format!("{}=true", crate::machine::RELEASED_LABEL)))
        .await
    {
        Ok(l) => l.items,
        Err(kube::Error::Api(e)) if e.code == 404 => return Ok(()),
        Err(e) => return Err(e),
    };
    if kept.is_empty() {
        return Ok(());
    }
    // a machine recreated under the same name still uses its volumes
    let live: Vec<String> = Api::<Machine>::namespaced(ctx.client.clone(), ns)
        .list(&ListParams::default())
        .await?
        .items
        .iter()
        .map(|m| m.name_any())
        .collect();
    let cutoff = Timestamp::now().as_second() - retention.as_secs() as i64;
    for pvc in kept {
        let name = pvc.name_any();
        let Some(machine) = machine_of_pvc(&name).map(String::from) else {
            continue;
        };
        if live.contains(&machine) {
            continue;
        }
        let released = pvc
            .annotations()
            .get(RELEASED_ANNOTATION)
            .and_then(|t| t.parse::<Timestamp>().ok());
        match released {
            Some(t) if t.as_second() <= cutoff => {}
            _ => continue,
        }
        match api.delete(&name, &DeleteParams::default()).await {
            Ok(_) => {
                info!(pvc = %name, %ns, "kept volume deleted (retention expired)");
                let volume = name
                    .strip_prefix(machine.as_str())
                    .and_then(|v| v.strip_prefix('-'))
                    .unwrap_or_default();
                crate::backup::start_forget(ctx, ns, &account.name_any(), &machine, volume).await;
            }
            Err(kube::Error::Api(e)) if e.code == 404 => {}
            Err(e) => warn!(pvc = %name, %ns, error = %e, "deleting a kept volume failed"),
        }
    }
    Ok(())
}

/// Scheduler message of a pod that cannot be placed (`PodScheduled=False`, `Unschedulable`).
fn unschedulable(pod: &Pod) -> Option<String> {
    pod.status
        .as_ref()?
        .conditions
        .as_ref()?
        .iter()
        .find(|c| {
            c.type_ == "PodScheduled"
                && c.status == "False"
                && c.reason.as_deref() == Some("Unschedulable")
        })
        .map(|c| c.message.clone().unwrap_or_default())
}

/// Nodes the other machines of the namespace (= account) run on, sorted, without duplicates.
fn account_nodes(all: &[Machine], ns: &str, own: &str) -> Vec<String> {
    let mut nodes: Vec<String> = all
        .iter()
        .filter(|m| m.namespace().as_deref() == Some(ns) && m.name_any() != own)
        .filter_map(|m| m.status.as_ref()?.node.clone())
        .collect();
    nodes.sort();
    nodes.dedup();
    nodes
}

/// Handoff mode `rwo` keeps all machines of an account on one node; say why this one waits.
fn handoff_placement_message(scheduler: &str, nodes: &[String]) -> String {
    let wanted = match nodes {
        [] => "one node".to_string(),
        n => format!("node {}", n.join(", ")),
    };
    format!(
        "handoff mode rwo: all machines of this account must run on {wanted} (shared \
         ReadWriteOnce volume), which has no room or does not match this machine's profile: \
         {scheduler}"
    )
}

/// Next step of deleting a machine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CleanupStep {
    /// Drain the daemon if tasks run, then delete the StatefulSet (grace period lets tasks finish).
    DrainAndDelete,
    /// The pod is still terminating; a running daemon would register its runtimes again.
    WaitForPod,
    /// Delete the machine's runtimes in Multica (recorded + found by device name), then remove the
    /// finalizer.
    DeleteRuntimes,
}

pub fn cleanup_step(sts_exists: bool, pod_exists: bool) -> CleanupStep {
    if sts_exists {
        CleanupStep::DrainAndDelete
    } else if pod_exists {
        CleanupStep::WaitForPod
    } else {
        CleanupStep::DeleteRuntimes
    }
}

/// Runtimes to delete: the recorded ones plus those Multica lists with the machine's device name
/// (covers a machine deleted before its first status round recorded the runtimes).
pub fn runtimes_to_delete(
    recorded: &[RuntimeRef],
    listed: &[multica_client::Runtime],
    device: &str,
) -> Vec<RuntimeRef> {
    let mut out = recorded.to_vec();
    for r in listed.iter().filter(|r| r.device_info == device) {
        if !out.iter().any(|o| o.id == r.id) {
            out.push(RuntimeRef {
                provider: r.provider.clone(),
                id: r.id.clone(),
                workspace_id: r.workspace_id.clone(),
            });
        }
    }
    out
}

/// Every runtime of the key's user in every workspace (filtered by device name by the caller).
async fn listed_runtimes(
    client: &multica_client::Client,
) -> multica_client::Result<Vec<multica_client::Runtime>> {
    let mut out = vec![];
    for ws in client.workspaces().await? {
        out.extend(client.my_runtimes(&ws.id).await?);
    }
    Ok(out)
}

/// Condition for runtimes Multica refused to delete; `409` = agents still bound to them.
pub fn runtime_delete_condition(errors: &[(String, multica_client::Error)]) -> Condition {
    let bound = errors
        .iter()
        .any(|(_, e)| e.status() == Some(reqwest::StatusCode::CONFLICT));
    let msg = errors
        .iter()
        .map(|(id, e)| format!("runtime {id}: {e}"))
        .collect::<Vec<_>>()
        .join("; ");
    if bound {
        Condition::new(
            "Deleting",
            false,
            "AgentsBound",
            format!("move or archive the agents on this machine first; {msg}"),
        )
    } else {
        Condition::new("Deleting", false, "RuntimeDeleteFailed", msg)
    }
}

async fn cleanup(machine: &Machine, ctx: &Ctx) -> Result<Action, Error> {
    let name = machine.name_any();
    let ns = machine.namespace().unwrap_or_default();
    let mut prev = machine.status.clone().unwrap_or_default();
    let sts_api = Api::<StatefulSet>::namespaced(ctx.client.clone(), &ns);
    let current = sts_api.get_opt(&name).await?;
    let pod = Api::<Pod>::namespaced(ctx.client.clone(), &ns)
        .get_opt(&format!("{name}-0"))
        .await?;
    let secrets = Api::<Secret>::namespaced(ctx.client.clone(), &ns);
    let deleting =
        |prev: &MachineStatus, cond: Condition, runtimes: Vec<RuntimeRef>| MachineStatus {
            phase: MachinePhase::Draining,
            runtimes,
            conditions: vec![cond],
            ..prev.clone()
        };

    match cleanup_step(current.is_some(), pod.is_some()) {
        CleanupStep::DrainAndDelete => {
            if pod.is_some() {
                let token = secrets
                    .get_opt(&agent_secret_name(&name))
                    .await?
                    .and_then(|s| secret_field(s, "token"))
                    .unwrap_or_default();
                let url = agent_url(&name, &ns);
                let agent = agent_status(ctx, &url, &token).await;
                // remember runtimes the status rounds have not recorded yet
                for r in agent.runtimes.iter() {
                    if !prev.runtimes.iter().any(|p| p.id == r.id) {
                        prev.runtimes.push(r.clone());
                    }
                }
                let busy = agent.daemon_reachable && agent.active_tasks != Some(0);
                if busy && let Err(e) = agent_drain(ctx, &url, &token).await {
                    warn!(machine = %name, %ns, %url, error = %e, "cleanup drain request failed");
                    let c = Condition::new("Deleting", false, "DrainFailed", e.clone());
                    write_status(ctx, machine, &deleting(&prev, c, prev.runtimes.clone())).await?;
                    // Error, not Ok: returning Ok would remove the finalizer immediately (R3).
                    return Err(Error::CleanupPending(format!("drain failed: {e}")));
                }
            }
            match sts_api.delete(&name, &DeleteParams::default()).await {
                Ok(_) => {}
                Err(kube::Error::Api(e)) if e.code == 404 => {}
                Err(e) => return Err(e.into()),
            }
            info!(machine = %name, %ns, "drained, StatefulSet deleted");
            let c = Condition::new("Deleting", false, "Draining", "waiting for the pod to stop");
            write_status(ctx, machine, &deleting(&prev, c, prev.runtimes.clone())).await?;
            // Not `Ok`: that would remove the finalizer right here (R3) and skip the steps below.
            Err(Error::CleanupPending("waiting for the pod to stop".into()))
        }
        CleanupStep::WaitForPod => Err(Error::CleanupPending("waiting for the pod to stop".into())),
        CleanupStep::DeleteRuntimes => {
            let Some(key) = secrets
                .get_opt(KEY_SECRET)
                .await?
                .and_then(|s| secret_field(s, "MULTICA_TOKEN"))
            else {
                if prev.runtimes.is_empty() {
                    warn!(machine = %name, %ns, "no account key: runtimes in Multica (if any) are not deleted");
                    release_volumes(ctx, &ns, &name).await?;
                    return Ok(Action::await_change());
                }
                warn!(machine = %name, %ns, "no account key: runtimes in Multica cannot be deleted yet");
                let c = Condition::new(
                    "Deleting",
                    false,
                    "KeyMissing",
                    format!("Secret {KEY_SECRET} missing: cannot delete the runtimes in Multica"),
                );
                write_status(ctx, machine, &deleting(&prev, c, prev.runtimes.clone())).await?;
                return Err(Error::CleanupPending(
                    "account key missing; runtimes not deleted yet".into(),
                ));
            };
            let client = multica_client::Client::with_http(
                ctx.http.clone(),
                &ctx.config.multica_server_url,
                key,
            );
            let device = device_name(account_of_namespace(&ns).unwrap_or_default(), &name);
            let listed = match listed_runtimes(&client).await {
                Ok(l) => l,
                Err(e) => {
                    warn!(machine = %name, %ns, %device, error = %e, "listing runtimes in Multica failed");
                    let c = Condition::new(
                        "Deleting",
                        false,
                        "RuntimeLookupFailed",
                        format!("listing runtimes of device {device}: {e}"),
                    );
                    write_status(ctx, machine, &deleting(&prev, c, prev.runtimes.clone())).await?;
                    return Err(Error::CleanupPending(format!("runtime lookup failed: {e}")));
                }
            };
            let all = runtimes_to_delete(&prev.runtimes, &listed, &device);
            let ids: Vec<&str> = all.iter().map(|r| r.id.as_str()).collect();
            info!(machine = %name, %ns, %device, runtimes = ?ids, "deleting runtimes in Multica");
            let mut left = Vec::new();
            let mut errors = Vec::new();
            for r in &all {
                match client.delete_runtime(&r.workspace_id, &r.id).await {
                    Ok(()) => {}
                    Err(e) if e.status() == Some(reqwest::StatusCode::NOT_FOUND) => {}
                    Err(e) => {
                        warn!(machine = %name, %ns, runtime = %r.id, ws = %r.workspace_id, error = %e, "deleting runtime in Multica failed");
                        left.push(r.clone());
                        errors.push((r.id.clone(), e));
                    }
                }
            }
            if left.is_empty() {
                info!(machine = %name, %ns, runtimes = all.len(), "runtimes deleted");
                // Kept volumes get a release time; the account's retention sweep deletes them later.
                release_volumes(ctx, &ns, &name).await?;
                return Ok(Action::await_change());
            }
            let c = runtime_delete_condition(&errors);
            write_status(ctx, machine, &deleting(&prev, c, left.clone())).await?;
            Err(Error::CleanupPending(format!(
                "{} runtime(s) still in Multica",
                left.len()
            )))
        }
    }
}

#[cfg(test)]
mod tests {

    fn claim(size: &str) -> PersistentVolumeClaim {
        serde_json::from_value(serde_json::json!({
            "metadata": {"name": "web-data"},
            "spec": {"resources": {"requests": {"storage": size}}}
        }))
        .unwrap()
    }

    #[test]
    fn volumes_never_shrink() {
        let size = |p: &PersistentVolumeClaim| requested(p).unwrap().0.clone();
        assert_eq!(
            size(&keep_larger(claim("100Gi"), Some(&claim("200Gi")))),
            "200Gi"
        );
        assert_eq!(
            size(&keep_larger(claim("300Gi"), Some(&claim("200Gi")))),
            "300Gi"
        );
        assert_eq!(size(&keep_larger(claim("100Gi"), None)), "100Gi");
    }

    #[test]
    fn data_source_only_from_the_existing_claim() {
        let restored: PersistentVolumeClaim = serde_json::from_value(serde_json::json!({
            "metadata": {"name": "web-home"},
            "spec": {"dataSourceRef": {"apiGroup": "volsync.backube",
                "kind": "ReplicationDestination", "name": "web-home-restore"}}
        }))
        .unwrap();
        let mut wanted = claim("10Gi");
        wanted.spec.as_mut().unwrap().data_source_ref =
            restored.spec.clone().unwrap().data_source_ref;
        // an existing claim without a source is never given one
        let w = keep_data_source(wanted.clone(), Some(&claim("10Gi")));
        assert!(w.spec.unwrap().data_source_ref.is_none());
        // an existing restored claim keeps its (immutable) source
        let w = keep_data_source(claim("10Gi"), Some(&restored));
        assert_eq!(
            w.spec.unwrap().data_source_ref.unwrap().name,
            "web-home-restore"
        );
        // a new claim starts without one (the restore sets it afterwards)
        assert!(
            keep_data_source(wanted, None)
                .spec
                .unwrap()
                .data_source_ref
                .is_none()
        );
    }

    use super::*;
    use k8s_openapi::apimachinery::pkg::apis::meta::v1::Time;

    fn machine(ns: &str, name: &str, phase: Option<MachinePhase>) -> Machine {
        let mut m = Machine::new(name, Default::default());
        m.metadata.namespace = Some(ns.into());
        m.status = phase.map(|phase| MachineStatus {
            phase,
            ..Default::default()
        });
        m
    }

    fn ts(s: &str) -> Timestamp {
        s.parse().unwrap()
    }

    fn sts(yaml: &str) -> StatefulSet {
        serde_yaml::from_str(yaml).unwrap()
    }

    const STS: &str = r#"
metadata: {name: web}
spec:
  replicas: 1
  serviceName: web
  selector: {matchLabels: {a: b}}
  template:
    metadata:
      annotations: {fleet.multica-community.github.io/applied-hash: h1}
    spec:
      runtimeClassName: kata
      containers:
        - name: machine
          image: img:1
          resources: {limits: {cpu: "2"}}
          env: [{name: A, value: "1"}]
status: {replicas: 1, readyReplicas: 1}
"#;

    #[test]
    fn rwo_placement_explains_the_unschedulable_pod() {
        let pod: Pod = serde_json::from_value(serde_json::json!({
            "metadata": {"name": "web-0"},
            "status": {"conditions": [{
                "type": "PodScheduled", "status": "False", "reason": "Unschedulable",
                "message": "0/3 nodes are available: 1 Insufficient memory"
            }]}
        }))
        .unwrap();
        assert_eq!(
            unschedulable(&pod).as_deref(),
            Some("0/3 nodes are available: 1 Insufficient memory")
        );
        assert!(unschedulable(&Pod::default()).is_none());
        let m = |ns: &str, name: &str, node: Option<&str>| {
            let mut m = Machine::new(name, Default::default());
            m.metadata.namespace = Some(ns.into());
            m.status = Some(api::machine::MachineStatus {
                node: node.map(String::from),
                ..Default::default()
            });
            m
        };
        let all = [
            m("fleet-alice", "web", None),
            m("fleet-alice", "db", Some("n2")),
            m("fleet-alice", "ci", Some("n2")),
            m("fleet-bob", "x", Some("n1")),
        ];
        let nodes = account_nodes(&all, "fleet-alice", "web");
        assert_eq!(nodes, ["n2"]);
        let msg = handoff_placement_message("no room", &nodes);
        assert!(msg.contains("must run on node n2") && msg.ends_with("no room"));
        assert!(handoff_placement_message("x", &[]).contains("on one node"));
    }

    #[test]
    fn account_from_namespace() {
        assert_eq!(account_of_namespace("fleet-alice"), Some("alice"));
        assert_eq!(account_of_namespace("fleet-"), None);
        assert_eq!(account_of_namespace("default"), None);
    }

    #[test]
    fn agent_status_with_runtimes() {
        let v = json!({
            "daemon_reachable": true,
            "active_task_count": 2,
            "daemon": {"workspaces": [
                {"id": "ws1", "runtimes": ["r1", "r2"]},
                {"id": "ws2", "runtimes": ["r3"]}
            ]}
        });
        let s = parse_agent_status(&v);
        assert!(s.daemon_reachable);
        assert_eq!(s.active_tasks, Some(2));
        let ids: Vec<_> = s
            .runtimes
            .iter()
            .map(|r| (r.workspace_id.as_str(), r.id.as_str()))
            .collect();
        assert_eq!(ids, [("ws1", "r1"), ("ws1", "r2"), ("ws2", "r3")]);
    }

    #[test]
    fn agent_status_daemon_down() {
        let s = parse_agent_status(&json!({"daemon_reachable": false, "error": "x"}));
        assert_eq!(s, AgentStatus::default());
    }

    #[test]
    fn parallel_limit_counts_other_busy_machines() {
        let me = machine("fleet-a", "m", Some(MachinePhase::Draining));
        let all = vec![
            me.clone(),
            machine("fleet-b", "m", Some(MachinePhase::Restarting)),
            machine("fleet-c", "m", Some(MachinePhase::Online)),
            machine("fleet-d", "m", None),
        ];
        assert!(update_slot_free(&all, &me, 2));
        assert!(!update_slot_free(&all, &me, 1));
        assert!(!update_slot_free(&all, &me, 0));
    }

    #[test]
    fn observe_missing_statefulset() {
        let o = observe(
            None,
            None,
            &AgentStatus::default(),
            &MachineStatus::default(),
            true,
            ts("2026-01-01T00:00:00Z"),
        );
        assert!(!o.exists);
        assert!(o.update_slot_free);
    }

    #[test]
    fn observe_running_statefulset() {
        let s = sts(STS);
        let prev = MachineStatus {
            update_waiting_since: Some("2026-01-01T00:00:00Z".into()),
            ..Default::default()
        };
        let agent = AgentStatus {
            daemon_reachable: true,
            active_tasks: Some(1),
            runtimes: vec![],
        };
        let o = observe(
            Some(&s),
            None,
            &agent,
            &prev,
            false,
            ts("2026-01-01T01:00:00Z"),
        );
        assert!(o.exists);
        assert_eq!(o.running_hash.as_deref(), Some("h1"));
        assert_eq!((o.replicas, o.ready), (1, 1));
        assert_eq!(o.active_tasks, Some(1));
        assert_eq!(o.waiting_for, Some(Duration::from_secs(3600)));
        assert_eq!(o.starting_for, None);
        assert!(!o.update_slot_free);
    }

    #[test]
    fn observe_starting_pod() {
        let mut s = sts(STS);
        s.status.as_mut().unwrap().ready_replicas = None;
        let mut pod = Pod::default();
        pod.metadata.creation_timestamp = Some(Time(ts("2026-01-01T00:00:00Z")));
        let o = observe(
            Some(&s),
            Some(&pod),
            &AgentStatus::default(),
            &MachineStatus::default(),
            true,
            ts("2026-01-01T00:05:00Z"),
        );
        assert_eq!(o.ready, 0);
        assert_eq!(o.starting_for, Some(Duration::from_secs(300)));
    }

    #[test]
    fn phase_while_old_pod_drains_and_new_starts() {
        use MachinePhase::*;
        assert_eq!(shown_phase(Online, Online, true), Draining);
        assert_eq!(shown_phase(Starting, Draining, false), Restarting);
        assert_eq!(shown_phase(Starting, Restarting, false), Restarting);
        assert_eq!(shown_phase(Online, Restarting, false), Online);
        assert_eq!(shown_phase(Starting, Pending, false), Starting);
        assert_eq!(shown_phase(Paused, Online, true), Paused);
    }

    #[test]
    fn pending_changes_names_what_differs() {
        let cur = sts(STS);
        let same = cur.clone();
        assert_eq!(pending_changes(&cur, &same), ["podTemplate"]);

        let wanted = sts(&STS
            .replace("img:1", "img:2")
            .replace("cpu: \"2\"", "cpu: \"4\"")
            .replace("value: \"1\"", "value: \"2\"")
            .replace("runtimeClassName: kata", "runtimeClassName: kata-qemu"));
        assert_eq!(
            pending_changes(&cur, &wanted),
            ["image", "resources", "env", "profile"]
        );
    }

    #[test]
    fn cleanup_order() {
        use CleanupStep::*;
        assert_eq!(cleanup_step(true, true), DrainAndDelete);
        assert_eq!(cleanup_step(true, false), DrainAndDelete);
        assert_eq!(cleanup_step(false, true), WaitForPod);
        assert_eq!(cleanup_step(false, false), DeleteRuntimes);
    }

    #[test]
    fn runtimes_found_by_device_name_join_the_recorded_ones() {
        let rt = |id: &str, device: &str| -> multica_client::Runtime {
            serde_json::from_value(json!({
                "id": id, "workspace_id": "ws1", "name": "Claude", "provider": "claude",
                "device_info": device,
            }))
            .unwrap()
        };
        let recorded = vec![RuntimeRef {
            id: "r1".into(),
            workspace_id: "ws1".into(),
            ..Default::default()
        }];
        let listed = [
            rt("r1", "acc-web"),
            rt("r2", "acc-web"),
            rt("r3", "acc-other"),
        ];
        let ids: Vec<String> = runtimes_to_delete(&recorded, &listed, "acc-web")
            .into_iter()
            .map(|r| r.id)
            .collect();
        assert_eq!(ids, ["r1", "r2"]);
        // nothing recorded (machine deleted before its first status round)
        let all = runtimes_to_delete(&[], &listed, "acc-web");
        assert_eq!(all.len(), 2);
        assert_eq!(all[1].provider, "claude");
    }

    #[test]
    fn finalizer_removal_404_is_success() {
        use kube::runtime::finalizer::Error as F;
        let api = |code: u16| {
            kube::Error::Api(Box::new(kube::core::Status {
                code,
                ..Default::default()
            }))
        };
        assert!(finalizer_already_gone(&F::RemoveFinalizer(api(404))));
        assert!(!finalizer_already_gone(&F::RemoveFinalizer(api(409))));
    }

    #[test]
    fn volume_retention_is_zero_or_account_override() {
        let a = |retention: &str| -> Account {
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
        let default = Duration::from_secs(14 * 86_400);
        assert_eq!(volume_retention(&a("{}"), default), default);
        assert_eq!(
            volume_retention(&a("{volumes: '0'}"), default),
            Duration::ZERO
        );
        assert_eq!(
            volume_retention(&a("{volumes: 3d}"), default),
            Duration::from_secs(3 * 86_400)
        );
        assert_eq!(volume_retention(&a("{volumes: bad}"), default), default);
    }

    #[test]
    fn cleanup_pending_is_requeued_shortly() {
        let e = Error::CleanupPending("waiting".into());
        assert_eq!(cleanup_pending_duration(&e), Some(Duration::from_secs(10)));
    }

    #[test]
    fn storage_conditions() {
        let ok = storage_condition(&[]);
        assert_eq!(
            (ok.status.as_str(), ok.reason.as_deref()),
            ("True", Some("Applied"))
        );
        let bad = storage_condition(&["web-data: shrink".into(), "web-home: class".into()]);
        assert_eq!(bad.status, "False");
        assert_eq!(
            bad.message.as_deref(),
            Some("web-data: shrink; web-home: class")
        );
    }

    #[test]
    fn runtime_delete_conditions() {
        let api_err = |code: u16| multica_client::Error::Api {
            status: reqwest::StatusCode::from_u16(code).unwrap(),
            message: "nope".into(),
        };
        let c =
            runtime_delete_condition(&[("r1".into(), api_err(500)), ("r2".into(), api_err(409))]);
        assert_eq!(c.reason.as_deref(), Some("AgentsBound"));
        let msg = c.message.unwrap();
        assert!(msg.contains("runtime r1") && msg.contains("runtime r2"));
        let c = runtime_delete_condition(&[("r1".into(), api_err(403))]);
        assert_eq!(c.reason.as_deref(), Some("RuntimeDeleteFailed"));
    }

    fn overhead_pod(uid: &str, memory: &str) -> Pod {
        serde_yaml::from_str(&format!(
            "metadata: {{name: web-0, uid: {uid}}}\n\
             spec:\n  runtimeClassName: kata-qemu\n  containers: []\n  \
             overhead: {{cpu: '1', memory: {memory}}}"
        ))
        .unwrap()
    }

    fn kata(memory: &str) -> RuntimeClass {
        serde_yaml::from_str(&format!(
            "metadata: {{name: kata-qemu}}\nhandler: kata\n\
             overhead: {{podFixed: {{cpu: 1000m, memory: {memory}}}}}"
        ))
        .unwrap()
    }

    /// HOME-124: delete once per pod and value; the new pod with the new overhead ends it.
    #[test]
    fn overhead_drift_recreates_once() {
        let old = overhead_pod("u1", "1280Mi");
        let rc = kata("2560Mi");
        let c = overhead_check(Some(&old), Some(&rc), None);
        assert_eq!(c.runtime_class, "kata-qemu");
        assert_eq!(
            c.drift,
            Some((
                "cpu=1, memory=1280Mi".into(),
                "cpu=1000m, memory=2560Mi".into()
            ))
        );
        assert!(!c.not_applied && !c.current);
        let cond = overhead_condition(&c, false, true).unwrap();
        assert_eq!(cond.reason.as_deref(), Some("Outdated"));
        let msg = cond.message.unwrap();
        assert!(msg.contains("1280Mi") && msg.contains("2560Mi"), "{msg}");
        assert_eq!(
            overhead_condition(&c, false, false)
                .unwrap()
                .reason
                .as_deref(),
            Some("WaitingForQuota")
        );
        assert_eq!(
            overhead_condition(&c, true, true)
                .unwrap()
                .reason
                .as_deref(),
            Some("Recreating")
        );

        // after the deletion: the same pod is not deleted again …
        let rec = OverheadRecreate {
            pod_uid: "u1".into(),
            overhead: "cpu=1000m, memory=2560Mi".into(),
        };
        assert!(overhead_check(Some(&old), Some(&rc), Some(&rec)).not_applied);
        // … nor its terminating self (nothing to look at)
        let mut terminating = old.clone();
        terminating.metadata.deletion_timestamp = Some(Time(Timestamp::now()));
        assert_eq!(
            overhead_check(Some(&terminating), Some(&rc), Some(&rec)),
            OverheadCheck::default()
        );
        // the new pod has the new overhead: done, the record is cleared
        let new = overhead_pod("u2", "2.5Gi");
        let c = overhead_check(Some(&new), Some(&rc), Some(&rec));
        assert!(c.current && c.drift.is_none());
        assert_eq!(overhead_condition(&c, false, true), None);
        // a new pod that still differs for the same value: no loop
        let again = overhead_pod("u2", "1280Mi");
        let c = overhead_check(Some(&again), Some(&rc), Some(&rec));
        assert!(c.not_applied);
        assert_eq!(
            overhead_condition(&c, false, true)
                .unwrap()
                .reason
                .as_deref(),
            Some("NotApplied")
        );
        // the RuntimeClass changed again: a new value may recreate once more
        let c = overhead_check(Some(&again), Some(&kata("3Gi")), Some(&rec));
        assert!(c.drift.is_some() && !c.not_applied);
    }

    #[test]
    fn overhead_without_runtime_class_does_nothing() {
        let pod = overhead_pod("u1", "1280Mi");
        let c = overhead_check(Some(&pod), None, None);
        assert!(c.drift.is_none() && !c.current);
        assert_eq!(overhead_condition(&c, false, true), None);
        assert_eq!(
            overhead_check(None, Some(&kata("2560Mi")), None),
            OverheadCheck::default()
        );
        // same value, other notation
        let c = overhead_check(Some(&pod), Some(&kata("1.25Gi")), None);
        assert!(c.current && c.drift.is_none());
    }

    #[test]
    fn overhead_waits_for_the_raised_quota() {
        let q = |pairs: &[(&str, &str)]| -> std::collections::BTreeMap<String, Quantity> {
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), Quantity(v.to_string())))
                .collect()
        };
        let required = [
            ("limits.cpu".to_string(), Quantity("11000m".into())),
            ("limits.memory".to_string(), Quantity("16.5Gi".into())),
        ];
        let old = q(&[("limits.cpu", "11000m"), ("limits.memory", "16Gi")]);
        assert!(!quota_covers(Some(&old), &required));
        let raised = q(&[("limits.cpu", "11"), ("limits.memory", "17716740096")]);
        assert!(quota_covers(Some(&raised), &required));
        // no quota limits nothing
        assert!(quota_covers(None, &required));
        assert!(quota_covers(Some(&q(&[("pods", "3")])), &required));
    }
}
