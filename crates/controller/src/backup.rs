//! Applies the per-volume backup objects of `FLEET_BACKUP_OBJECTS` (see `api::backup`).
//!
//! Each rendered object gets the PVC as owner, so Kubernetes deletes it together with the volume
//! (machine deleted with `Delete`, or a kept volume expired). Objects are applied with server-side
//! apply every round; objects a changed template no longer renders are not pruned — they carry the
//! label `fleet.multica-community.github.io/backup-of=<pvc>` for a manual cleanup.
//!
//! Restore on create (`FLEET_BACKUP_RESTORE_*`): before a selected volume's PVC is created, the
//! restore objects (and the restore restic Secret) are applied with the *Machine* as owner, and the
//! new PVC points at them through `dataSourceRef` (volume populator). An existing PVC is never
//! touched.

use std::collections::HashMap;
use std::sync::Mutex;

use std::collections::BTreeMap;

use api::backup::{BACKUP_OF_LABEL, BackupVars};
use k8s_openapi::ByteString;
use k8s_openapi::api::core::v1::{PersistentVolumeClaim, Secret, TypedObjectReference};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::{ObjectMeta, OwnerReference};
use kube::api::{Api, ApiResource, DynamicObject, GroupVersionKind, Patch, PatchParams};
use kube::{Resource, ResourceExt};
use serde_json::{Value, json};

use crate::Ctx;
use crate::account::MANAGER;

/// Discovered API resources of the template's kinds (`apiVersion/kind` → resource).
#[derive(Default)]
pub struct KindCache(Mutex<HashMap<String, ApiResource>>);

/// `group/version` + kind → GVK (`v1` is the core group).
pub fn gvk(api_version: &str, kind: &str) -> GroupVersionKind {
    match api_version.split_once('/') {
        Some((g, v)) => GroupVersionKind::gvk(g, v, kind),
        None => GroupVersionKind::gvk("", api_version, kind),
    }
}

/// Adds the owner (no controller flag: the backup tool may own the object as well).
pub fn with_owner(mut obj: Value, owner: &OwnerReference) -> Value {
    if let Some(meta) = obj.get_mut("metadata").and_then(Value::as_object_mut) {
        meta.insert("ownerReferences".into(), json!([owner]));
    }
    obj
}

/// Owner reference to a Machine (no controller flag).
pub fn machine_owner(m: &api::Machine) -> OwnerReference {
    OwnerReference {
        api_version: "fleet.multica-community.github.io/v1alpha1".into(),
        kind: "Machine".into(),
        name: m.name_any(),
        uid: m.meta().uid.clone().unwrap_or_default(),
        ..Default::default()
    }
}

/// Key of the repository URL in a restic Secret.
pub const REPOSITORY_KEY: &str = "RESTIC_REPOSITORY";

/// A per-PVC restic Secret: the keys of the `FLEET_BACKUP_SECRET_REF` source plus
/// `RESTIC_REPOSITORY`, labelled with the PVC it belongs to.
pub fn restic_secret(
    source: &Secret,
    name: &str,
    namespace: &str,
    pvc: &str,
    repository: &str,
    owner: OwnerReference,
) -> Secret {
    let mut data: BTreeMap<String, ByteString> = source.data.clone().unwrap_or_default();
    for (k, v) in source.string_data.clone().unwrap_or_default() {
        data.insert(k, ByteString(v.into_bytes()));
    }
    data.insert(
        REPOSITORY_KEY.into(),
        ByteString(repository.as_bytes().to_vec()),
    );
    Secret {
        metadata: ObjectMeta {
            name: Some(name.into()),
            namespace: Some(namespace.into()),
            labels: Some(BTreeMap::from([
                (BACKUP_OF_LABEL.to_string(), pvc.to_string()),
                (
                    "app.kubernetes.io/managed-by".to_string(),
                    MANAGER.to_string(),
                ),
            ])),
            owner_references: Some(vec![owner]),
            ..Default::default()
        },
        type_: Some("Opaque".into()),
        data: Some(data),
        ..Default::default()
    }
}

