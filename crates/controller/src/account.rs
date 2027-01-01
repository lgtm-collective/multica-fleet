//! Desired objects of an `Account`: namespace, quota, policies, key copy and handoff PVC.
//! Pure functions; the reconcile loop applies them with server-side apply.

use std::collections::BTreeMap;

use api::{ACCOUNT_LABEL, Account, Config, HandoffMode, account_namespace};
use k8s_openapi::ByteString;
use k8s_openapi::api::core::v1::{
    Namespace, PersistentVolumeClaim, PersistentVolumeClaimSpec, ResourceQuota, ResourceQuotaSpec,
    Secret, ServiceAccount, VolumeResourceRequirements,
};
use k8s_openapi::api::networking::v1::{
    NetworkPolicy, NetworkPolicyEgressRule, NetworkPolicyIngressRule, NetworkPolicyPeer,
    NetworkPolicyPort, NetworkPolicySpec,
};
use k8s_openapi::api::rbac::v1::{RoleBinding, RoleRef, Subject};
use k8s_openapi::apimachinery::pkg::api::resource::Quantity;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::{LabelSelector, ObjectMeta, OwnerReference};
use k8s_openapi::apimachinery::pkg::util::intstr::IntOrString;
use kube::Resource;
use serde_json::json;

use crate::overhead::QuotaOverhead;

/// Name of the copied key Secret in `fleet-<user>`; machines use it as `envFrom` (`MULTICA_TOKEN`).
pub const KEY_SECRET: &str = "multica-key";
/// Key of the personal access key in the source Secret in the system namespace.
pub const KEY_SOURCE_FIELD: &str = "token";
/// ServiceAccount of machine pods (no token mounted, no RBAC).
pub const MACHINE_SERVICE_ACCOUNT: &str = "machine";
/// Field manager for server-side apply.
pub const MANAGER: &str = "multica-fleet-controller";

pub struct AccountObjects {
    pub namespace: Namespace,
    pub service_account: ServiceAccount,
    pub network_policies: Vec<NetworkPolicy>,
    pub quota: ResourceQuota,
    /// `None` while the source Secret is missing.
    pub key_secret: Option<Secret>,
    /// Grants the controller its Secret access in this namespace (it has none cluster-wide);
    /// `None` without `FLEET_CONTROLLER_SECRETS_CLUSTERROLE` / `FLEET_CONTROLLER_SERVICE_ACCOUNT`.
    pub secrets_role_binding: Option<RoleBinding>,
    /// Shared session-handoff volume for all machines of this account: ReadWriteMany `handoff`
    /// (mode `rwx`), ReadWriteOnce `handoff-rwo` (mode `rwo`), none in modes `local` / `off`.
    pub handoff_pvc: Option<PersistentVolumeClaim>,
}

