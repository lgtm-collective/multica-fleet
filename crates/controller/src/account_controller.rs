//! Reconcile loop of `Account`: applies the objects from [`crate::account::desired`], writes the status,
//! and on deletion waits for the account's machines to be gone before deleting the namespace.

use std::sync::Arc;
use std::time::Duration;

use api::{Account, Condition, Machine, account_namespace};
use futures::StreamExt;
use k8s_openapi::api::core::v1::{
    ConfigMap, Namespace, PersistentVolumeClaim, ResourceQuota, Secret, ServiceAccount,
};
use k8s_openapi::api::networking::v1::NetworkPolicy;
use k8s_openapi::api::rbac::v1::RoleBinding;
use kube::api::{Api, DeleteParams, ListParams, Patch, PatchParams};
use kube::runtime::controller::{Action, Controller};
use kube::runtime::finalizer::{Event, finalizer};
use kube::runtime::{WatchStreamExt, watcher};
use kube::{Resource, ResourceExt};
use serde_json::json;
use tracing::{info, warn};

use crate::account::{Admin, KEY_SECRET, KEY_SOURCE_FIELD, MANAGER, copies, desired};
use crate::overhead::QuotaOverhead;

pub const FINALIZER: &str = "fleet.multica-community.github.io/account";

pub use crate::Ctx;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("kubernetes: {0}")]
    Kube(#[from] kube::Error),
    #[error("finalizer: {0}")]
    Finalizer(#[source] Box<kube::runtime::finalizer::Error<Error>>),
    /// Cleanup is not done yet; must be an error so kube-runtime keeps the finalizer.
    #[error("cleanup pending: {0}")]
    CleanupPending(String),
}

/// The cleanup asked to run again later (not a failure: debug log, shorter requeue).
pub fn cleanup_pending_duration(e: &Error) -> Option<Duration> {
    let inner = match e {
        Error::CleanupPending(_) => return Some(Duration::from_secs(10)),
        Error::Finalizer(f) => f.as_ref(),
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

/// Agent profiles the portal keeps in the system namespace (`ctx.config.system_namespace`):
/// copied into the account namespace, with the profiles' MCP servers resolved from the
/// `McpServer`s there and the allowed `SharedSkillset`s added; copies whose source is gone are
/// deleted.
/// Returns the sources (the portal's Secrets of the account in the system namespace).
async fn sync_copies(account: &Account, ctx: &Ctx, ns: &str) -> Result<Vec<Secret>, Error> {
    let name = account.name_any();
    let system_ns = &ctx.config.system_namespace;
    let sources = Api::<Secret>::namespaced(ctx.client.clone(), system_ns)
        .list(&ListParams::default().labels(&format!(
            "{}={name},{}=true",
            api::ACCOUNT_LABEL,
            api::COPY_LABEL
        )))
        .await?
        .items;
    let server_api = Api::<api::McpServer>::namespaced(ctx.client.clone(), system_ns);
    let provider_api = Api::<api::PiSharedProvider>::namespaced(ctx.client.clone(), system_ns);
    let shared_api = Api::<api::SharedSkillset>::namespaced(ctx.client.clone(), system_ns);
    let profile_api = Api::<api::SharedAgentProfile>::namespaced(ctx.client.clone(), system_ns);
    let cache_api = Api::<ConfigMap>::namespaced(ctx.client.clone(), system_ns);
    let lp = ListParams::default();
    let cache_lp =
        ListParams::default().labels(&format!("{}=true", api::shared_skillset::CACHE_LABEL));
    let (servers, pi_providers, shared_skillsets, shared_profiles, cache_maps) = tokio::try_join!(
        server_api.list(&lp),
        provider_api.list(&lp),
        shared_api.list(&lp),
        profile_api.list(&lp),
        cache_api.list(&cache_lp)
    )?;
    let skillset_cache: std::collections::BTreeMap<
        String,
        std::collections::BTreeMap<String, String>,
    > = cache_maps
        .items
        .iter()
        .filter_map(api::shared_skillset::parse_cache)
        .collect();
    // Resolve the API keys of shared providers that reference a Secret, so the per-task
    // `shared_<name>` profiles carry them. A missing Secret/key leaves the variable unset (the
    // provider's catalog still exists and the portal lists a CRD fallback).
    let secret_api = Api::<Secret>::namespaced(ctx.client.clone(), system_ns);
    let mut shared_keys = std::collections::BTreeMap::new();
    for p in &pi_providers.items {
        if !api::pi_shared_provider::allowed(&p.spec, &account.spec.owner.groups)
            || api::pi_shared_provider::validate(&p.spec).is_err()
        {
            continue;
        }
        let Some(r) = &p.spec.api_key_secret_ref else {
            continue;
        };
        if r.name.trim().is_empty() || r.key.trim().is_empty() {
            continue;
        }
        let provider_name = p.metadata.name.clone().unwrap_or_default();
        let secret = secret_api.get_opt(&r.name).await?;
        let value = secret
            .and_then(|s| s.data)
            .and_then(|mut d| d.remove(&r.key))
            .and_then(|v| String::from_utf8(v.0).ok())
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty());
        match value {
            Some(v) => {
                shared_keys.insert(provider_name, v);
            }
            None => warn!(
                account = %name,
                provider = %provider_name,
                secret = %r.name,
                key = %r.key,
                "shared provider key Secret/key is missing or empty"
            ),
        }
    }
    // Values of the `secretVars` of the shared agent profiles the account may use; a missing
    // Secret/key leaves the variable unset.
    let groups = &account.spec.owner.groups;
    let mut secret_vars = std::collections::BTreeMap::new();
    let mut secrets = std::collections::BTreeMap::new();
    for p in api::shared_agent_profile::allowed_profiles(&shared_profiles.items, groups) {
        for r in p.spec.secret_vars.values() {
            if !secrets.contains_key(&r.name) {
                let data = secret_api.get_opt(&r.name).await?.and_then(|s| s.data);
                secrets.insert(r.name.clone(), data.unwrap_or_default());
            }
            match secrets[&r.name]
                .get(&r.key)
                .and_then(|v| String::from_utf8(v.0.clone()).ok())
            {
                Some(v) => {
                    secret_vars.insert((r.name.clone(), r.key.clone()), v);
                }
                None => warn!(
                    account = %name,
                    profile = %p.name_any(),
                    secret = %r.name,
                    key = %r.key,
                    "shared agent profile Secret/key is missing"
                ),
            }
        }
    }
    let admin = Admin {
        servers: &servers.items,
        pi_providers: &pi_providers.items,
        skillsets: &shared_skillsets.items,
        skillset_cache,
        profiles: &shared_profiles.items,
        provider_keys: shared_keys,
        secret_vars,
    };
    let wanted = copies(account, &sources, &admin);
    let target = Api::<Secret>::namespaced(ctx.client.clone(), ns);
    for s in &wanted {
        target
            .patch(&s.name_any(), &ssa(), &Patch::Apply(s))
            .await?;
    }
    let existing = target
        .list(&ListParams::default().labels(&format!("{}=true", api::COPIED_LABEL)))
        .await?
        .items;
    for s in existing {
        if !wanted.iter().any(|w| w.name_any() == s.name_any()) {
            info!(account = %name, secret = %s.name_any(), "removing copy without source");
            target
                .delete(&s.name_any(), &DeleteParams::default())
                .await?;
        }
    }
    Ok(sources)
}

/// Applies the user groups of the account's agents in Multica (see `crate::agent_sharing`).
async fn sync_sharing(
    account: &Account,
    ctx: &Ctx,
    token: &[u8],
    sources: &[Secret],
) -> Result<Option<Condition>, Error> {
    let Some(profiles) = sources.iter().find(|s| {
        s.annotations()
            .get(api::COPY_AS_ANNOTATION)
            .map(String::as_str)
            == Some(api::ENV_PROFILES_SECRET)
    }) else {
        return Ok(None);
    };
    let profiles: std::collections::BTreeMap<String, String> = profiles
        .data
        .clone()
        .unwrap_or_default()
        .into_iter()
        .map(|(k, v)| (k, String::from_utf8_lossy(&v.0).into_owned()))
        .collect();
    if !profiles.contains_key(api::AGENTS_MAP_KEY) {
        return Ok(None);
    }
    let shared =
        Api::<api::SharedUserGroup>::namespaced(ctx.client.clone(), &ctx.config.system_namespace)
            .list(&ListParams::default())
            .await?
            .items;
    let key = String::from_utf8_lossy(token).trim().to_string();
    let client =
        multica_client::Client::with_http(ctx.http.clone(), &ctx.config.multica_server_url, &key);
    Ok(crate::agent_sharing::sync(
        &account.name_any(),
        &client,
        &profiles,
        &shared,
        &account.spec.owner.groups,
    )
    .await)
}

pub async fn run(ctx: Arc<Ctx>) {
    let client = ctx.client.clone();
    let system_ns = ctx.config.system_namespace.clone();
    let metrics = ctx.metrics.clone();
    metrics.accounts_loop.start();
    let accounts: Api<Account> = Api::all(client.clone());
    let owned = watcher::Config::default().labels(api::ACCOUNT_LABEL);
    Controller::new(accounts, watcher::Config::default())
        // No `.owns(Secret)`: the controller cannot list/watch Secrets cluster-wide (only in the
        // system namespace and the account namespaces it binds itself in), so drift of a Secret in
        // an account namespace is corrected by the periodic requeue below.
        .owns(Api::<ResourceQuota>::all(client.clone()), owned.clone())
        // key, tokens and env profiles the portal writes in the system namespace
        .watches(
            Api::<Secret>::namespaced(client.clone(), &system_ns),
            owned,
            |s: Secret| {
                s.labels()
                    .get(api::ACCOUNT_LABEL)
                    .map(|a| kube::runtime::reflector::ObjectRef::<Account>::new(a))
            },
        )
        // an admin changed an MCP server, Pi shared provider, shared skill set or agent profile: every account's
        // profiles are resolved again
        .reconcile_all_on(
            watcher(
                Api::<api::McpServer>::namespaced(client.clone(), &system_ns),
                watcher::Config::default(),
            )
            .touched_objects()
            .filter_map(|r| async move { r.ok().map(|_| ()) }),
        )
        .reconcile_all_on(
            watcher(
                Api::<api::PiSharedProvider>::namespaced(client.clone(), &system_ns),
                watcher::Config::default(),
            )
            .touched_objects()
            .filter_map(|r| async move { r.ok().map(|_| ()) }),
        )
        .reconcile_all_on(
            watcher(
                Api::<api::SharedSkillset>::namespaced(client.clone(), &system_ns),
                watcher::Config::default(),
            )
            .touched_objects()
            .filter_map(|r| async move { r.ok().map(|_| ()) }),
        )
        // resolved Git skill sets (cache ConfigMaps written by the skillset controller)
        .reconcile_all_on(
            watcher(
                Api::<ConfigMap>::namespaced(client.clone(), &system_ns),
                watcher::Config::default()
                    .labels(&format!("{}=true", api::shared_skillset::CACHE_LABEL)),
            )
            .touched_objects()
            .filter_map(|r| async move { r.ok().map(|_| ()) }),
        )
        .reconcile_all_on(
            watcher(
                Api::<api::SharedAgentProfile>::namespaced(client.clone(), &system_ns),
                watcher::Config::default(),
            )
            .touched_objects()
            .filter_map(|r| async move { r.ok().map(|_| ()) }),
        )
        // an admin changed a shared user group: agents shared with it are applied again
        .reconcile_all_on(
            watcher(
                Api::<api::SharedUserGroup>::namespaced(client.clone(), &system_ns),
                watcher::Config::default(),
            )
            .touched_objects()
            .filter_map(|r| async move { r.ok().map(|_| ()) }),
        )
        // a rotated shared-provider API key Secret in the system namespace reaches running machines
        .reconcile_all_on(
            watcher(
                Api::<Secret>::namespaced(client.clone(), &system_ns),
                watcher::Config::default(),
            )
            .touched_objects()
            .filter_map(|r| async move { r.ok().map(|_| ()) }),
        )
        // a changed RuntimeClass overhead changes every account's quota (HOME-124); backoff: a
        // missing RBAC rule must not turn the watch into a busy loop
        .reconcile_all_on(
            watcher(
                Api::<k8s_openapi::api::node::v1::RuntimeClass>::all(client.clone()),
                watcher::Config::default(),
            )
            .default_backoff()
            .touched_objects()
            .filter_map(|r| async move { r.ok().map(|_| ()) }),
        )
        // collapse the burst after creation (finalizer, status, owned objects, quota status)
        .with_config(crate::controller_config())
        .shutdown_on_signal()
        .run(reconcile, error_policy, ctx)
        .for_each(|res| {
            let metrics = metrics.clone();
            async move {
                let l = &metrics.accounts_loop;
                match res {
                    Ok((obj, _)) => {
                        l.reconciled(true);
                        info!(account = %obj.name, "reconciled")
                    }
                    Err(kube::runtime::controller::Error::ObjectNotFound(obj)) => {
                        l.reconciled(true);
                        metrics.set_account(&obj.name, false);
                    }
                    Err(kube::runtime::controller::Error::ReconcilerFailed(e, _))
                        if cleanup_pending_duration(&e).is_some() =>
                    {
                        l.reconciled(true);
                        tracing::debug!("account deletion in progress")
                    }
                    Err(e) => {
                        l.reconciled(false);
                        warn!(error = %e, "account reconcile failed")
                    }
                }
            }
        })
        .await;
    metrics.accounts_loop.stop();
}

fn error_policy(account: Arc<Account>, err: &Error, _: Arc<Ctx>) -> Action {
    let name = account.name_any();
    if let Some(d) = cleanup_pending_duration(err) {
        tracing::debug!(account = %name, error = %err, "account cleanup pending");
        return Action::requeue(d);
    }
    warn!(account = %name, error = %err, "account reconcile failed");
    Action::requeue(Duration::from_secs(30))
}

async fn reconcile(account: Arc<Account>, ctx: Arc<Ctx>) -> Result<Action, Error> {
    let api: Api<Account> = Api::all(ctx.client.clone());
    finalizer(&api, FINALIZER, account, |event| async {
        match event {
            Event::Apply(a) => {
                ctx.metrics.set_account(&a.name_any(), true);
                apply(&a, &ctx).await
            }
            Event::Cleanup(a) => {
                let r = cleanup(&a, &ctx).await;
                if r.is_ok() {
                    ctx.metrics.set_account(&a.name_any(), false);
                }
                r
            }
        }
    })
    .await
    .map_err(|e| Error::Finalizer(Box::new(e)))
}

fn ssa() -> PatchParams {
    PatchParams::apply(MANAGER).force()
}

async fn apply(account: &Account, ctx: &Ctx) -> Result<Action, Error> {
    let name = account.name_any();
    let ns = account_namespace(&name);
    let client = &ctx.client;

    // The key Secret must live in the system namespace: the portal cannot point the controller
    // elsewhere.
    let system_ns = &ctx.config.system_namespace;
    let key_ref = &account.spec.multica.key_secret_ref;
    let token = if &key_ref.namespace == system_ns {
        Api::<Secret>::namespaced(client.clone(), system_ns)
            .get_opt(&key_ref.name)
            .await?
            .and_then(|s| s.data)
            .and_then(|mut d| d.remove(KEY_SOURCE_FIELD))
            .map(|b| b.0)
    } else {
        None
    };

    // The quota reserves the largest pod overhead of the machines' RuntimeClasses (HOME-124).
    let overhead = QuotaOverhead::of(&crate::overhead::machine_runtime_classes(ctx).await);
    let objs = desired(account, token.as_deref(), &ctx.config, overhead);
    Api::<Namespace>::all(client.clone())
        .patch(&ns, &ssa(), &Patch::Apply(&objs.namespace))
        .await?;
    // Secret access in this namespace comes only from this binding: apply it before any Secret.
    if let Some(rb) = &objs.secrets_role_binding {
        Api::<RoleBinding>::namespaced(client.clone(), &ns)
            .patch(&rb.name_any(), &ssa(), &Patch::Apply(rb))
            .await?;
    }
    let sa = objs
        .service_account
        .metadata
        .name
        .clone()
        .unwrap_or_default();
    Api::<ServiceAccount>::namespaced(client.clone(), &ns)
        .patch(&sa, &ssa(), &Patch::Apply(&objs.service_account))
        .await?;
    let np_api = Api::<NetworkPolicy>::namespaced(client.clone(), &ns);
    for np in &objs.network_policies {
        np_api
            .patch(&np.name_any(), &ssa(), &Patch::Apply(np))
            .await?;
    }
    if !objs
        .network_policies
        .iter()
        .any(|n| n.name_any() == crate::account::BACKUP_EGRESS_POLICY)
    {
        match np_api
            .delete(
                crate::account::BACKUP_EGRESS_POLICY,
                &DeleteParams::default(),
            )
            .await
        {
            Ok(_) => {}
            Err(kube::Error::Api(e)) if e.code == 404 => {}
            Err(e) => return Err(e.into()),
        }
    }
    Api::<ResourceQuota>::namespaced(client.clone(), &ns)
        .patch(&objs.quota.name_any(), &ssa(), &Patch::Apply(&objs.quota))
        .await?;
    let pvc_api = Api::<PersistentVolumeClaim>::namespaced(client.clone(), &ns);
    if let Some(pvc) = &objs.handoff_pvc {
        let existing = pvc_api.get_opt(&pvc.name_any()).await?;
        let wanted = crate::machine_controller::keep_larger(pvc.clone(), existing.as_ref());
        pvc_api
            .patch(&wanted.name_any(), &ssa(), &Patch::Apply(&wanted))
            .await?;
    }
    let key_api = Api::<Secret>::namespaced(client.clone(), &ns);
    if let Some(secret) = &objs.key_secret {
        key_api
            .patch(&secret.name_any(), &ssa(), &Patch::Apply(secret))
            .await?;
    } else {
        // The source key is gone or invalid: do not keep handing the old key to machines.
        match key_api.delete(KEY_SECRET, &DeleteParams::default()).await {
            Ok(_) => {}
            Err(kube::Error::Api(e)) if e.code == 404 => {}
            Err(e) => return Err(e.into()),
        }
    }
    let sources = sync_copies(account, ctx, &ns).await?;
    let sharing = match (&token, &objs.key_secret) {
        (Some(t), Some(_)) => sync_sharing(account, ctx, t, &sources).await?,
        _ => None,
    };
    // kept volumes of deleted machines expire (R4); also runs while the account is idle
    crate::machine_controller::sweep_volumes(account, ctx, &ns).await?;

    let ready = if &key_ref.namespace != system_ns {
        Condition::new(
            "Ready",
            false,
            "KeySecretNamespace",
            format!("key Secret must be in {system_ns}"),
        )
    } else if objs.key_secret.is_none() {
        Condition::new(
            "Ready",
            false,
            "KeySecretMissing",
            format!(
                "Secret {system_ns}/{} has no key {KEY_SOURCE_FIELD:?}",
                key_ref.name
            ),
        )
    } else {
        Condition::new("Ready", true, "Reconciled", format!("namespace {ns} ready"))
    };
    let ok = ready.status == "True";
    let wanted = json!({
        "namespace": ns,
        "conditions": std::iter::once(ready).chain(sharing).collect::<Vec<_>>(),
        "observedGeneration": account.meta().generation,
    });
    // write only on change: every status write is a watch event that reconciles again
    if !status_matches(account, &wanted) {
        let status = json!({
            "apiVersion": "fleet.multica-community.github.io/v1alpha1",
            "kind": "Account",
            "status": wanted,
        });
        Api::<Account>::all(client.clone())
            .patch_status(&name, &ssa(), &Patch::Apply(status))
            .await?;
    }

    // Without the key, retry sooner; otherwise the owned-object watches trigger us (account-namespace
    // Secrets are not watched: their drift is corrected here).
    Ok(Action::requeue(Duration::from_secs(if ok {
        600
    } else {
        60
    })))
}

/// The account's current status already equals `wanted` (fields the status writer sets).
fn status_matches(account: &Account, wanted: &serde_json::Value) -> bool {
    let current = serde_json::to_value(&account.status).unwrap_or_default();
    wanted
        .as_object()
        .is_some_and(|w| w.iter().all(|(k, v)| current.get(k) == Some(v)))
}

/// Machines drain and delete their own runtimes (their finalizers); the account waits for them,
/// then deletes its namespace (PVs follow `FLEET_STORAGE_RECLAIM_POLICY`).
async fn cleanup(account: &Account, ctx: &Ctx) -> Result<Action, Error> {
    let ns = account_namespace(&account.name_any());
    let machines = Api::<Machine>::namespaced(ctx.client.clone(), &ns);
    let remaining = match machines.list(&ListParams::default()).await {
        Ok(list) => list.items,
        Err(kube::Error::Api(e)) if e.code == 404 => vec![],
        Err(e) => return Err(e.into()),
    };
    if !remaining.is_empty() {
        for m in &remaining {
            if m.meta().deletion_timestamp.is_none() {
                machines
                    .delete(&m.name_any(), &DeleteParams::default())
                    .await?;
            }
        }
        info!(namespace = %ns, machines = remaining.len(), "waiting for machines to be deleted");
        return Err(Error::CleanupPending(format!(
            "waiting for {} machine(s) to be deleted",
            remaining.len()
        )));
    }
    match Api::<Namespace>::all(ctx.client.clone())
        .delete(&ns, &DeleteParams::default())
        .await
    {
        Ok(_) => {}
        Err(kube::Error::Api(e)) if e.code == 404 => {}
        Err(e) => return Err(e.into()),
    }
    // The namespace is going away; also remove the account-owned Secrets in the system namespace
    // (the Multica key and the agent profiles), so recreating the same identity does not inherit
    // stale credentials or profiles.
    let secrets = Api::<Secret>::namespaced(ctx.client.clone(), &ctx.config.system_namespace);
    let sources = match secrets
        .list(&ListParams::default().labels(&format!(
            "{}={}",
            api::ACCOUNT_LABEL,
            account.name_any()
        )))
        .await
    {
        Ok(list) => list.items,
        Err(kube::Error::Api(e)) if e.code == 404 => vec![],
        Err(e) => return Err(e.into()),
    };
    for secret in sources {
        match secrets
            .delete(&secret.name_any(), &DeleteParams::default())
            .await
        {
            Ok(_) => {}
            Err(kube::Error::Api(e)) if e.code == 404 => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(Action::await_change())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleanup_pending_is_requeued_shortly() {
        let e = Error::CleanupPending("waiting for machines".into());
        assert_eq!(cleanup_pending_duration(&e), Some(Duration::from_secs(10)));
        assert_eq!(
            cleanup_pending_duration(&Error::CleanupPending("x".into())),
            Some(Duration::from_secs(10))
        );
    }

    #[test]
    fn status_write_skipped_when_unchanged() {
        let mut a = Account::new("alice", Default::default());
        a.metadata.generation = Some(1);
        let wanted = json!({
            "namespace": "fleet-alice",
            "conditions": [Condition::new("Ready", true, "Reconciled", "namespace fleet-alice ready")],
            "observedGeneration": 1,
        });
        assert!(!status_matches(&a, &wanted));
        a.status = serde_json::from_value(wanted.clone()).unwrap();
        assert!(status_matches(&a, &wanted));
        let mut changed = wanted.clone();
        changed["observedGeneration"] = json!(2);
        assert!(!status_matches(&a, &changed));
    }
}