/// Owner reference to a PVC (no controller flag).
pub fn pvc_owner(pvc: &PersistentVolumeClaim) -> OwnerReference {
    OwnerReference {
        api_version: "v1".into(),
        kind: "PersistentVolumeClaim".into(),
        name: pvc.name_any(),
        uid: pvc.meta().uid.clone().unwrap_or_default(),
        ..Default::default()
    }
}

/// Reads the `FLEET_BACKUP_SECRET_REF` source Secret from the system namespace.
pub async fn source_secret(ctx: &Ctx) -> Result<Option<Secret>, String> {
    let Some(name) = &ctx.config.backup.secret_ref else {
        return Ok(None);
    };
    Api::<Secret>::namespaced(ctx.client.clone(), &ctx.config.system_namespace)
        .get_opt(name)
        .await
        .map_err(|e| format!("backup secret {name}: {e}"))?
        .map(Some)
        .ok_or_else(|| {
            format!(
                "backup secret {name} not found in {}",
                ctx.config.system_namespace
            )
        })
}

/// Applies one restic Secret (server-side apply).
pub async fn apply_secret(ctx: &Ctx, secret: &Secret) -> Result<(), String> {
    let name = secret.metadata.name.clone().unwrap_or_default();
    let ns = secret.metadata.namespace.clone().unwrap_or_default();
    Api::<Secret>::namespaced(ctx.client.clone(), &ns)
        .patch(
            &name,
            &PatchParams::apply(MANAGER).force(),
            &Patch::Apply(secret),
        )
        .await
        .map(|_| ())
        .map_err(|e| format!("restic secret {name}: {e}"))
}

async fn resource(ctx: &Ctx, api_version: &str, kind: &str) -> Result<ApiResource, String> {
    let key = format!("{api_version}/{kind}");
    if let Some(ar) = ctx.backup_kinds.0.lock().unwrap().get(&key) {
        return Ok(ar.clone());
    }
    let (ar, _) = kube::discovery::pinned_kind(&ctx.client, &gvk(api_version, kind))
        .await
        .map_err(|e| format!("{key} not found in the cluster: {e}"))?;
    ctx.backup_kinds.0.lock().unwrap().insert(key, ar.clone());
    Ok(ar)
}

/// Renders and applies the objects for one PVC; returns the volume's backup state read from the
/// applied objects' status, and the errors (empty = all applied).
pub async fn apply_objects(
    ctx: &Ctx,
    pvc: &PersistentVolumeClaim,
    vars: &BackupVars<'_>,
) -> (Option<api::machine::VolumeBackup>, Vec<String>) {
    let objs = match ctx.config.backup.render(vars) {
        Ok(o) => o,
        Err(e) => {
            tracing::warn!(pvc = %pvc.name_any(), error = %e, "rendering backup template failed");
            return (None, vec![format!("backup template: {e}")]);
        }
    };
    let (applied, errors) = apply_rendered(ctx, vars, objs, &pvc_owner(pvc)).await;
    let state = applied
        .iter()
        .find_map(|o| api::backup::volume_backup(vars.volume, o));
    (state, errors)
}