/// One PVC in `fleet-<account>` holding the issue run ledger, portable session bundles, repo
/// snapshots and transcripts shared by all machines of that account (see [`HandoffMode`]).
pub fn handoff_pvc(account: &Account, cfg: &Config) -> Option<PersistentVolumeClaim> {
    let mode = cfg.handoff_mode;
    let name = mode.pvc()?;
    let (access, class) = match mode {
        HandoffMode::Rwo => (
            "ReadWriteOnce",
            cfg.handoff_rwo_storage_class
                .clone()
                .or_else(|| cfg.storage_class.clone()),
        ),
        _ => ("ReadWriteMany", cfg.handoff_storage_class.clone()),
    };
    let acc = account.metadata.name.clone().unwrap_or_default();
    let mut labels = labels(&acc);
    labels.extend(cfg.handoff_pvc_labels.clone());
    let annotations =
        (!cfg.handoff_pvc_annotations.is_empty()).then(|| cfg.handoff_pvc_annotations.clone());
    Some(PersistentVolumeClaim {
        metadata: ObjectMeta {
            name: Some(name.into()),
            namespace: Some(account_namespace(&acc)),
            labels: Some(labels),
            annotations,
            ..Default::default()
        },
        spec: Some(PersistentVolumeClaimSpec {
            access_modes: Some(vec![access.into()]),
            storage_class_name: class,
            resources: Some(VolumeResourceRequirements {
                requests: Some(BTreeMap::from([(
                    "storage".into(),
                    Quantity(cfg.handoff_size.clone()),
                )])),
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    })
}

fn labels(account: &str) -> BTreeMap<String, String> {
    BTreeMap::from([
        (ACCOUNT_LABEL.to_string(), account.to_string()),
        (
            "app.kubernetes.io/managed-by".to_string(),
            MANAGER.to_string(),
        ),
    ])
}

fn owner_ref(account: &Account) -> Option<OwnerReference> {
    account.controller_owner_ref(&())
}

fn meta(account: &Account, name: &str) -> ObjectMeta {
    let acc = account.metadata.name.clone().unwrap_or_default();
    ObjectMeta {
        name: Some(name.to_string()),
        namespace: Some(account_namespace(&acc)),
        labels: Some(labels(&acc)),
        owner_references: owner_ref(account).map(|o| vec![o]),
        ..Default::default()
    }
}

/// Quota name of the machine count: each machine is exactly one StatefulSet, while backup,
/// restore and forget pods are not (a `pods` count would let them block or be blocked by machines).
pub const MACHINE_COUNT_QUOTA: &str = "count/statefulsets.apps";
/// `n ×` (the per-machine maximum + pod overhead headroom + `backup`, the room for one backup
/// mover pod), as millicores (`cpu`) or bytes. Unparsable input (config is checked at load; `0`
/// and `""` mean none) counts as 0.
fn scaled(max: &str, overhead: f64, backup: &str, n: u32, cpu: bool) -> Quantity {
    let q = |s: &str| api::config::parse_quantity(s).unwrap_or(0.0);
    let v = (q(max) + overhead + q(backup)) * f64::from(n);
    Quantity(if cpu {
        format!("{}m", (v * 1000.0).round() as u64)
    } else {
        format!("{}", v.round() as u64)
    })
}

/// The account's `limits.cpu` and `limits.memory` quota: per machine the maximum, the pod overhead
/// of its RuntimeClass ([`QuotaOverhead`]: the largest of the machines' classes, at least 1 core
/// and 2 GiB) and, while backups are on, the room for one backup mover pod.
pub fn quota_limits(
    account: &Account,
    cfg: &Config,
    overhead: QuotaOverhead,
) -> [(String, Quantity); 2] {
    let n = max_machines(account, cfg);
    // Room for one backup mover pod per machine, only while backups are on.
    let (backup_cpu, backup_memory) = if cfg.backup.enabled() {
        (
            cfg.backup.quota_headroom_cpu.as_str(),
            cfg.backup.quota_headroom_memory.as_str(),
        )
    } else {
        ("", "")
    };
    [
        (
            "limits.cpu".to_string(),
            scaled(
                &cfg.max_machine_cpu_limit,
                overhead.cpu,
                backup_cpu,
                n,
                true,
            ),
        ),
        (
            "limits.memory".to_string(),
            scaled(
                &cfg.max_machine_memory_limit,
                overhead.memory,
                backup_memory,
                n,
                false,
            ),
        ),
    ]
}

fn max_machines(account: &Account, cfg: &Config) -> u32 {
    account
        .spec
        .limits
        .as_ref()
        .and_then(|l| l.max_machines)
        .unwrap_or(cfg.default_max_machines_per_user)
}

/// Builds everything an account needs. `token` is the personal access key from the source Secret.
/// `overhead` is the pod overhead the quota reserves per machine (see [`quota_limits`]).
pub fn desired(
    account: &Account,
    token: Option<&[u8]>,
    cfg: &Config,
    overhead: QuotaOverhead,
) -> AccountObjects {
    let acc = account.metadata.name.clone().unwrap_or_default();
    let ns = account_namespace(&acc);

    // The namespace is deliberately not owned by the Account: deleting it is the finalizer's job
    // (drain machines, delete runtimes), never the garbage collector's.
    // Installation extras (`FLEET_ACCOUNT_NAMESPACE_*`) first, so our own labels win.
    let mut ns_labels = cfg.account_namespace_labels.clone();
    ns_labels.extend(labels(&acc));
    // Machines run privileged inside their Kata VM; nobody but the controller creates pods here.
    ns_labels.insert(
        "pod-security.kubernetes.io/enforce".into(),
        "privileged".into(),
    );
    let namespace = Namespace {
        metadata: ObjectMeta {
            name: Some(ns.clone()),
            labels: Some(ns_labels),
            annotations: (!cfg.account_namespace_annotations.is_empty())
                .then(|| cfg.account_namespace_annotations.clone()),
            ..Default::default()
        },
        ..Default::default()
    };

    let service_account = ServiceAccount {
        metadata: meta(account, MACHINE_SERVICE_ACCOUNT),
        automount_service_account_token: Some(false),
        ..Default::default()
    };

    // Machines, not pods: backup/restore pods must neither count as machines nor be refused
    // because the account already runs its maximum of machines. Optional
    // (`FLEET_QUOTA_MACHINE_COUNT`): an account at its limit keeps this entry at 100 %, which
    // fires `KubeQuotaFullyUsed`; off, only the portal (`maxMachines`) enforces the count. The
    // server-side apply drops the entry from existing quotas, since the controller owns it.
    // No `persistentvolumeclaims` quota: kept volumes of deleted machines would count against it
    // and block creating a new machine (cluster test R4); they expire by `FLEET_RETENTION_VOLUMES`.
    let machine_count = cfg.quota_machine_count.then(|| {
        (
            MACHINE_COUNT_QUOTA.to_string(),
            Quantity(max_machines(account, cfg).to_string()),
        )
    });
    let quota = ResourceQuota {
        metadata: meta(account, "fleet"),
        spec: Some(ResourceQuotaSpec {
            hard: Some(
                machine_count
                    .into_iter()
                    // safety net behind the portal's per-machine maximums
                    .chain(quota_limits(account, cfg, overhead))
                    .collect(),
            ),
            ..Default::default()
        }),
        ..Default::default()
    };

    let key_secret = token.map(|t| Secret {
        metadata: meta(account, KEY_SECRET),
        type_: Some("Opaque".into()),
        data: Some(BTreeMap::from([(
            "MULTICA_TOKEN".to_string(),
            ByteString(t.to_vec()),
        )])),
        ..Default::default()
    });

    AccountObjects {
        namespace,
        service_account,
        network_policies: {
            let mut nps = network_policies(account, &cfg.system_namespace);
            nps.extend(backup_egress_policy(account, &cfg.backup));
            nps
        },
        quota,
        key_secret,
        secrets_role_binding: secrets_role_binding(account, cfg),
        handoff_pvc: handoff_pvc(account, cfg),
    }
}

/// Name of the RoleBinding that gives the controller Secret access in an account namespace.
pub const SECRETS_ROLE_BINDING: &str = "multica-fleet-controller-secrets";

/// RoleBinding of the controller's ServiceAccount to the secrets ClusterRole in `fleet-<account>`.
/// The chart's admission policy accepts only exactly this shape from the controller.
pub fn secrets_role_binding(account: &Account, cfg: &Config) -> Option<RoleBinding> {
    let role = cfg.controller_secrets_cluster_role.clone()?;
    let sa = cfg.controller_service_account.clone()?;
    Some(RoleBinding {
        metadata: meta(account, SECRETS_ROLE_BINDING),
        role_ref: RoleRef {
            api_group: "rbac.authorization.k8s.io".into(),
            kind: "ClusterRole".into(),
            name: role,
        },
        subjects: Some(vec![Subject {
            kind: "ServiceAccount".into(),
            name: sa,
            namespace: Some(cfg.system_namespace.clone()),
            ..Default::default()
        }]),
    })
}

/// Name of the mover pods' egress policy (`FLEET_BACKUP_EGRESS`).
pub const BACKUP_EGRESS_POLICY: &str = "allow-backup-egress";

/// Egress of the backup tool's mover pods (restic → S3), which the namespace's default deny would
/// block otherwise. `None` without `FLEET_BACKUP_EGRESS`; the reconcile then deletes the policy.
fn backup_egress_policy(
    account: &Account,
    backup: &api::backup::BackupConfig,
) -> Option<NetworkPolicy> {
    if backup.egress.is_empty() {
        return None;
    }
    Some(NetworkPolicy {
        metadata: meta(account, BACKUP_EGRESS_POLICY),
        spec: Some(NetworkPolicySpec {
            pod_selector: Some(LabelSelector {
                match_labels: Some(backup.mover_pod_labels.clone()),
                ..Default::default()
            }),
            policy_types: Some(vec!["Egress".into()]),
            egress: Some(
                backup
                    .egress
                    .iter()
                    .map(crate::machine::egress_rule)
                    .collect(),
            ),
            ..Default::default()
        }),
    })
}

/// Default deny in the user namespace; ingress only from the system namespace (portal, controller →
/// fleet-agent); egress only DNS here. Machines get their egress presets per machine.
fn network_policies(account: &Account, system_namespace: &str) -> Vec<NetworkPolicy> {
    let all_pods = LabelSelector::default();
    let system = NetworkPolicyPeer {
        namespace_selector: Some(LabelSelector {
            match_labels: Some(BTreeMap::from([(
                "kubernetes.io/metadata.name".to_string(),
                system_namespace.to_string(),
            )])),
            ..Default::default()
        }),
        ..Default::default()
    };
    let dns_port = |protocol: &str| NetworkPolicyPort {
        port: Some(IntOrString::Int(53)),
        protocol: Some(protocol.into()),
        ..Default::default()
    };
    vec![
        NetworkPolicy {
            metadata: meta(account, "default-deny"),
            spec: Some(NetworkPolicySpec {
                pod_selector: Some(all_pods.clone()),
                policy_types: Some(vec!["Ingress".into(), "Egress".into()]),
                ..Default::default()
            }),
        },
        NetworkPolicy {
            metadata: meta(account, "allow-fleet-system"),
            spec: Some(NetworkPolicySpec {
                pod_selector: Some(all_pods.clone()),
                policy_types: Some(vec!["Ingress".into()]),
                ingress: Some(vec![NetworkPolicyIngressRule {
                    from: Some(vec![system]),
                    ..Default::default()
                }]),
                ..Default::default()
            }),
        },
        NetworkPolicy {
            metadata: meta(account, "allow-dns"),
            spec: Some(NetworkPolicySpec {
                pod_selector: Some(all_pods),
                policy_types: Some(vec!["Egress".into()]),
                egress: Some(vec![NetworkPolicyEgressRule {
                    ports: Some(vec![dns_port("UDP"), dns_port("TCP")]),
                    ..Default::default()
                }]),
                ..Default::default()
            }),
        },
    ]
}

#[cfg(test)]
mod copy_tests {
    use super::*;

    fn src(acc: &str, copy: bool, target: Option<&str>) -> Secret {
        let mut labels = BTreeMap::from([(api::ACCOUNT_LABEL.to_string(), acc.to_string())]);
        if copy {
            labels.insert(api::COPY_LABEL.into(), "true".into());
        }
        Secret {
            metadata: ObjectMeta {
                name: Some(format!("src-{}", target.unwrap_or("x"))),
                namespace: Some(api::SYSTEM_NAMESPACE.into()),
                labels: Some(labels),
                annotations: target.map(|t| {
                    BTreeMap::from([(api::COPY_AS_ANNOTATION.to_string(), t.to_string())])
                }),
                ..Default::default()
            },
            data: Some(BTreeMap::from([(
                "K".to_string(),
                ByteString(b"v".to_vec()),
            )])),
            ..Default::default()
        }
    }

    #[test]
    fn copies_only_marked_valid_own_secrets() {
        let a: Account = serde_yaml::from_str(
            "apiVersion: fleet.multica-community.github.io/v1alpha1\nkind: Account\nmetadata: {name: alice, uid: u}\nspec: {owner: {issuer: i, subject: s}, multica: {userID: m, keySecretRef: {namespace: fleet-system, name: k}}}",
        )
        .unwrap();
        let c = copies(
            &a,
            &[
                src("alice", true, Some("gh-token")),
                src("alice", true, Some("env-profiles")),
                src("bob", true, Some("bob-token")),
                src("alice", false, Some("not-marked")),
                src("alice", true, None),
                src("alice", true, Some("multica-key")),
                src("alice", true, Some("web-fleet-agent")),
                src("alice", true, Some("Bad_Name")),
                src("alice", true, Some("gh-token")),
            ],
            &Admin::default(),
        );
        let names: Vec<_> = c.iter().map(|s| s.metadata.name.clone().unwrap()).collect();
        assert_eq!(names, ["gh-token", "env-profiles"]);
        assert_eq!(c[0].metadata.namespace.as_deref(), Some("fleet-alice"));
        assert_eq!(
            c[0].metadata.labels.as_ref().unwrap()[api::COPIED_LABEL],
            "true"
        );
        assert_eq!(c[0].data.as_ref().unwrap()["K"].0, b"v");
    }

    #[test]
    fn agent_profiles_get_their_mcp_servers() {
        let servers = [
            api::McpServer::new(
                "gitea",
                serde_yaml::from_str("command: gitea-mcp\ngroups: [dev]").unwrap(),
            ),
            api::McpServer::new("docs", serde_yaml::from_str("url: https://d").unwrap()),
        ];
        let doc = br#"{"description":"","vars":{"T":"x"},"mcpServers":["gitea","docs"],"skillsets":["ops"]}"#;
        let data = BTreeMap::from([
            ("p.json".to_string(), ByteString(doc.to_vec())),
            ("junk.json".to_string(), ByteString(b"{oops".to_vec())),
        ]);
        let admin = Admin {
            servers: &servers,
            ..Default::default()
        };
        let out = resolve_profiles(Some(&data), &admin, &["dev".into()]);
        assert_eq!(out.len(), 1);
        let p: serde_json::Value = serde_json::from_slice(&out["user-p.json"].0).unwrap();
        assert_eq!(p["mcp"]["gitea"]["command"], "gitea-mcp");
        assert_eq!(p["mcp"]["docs"]["url"], "https://d");
        assert_eq!(p["skillsets"], serde_json::json!(["ops"]));
        assert!(p.get("mcpServers").is_none());
        let out = resolve_profiles(Some(&data), &admin, &[]);
        let p: serde_json::Value = serde_json::from_slice(&out["user-p.json"].0).unwrap();
        assert!(p["mcp"].get("gitea").is_none());
        // the agents map is copied unchanged
        let map = br#"{"ag-1":{"subscription":"max","profiles":["p"]}}"#.to_vec();
        let mut data = data;
        data.insert(api::AGENTS_MAP_KEY.into(), ByteString(map.clone()));
        let out = resolve_profiles(Some(&data), &admin, &[]);
        assert_eq!(out[api::AGENTS_MAP_KEY].0, map);
        // personal user groups stay with the controller
        data.insert(
            api::shared_user_group::USER_GROUPS_KEY.into(),
            ByteString(br#"{"team":{"members":["a@x.io"]}}"#.to_vec()),
        );
        let out = resolve_profiles(Some(&data), &admin, &[]);
        assert!(!out.contains_key(api::shared_user_group::USER_GROUPS_KEY));
        // user servers are resolved by name and the map itself is not handed on
        let doc = br#"{"vars":{},"mcpServers":["user-wiki","user-gone"]}"#;
        let data = BTreeMap::from([
            ("p.json".to_string(), ByteString(doc.to_vec())),
            (
                api::mcp::USER_MCP_KEY.to_string(),
                ByteString(br#"{"wiki":{"url":"https://w/mcp","headers":{"X-Key":"k"}}}"#.to_vec()),
            ),
        ]);
        let out = resolve_profiles(Some(&data), &admin, &[]);
        assert_eq!(out.len(), 1);
        let p: serde_json::Value = serde_json::from_slice(&out["user-p.json"].0).unwrap();
        assert_eq!(p["mcp"]["user-wiki"]["headers"]["X-Key"], "k");
        assert!(p["mcp"].get("user-gone").is_none());
    }
    fn skills(all: &[api::SharedSkillset]) -> Admin<'_> {
        Admin {
            skillsets: all,
            ..Default::default()
        }
    }

    #[test]
    fn shared_skill_sets_respect_groups_and_are_resolved() {
        let all = [
            api::SharedSkillset::new(
                "team",
                serde_yaml::from_str(
                    "description: Team skills\ngroups: [dev]\nskills: {review: \"# Review\\n\"}",
                )
                .unwrap(),
            ),
            api::SharedSkillset::new(
                "open",
                serde_yaml::from_str("description: Everyone\nskills: {help: \"# Help\\n\"}")
                    .unwrap(),
            ),
            api::SharedSkillset::new(
                "broken",
                serde_yaml::from_str("groups: [dev]\nskills: {'bad/name': x}").unwrap(),
            ),
        ];
        let out = resolve_profiles(None, &skills(&all), &["dev".into()]);
        let sets: serde_json::Value =
            serde_json::from_slice(&out[api::SHARED_SKILLSETS_KEY].0).unwrap();
        assert_eq!(sets["team"]["skills"]["review"], "# Review\n");
        assert_eq!(sets["open"]["description"], "Everyone");
        assert!(sets.get("broken").is_none());
        let out = resolve_profiles(None, &skills(&all), &[]);
        let sets: serde_json::Value =
            serde_json::from_slice(&out[api::SHARED_SKILLSETS_KEY].0).unwrap();
        assert!(sets.get("team").is_none() && sets.get("open").is_some());
        let out = resolve_profiles(None, &skills(&all[0..1]), &[]);
        assert!(!out.contains_key(api::SHARED_SKILLSETS_KEY));
    }

    #[test]
    fn git_backed_shared_skill_sets_use_the_cache() {
        let all = [api::SharedSkillset::new(
            "gitdocs",
            serde_yaml::from_str(
                "description: Git docs\ngroups: [dev]\nsource:\n  git:\n    url: https://example/repo.git\n",
            )
            .unwrap(),
        )];
        // not synced yet: no shared-skillsets entry
        let out = resolve_profiles(None, &skills(&all), &["dev".into()]);
        assert!(!out.contains_key(api::SHARED_SKILLSETS_KEY));
        // synced: cached markdown reaches the account
        let cache = BTreeMap::from([(
            "gitdocs".to_string(),
            BTreeMap::from([("guide".to_string(), "# Guide\n".to_string())]),
        )]);
        let admin = Admin {
            skillsets: &all,
            skillset_cache: cache,
            ..Default::default()
        };
        let out = resolve_profiles(None, &admin, &["dev".into()]);
        let sets: serde_json::Value =
            serde_json::from_slice(&out[api::SHARED_SKILLSETS_KEY].0).unwrap();
        assert_eq!(sets["gitdocs"]["skills"]["guide"], "# Guide\n");
        let out = resolve_profiles(None, &admin, &[]);
        assert!(!out.contains_key(api::SHARED_SKILLSETS_KEY));
    }

    #[test]
    fn shared_provider_profiles_and_catalogs() {
        let provider = api::PiSharedProvider::new(
            "gateway",
            serde_yaml::from_str(
                r#"
displayName: Internal gateway
groups: [dev]
baseUrl: https://llm.example/v1
api: openai-completions
apiKeySecretRef: {name: gateway-key, key: token}
models: [{id: combo-text, name: Text}]
"#,
            )
            .unwrap(),
        );
        let admin = Admin {
            pi_providers: std::slice::from_ref(&provider),
            provider_keys: BTreeMap::from([("gateway".to_string(), "sk-secret".to_string())]),
            ..Default::default()
        };
        let out = resolve_profiles(None, &admin, &["dev".into()]);
        let pi: serde_json::Value = serde_json::from_slice(&out[api::PI_PROVIDERS_KEY].0).unwrap();
        assert_eq!(
            pi["providers"]["gateway"]["apiKey"],
            "$FLEET_PI_GATEWAY_KEY"
        );
        assert_eq!(pi["providers"]["gateway"]["models"][0]["id"], "combo-text");
        let omp: serde_json::Value =
            serde_json::from_slice(&out[api::OMP_PROVIDERS_KEY].0).unwrap();
        assert_eq!(
            omp["providers"]["gateway"]["apiKey"],
            "FLEET_PI_GATEWAY_KEY"
        );
        let shared: serde_json::Value =
            serde_json::from_slice(&out["shared_gateway.json"].0).unwrap();
        assert_eq!(shared["vars"]["FLEET_PI_GATEWAY_KEY"], "sk-secret");
        assert_eq!(shared["mcp"], serde_json::json!({}));
        // an account outside the provider's groups gets neither catalog nor profile
        let out = resolve_profiles(None, &admin, &[]);
        assert!(out.is_empty(), "{:?}", out.keys().collect::<Vec<_>>());
    }

    #[test]
    fn own_profiles_get_user_prefix_and_shared_profiles_are_added() {
        let servers = [api::McpServer::new(
            "docs",
            serde_yaml::from_str("url: https://d\ngroups: [dev]").unwrap(),
        )];
        let profiles = [
            api::SharedAgentProfile::new(
                "team",
                serde_yaml::from_str(
                    "groups: [dev]\nenvSets: [team, github]\nmcpServers: [docs]\nskillsets: [review]",
                )
                .unwrap(),
            ),
            api::SharedAgentProfile::new("bad", serde_yaml::from_str("envSets: [user-x]").unwrap()),
        ];
        let env_sets = [
            api::SharedEnvSet::new(
                "team",
                serde_yaml::from_str("vars: {A: '1', H: team}\nsecretVars: {T: {name: s, key: k}}")
                    .unwrap(),
            ),
            api::SharedEnvSet::new(
                "github",
                serde_yaml::from_str("groups: [dev]\nvars: {H: github.com}").unwrap(),
            ),
        ];
        let admin = Admin {
            servers: &servers,
            profiles: &profiles,
            env_sets: &env_sets,
            secret_vars: BTreeMap::from([(("s".into(), "k".into()), "tok".into())]),
            ..Default::default()
        };
        let data = BTreeMap::from([
            (
                "team.json".to_string(),
                ByteString(
                    br#"{"vars":{"OLD":"ignored"},"envSets":["user-ops","github"]}"#.to_vec(),
                ),
            ),
            (
                "sub_max.json".to_string(),
                ByteString(br#"{"vars":{"TOKEN":"sub"}}"#.to_vec()),
            ),
            (
                api::shared_env_set::USER_ENV_SETS_KEY.to_string(),
                ByteString(br#"{"ops":{"vars":{"B":"2","H":"mine"}}}"#.to_vec()),
            ),
        ]);
        let out = resolve_profiles(Some(&data), &admin, &["dev".into()]);
        let keys: Vec<_> = out.keys().cloned().collect();
        assert_eq!(keys, ["sub_max.json", "team.json", "user-team.json"]);
        let own: serde_json::Value = serde_json::from_slice(&out["user-team.json"].0).unwrap();
        assert_eq!(own["vars"], serde_json::json!({"B": "2", "H": "mine"}));
        assert!(own.get("envSets").is_none());
        let sub: serde_json::Value = serde_json::from_slice(&out["sub_max.json"].0).unwrap();
        assert_eq!(sub["vars"]["TOKEN"], "sub");
        let team: serde_json::Value = serde_json::from_slice(&out["team.json"].0).unwrap();
        assert_eq!(
            team["vars"],
            serde_json::json!({"A": "1", "H": "team", "T": "tok"})
        );
        assert_eq!(team["mcp"]["docs"]["url"], "https://d");
        assert_eq!(team["skillsets"], serde_json::json!(["review"]));
        // outside the groups: no shared profile, and the own profile loses the `github` set
        let out = resolve_profiles(Some(&data), &admin, &[]);
        let keys: Vec<_> = out.keys().cloned().collect();
        assert_eq!(keys, ["sub_max.json", "user-team.json"]);
        let data = BTreeMap::from([(
            "team.json".to_string(),
            ByteString(br#"{"envSets":["github"]}"#.to_vec()),
        )]);
        let out = resolve_profiles(Some(&data), &admin, &[]);
        let own: serde_json::Value = serde_json::from_slice(&out["user-team.json"].0).unwrap();
        assert_eq!(own["vars"], serde_json::json!({}));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn account(max: Option<u32>) -> Account {
        let mut a: Account = serde_yaml::from_str(&format!(
            r#"
apiVersion: fleet.multica-community.github.io/v1alpha1
kind: Account
metadata: {{name: alice, uid: "11111111-2222-3333-4444-555555555555"}}
spec:
  owner: {{issuer: "https://id", subject: "s"}}
  multica: {{userID: "u1", keySecretRef: {{namespace: fleet-system, name: account-alice-key}}}}
  limits: {{maxMachines: {}}}
"#,
            max.map(|m| m.to_string()).unwrap_or("null".into())
        ))
        .unwrap();
        a.metadata.resource_version = None;
        a
    }

    fn cfg() -> Config {
        Config::from_vars([("FLEET_MULTICA_SERVER_URL", "http://m")]).unwrap()
    }

    #[test]
    fn secrets_role_binding_binds_only_the_controller() {
        assert!(
            desired(&account(None), None, &cfg(), QuotaOverhead::default())
                .secrets_role_binding
                .is_none()
        );
        let c = Config::from_vars([
            ("FLEET_MULTICA_SERVER_URL", "http://m"),
            ("FLEET_SYSTEM_NAMESPACE", "agents-system"),
            (
                "FLEET_CONTROLLER_SECRETS_CLUSTERROLE",
                "fleet-controller-secrets",
            ),
            ("FLEET_CONTROLLER_SERVICE_ACCOUNT", "fleet-controller"),
        ])
        .unwrap();
        let rb = desired(&account(None), None, &c, QuotaOverhead::default())
            .secrets_role_binding
            .unwrap();
        assert_eq!(rb.metadata.namespace.as_deref(), Some("fleet-alice"));
        assert_eq!(rb.metadata.name.as_deref(), Some(SECRETS_ROLE_BINDING));
        assert_eq!(rb.role_ref.kind, "ClusterRole");
        assert_eq!(rb.role_ref.name, "fleet-controller-secrets");
        let subjects = rb.subjects.unwrap();
        assert_eq!(subjects.len(), 1);
        assert_eq!(subjects[0].kind, "ServiceAccount");
        assert_eq!(subjects[0].name, "fleet-controller");
        assert_eq!(subjects[0].namespace.as_deref(), Some("agents-system"));
    }

    #[test]
    fn namespace_is_labelled_and_not_owned() {
        let o = desired(&account(None), None, &cfg(), QuotaOverhead::default());
        let md = &o.namespace.metadata;
        assert_eq!(md.name.as_deref(), Some("fleet-alice"));
        let l = md.labels.as_ref().unwrap();
        assert_eq!(l[ACCOUNT_LABEL], "alice");
        assert_eq!(l["pod-security.kubernetes.io/enforce"], "privileged");
        assert!(md.owner_references.is_none());
        assert!(o.key_secret.is_none());
    }

    #[test]
    fn owned_objects_point_to_the_account() {
        let o = desired(
            &account(None),
            Some(b"mul_x"),
            &cfg(),
            QuotaOverhead::default(),
        );
        let s = o.key_secret.unwrap();
        assert_eq!(s.metadata.namespace.as_deref(), Some("fleet-alice"));
        assert_eq!(s.data.unwrap()["MULTICA_TOKEN"].0, b"mul_x");
        let or = &s.metadata.owner_references.unwrap()[0];
        assert_eq!((or.kind.as_str(), or.name.as_str()), ("Account", "alice"));
        assert_eq!(or.controller, Some(true));
        assert_eq!(
            o.service_account.automount_service_account_token,
            Some(false)
        );
    }

    #[test]
    fn quota_follows_limits() {
        let hard = |o: AccountObjects| o.quota.spec.unwrap().hard.unwrap();
        let h = hard(desired(
            &account(None),
            None,
            &cfg(),
            QuotaOverhead::default(),
        ));
        // default (`FLEET_QUOTA_MACHINE_COUNT` on): exactly the machine count and the limits
        assert_eq!(
            h.keys().map(String::as_str).collect::<Vec<_>>(),
            [MACHINE_COUNT_QUOTA, "limits.cpu", "limits.memory"]
        );
        // machines are StatefulSets; backup/restore pods are not counted as machines
        assert_eq!(h[MACHINE_COUNT_QUOTA].0, "3");
        assert!(!h.contains_key("pods"));
        // kept volumes must never block a new machine (R4): no PVC count in the quota
        assert!(!h.contains_key("persistentvolumeclaims"));
        // backups off: 3 × (16 CPU + 1 overhead headroom), 3 × (64Gi + 2Gi)
        assert_eq!(h["limits.cpu"].0, "51000m");
        assert_eq!(h["limits.memory"].0, (3 * 66 * GI).to_string());
        let h = hard(desired(
            &account(Some(5)),
            None,
            &cfg(),
            QuotaOverhead::default(),
        ));
        assert_eq!(h[MACHINE_COUNT_QUOTA].0, "5");
    }

    /// HOME-143: `FLEET_QUOTA_MACHINE_COUNT=false` leaves the machine count out of the quota;
    /// `limits.cpu` / `limits.memory` still scale with the maximum of machines.
    #[test]
    fn quota_without_machine_count() {
        let c = Config::from_vars([
            ("FLEET_MULTICA_SERVER_URL", "http://m"),
            ("FLEET_QUOTA_MACHINE_COUNT", "false"),
        ])
        .unwrap();
        let hard = |n| {
            desired(&account(n), None, &c, QuotaOverhead::default())
                .quota
                .spec
                .unwrap()
                .hard
                .unwrap()
        };
        let h = hard(None);
        assert_eq!(
            h.keys().map(String::as_str).collect::<Vec<_>>(),
            ["limits.cpu", "limits.memory"]
        );
        // same limits as with the count: 3 × (16 CPU + 1), 3 × (64Gi + 2Gi)
        assert_eq!(h["limits.cpu"].0, "51000m");
        assert_eq!(h["limits.memory"].0, (3 * 66 * GI).to_string());
        assert_eq!(hard(Some(1))["limits.cpu"].0, "17000m");
    }

    /// HOME-143: the quota is server-side applied by the controller, which owns every `hard`
    /// entry (a granular map), so an apply without the count removes it from an existing quota.
    /// The applied object must therefore not carry the key at all (not even empty).
    #[test]
    fn quota_apply_drops_the_machine_count() {
        let c = Config::from_vars([
            ("FLEET_MULTICA_SERVER_URL", "http://m"),
            ("FLEET_QUOTA_MACHINE_COUNT", "false"),
        ])
        .unwrap();
        let before = desired(&account(None), None, &cfg(), QuotaOverhead::default()).quota;
        let after = desired(&account(None), None, &c, QuotaOverhead::default()).quota;
        assert_eq!(before.metadata.name, after.metadata.name);
        let json = serde_json::to_value(&after).unwrap();
        assert!(json["spec"]["hard"].get(MACHINE_COUNT_QUOTA).is_none());
        assert!(
            serde_json::to_value(&before).unwrap()["spec"]["hard"][MACHINE_COUNT_QUOTA].is_string()
        );
    }

    const GI: u64 = 1024 * 1024 * 1024;

    fn backup_cfg(extra: &[(&str, &str)]) -> Config {
        let mut vars = vec![
            ("FLEET_MULTICA_SERVER_URL", "http://m"),
            ("FLEET_MAX_MACHINE_CPU_LIMIT", "8"),
            ("FLEET_MAX_MACHINE_MEMORY_LIMIT", "14Gi"),
            ("FLEET_BACKUP_VOLUMES", "home"),
        ];
        vars.extend_from_slice(extra);
        Config::from_vars(vars).unwrap()
    }

    #[test]
    fn quota_reserves_one_backup_pod_per_machine() {
        let hard = |c: &Config, n| {
            desired(&account(Some(n)), None, c, QuotaOverhead::default())
                .quota
                .spec
                .unwrap()
                .hard
        };
        let h = hard(&backup_cfg(&[]), 2).unwrap();
        // 2 × (8 + 1 overhead + 2 backup) CPU, 2 × (14Gi + 2Gi + 2Gi)
        assert_eq!(h["limits.cpu"].0, "22000m");
        assert_eq!(h["limits.memory"].0, (2 * 18 * GI).to_string());
        let c = backup_cfg(&[
            ("FLEET_BACKUP_QUOTA_HEADROOM_CPU", "500m"),
            ("FLEET_BACKUP_QUOTA_HEADROOM_MEMORY", "0"),
        ]);
        let h = hard(&c, 1).unwrap();
        assert_eq!(h["limits.cpu"].0, "9500m");
        assert_eq!(h["limits.memory"].0, (16 * GI).to_string());
    }

    /// HOME-124: the quota reserves the RuntimeClass overhead, never less than 2 GiB / 1 core.
    #[test]
    fn quota_uses_the_runtime_class_overhead() {
        use crate::overhead::QuotaOverhead;
        use k8s_openapi::api::node::v1::{Overhead, RuntimeClass};
        let c = backup_cfg(&[("FLEET_MAX_MACHINE_MEMORY_LIMIT", "12Gi")]);
        let rc = |mem: &str| RuntimeClass {
            handler: "kata-qemu".into(),
            overhead: Some(Overhead {
                pod_fixed: Some(BTreeMap::from([
                    ("memory".to_string(), Quantity(mem.into())),
                    ("cpu".to_string(), Quantity("250m".into())),
                ])),
            }),
            ..Default::default()
        };
        let memory = |o: QuotaOverhead| {
            let h = desired(&account(Some(1)), None, &c, o)
                .quota
                .spec
                .unwrap()
                .hard
                .unwrap();
            (h["limits.memory"].0.clone(), h["limits.cpu"].0.clone())
        };
        // 12Gi + 2560Mi + 2Gi backup = 16.5 GiB; cpu stays 8 + 1 + 2
        let big = rc("2560Mi");
        assert_eq!(
            memory(QuotaOverhead::of([&big])),
            (((33 * GI) / 2).to_string(), "11000m".into())
        );
        // 1280Mi is below the 2 GiB minimum: still 16 GiB
        let small = rc("1280Mi");
        assert_eq!(
            memory(QuotaOverhead::of([&small])),
            ((16 * GI).to_string(), "11000m".into())
        );
        // RuntimeClass unreadable: the minimum
        assert_eq!(
            memory(QuotaOverhead::of([])),
            ((16 * GI).to_string(), "11000m".into())
        );
    }

    /// The case that broke a plain limit of 1: one machine at its maximum, with a backup running,
    /// and the machine pod recreated (restart) while the backup pod still runs.
    #[test]
    fn limit_of_one_fits_a_machine_and_a_running_backup() {
        let c = backup_cfg(&[]);
        let h = desired(&account(Some(1)), None, &c, QuotaOverhead::default())
            .quota
            .spec
            .unwrap()
            .hard
            .unwrap();
        let parse = |k: &str| api::config::parse_quantity(&h[k].0).unwrap();
        assert_eq!(h[MACHINE_COUNT_QUOTA].0, "1");
        assert_eq!(h["limits.memory"].0, (18 * GI).to_string());
        // machine pod: its limits + the Kata pod overhead it really accounts (15.25Gi for 14Gi)
        let machine = (8.0 + 1.0, 15.25 * GI as f64);
        // backup mover pod with the configured limits (2 CPU / 2Gi)
        let backup = (2.0, 2.0 * GI as f64);
        assert!(machine.0 + backup.0 <= parse("limits.cpu"));
        assert!(machine.1 + backup.1 <= parse("limits.memory"));
        // the pod count is not limited, so neither the backup nor the restarted machine pod
        // can be refused for being "one pod too many"
        assert!(!h.contains_key("pods"));
    }

    #[test]
    fn handoff_pvc_is_rwx_per_account() {
        let c = Config::from_vars([
            ("FLEET_MULTICA_SERVER_URL", "http://m"),
            ("FLEET_HANDOFF_STORAGE_CLASS", "cephfs"),
            ("FLEET_HANDOFF_SIZE", "25Gi"),
            ("FLEET_HANDOFF_PVC_LABELS", "backup=daily"),
        ])
        .unwrap();
        let o = desired(&account(None), None, &c, QuotaOverhead::default());
        let pvc = o.handoff_pvc.as_ref().unwrap();
        assert_eq!(pvc.metadata.name.as_deref(), Some(api::HANDOFF_PVC));
        assert_eq!(pvc.metadata.namespace.as_deref(), Some("fleet-alice"));
        assert_eq!(pvc.metadata.labels.as_ref().unwrap()["backup"], "daily");
        let spec = pvc.spec.as_ref().unwrap();
        assert_eq!(
            spec.access_modes.as_deref(),
            Some(&["ReadWriteMany".to_string()][..])
        );
        assert_eq!(spec.storage_class_name.as_deref(), Some("cephfs"));
        assert_eq!(
            spec.resources.as_ref().unwrap().requests.as_ref().unwrap()["storage"].0,
            "25Gi"
        );
    }

    #[test]
    fn handoff_pvc_follows_the_mode() {
        let c = Config::from_vars([
            ("FLEET_MULTICA_SERVER_URL", "http://m"),
            ("FLEET_HANDOFF_MODE", "rwo"),
            ("FLEET_STORAGE_CLASS", "rbd"),
        ])
        .unwrap();
        let pvc = desired(&account(None), None, &c, QuotaOverhead::default())
            .handoff_pvc
            .unwrap();
        assert_eq!(pvc.metadata.name.as_deref(), Some(api::HANDOFF_PVC_RWO));
        let spec = pvc.spec.unwrap();
        assert_eq!(
            spec.access_modes.as_deref(),
            Some(&["ReadWriteOnce".to_string()][..])
        );
        assert_eq!(spec.storage_class_name.as_deref(), Some("rbd"));
        for (mode, pvc) in [
            (HandoffMode::Rwx, Some(api::HANDOFF_PVC)),
            (HandoffMode::Rwo, Some(api::HANDOFF_PVC_RWO)),
            (HandoffMode::Local, None),
            (HandoffMode::Off, None),
        ] {
            let c = Config::from_vars([
                ("FLEET_MULTICA_SERVER_URL", "http://m"),
                ("FLEET_HANDOFF_MODE", mode.as_str()),
            ])
            .unwrap();
            let got = desired(&account(None), None, &c, QuotaOverhead::default()).handoff_pvc;
            assert_eq!(
                got.and_then(|p| p.metadata.name).as_deref(),
                pvc,
                "{mode:?}"
            );
        }
    }

    #[test]
    fn namespace_metadata_from_config() {
        let cfg = Config::from_vars([
            ("FLEET_MULTICA_SERVER_URL", "http://m"),
            (
                "FLEET_ACCOUNT_NAMESPACE_LABELS",
                "team=a,pod-security.kubernetes.io/enforce=restricted",
            ),
            (
                "FLEET_ACCOUNT_NAMESPACE_ANNOTATIONS",
                "volsync.backube/privileged-movers=true",
            ),
        ])
        .unwrap();
        let o = desired(&account(None), None, &cfg, QuotaOverhead::default());
        let md = &o.namespace.metadata;
        let l = md.labels.as_ref().unwrap();
        assert_eq!(l["team"], "a");
        assert_eq!(l["pod-security.kubernetes.io/enforce"], "privileged");
        assert_eq!(l[ACCOUNT_LABEL], "alice");
        assert_eq!(
            md.annotations.as_ref().unwrap()["volsync.backube/privileged-movers"],
            "true"
        );
    }

    #[test]
    fn namespace_without_extra_annotations() {
        let o = desired(&account(None), None, &cfg(), QuotaOverhead::default());
        assert!(o.namespace.metadata.annotations.is_none());
    }

    #[test]
    fn backup_egress_only_when_configured() {
        let o = desired(&account(None), None, &cfg(), QuotaOverhead::default());
        assert!(
            !o.network_policies
                .iter()
                .any(|n| n.metadata.name.as_deref() == Some(BACKUP_EGRESS_POLICY))
        );
        let cfg = Config::from_vars([
            ("FLEET_MULTICA_SERVER_URL", "http://m"),
            (
                "FLEET_BACKUP_EGRESS",
                r#"[{"name":"s3","to":[{"namespaceSelector":{"kubernetes.io/metadata.name":"storage"}}],"ports":[{"port":3900,"protocol":"TCP"}]}]"#,
            ),
        ])
        .unwrap();
        let o = desired(&account(None), None, &cfg, QuotaOverhead::default());
        let np = o
            .network_policies
            .iter()
            .find(|n| n.metadata.name.as_deref() == Some(BACKUP_EGRESS_POLICY))
            .unwrap();
        let spec = np.spec.as_ref().unwrap();
        assert_eq!(
            spec.pod_selector
                .as_ref()
                .unwrap()
                .match_labels
                .as_ref()
                .unwrap()["app.kubernetes.io/created-by"],
            "volsync"
        );
        let rule = &spec.egress.as_ref().unwrap()[0];
        assert_eq!(
            rule.ports.as_ref().unwrap()[0].port,
            Some(IntOrString::Int(3900))
        );
        assert_eq!(
            rule.to.as_ref().unwrap()[0]
                .namespace_selector
                .as_ref()
                .unwrap()
                .match_labels
                .as_ref()
                .unwrap()["kubernetes.io/metadata.name"],
            "storage"
        );
    }

    #[test]
    fn network_policies_default_deny() {
        let o = desired(&account(None), None, &cfg(), QuotaOverhead::default());
        let names: Vec<_> = o
            .network_policies
            .iter()
            .map(|p| p.metadata.name.clone().unwrap())
            .collect();
        assert_eq!(names, ["default-deny", "allow-fleet-system", "allow-dns"]);
        let deny = o.network_policies[0].spec.as_ref().unwrap();
        assert!(deny.ingress.is_none() && deny.egress.is_none());
    }

    #[test]
    fn system_namespace_selects_the_ingress_peer() {
        let c = Config::from_vars([
            ("FLEET_MULTICA_SERVER_URL", "http://m"),
            ("FLEET_SYSTEM_NAMESPACE", "agents-system"),
        ])
        .unwrap();
        let o = desired(&account(None), None, &c, QuotaOverhead::default());
        let from = o.network_policies[1]
            .spec
            .as_ref()
            .unwrap()
            .ingress
            .as_ref()
            .unwrap()[0]
            .from
            .as_ref()
            .unwrap()[0]
            .namespace_selector
            .as_ref()
            .unwrap()
            .match_labels
            .as_ref()
            .unwrap();
        assert_eq!(from["kubernetes.io/metadata.name"], "agents-system");
    }
}

/// Names a copy may not take (controller-managed Secrets in the account namespace).
fn reserved(name: &str) -> bool {
    name == KEY_SECRET || name.ends_with("-fleet-agent")
}

/// What the admins define in the system namespace that an account's profiles are resolved
/// against, with the Secret values the controller read for them.
#[derive(Default)]
pub struct Admin<'a> {
    pub servers: &'a [api::McpServer],
    pub pi_providers: &'a [api::PiSharedProvider],
    pub skillsets: &'a [api::SharedSkillset],
    /// Resolved skills of Git-backed `SharedSkillset`s (from the cache ConfigMaps).
    pub skillset_cache: BTreeMap<String, BTreeMap<String, String>>,
    pub profiles: &'a [api::SharedAgentProfile],
    pub env_sets: &'a [api::SharedEnvSet],
    /// Provider name -> its resolved `apiKeySecretRef` value.
    pub provider_keys: BTreeMap<String, String>,
    /// (Secret, key) -> value, for the `secretVars` of shared env sets.
    pub secret_vars: BTreeMap<(String, String), String>,
}

impl Admin<'_> {
    /// A profile document with its `envSets` expanded into `vars` (the variables of the profile
    /// itself are ignored: they come only from env sets, HOME-128).
    fn with_env_sets(
        &self,
        mut doc: serde_json::Value,
        user_sets: &BTreeMap<String, api::shared_env_set::UserEnvSet>,
        groups: &[String],
    ) -> serde_json::Value {
        let picks = api::shared_env_set::picks_of(&doc);
        let ex = api::shared_env_set::expand(&picks, user_sets, self.env_sets, groups, |r| {
            self.secret_vars
                .get(&(r.name.clone(), r.key.clone()))
                .cloned()
        });
        doc["vars"] = json!(ex.values());
        doc
    }
}

/// The agent profiles Secret as machines read it: the user's own profiles as `user-<name>.json`
/// (subscriptions `sub_<name>.json` keep their name) with their env sets expanded into `vars`
/// ([`api::shared_env_set::expand`]) and their MCP server names resolved from the `McpServer`s
/// the account may use ([`api::mcp::resolve_profile`]), one `<name>.json` per allowed
/// `SharedAgentProfile` (resolved the same way), the generated Pi/OMP model catalogs (`pi-providers`,
/// `omp-providers`), one `shared_<name>.json` profile per allowed `PiSharedProvider` (the selected
/// provider's key is delivered to its tasks through that profile) and the allowed
/// `SharedSkillset`s (`shared-skillsets`).
pub fn resolve_profiles(
    data: Option<&BTreeMap<String, ByteString>>,
    admin: &Admin,
    groups: &[String],
) -> BTreeMap<String, ByteString> {
    let servers = admin.servers;
    let pi_providers = admin.pi_providers;
    let shared_skillsets = admin.skillsets;
    let shared_keys = &admin.provider_keys;
    let user_servers = data
        .and_then(|d| d.get(api::mcp::USER_MCP_KEY))
        .and_then(|v| serde_json::from_slice(&v.0).ok())
        .map(|raw| api::mcp::parse_user_map(&raw))
        .unwrap_or_default();
    let user_sets = data
        .and_then(|d| d.get(api::shared_env_set::USER_ENV_SETS_KEY))
        .and_then(|v| serde_json::from_slice(&v.0).ok())
        .map(|raw| api::shared_env_set::parse_user_map(&raw))
        .unwrap_or_default();
    let mut out: BTreeMap<String, ByteString> = data
        .into_iter()
        .flatten()
        .filter_map(|(k, v)| {
            if k == api::mcp::USER_MCP_KEY {
                return None; // consumed above, not for the machine
            }
            if k == api::shared_user_group::USER_GROUPS_KEY {
                return None; // read by the agent sharing sync, not for the machine
            }
            if k == api::shared_env_set::USER_ENV_SETS_KEY {
                return None; // expanded into the profiles below, not for the machine
            }
            if k == api::AGENTS_MAP_KEY {
                return Some((k.clone(), v.clone())); // copied as is
            }
            if k == api::PI_PROVIDERS_KEY || k == api::OMP_PROVIDERS_KEY {
                return None; // always replaced by the resolved catalogs below
            }
            if k == api::SHARED_SKILLSETS_KEY {
                return None; // always replaced by the resolved shared skill sets below
            }
            let mut doc: serde_json::Value = serde_json::from_slice(&v.0).ok()?;
            let key = match k.strip_suffix(".json") {
                Some(stem) if !stem.starts_with("sub_") && !stem.starts_with("shared_") => {
                    doc = admin.with_env_sets(doc, &user_sets, groups);
                    format!("{}.json", api::shared_agent_profile::user_name(stem))
                }
                _ => k.clone(),
            };
            let out = api::mcp::resolve_profile(&doc, servers, &user_servers, groups);
            Some((key, ByteString(out.to_string().into_bytes())))
        })
        .collect();
    for p in api::shared_agent_profile::allowed_profiles(admin.profiles, groups) {
        let doc = admin.with_env_sets(
            api::shared_agent_profile::profile_doc(&p.spec),
            &BTreeMap::new(),
            groups,
        );
        let doc = api::mcp::resolve_profile(&doc, servers, &BTreeMap::new(), groups);
        out.insert(
            format!("{}.json", kube::ResourceExt::name_any(p)),
            ByteString(doc.to_string().into_bytes()),
        );
    }
    if let Some(catalog) = api::pi_shared_provider::resolve_for(pi_providers, groups, false) {
        out.insert(
            api::PI_PROVIDERS_KEY.into(),
            ByteString(catalog.to_string().into_bytes()),
        );
    }
    if let Some(catalog) = api::pi_shared_provider::resolve_for(pi_providers, groups, true) {
        out.insert(
            api::OMP_PROVIDERS_KEY.into(),
            ByteString(catalog.to_string().into_bytes()),
        );
    }
    if let Some(sets) =
        api::shared_skillset::resolve_cached(shared_skillsets, &admin.skillset_cache, groups)
    {
        out.insert(
            api::SHARED_SKILLSETS_KEY.into(),
            ByteString(sets.to_string().into_bytes()),
        );
    }
    let mut allowed: Vec<_> = pi_providers
        .iter()
        .filter(|p| {
            api::pi_shared_provider::allowed(&p.spec, groups)
                && api::pi_shared_provider::validate(&p.spec).is_ok()
        })
        .collect();
    allowed.sort_by_key(|p| p.metadata.name.clone().unwrap_or_default());
    for p in allowed {
        let name = p.metadata.name.clone().unwrap_or_default();
        let mut vars = serde_json::Map::new();
        if let Some(key) = shared_keys.get(&name) {
            vars.insert(api::pi_shared_provider::key_var(&name), json!(key));
        }
        let doc = json!({
            "description": format!("Shared provider {name}"),
            "vars": vars,
            "mcp": {},
            "skillsets": [],
        });
        out.insert(
            format!("{}.json", api::pi_shared_provider::profile_name(&name)),
            ByteString(doc.to_string().into_bytes()),
        );
    }
    out
}

/// Copies of the account's Secrets in the system namespace marked with [`api::COPY_LABEL`] (agent
/// profiles), named by [`api::COPY_AS_ANNOTATION`]. Invalid or reserved names
/// are skipped. The agent profiles get their MCP servers resolved ([`resolve_profiles`]).
pub fn copies(account: &Account, sources: &[Secret], admin: &Admin) -> Vec<Secret> {
    let acc = account.metadata.name.clone().unwrap_or_default();
    let mut out: Vec<Secret> = vec![];
    for src in sources {
        let labels = src.metadata.labels.clone().unwrap_or_default();
        if labels.get(api::ACCOUNT_LABEL) != Some(&acc)
            || labels.get(api::COPY_LABEL).map(String::as_str) != Some("true")
        {
            continue;
        }
        let Some(target) = src
            .metadata
            .annotations
            .as_ref()
            .and_then(|a| a.get(api::COPY_AS_ANNOTATION))
        else {
            continue;
        };
        let valid = (1..=63).contains(&target.len())
            && target.starts_with(|c: char| c.is_ascii_lowercase())
            && !target.ends_with('-')
            && target
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
        if !valid
            || reserved(target)
            || out
                .iter()
                .any(|o| o.metadata.name.as_deref() == Some(target))
        {
            continue;
        }
        let mut meta = meta(account, target);
        meta.labels
            .get_or_insert_with(Default::default)
            .insert(api::COPIED_LABEL.into(), "true".into());
        let data = if target == api::ENV_PROFILES_SECRET {
            Some(resolve_profiles(
                src.data.as_ref(),
                admin,
                &account.spec.owner.groups,
            ))
        } else {
            src.data.clone()
        };
        out.push(Secret {
            metadata: meta,
            type_: Some("Opaque".into()),
            data,
            ..Default::default()
        });
    }
    out
}