/// Prepares the restore of a selected volume whose PVC does not exist yet: resolves the source
/// (`Machine.spec.restoreFrom`), applies the restore restic Secret and the restore objects (owner:
/// the Machine) and returns the `dataSourceRef` for the new PVC. `Ok(None)`: no restore (off, or
/// `restoreFrom: none`). An error means the PVC must not be created yet — an empty volume would
/// never be restored afterwards.
pub async fn prepare_restore(
    ctx: &Ctx,
    machine: &api::Machine,
    vars: BackupVars<'_>,
    source: Option<&Secret>,
) -> Result<Option<TypedObjectReference>, String> {
    let cfg = &ctx.config.backup;
    let Some(from) = cfg.restore_source(vars.machine, machine.spec.restore_from.as_deref())? else {
        return Ok(None);
    };
    let secret_name = if cfg.restic() {
        api::backup::restore_secret(vars.pvc)
    } else {
        vars.restic_secret.to_string()
    };
    let vars = BackupVars {
        source_machine: &from,
        restic_secret: &secret_name,
        ..vars
    };
    let owner = machine_owner(machine);
    if cfg.restic() {
        let src = source.ok_or_else(|| "restore: backup secret missing".to_string())?;
        let repo = cfg.repository_for(&vars).unwrap_or_default();
        apply_secret(
            ctx,
            &restic_secret(
                src,
                &secret_name,
                vars.namespace,
                vars.pvc,
                &repo,
                owner.clone(),
            ),
        )
        .await?;
    }
    let objs = cfg
        .render_restore(&vars)
        .map_err(|e| format!("restore template: {e}"))?;
    let (_, errors) = apply_rendered(ctx, &vars, objs, &owner).await;
    if !errors.is_empty() {
        return Err(errors.join("; "));
    }
    let r = cfg.data_source_ref(&vars)?;
    tracing::info!(pvc = %vars.pvc, ns = %vars.namespace, source = %from, "volume restored from backup on create");
    r.map(|v| serde_json::from_value(v).map_err(|e| format!("restore dataSourceRef: {e}")))
        .transpose()
}

/// A selected volume of a machine as the restore templates see it.
pub struct Volume {
    pub pvc: String,
    pub volume: String,
    pub size: String,
    pub storage_class: String,
}

/// The selected volumes among the machine's desired claims.
pub fn selected_volumes(ctx: &Ctx, machine: &str, pvcs: &[PersistentVolumeClaim]) -> Vec<Volume> {
    pvcs.iter()
        .filter_map(|p| {
            let pvc = p.name_any();
            let volume = pvc.strip_prefix(machine)?.strip_prefix('-')?.to_string();
            ctx.config.backup.selects(&volume).then(|| {
                let spec = p.spec.as_ref();
                Volume {
                    size: spec
                        .and_then(|s| s.resources.as_ref())
                        .and_then(|r| r.requests.as_ref())
                        .and_then(|r| r.get("storage"))
                        .map(|q| q.0.clone())
                        .unwrap_or_default(),
                    storage_class: spec
                        .and_then(|s| s.storage_class_name.clone())
                        .unwrap_or_default(),
                    pvc,
                    volume,
                }
            })
        })
        .collect()
}

fn now() -> String {
    k8s_openapi::jiff::Timestamp::now().to_string()
}

/// One round of an in-place restore (`Machine.spec.restoreRequest`). `stopped`: the machine's pod
/// is gone. While it runs, the caller keeps the machine paused.
pub async fn restore_in_place(
    ctx: &Ctx,
    machine: &api::Machine,
    account: &str,
    request: &api::machine::RestoreRequest,
    stopped: bool,
    volumes: &[Volume],
    prev: Option<&api::machine::RestoreStatus>,
) -> api::machine::RestoreStatus {
    use api::machine::{RESTORE_COMPLETED, RESTORE_RESTORING, RESTORE_STOPPING, RestoreStatus};
    let ns = machine.namespace().unwrap_or_default();
    let name = machine.name_any();
    let started_at = prev
        .filter(|p| p.id == request.id)
        .and_then(|p| p.started_at.clone())
        .or_else(|| Some(now()));
    let status = |phase: &str, message: Option<String>| RestoreStatus {
        id: request.id.clone(),
        phase: phase.into(),
        message,
        started_at: started_at.clone(),
        finished_at: (phase == RESTORE_COMPLETED).then(now),
    };
    if !stopped {
        return status(
            RESTORE_STOPPING,
            Some("waiting for the machine to stop".into()),
        );
    }
    let cfg = &ctx.config.backup;
    let from = match request.from.as_deref().map(str::trim) {
        None | Some("") | Some(api::backup::RESTORE_SELF) => name.clone(),
        Some(f) if api::backup::valid_machine_name(f) => f.to_string(),
        Some(f) => {
            return status(
                RESTORE_RESTORING,
                Some(format!("from {f:?}: not a machine name")),
            );
        }
    };
    let source = if cfg.restic() && from != name {
        match source_secret(ctx).await {
            Ok(s) => s,
            Err(e) => return status(RESTORE_RESTORING, Some(e)),
        }
    } else {
        None
    };
    let owner = machine_owner(machine);
    let mut errors = vec![];
    let mut done = !volumes.is_empty();
    let mut results = vec![];
    for v in volumes {
        let secret_name = if cfg.restic() && from != name {
            api::backup::restore_secret(&v.pvc)
        } else {
            api::backup::restic_secret(&v.pvc)
        };
        let vars = BackupVars {
            namespace: &ns,
            pvc: &v.pvc,
            machine: &name,
            account,
            volume: &v.volume,
            size: &v.size,
            source_machine: &from,
            restic_secret: &secret_name,
            storage_class: &v.storage_class,
            request: &request.id,
            restore_as_of: request.as_of.as_deref().unwrap_or_default(),
        };
        if let Some(src) = source.as_ref() {
            let repo = cfg.repository_for(&vars).unwrap_or_default();
            let secret = restic_secret(src, &secret_name, &ns, &v.pvc, &repo, owner.clone());
            if let Err(e) = apply_secret(ctx, &secret).await {
                errors.push(e);
                done = false;
                continue;
            }
        }
        let objs = match cfg.render_in_place(&vars) {
            Ok(o) => o,
            Err(e) => {
                errors.push(format!("in-place restore template: {e}"));
                done = false;
                continue;
            }
        };
        let (applied, errs) = apply_rendered(ctx, &vars, objs, &owner).await;
        if !errs.is_empty() {
            done = false;
        }
        errors.extend(errs);
        for o in &applied {
            done &= api::backup::in_place_done(o, &request.id);
            if let Some(r) = o["status"]["latestMoverStatus"]["result"].as_str() {
                results.push(format!("{}: {r}", v.volume));
            }
        }
    }
    if done {
        delete_in_place(ctx, machine, account, volumes).await;
        tracing::info!(machine = %name, %ns, request = %request.id, source = %from, "in-place restore completed");
        return status(RESTORE_COMPLETED, Some(format!("restored from {from}")));
    }
    let mut msg = errors;
    if !results.is_empty() {
        msg.push(format!("last mover result: {}", results.join(", ")));
    }
    if volumes.is_empty() {
        msg.push("no backed-up volumes".into());
    }
    status(RESTORE_RESTORING, (!msg.is_empty()).then(|| msg.join("; ")))
}

/// Deletes the in-place restore objects (completed or cancelled restore); errors are logged.
pub async fn delete_in_place(ctx: &Ctx, machine: &api::Machine, account: &str, volumes: &[Volume]) {
    let ns = machine.namespace().unwrap_or_default();
    let name = machine.name_any();
    for v in volumes {
        let vars = BackupVars {
            namespace: &ns,
            pvc: &v.pvc,
            machine: &name,
            account,
            volume: &v.volume,
            size: &v.size,
            source_machine: &name,
            storage_class: &v.storage_class,
            ..Default::default()
        };
        let Ok(objs) = ctx.config.backup.render_in_place(&vars) else {
            continue;
        };
        for o in objs {
            let (Some(av), Some(kind), Some(obj_name)) = (
                o["apiVersion"].as_str(),
                o["kind"].as_str(),
                o["metadata"]["name"].as_str(),
            ) else {
                continue;
            };
            let Ok(ar) = resource(ctx, av, kind).await else {
                continue;
            };
            let api = Api::<DynamicObject>::namespaced_with(ctx.client.clone(), &ns, &ar);
            match api.delete(obj_name, &Default::default()).await {
                Ok(_) => {}
                Err(kube::Error::Api(e)) if e.code == 404 => {}
                Err(e) => {
                    tracing::warn!(%ns, %kind, name = %obj_name, error = %e, "deleting in-place restore object failed")
                }
            }
        }
    }
}

/// The forget Job of a volume (`FLEET_BACKUP_FORGET_ON_DELETE`): restic with the credentials of
/// Secret `<pvc>-restic-forget`, labelled like the mover pods so `allow-backup-egress` applies.
/// Requests and limits (CPU, memory) of the forget Job's container.
pub const FORGET_REQUESTS: (&str, &str) = ("100m", "256Mi");
pub const FORGET_LIMITS: (&str, &str) = ("1", "1Gi");

pub fn forget_job(
    backup: &api::backup::BackupConfig,
    ns: &str,
    pvc: &str,
) -> k8s_openapi::api::batch::v1::Job {
    use k8s_openapi::api::batch::v1::{Job, JobSpec};
    use k8s_openapi::api::core::v1::{
        Container, EnvFromSource, EnvVar, PodSpec, PodTemplateSpec, ResourceRequirements,
        SecretEnvSource, SecurityContext,
    };
    use k8s_openapi::apimachinery::pkg::api::resource::Quantity;
    let quantities = |cpu: &str, memory: &str| {
        BTreeMap::from([
            ("cpu".to_string(), Quantity(cpu.into())),
            ("memory".to_string(), Quantity(memory.into())),
        ])
    };
    let mut labels = backup.mover_pod_labels.clone();
    labels.insert(BACKUP_OF_LABEL.into(), pvc.into());
    Job {
        metadata: ObjectMeta {
            name: Some(api::backup::forget_job(pvc)),
            namespace: Some(ns.into()),
            labels: Some(BTreeMap::from([
                (BACKUP_OF_LABEL.to_string(), pvc.to_string()),
                (
                    "app.kubernetes.io/managed-by".to_string(),
                    MANAGER.to_string(),
                ),
            ])),
            ..Default::default()
        },
        spec: Some(JobSpec {
            backoff_limit: Some(6),
            ttl_seconds_after_finished: Some(7 * 24 * 3600),
            template: PodTemplateSpec {
                metadata: Some(ObjectMeta {
                    labels: Some(labels),
                    ..Default::default()
                }),
                spec: Some(PodSpec {
                    restart_policy: Some("OnFailure".into()),
                    automount_service_account_token: Some(false),
                    containers: vec![Container {
                        name: "forget".into(),
                        image: Some(backup.forget_image.clone()),
                        command: Some(vec![
                            "/bin/sh".into(),
                            "-c".into(),
                            api::backup::FORGET_SCRIPT.into(),
                        ]),
                        // The account quota caps limits.cpu/limits.memory: a pod without limits
                        // is refused there. They fit in the share of the deleted machine.
                        resources: Some(ResourceRequirements {
                            requests: Some(quantities(FORGET_REQUESTS.0, FORGET_REQUESTS.1)),
                            limits: Some(quantities(FORGET_LIMITS.0, FORGET_LIMITS.1)),
                            ..Default::default()
                        }),
                        env: Some(vec![EnvVar {
                            name: "RESTIC_CACHE_DIR".into(),
                            value: Some("/tmp/restic-cache".into()),
                            ..Default::default()
                        }]),
                        env_from: Some(vec![EnvFromSource {
                            secret_ref: Some(SecretEnvSource {
                                name: forget_secret(pvc),
                                optional: Some(false),
                            }),
                            ..Default::default()
                        }]),
                        security_context: Some(SecurityContext {
                            run_as_non_root: Some(true),
                            run_as_user: Some(65534),
                            allow_privilege_escalation: Some(false),
                            ..Default::default()
                        }),
                        ..Default::default()
                    }],
                    ..Default::default()
                }),
            },
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// Secret of the forget Job (owned by the Job, so it goes with it).
pub fn forget_secret(pvc: &str) -> String {
    format!("{pvc}-restic-forget")
}

/// Starts the forget Job of a volume whose PVC is gone (no-op unless `forgetOnDelete` and
/// `secretRef`/`repository` are set). Errors are logged; the repository then simply stays.
pub async fn start_forget(ctx: &Ctx, ns: &str, account: &str, machine: &str, volume: &str) {
    use k8s_openapi::api::batch::v1::Job;
    let cfg = &ctx.config.backup;
    if !cfg.forget_on_delete || !cfg.restic() || !cfg.selects(volume) {
        return;
    }
    let pvc = format!("{machine}-{volume}");
    let res = async {
        let src = source_secret(ctx)
            .await?
            .ok_or_else(|| "backup secret missing".to_string())?;
        let vars = BackupVars {
            namespace: ns,
            pvc: &pvc,
            machine,
            account,
            volume,
            source_machine: machine,
            ..Default::default()
        };
        let repo = cfg.repository_for(&vars).unwrap_or_default();
        let job = Api::<Job>::namespaced(ctx.client.clone(), ns)
            .patch(
                &api::backup::forget_job(&pvc),
                &PatchParams::apply(MANAGER).force(),
                &Patch::Apply(&forget_job(cfg, ns, &pvc)),
            )
            .await
            .map_err(|e| format!("forget job: {e}"))?;
        let owner = OwnerReference {
            api_version: "batch/v1".into(),
            kind: "Job".into(),
            name: job.name_any(),
            uid: job.meta().uid.clone().unwrap_or_default(),
            ..Default::default()
        };
        apply_secret(
            ctx,
            &restic_secret(&src, &forget_secret(&pvc), ns, &pvc, &repo, owner),
        )
        .await?;
        tracing::info!(%ns, %pvc, %repo, "forgetting the restic repository of a deleted volume");
        Ok::<(), String>(())
    }
    .await;
    if let Err(e) = res {
        tracing::warn!(%ns, %pvc, error = %e, "starting the forget job failed");
    }
}

/// Applies rendered objects with `owner`; returns the applied objects (as the API server returned
/// them, with status) and the errors.
async fn apply_rendered(
    ctx: &Ctx,
    vars: &BackupVars<'_>,
    objs: Vec<Value>,
    owner: &OwnerReference,
) -> (Vec<Value>, Vec<String>) {
    let mut applied = vec![];
    let mut errors = vec![];
    for obj in objs {
        let (Some(api_version), Some(kind), Some(name)) = (
            obj["apiVersion"].as_str().map(String::from),
            obj["kind"].as_str().map(String::from),
            obj["metadata"]["name"].as_str().map(String::from),
        ) else {
            continue; // checked by `render`
        };
        let res = async {
            let ar = resource(ctx, &api_version, &kind).await?;
            let api =
                Api::<DynamicObject>::namespaced_with(ctx.client.clone(), vars.namespace, &ar);
            let params = PatchParams::apply(MANAGER).force();
            api.patch(&name, &params, &Patch::Apply(&with_owner(obj, owner)))
                .await
                .map_err(|e| e.to_string())
        }
        .await;
        match res {
            Ok(o) => {
                ctx.metrics
                    .backup_objects_applied
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if let Ok(mut v) = serde_json::to_value(&o) {
                    v["kind"] = Value::String(kind.clone());
                    applied.push(v);
                }
            }
            Err(e) => {
                ctx.metrics
                    .backup_objects_failed
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                tracing::warn!(pvc = %vars.pvc, %kind, %name, error = %e, "applying backup object failed");
                errors.push(format!("backup {kind} {name}: {e}"));
            }
        }
    }
    (applied, errors)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gvk_of_core_and_group_kinds() {
        let g = gvk("volsync.backube/v1alpha1", "ReplicationSource");
        assert_eq!(
            (g.group.as_str(), g.version.as_str()),
            ("volsync.backube", "v1alpha1")
        );
        let g = gvk("v1", "ConfigMap");
        assert_eq!(
            (g.group.as_str(), g.version.as_str(), g.kind.as_str()),
            ("", "v1", "ConfigMap")
        );
    }

    #[test]
    fn restic_secret_adds_the_repository() {
        let src: Secret = serde_json::from_value(json!({
            "metadata": {"name": "volsync-restic", "namespace": "fleet-system"},
            "data": {"RESTIC_PASSWORD": "cHc=", "RESTIC_REPOSITORY": "b2xk"},
            "stringData": {"AWS_ACCESS_KEY_ID": "k"},
        }))
        .unwrap();
        let pvc: PersistentVolumeClaim =
            serde_json::from_value(json!({"metadata": {"name": "web-home", "uid": "u1"}})).unwrap();
        let s = restic_secret(
            &src,
            "web-home-restic",
            "fleet-alice",
            "web-home",
            "s3:http://s3/volsync/alice/web-home",
            pvc_owner(&pvc),
        );
        let d = s.data.unwrap();
        assert_eq!(d["RESTIC_PASSWORD"].0, b"pw");
        assert_eq!(d["AWS_ACCESS_KEY_ID"].0, b"k");
        assert_eq!(d[REPOSITORY_KEY].0, b"s3:http://s3/volsync/alice/web-home");
        assert_eq!(s.metadata.namespace.as_deref(), Some("fleet-alice"));
        assert_eq!(s.metadata.labels.unwrap()[BACKUP_OF_LABEL], "web-home");
        assert_eq!(s.metadata.owner_references.unwrap()[0].uid, "u1");
    }

    #[test]
    fn machine_owner_reference() {
        let mut m = api::Machine::new("web", Default::default());
        m.metadata.uid = Some("u2".into());
        let o = with_owner(json!({"metadata": {"name": "x"}}), &machine_owner(&m));
        let r = &o["metadata"]["ownerReferences"][0];
        assert_eq!(r["kind"], "Machine");
        assert_eq!(
            r["apiVersion"],
            "fleet.multica-community.github.io/v1alpha1"
        );
        assert_eq!(
            (r["name"].as_str(), r["uid"].as_str()),
            (Some("web"), Some("u2"))
        );
    }

    #[test]
    fn forget_job_uses_its_secret_and_mover_labels() {
        let cfg = api::Config::from_vars([
            ("FLEET_MULTICA_SERVER_URL", "http://m"),
            ("FLEET_BACKUP_VOLUMES", "home"),
            ("FLEET_BACKUP_FORGET_ON_DELETE", "true"),
        ])
        .unwrap();
        let j = forget_job(&cfg.backup, "fleet-alice", "web-home");
        assert_eq!(j.metadata.name.as_deref(), Some("web-home-forget"));
        let t = j.spec.unwrap().template;
        assert_eq!(
            t.metadata.unwrap().labels.unwrap()["app.kubernetes.io/created-by"],
            "volsync"
        );
        let c = &t.spec.unwrap().containers[0];
        assert_eq!(c.image.as_deref(), Some(api::backup::DEFAULT_FORGET_IMAGE));
        assert_eq!(
            c.env_from.as_ref().unwrap()[0]
                .secret_ref
                .as_ref()
                .unwrap()
                .name,
            "web-home-restic-forget"
        );
        assert!(c.command.as_ref().unwrap()[2].contains("restic forget --prune"));
        // the account quota refuses pods without CPU/memory limits
        let r = c.resources.as_ref().unwrap();
        let limits = r.limits.as_ref().unwrap();
        assert_eq!(limits["cpu"].0, FORGET_LIMITS.0);
        assert_eq!(limits["memory"].0, FORGET_LIMITS.1);
        assert_eq!(r.requests.as_ref().unwrap()["memory"].0, FORGET_REQUESTS.1);
    }

    #[test]
    fn owner_is_the_pvc() {
        let pvc: PersistentVolumeClaim =
            serde_json::from_value(json!({"metadata": {"name": "web-home", "uid": "u1"}})).unwrap();
        let o = with_owner(json!({"metadata": {"name": "x"}}), &pvc_owner(&pvc));
        assert_eq!(
            o["metadata"]["ownerReferences"][0]["kind"],
            "PersistentVolumeClaim"
        );
        assert_eq!(o["metadata"]["ownerReferences"][0]["name"], "web-home");
        assert_eq!(o["metadata"]["ownerReferences"][0]["uid"], "u1");
    }
}
