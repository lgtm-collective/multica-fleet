//! Desired objects of a `Machine`: PVCs, Service, egress policy, StatefulSet and status.
//! Pure functions; the reconcile loop decides *when* a changed StatefulSet may be applied.

use std::collections::BTreeMap;

use api::config::{ReclaimPolicy, StorageLayout, go_duration};
use api::machine::DataVolumeMode;
use api::profile::{EgressPeer, EgressPort, EgressPreset};
use api::{
    ACCOUNT_LABEL, Account, Config, HandoffMode, MACHINE_LABEL, Machine, MachineProfileSpec,
};
use k8s_openapi::ByteString;
use k8s_openapi::api::apps::v1::{StatefulSet, StatefulSetSpec};
use k8s_openapi::api::core::v1::{
    Affinity, ConfigMapVolumeSource, Container, EmptyDirVolumeSource, EnvFromSource, EnvVar,
    PersistentVolumeClaim, PersistentVolumeClaimSpec, PersistentVolumeClaimVolumeSource,
    PodAffinity, PodAffinityTerm, PodSecurityContext, PodSpec, PodTemplateSpec,
    ResourceRequirements, Secret, SecretEnvSource, SecretVolumeSource, SecurityContext, Service,
    ServicePort, ServiceSpec, Toleration, Volume, VolumeDevice, VolumeMount,
    VolumeResourceRequirements,
};
use k8s_openapi::api::networking::v1::{
    IPBlock, NetworkPolicy, NetworkPolicyEgressRule, NetworkPolicyPeer, NetworkPolicyPort,
    NetworkPolicySpec,
};
use k8s_openapi::apimachinery::pkg::api::resource::Quantity;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::{LabelSelector, ObjectMeta};
use k8s_openapi::apimachinery::pkg::util::intstr::IntOrString;
use kube::{Resource, ResourceExt};

use crate::account::{KEY_SECRET, MACHINE_SERVICE_ACCOUNT, MANAGER};

/// Port of the daemon's local health server (`GET /health`, `POST /shutdown`).
pub const DAEMON_PORT: i32 = 19514;
/// Port of `fleet-agent` in the machine pod.
pub const FLEET_AGENT_PORT: i32 = 8443;
/// The daemon's device name (`MULTICA_DAEMON_DEVICE_NAME`); Multica stores it as the runtimes'
/// `device_info`, so the finalizer can find a machine's runtimes without its recorded status.
pub fn device_name(account: &str, machine: &str) -> String {
    format!("{account}-{machine}")
}

/// Block device the entrypoint formats and mounts for Docker data.
pub const DOCKER_DEVICE: &str = "/dev/docker-disk";
/// Device path of the data volume in `Block` mode; the image mounts it at `/data`.
pub const DATA_DEVICE: &str = "/dev/data-disk";
/// Directory on the data disk bind-mounted at `/home/agent` by the image in the single-disk
/// layout with `Block` data mode (`FLEET_HOME_ON_DATA`).
pub const HOME_ON_DATA_DIR: &str = "/data/home";
/// Annotation on the pod template with the hash of all inputs (detects pending changes).
pub const HASH_ANNOTATION: &str = "fleet.multica-community.github.io/applied-hash";
/// Pod template annotation carrying `Machine.spec.restartRequest`: a new value changes the
/// template (and its hash), which restarts the pod.
pub const RESTART_ANNOTATION: &str = "fleet.multica-community.github.io/restart-request";
pub use api::machine::{RELEASED_ANNOTATION, RELEASED_LABEL, VOLUMES, machine_of_pvc};

/// Directory of the fleet-agent token (`token`) in the machine; see `fleet.sh`.
pub const FLEET_AGENT_TOKEN_DIR: &str = "/etc/fleet-agent";

/// Secret with the machine's fleet-agent token (key `token`), in the machine's namespace.
pub fn agent_secret_name(machine: &str) -> String {
    format!("{machine}-fleet-agent")
}

/// The token Secret; derived from the installation key and kept in sync by the controller.
pub fn agent_token_secret(machine: &Machine, token: &str) -> Secret {
    let name = machine.name_any();
    Secret {
        metadata: ObjectMeta {
            name: Some(agent_secret_name(&name)),
            namespace: machine.namespace(),
            labels: Some(BTreeMap::from([(MACHINE_LABEL.to_string(), name.clone())])),
            owner_references: machine.controller_owner_ref(&()).map(|o| vec![o]),
            ..Default::default()
        },
        type_: Some("Opaque".into()),
        data: Some(BTreeMap::from([(
            "token".to_string(),
            ByteString(token.as_bytes().to_vec()),
        )])),
        ..Default::default()
    }
}

pub struct MachineObjects {
    pub statefulset: StatefulSet,
    pub service: Service,
    /// Volumes `<machine>-home`, `<machine>-data` (+ `<machine>-docker`), owned by the controller and
    /// not by the StatefulSet, so their size can grow later (volumeClaimTemplates are immutable).
    pub pvcs: Vec<PersistentVolumeClaim>,
    /// Hash of the pod template; differs from the running one → restart needed.
    pub hash: String,
    /// `<machine>-egress`: the account namespace denies everything but DNS, so the machine needs its
    /// own allow rule (see [`desired`]). Applied every round, like the Service; restarts nothing.
    pub egress: NetworkPolicy,
}

/// Checks a profile before machines use it.
pub fn validate_profile(profile: &MachineProfileSpec, cfg: &Config) -> Result<(), String> {
    api::profile::validate(profile, cfg)
}

fn runtime_class(profile: &MachineProfileSpec, cfg: &Config) -> String {
    api::profile::runtime_class(profile, cfg)
}

fn env(name: &str, value: impl Into<String>) -> EnvVar {
    EnvVar {
        name: name.into(),
        value: Some(value.into()),
        ..Default::default()
    }
}

/// Name of a machine volume (`home`, `data`, `docker`).
pub fn pvc_name(machine: &str, volume: &str) -> String {
    format!("{machine}-{volume}")
}

/// Name of the machine's egress policy.
pub fn egress_name(machine: &str) -> String {
    format!("{machine}-egress")
}

fn q(s: &str) -> Quantity {
    Quantity(s.to_string())
}

fn selector(labels: &BTreeMap<String, String>) -> LabelSelector {
    LabelSelector {
        match_labels: Some(labels.clone()),
        ..Default::default()
    }
}

fn egress_peer(peer: &EgressPeer) -> NetworkPolicyPeer {
    NetworkPolicyPeer {
        ip_block: peer.ip_block.as_ref().map(|b| IPBlock {
            cidr: b.cidr.clone(),
            except: (!b.except.is_empty()).then(|| b.except.clone()),
        }),
        namespace_selector: peer.namespace_selector.as_ref().map(selector),
        pod_selector: peer.pod_selector.as_ref().map(selector),
    }
}

fn egress_port(port: &EgressPort) -> NetworkPolicyPort {
    NetworkPolicyPort {
        port: port.port.map(|p| IntOrString::Int(i32::from(p))),
        protocol: Some(port.protocol.as_str().into()),
        ..Default::default()
    }
}

pub(crate) fn egress_rule(preset: &EgressPreset) -> NetworkPolicyEgressRule {
    NetworkPolicyEgressRule {
        to: (!preset.to.is_empty()).then(|| preset.to.iter().map(egress_peer).collect()),
        ports: (!preset.ports.is_empty()).then(|| preset.ports.iter().map(egress_port).collect()),
    }
}

/// Empty `egress` keeps the historical allow-all rule. Presets replace it with one rule each;
/// Kubernetes unions the rules (and the account namespace's `allow-dns` rule) with this policy.
fn egress_rules(profile: &MachineProfileSpec) -> Vec<NetworkPolicyEgressRule> {
    if profile.egress.is_empty() {
        vec![NetworkPolicyEgressRule::default()]
    } else {
        profile.egress.iter().map(egress_rule).collect()
    }
}

/// Node label the handoff co-location uses.
pub const HOSTNAME_LABEL: &str = "kubernetes.io/hostname";

/// Handoff mode `rwo`: every machine of the account must run on the node that has the
/// ReadWriteOnce volume attached. A required pod affinity to the account's machines on
/// `kubernetes.io/hostname` keeps them together: the scheduler places pods one at a time, so the
/// first one may go anywhere (it matches its own term) and every later one follows it. A
/// node-local volume (local-path, TopoLVM) pins all of them to its node by itself. No node name is
/// written into the template, so moving to another node never restarts running machines.
pub fn handoff_affinity(account: &Account, cfg: &Config) -> Option<Affinity> {
    if cfg.handoff_mode != HandoffMode::Rwo {
        return None;
    }
    Some(Affinity {
        pod_affinity: Some(PodAffinity {
            required_during_scheduling_ignored_during_execution: Some(vec![PodAffinityTerm {
                label_selector: Some(LabelSelector {
                    match_labels: Some(BTreeMap::from([(
                        ACCOUNT_LABEL.to_string(),
                        account.name_any(),
                    )])),
                    ..Default::default()
                }),
                topology_key: HOSTNAME_LABEL.into(),
                ..Default::default()
            }]),
            ..Default::default()
        }),
        ..Default::default()
    })
}

/// Storage class of the data volume: `FLEET_DATA_STORAGE_CLASS`, else `FLEET_STORAGE_CLASS`.
fn data_storage_class(cfg: &Config) -> Option<String> {
    cfg.data_storage_class
        .clone()
        .or_else(|| cfg.storage_class.clone())
}

/// Wanted data-volume mode differs from the existing PVC's (immutable) one: the message for the
/// machine's `DataVolumeMode` condition, `None` when they match.
pub fn data_mode_mismatch(
    profile: &MachineProfileSpec,
    cfg: &Config,
    existing: DataVolumeMode,
) -> Option<String> {
    let wanted = api::profile::effective(profile, cfg).data_volume_mode;
    (wanted != existing).then(|| {
        format!(
            "data volume is {}, the profile wants {}; volumeMode cannot change, so the machine \
             keeps {} until the data volume is recreated (its contents are lost)",
            existing.as_str(),
            wanted.as_str(),
            existing.as_str()
        )
    })
}

/// Builds the StatefulSet and headless Service of a machine.
pub fn desired(
    machine: &Machine,
    profile: &MachineProfileSpec,
    account: &Account,
    cfg: &Config,
) -> MachineObjects {
    desired_keeping(machine, profile, account, cfg, None)
}

/// [`desired`], with the mode of an already existing data PVC: `volumeMode` is immutable, so an
/// existing volume keeps its mode and the pod is built for it; the wanted mode only applies to a new
/// volume (see [`data_mode_mismatch`]).
pub fn desired_keeping(
    machine: &Machine,
    profile: &MachineProfileSpec,
    account: &Account,
    cfg: &Config,
    existing_data_mode: Option<DataVolumeMode>,
) -> MachineObjects {
    let name = machine.name_any();
    let ns = machine.namespace().unwrap_or_default();
    let acc = account.name_any();
    let spec = &machine.spec;
    let mut eff = api::profile::effective(profile, cfg);
    if let Some(mode) = existing_data_mode {
        eff.data_volume_mode = mode;
    }
    let data_block = eff.data_volume_mode == DataVolumeMode::Block;
    let single_disk = cfg.storage_layout == StorageLayout::Single;
    let handoff = cfg.handoff_mode;

    let labels = BTreeMap::from([
        (ACCOUNT_LABEL.to_string(), acc.clone()),
        (MACHINE_LABEL.to_string(), name.clone()),
    ]);
    let mut obj_labels = labels.clone();
    obj_labels.insert("app.kubernetes.io/managed-by".into(), MANAGER.into());
    let meta = ObjectMeta {
        name: Some(name.clone()),
        namespace: Some(ns.clone()),
        labels: Some(obj_labels),
        owner_references: machine.controller_owner_ref(&()).map(|o| vec![o]),
        ..Default::default()
    };

    // ---- environment
    let retention = account
        .spec
        .retention
        .as_ref()
        .and_then(|r| r.task_dirs.clone())
        .unwrap_or_default();
    let gc =
        |user: &Option<String>, default| go_duration(cfg.clamp_retention(user.as_deref(), default));
    let mut envs = vec![
        env(
            "DIND_MODE",
            if profile.docker.enabled {
                "rootful"
            } else {
                "off"
            },
        ),
        // every task runs in its bubblewrap sandbox; not configurable (HOME-25)
        env("AGENT_SANDBOX", "required"),
        env("MULTICA_SERVER_URL", &cfg.multica_server_url),
        env("MULTICA_DAEMON_DEVICE_NAME", device_name(&acc, &name)),
        env("MULTICA_AGENT_RUNTIME_NAME", &spec.display_name),
        env(
            "MULTICA_DAEMON_MAX_CONCURRENT_TASKS",
            eff.max_concurrent_tasks.to_string(),
        ),
        env("MULTICA_DAEMON_PORT", DAEMON_PORT.to_string()),
        // always-on workspace cleanup at task start (HOME-113); the profile field, not its env
        env(
            "FLEET_AGENT_MIN_FREE_PERCENT",
            eff.min_free_disk_percent.to_string(),
        ),
        // automatic Docker prune at that cleanup (HOME-118), 0 = off
        env(
            "FLEET_AGENT_DOCKER_UNUSED_DAYS",
            eff.docker_prune_unused_days.to_string(),
        ),
        // fleet-agent terminal (P2c): login allow-list and idle timeout
        env("FLEET_LOGIN_COMMANDS", cfg.login_commands.join(",")),
        env(
            "FLEET_SHELL_IDLE_TIMEOUT_SECONDS",
            cfg.shell_idle_timeout.as_secs().to_string(),
        ),
        env(
            "MULTICA_GC_COMPLETED_TASK_TTL",
            gc(&retention.completed, cfg.retention_task_dirs_completed),
        ),
        env(
            "MULTICA_GC_ARTIFACT_TTL",
            gc(&retention.artifacts, cfg.retention_task_dirs_artifacts),
        ),
        env(
            "MULTICA_GC_IDLE_CHAT_CHECKOUT_TTL",
            gc(&retention.idle_chat, cfg.retention_task_dirs_idle_chat),
        ),
        // Session handoff across agents and machines: shared per-account volume (HOME-44), or a
        // per-machine ledger on `data` in modes `local` / `off` (HOME-60).
        env("FLEET_MACHINE_NAME", &name),
        env("FLEET_HANDOFF_MODE", handoff.as_str()),
        env(
            "AGENT_SANDBOX_HANDOFF_DIR",
            if handoff.pvc().is_some() {
                api::HANDOFF_MOUNT_PATH
            } else {
                api::HANDOFF_LOCAL_DIR
            },
        ),
        env(
            "FLEET_HANDOFF_DIRECT_MAX_TOKENS",
            cfg.handoff_direct_max_tokens.to_string(),
        ),
        env("FLEET_HANDOFF_MAX_RUNS", cfg.handoff_max_runs.to_string()),
        env(
            "FLEET_HANDOFF_RETENTION_SECONDS",
            cfg.handoff_retention.as_secs().to_string(),
        ),
    ];
    if handoff == HandoffMode::Off {
        envs.push(env("AGENT_SANDBOX_HANDOFF", "off"));
    }
    if let Some(app) = &cfg.multica_app_url {
        envs.push(env("MULTICA_APP_URL", app));
    }
    if !eff.clis.is_empty() {
        // read by the machine image's entrypoint (P2): only these CLIs are offered to the daemon
        envs.push(env("FLEET_MACHINE_CLIS", eff.clis.join(",")));
    }
    // the image fits the guest RAM into the pod's host cgroup only inside a Kata VM (memory.sh): in a
    // runc container /sys/devices/system/memory is the node's
    if cfg
        .machine_kata_runtime_classes
        .contains(&runtime_class(profile, cfg))
    {
        envs.push(env("FLEET_KATA_VM", "1"));
    }
    // Without a docker disk (layouts home-data, single) Docker lives under /data/docker.
    if cfg.storage_layout.docker_disk() && profile.docker.enabled {
        envs.push(env("FLEET_DOCKER_DEVICE", DOCKER_DEVICE));
    }
    if data_block {
        envs.push(env("FLEET_DATA_DEVICE", DATA_DEVICE));
        if single_disk {
            envs.push(env("FLEET_HOME_ON_DATA", HOME_ON_DATA_DIR));
        }
    }
    for (k, v) in &profile.env {
        if !envs.iter().any(|e| &e.name == k) {
            envs.push(env(k, v));
        }
    }

    let secret_env = |n: &str| EnvFromSource {
        secret_ref: Some(SecretEnvSource {
            name: n.into(),
            optional: Some(false),
        }),
        ..Default::default()
    };
    // only the Multica key: agent profiles (variables, MCP servers) are applied per task
    let env_from = vec![secret_env(KEY_SECRET)];

    // ---- resources
    let resources = ResourceRequirements {
        requests: Some(BTreeMap::from([
            ("cpu".into(), q(&eff.cpu_request)),
            ("memory".into(), q(&eff.memory_request)),
        ])),
        limits: Some(BTreeMap::from([
            ("cpu".into(), q(&eff.cpu_limit)),
            ("memory".into(), q(&eff.memory_limit)),
        ])),
        ..Default::default()
    };

    // ---- volumes
    let mount = |n: &str, p: &str| VolumeMount {
        name: n.into(),
        mount_path: p.into(),
        ..Default::default()
    };
    let mut mounts = Vec::new();
    if single_disk {
        if !data_block {
            // One filesystem PVC: home is its `home` subdirectory, the root is mounted at /data.
            // Mount home first (like the split layout), before any profile file mounts below it.
            mounts.push(VolumeMount {
                name: "data".into(),
                mount_path: "/home/agent".into(),
                sub_path: Some("home".into()),
                ..Default::default()
            });
            mounts.push(mount("data", "/data"));
        }
        // Block mode: the image mounts the device at /data and bind-mounts /data/home at
        // /home/agent (FLEET_HOME_ON_DATA), preserving kubelet-mounted files below /home/agent.
    } else {
        mounts.push(mount("home", "/home/agent"));
        if !data_block {
            mounts.push(mount("data", "/data"));
        }
    }
    mounts.extend([
        mount("shm", "/dev/shm"),
        mount("tmp", "/tmp"),
        VolumeMount {
            name: "fleet-agent".into(),
            mount_path: FLEET_AGENT_TOKEN_DIR.into(),
            read_only: Some(true),
            ..Default::default()
        },
    ]);
    let mut volumes = vec![
        Volume {
            name: "shm".into(),
            empty_dir: Some(EmptyDirVolumeSource {
                medium: Some("Memory".into()),
                size_limit: Some(q("2Gi")),
            }),
            ..Default::default()
        },
        Volume {
            name: "tmp".into(),
            empty_dir: Some(Default::default()),
            ..Default::default()
        },
        Volume {
            name: "fleet-agent".into(),
            secret: Some(SecretVolumeSource {
                secret_name: Some(agent_secret_name(&name)),
                default_mode: Some(0o440), // agent user via fsGroup 1000
                ..Default::default()
            }),
            ..Default::default()
        },
    ];
    for (i, f) in profile.files.iter().enumerate() {
        let vol = format!("file-{i}");
        let key = f
            .key
            .clone()
            .unwrap_or_else(|| f.path.rsplit('/').next().unwrap_or(&f.path).to_string());
        volumes.push(Volume {
            name: vol.clone(),
            config_map: Some(ConfigMapVolumeSource {
                name: f.config_map_ref.name.clone(),
                ..Default::default()
            }),
            ..Default::default()
        });
        mounts.push(VolumeMount {
            name: vol,
            mount_path: f.path.clone(),
            sub_path: Some(key),
            read_only: Some(true),
            ..Default::default()
        });
    }

    // env profiles (portal, copied from the system namespace); optional, updates reach the pod without a restart
    volumes.push(Volume {
        name: "env-profiles".into(),
        secret: Some(SecretVolumeSource {
            secret_name: Some(api::ENV_PROFILES_SECRET.into()),
            optional: Some(true),
            default_mode: Some(0o440),
            ..Default::default()
        }),
        ..Default::default()
    });
    mounts.push(VolumeMount {
        name: "env-profiles".into(),
        mount_path: "/etc/multica-agent-runtime/profiles".into(),
        read_only: Some(true),
        ..Default::default()
    });

    // Retain: the PVCs outlive the Machine. Delete: garbage-collected with the Machine (after the
    // finalizer has stopped the pod).
    let pvc_owner = match cfg.storage_reclaim_policy {
        ReclaimPolicy::Retain => None,
        ReclaimPolicy::Delete => meta.owner_references.clone(),
    };
    // Backup hooks (`FLEET_BACKUP_*`): marks for whatever backup controller the cluster runs. Our
    // own labels win over a configured label of the same name.
    let pvc = |n: &str, size: &str, class: &Option<String>, block: bool| PersistentVolumeClaim {
        metadata: ObjectMeta {
            name: Some(pvc_name(&name, n)),
            namespace: Some(ns.clone()),
            labels: {
                let (backup_labels, _) = cfg.backup.metadata_for(n);
                let mut l = backup_labels.clone();
                l.extend(meta.labels.clone().unwrap_or_default());
                Some(l)
            },
            annotations: {
                let (_, backup_annotations) = cfg.backup.metadata_for(n);
                (!backup_annotations.is_empty()).then(|| backup_annotations.clone())
            },
            owner_references: pvc_owner.clone(),
            ..Default::default()
        },
        spec: Some(PersistentVolumeClaimSpec {
            access_modes: Some(vec!["ReadWriteOnce".into()]),
            storage_class_name: class.clone(),
            volume_mode: block.then(|| "Block".into()),
            resources: Some(VolumeResourceRequirements {
                requests: Some(BTreeMap::from([("storage".into(), q(size))])),
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    };
    let mut claims = vec![];
    let mut devices = vec![];
    if single_disk {
        claims.push(pvc(
            "data",
            &eff.data_pvc_size(cfg.storage_layout, profile.docker.enabled),
            &data_storage_class(cfg),
            data_block,
        ));
        if data_block {
            devices.push(VolumeDevice {
                name: "data".into(),
                device_path: DATA_DEVICE.into(),
            });
        }
        let claim = claims[0].metadata.name.clone().unwrap_or_default();
        volumes.push(Volume {
            name: "data".into(),
            persistent_volume_claim: Some(PersistentVolumeClaimVolumeSource {
                claim_name: claim,
                read_only: None,
            }),
            ..Default::default()
        });
    } else {
        claims.extend([
            pvc("home", &eff.home_size, &cfg.storage_class, false),
            pvc(
                "data",
                &eff.data_pvc_size(cfg.storage_layout, profile.docker.enabled),
                &data_storage_class(cfg),
                data_block,
            ),
        ]);
        if data_block {
            devices.push(VolumeDevice {
                name: "data".into(),
                device_path: DATA_DEVICE.into(),
            });
        }
        if cfg.storage_layout.docker_disk() && profile.docker.enabled {
            claims.push(pvc(
                "docker",
                &eff.docker_size,
                &cfg.docker_storage_class,
                true,
            ));
            devices.push(VolumeDevice {
                name: "docker".into(),
                device_path: DOCKER_DEVICE.into(),
            });
        }
        for (vol, c) in ["home", "data", "docker"].into_iter().zip(&claims) {
            let claim = c.metadata.name.clone().unwrap_or_default();
            volumes.push(Volume {
                name: vol.into(),
                persistent_volume_claim: Some(PersistentVolumeClaimVolumeSource {
                    claim_name: claim,
                    read_only: None,
                }),
                ..Default::default()
            });
        }
    }
    // Account-wide handoff store (created by the Account reconcile) in modes `rwx` / `rwo`.
    if let Some(claim) = handoff.pvc() {
        volumes.push(Volume {
            name: "handoff".into(),
            persistent_volume_claim: Some(PersistentVolumeClaimVolumeSource {
                claim_name: claim.into(),
                read_only: None,
            }),
            ..Default::default()
        });
        mounts.push(mount("handoff", api::HANDOFF_MOUNT_PATH));
    }

    let container = Container {
        name: "machine".into(),
        image: Some(profile.image.clone()),
        args: Some(vec!["daemon".into()]),
        env: Some(envs),
        env_from: Some(env_from),
        resources: Some(resources),
        security_context: Some(SecurityContext {
            // privileged inside the Kata VM only (privileged_without_host_devices = true): dockerd,
            // and mounting the data device (Block mode is limited to Kata runtime classes)
            privileged: Some(profile.docker.enabled || data_block),
            run_as_user: Some(0),
            ..Default::default()
        }),
        volume_mounts: Some(mounts),
        volume_devices: (!devices.is_empty()).then_some(devices),
        ports: Some(vec![k8s_openapi::api::core::v1::ContainerPort {
            name: Some("fleet-agent".into()),
            container_port: FLEET_AGENT_PORT,
            ..Default::default()
        }]),
        ..Default::default()
    };

    let pod_spec = PodSpec {
        runtime_class_name: Some(runtime_class(profile, cfg)),
        service_account_name: Some(MACHINE_SERVICE_ACCOUNT.into()),
        automount_service_account_token: Some(false),
        enable_service_links: Some(false),
        termination_grace_period_seconds: Some(cfg.machine_drain_timeout.as_secs() as i64),
        security_context: Some(PodSecurityContext {
            fs_group: Some(1000),
            fs_group_change_policy: Some("OnRootMismatch".into()),
            ..Default::default()
        }),
        node_selector: (!profile.node_selector.is_empty()).then(|| profile.node_selector.clone()),
        tolerations: (!profile.tolerations.is_empty()).then(|| {
            profile
                .tolerations
                .iter()
                .map(|t| Toleration {
                    key: t.key.clone(),
                    operator: t.operator.clone(),
                    value: t.value.clone(),
                    effect: t.effect.clone(),
                    toleration_seconds: t.toleration_seconds,
                })
                .collect()
        }),
        affinity: handoff_affinity(account, cfg),
        containers: vec![container],
        volumes: Some(volumes),
        ..Default::default()
    };

    let mut template = PodTemplateSpec {
        metadata: Some(ObjectMeta {
            labels: Some(labels.clone()),
            annotations: spec
                .restart_request
                .as_ref()
                .map(|r| BTreeMap::from([(RESTART_ANNOTATION.to_string(), r.clone())])),
            ..Default::default()
        }),
        spec: Some(pod_spec),
    };
    let hash = fnv_hash(&serde_json::to_string(&template).expect("pod template serializes"));
    template
        .metadata
        .as_mut()
        .unwrap()
        .annotations
        .get_or_insert_with(BTreeMap::new)
        .insert(HASH_ANNOTATION.to_string(), hash.clone());

    // ---- egress
    // `Account` installs default-deny (Ingress+Egress) plus DNS in the user namespace; a machine
    // alone would never reach the Multica server, registries or the internet. Empty
    // `MachineProfile.spec.egress` keeps an allow-all egress policy; presets narrow it to their
    // destinations and ports. The account's default-deny ingress still keeps other accounts out.
    let egress = NetworkPolicy {
        metadata: ObjectMeta {
            name: Some(egress_name(&name)),
            namespace: Some(ns.clone()),
            labels: meta.labels.clone(),
            owner_references: machine.controller_owner_ref(&()).map(|o| vec![o]),
            ..Default::default()
        },
        spec: Some(NetworkPolicySpec {
            pod_selector: Some(LabelSelector {
                match_labels: Some(labels.clone()),
                ..Default::default()
            }),
            policy_types: Some(vec!["Egress".into()]),
            egress: Some(egress_rules(profile)),
            ..Default::default()
        }),
    };

    let statefulset = StatefulSet {
        metadata: meta.clone(),
        spec: Some(StatefulSetSpec {
            // A blocked account is effectively paused, regardless of the machine's own flag.
            replicas: Some(if spec.paused || account.spec.blocked {
                0
            } else {
                1
            }),
            service_name: Some(name.clone()),
            selector: LabelSelector {
                match_labels: Some(labels.clone()),
                ..Default::default()
            },
            template,
            ..Default::default()
        }),
        ..Default::default()
    };

    let service = Service {
        metadata: meta,
        spec: Some(ServiceSpec {
            cluster_ip: Some("None".into()),
            selector: Some(labels),
            ports: Some(vec![ServicePort {
                name: Some("fleet-agent".into()),
                port: FLEET_AGENT_PORT,
                ..Default::default()
            }]),
            ..Default::default()
        }),
        ..Default::default()
    };

    MachineObjects {
        statefulset,
        service,
        egress,
        pvcs: claims,
        hash,
    }
}

/// FNV-1a 64: stable across Rust versions (unlike `DefaultHasher`).
fn fnv_hash(s: &str) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in s.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{h:016x}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pvc_machine_name() {
        assert_eq!(machine_of_pvc("web-home"), Some("web"));
        assert_eq!(machine_of_pvc("web-docker"), Some("web"));
        assert_eq!(machine_of_pvc("web-shm"), None);
        assert_eq!(machine_of_pvc("web"), None);
    }

    fn account(retention: &str) -> Account {
        serde_yaml::from_str(&format!(
            r#"
apiVersion: fleet.multica-community.github.io/v1alpha1
kind: Account
metadata: {{name: alice, uid: "a"}}
spec:
  owner: {{issuer: "https://id", subject: "s"}}
  multica: {{userID: "u1", keySecretRef: {{namespace: fleet-system, name: k}}}}
  retention: {retention}
"#
        ))
        .unwrap()
    }

    fn machine(extra: &str) -> Machine {
        serde_yaml::from_str(&format!(
            r#"
apiVersion: fleet.multica-community.github.io/v1alpha1
kind: Machine
metadata: {{name: web, namespace: fleet-alice, uid: "m"}}
spec:
  displayName: "alice · web"
  {extra}
"#
        ))
        .unwrap()
    }

    fn profile(yaml: &str) -> MachineProfileSpec {
        serde_yaml::from_str(yaml).unwrap()
    }

    fn cfg() -> Config {
        Config::from_vars([
            ("FLEET_MULTICA_SERVER_URL", "http://multica:8080"),
            ("FLEET_DOCKER_STORAGE_CLASS", "zvol"),
            ("FLEET_MACHINE_IMAGE", "img:1"),
        ])
        .unwrap()
    }

    fn container(o: &MachineObjects) -> &Container {
        &o.statefulset
            .spec
            .as_ref()
            .unwrap()
            .template
            .spec
            .as_ref()
            .unwrap()
            .containers[0]
    }

    fn mounts(o: &MachineObjects) -> &[k8s_openapi::api::core::v1::VolumeMount] {
        container(o).volume_mounts.as_deref().unwrap_or_default()
    }

    fn handoff_claim(o: &MachineObjects) -> Option<&str> {
        o.statefulset
            .spec
            .as_ref()?
            .template
            .spec
            .as_ref()?
            .volumes
            .as_ref()?
            .iter()
            .find(|v| v.name == "handoff")?
            .persistent_volume_claim
            .as_ref()
            .map(|p| p.claim_name.as_str())
    }

    #[test]
    fn rwo_handoff_keeps_machines_on_one_node() {
        let p = profile("image: img:1");
        let a = account("{}");
        let aff = |cfg: &Config| {
            desired(&machine(""), &p, &a, cfg)
                .statefulset
                .spec
                .unwrap()
                .template
                .spec
                .unwrap()
                .affinity
        };
        assert!(aff(&cfg()).is_none());
        let rwo = Config::from_vars([
            ("FLEET_MULTICA_SERVER_URL", "http://multica:8080"),
            ("FLEET_DOCKER_STORAGE_CLASS", "zvol"),
            ("FLEET_MACHINE_IMAGE", "img:1"),
            ("FLEET_HANDOFF_MODE", "rwo"),
        ])
        .unwrap();
        let got = aff(&rwo).unwrap();
        let term = &got
            .pod_affinity
            .unwrap()
            .required_during_scheduling_ignored_during_execution
            .unwrap()[0];
        assert_eq!(term.topology_key, HOSTNAME_LABEL);
        let sel = term.label_selector.as_ref().unwrap();
        assert_eq!(sel.match_labels.as_ref().unwrap()[ACCOUNT_LABEL], "alice");
        assert!(got.node_affinity.is_none());
    }

    #[test]
    fn handoff_mode_selects_volume_and_env() {
        let p = profile("image: img:1");
        let a = account("{}");
        for (mode, claim, dir, off) in [
            (
                HandoffMode::Rwx,
                Some(api::HANDOFF_PVC),
                api::HANDOFF_MOUNT_PATH,
                None,
            ),
            (
                HandoffMode::Rwo,
                Some(api::HANDOFF_PVC_RWO),
                api::HANDOFF_MOUNT_PATH,
                None,
            ),
            (HandoffMode::Local, None, api::HANDOFF_LOCAL_DIR, None),
            (HandoffMode::Off, None, api::HANDOFF_LOCAL_DIR, Some("off")),
        ] {
            let c = Config::from_vars([
                ("FLEET_MULTICA_SERVER_URL", "http://multica:8080"),
                ("FLEET_DOCKER_STORAGE_CLASS", "zvol"),
                ("FLEET_MACHINE_IMAGE", "img:1"),
                ("FLEET_HANDOFF_MODE", mode.as_str()),
            ])
            .unwrap();
            let o = desired(&machine(""), &p, &a, &c);
            assert_eq!(handoff_claim(&o), claim, "{mode:?}");
            assert_eq!(
                mounts(&o).iter().any(|m| m.name == "handoff"),
                claim.is_some()
            );
            assert_eq!(env_of(&o, "AGENT_SANDBOX_HANDOFF_DIR"), Some(dir));
            assert_eq!(env_of(&o, "AGENT_SANDBOX_HANDOFF"), off);
            assert_eq!(env_of(&o, "FLEET_HANDOFF_MODE"), Some(mode.as_str()));
        }
    }

    fn env_of<'a>(o: &'a MachineObjects, name: &str) -> Option<&'a str> {
        container(o)
            .env
            .as_ref()
            .unwrap()
            .iter()
            .find(|e| e.name == name)?
            .value
            .as_deref()
    }

    #[test]
    fn statefulset_with_defaults() {
        let o = desired(
            &machine(""),
            &profile("image: img:1"),
            &account("{}"),
            &cfg(),
        );
        let sts = o.statefulset.spec.as_ref().unwrap();
        assert_eq!(sts.replicas, Some(1));
        assert_eq!(sts.service_name.as_deref(), Some("web"));
        let pod = sts.template.spec.as_ref().unwrap();
        assert_eq!(pod.runtime_class_name.as_deref(), Some("kata-qemu"));
        assert_eq!(pod.termination_grace_period_seconds, Some(7200));
        assert_eq!(env_of(&o, "FLEET_KATA_VM"), Some("1"));
        assert_eq!(pod.automount_service_account_token, Some(false));
        let c = container(&o);
        assert_eq!(c.security_context.as_ref().unwrap().privileged, Some(true));
        assert_eq!(
            c.resources.as_ref().unwrap().limits.as_ref().unwrap()["memory"].0,
            "16Gi"
        );
        let from: Vec<_> = c
            .env_from
            .as_ref()
            .unwrap()
            .iter()
            .map(|e| e.secret_ref.as_ref().unwrap().name.clone())
            .collect();
        assert_eq!(from, ["multica-key"]);
        assert_eq!(env_of(&o, "DIND_MODE"), Some("rootful"));
        assert_eq!(
            env_of(&o, "MULTICA_AGENT_RUNTIME_NAME"),
            Some("alice · web")
        );
        assert_eq!(env_of(&o, "MULTICA_DAEMON_MAX_CONCURRENT_TASKS"), Some("4"));
        assert_eq!(env_of(&o, "FLEET_AGENT_MIN_FREE_PERCENT"), Some("33"));
        assert_eq!(env_of(&o, "FLEET_AGENT_DOCKER_UNUSED_DAYS"), Some("5"));
        assert_eq!(env_of(&o, "MULTICA_GC_COMPLETED_TASK_TTL"), Some("336h"));
        assert_eq!(
            env_of(&o, "AGENT_SANDBOX_HANDOFF_DIR"),
            Some(api::HANDOFF_MOUNT_PATH)
        );
        assert_eq!(env_of(&o, "FLEET_MACHINE_NAME"), Some("web"));
        assert_eq!(
            env_of(&o, "FLEET_HANDOFF_DIRECT_MAX_TOKENS"),
            Some("150000")
        );

        let claims = &o.pvcs;
        let names: Vec<_> = claims
            .iter()
            .map(|c| c.metadata.name.clone().unwrap())
            .collect();
        assert_eq!(names, ["web-home", "web-data", "web-docker"]);
        assert!(sts.volume_claim_templates.is_none());
        // Retain (default): PVCs are not owned by the Machine
        assert!(claims[0].metadata.owner_references.is_none());
        let vols = sts
            .template
            .spec
            .as_ref()
            .unwrap()
            .volumes
            .as_ref()
            .unwrap();
        let data = vols.iter().find(|v| v.name == "data").unwrap();
        assert_eq!(
            data.persistent_volume_claim.as_ref().unwrap().claim_name,
            "web-data"
        );
        let handoff = vols.iter().find(|v| v.name == "handoff").unwrap();
        assert_eq!(
            handoff.persistent_volume_claim.as_ref().unwrap().claim_name,
            api::HANDOFF_PVC
        );
        assert!(
            mounts(&o)
                .iter()
                .any(|m| m.name == "handoff" && m.mount_path == api::HANDOFF_MOUNT_PATH)
        );
        let docker = claims[2].spec.as_ref().unwrap();
        assert_eq!(docker.volume_mode.as_deref(), Some("Block"));
        assert_eq!(docker.storage_class_name.as_deref(), Some("zvol"));
        assert_eq!(
            c.volume_devices.as_ref().unwrap()[0].device_path,
            DOCKER_DEVICE
        );
        assert_eq!(c.volume_devices.as_ref().unwrap().len(), 1);
        // Filesystem data volume (default): mounted by the kubelet, no device
        let data_pvc = claims[1].spec.as_ref().unwrap();
        assert_eq!(data_pvc.volume_mode, None);
        assert_eq!(data_pvc.storage_class_name, None);
        assert!(
            mounts(&o)
                .iter()
                .any(|m| m.name == "data" && m.mount_path == "/data")
        );
        assert_eq!(env_of(&o, "FLEET_DATA_DEVICE"), None);
        assert_eq!(
            o.statefulset.metadata.owner_references.as_ref().unwrap()[0].kind,
            "Machine"
        );
    }

    fn single_cfg(extra: &[(&str, &str)]) -> Config {
        let mut vars = vec![
            ("FLEET_MULTICA_SERVER_URL", "http://multica:8080"),
            ("FLEET_MACHINE_IMAGE", "img:1"),
            ("FLEET_STORAGE_LAYOUT", "single"),
        ];
        vars.extend_from_slice(extra);
        Config::from_vars(vars).unwrap()
    }

    fn single_size(o: &MachineObjects) -> String {
        o.pvcs[0]
            .spec
            .as_ref()
            .unwrap()
            .resources
            .as_ref()
            .unwrap()
            .requests
            .as_ref()
            .unwrap()["storage"]
            .0
            .clone()
    }

    #[test]
    fn single_disk_layout_uses_one_pvc() {
        let p = profile("image: img:1");
        let a = account("{}");
        let c = single_cfg(&[]);
        let o = desired(&machine(""), &p, &a, &c);
        assert_eq!(o.pvcs.len(), 1);
        let claim = &o.pvcs[0];
        assert_eq!(claim.metadata.name.as_deref(), Some("web-data"));
        let spec = claim.spec.as_ref().unwrap();
        assert_eq!(spec.volume_mode, None);
        assert_eq!(single_size(&o), "155Gi");
        let vols = o
            .statefulset
            .spec
            .as_ref()
            .unwrap()
            .template
            .spec
            .as_ref()
            .unwrap()
            .volumes
            .as_ref()
            .unwrap();
        assert!(vols.iter().any(|v| v.name == "data"
            && v.persistent_volume_claim.as_ref().unwrap().claim_name == "web-data"));
        assert!(!vols.iter().any(|v| v.name == "home" || v.name == "docker"));
        assert!(
            mounts(&o)
                .iter()
                .any(|m| m.name == "data" && m.mount_path == "/data" && m.sub_path.is_none())
        );
        let home = mounts(&o)
            .iter()
            .find(|m| m.mount_path == "/home/agent")
            .unwrap();
        assert_eq!(
            (home.name.as_str(), home.sub_path.as_deref()),
            ("data", Some("home"))
        );
        assert_eq!(env_of(&o, "FLEET_DOCKER_DEVICE"), None);
        assert_eq!(env_of(&o, "FLEET_DATA_DEVICE"), None);
        assert_eq!(env_of(&o, "FLEET_HOME_ON_DATA"), None);
        assert!(container(&o).volume_devices.is_none());
        assert_eq!(
            container(&o).security_context.as_ref().unwrap().privileged,
            Some(true)
        );

        // Without Docker the disk is just home + data; profile sizes are summed.
        let no_docker = profile("image: img:1\ndocker: {enabled: false}");
        assert_eq!(
            single_size(&desired(&machine(""), &no_docker, &a, &c)),
            "105Gi"
        );
        let big = profile("image: img:1\nstorage: {home: 10Gi, data: 200Gi, docker: 20Gi}");
        assert_eq!(single_size(&desired(&machine(""), &big, &a, &c)), "230Gi");

        // Block mode: the one data PVC is a block device; the image bind-mounts /data/home.
        let bc = single_cfg(&[
            ("FLEET_DATA_VOLUME_MODE", "Block"),
            ("FLEET_DATA_STORAGE_CLASS", "zvol"),
        ]);
        let o = desired(&machine(""), &p, &a, &bc);
        assert_eq!(o.pvcs.len(), 1);
        let spec = o.pvcs[0].spec.as_ref().unwrap();
        assert_eq!(spec.volume_mode.as_deref(), Some("Block"));
        assert_eq!(spec.storage_class_name.as_deref(), Some("zvol"));
        assert_eq!(device_paths(&o), [("data".into(), DATA_DEVICE.into())]);
        assert!(
            !mounts(&o)
                .iter()
                .any(|m| m.name == "data" || m.mount_path == "/home/agent")
        );
        assert_eq!(env_of(&o, "FLEET_DATA_DEVICE"), Some(DATA_DEVICE));
        assert_eq!(env_of(&o, "FLEET_HOME_ON_DATA"), Some(HOME_ON_DATA_DIR));
        assert_eq!(env_of(&o, "FLEET_DOCKER_DEVICE"), None);
    }

    #[test]
    fn home_data_layout_puts_docker_on_data() {
        let p = profile("image: img:1");
        let a = account("{}");
        let c = single_cfg(&[("FLEET_STORAGE_LAYOUT", "home-data")]);
        let o = desired(&machine(""), &p, &a, &c);
        let names: Vec<_> = o
            .pvcs
            .iter()
            .map(|c| c.metadata.name.clone().unwrap())
            .collect();
        assert_eq!(names, ["web-home", "web-data"]);
        let size = |o: &MachineObjects| {
            data_pvc(o)
                .resources
                .as_ref()
                .unwrap()
                .requests
                .as_ref()
                .unwrap()["storage"]
                .0
                .clone()
        };
        // data + docker; home keeps its own size
        assert_eq!(size(&o), "150Gi");
        assert!(
            mounts(&o)
                .iter()
                .any(|m| m.name == "home" && m.mount_path == "/home/agent" && m.sub_path.is_none())
        );
        assert!(
            mounts(&o)
                .iter()
                .any(|m| m.name == "data" && m.mount_path == "/data")
        );
        assert!(container(&o).volume_devices.is_none());
        assert_eq!(env_of(&o, "FLEET_DOCKER_DEVICE"), None);
        assert_eq!(env_of(&o, "FLEET_HOME_ON_DATA"), None);
        assert_eq!(env_of(&o, "DIND_MODE"), Some("rootful"));

        let no_docker = profile("image: img:1\ndocker: {enabled: false}");
        assert_eq!(size(&desired(&machine(""), &no_docker, &a, &c)), "100Gi");

        // Block mode: only the data device; Docker data is /data/docker on its ext4.
        let bc = single_cfg(&[
            ("FLEET_STORAGE_LAYOUT", "home-data"),
            ("FLEET_DATA_VOLUME_MODE", "Block"),
            ("FLEET_DATA_STORAGE_CLASS", "zvol"),
        ]);
        let o = desired(&machine(""), &p, &a, &bc);
        assert_eq!(o.pvcs.len(), 2);
        assert_eq!(data_pvc(&o).volume_mode.as_deref(), Some("Block"));
        assert_eq!(device_paths(&o), [("data".into(), DATA_DEVICE.into())]);
        assert!(mounts(&o).iter().any(|m| m.name == "home"));
        assert_eq!(env_of(&o, "FLEET_DATA_DEVICE"), Some(DATA_DEVICE));
        assert_eq!(env_of(&o, "FLEET_DOCKER_DEVICE"), None);
        assert_eq!(env_of(&o, "FLEET_HOME_ON_DATA"), None);
    }

    fn block_cfg() -> Config {
        Config::from_vars([
            ("FLEET_MULTICA_SERVER_URL", "http://multica:8080"),
            ("FLEET_DOCKER_STORAGE_CLASS", "zvol"),
            ("FLEET_DATA_VOLUME_MODE", "Block"),
            ("FLEET_DATA_STORAGE_CLASS", "zvol-data"),
            ("FLEET_MACHINE_IMAGE", "img:1"),
        ])
        .unwrap()
    }

    fn data_pvc(o: &MachineObjects) -> &k8s_openapi::api::core::v1::PersistentVolumeClaimSpec {
        o.pvcs
            .iter()
            .find(|p| p.metadata.name.as_deref() == Some("web-data"))
            .unwrap()
            .spec
            .as_ref()
            .unwrap()
    }

    fn device_paths(o: &MachineObjects) -> Vec<(String, String)> {
        container(o)
            .volume_devices
            .iter()
            .flatten()
            .map(|d| (d.name.clone(), d.device_path.clone()))
            .collect()
    }

    #[test]
    fn block_data_volume() {
        let p = profile("image: img:1\ndocker: {enabled: false}");
        let o = desired(&machine(""), &p, &account("{}"), &block_cfg());
        let pvc = data_pvc(&o);
        assert_eq!(pvc.volume_mode.as_deref(), Some("Block"));
        assert_eq!(pvc.storage_class_name.as_deref(), Some("zvol-data"));
        assert_eq!(device_paths(&o), [("data".into(), DATA_DEVICE.into())]);
        assert!(!mounts(&o).iter().any(|m| m.name == "data"));
        assert!(!mounts(&o).iter().any(|m| m.mount_path == "/data"));
        assert_eq!(env_of(&o, "FLEET_DATA_DEVICE"), Some(DATA_DEVICE));
        assert_eq!(env_of(&o, "FLEET_DOCKER_DEVICE"), None);
        // mounting the device inside the VM needs privileges (Kata only)
        assert_eq!(
            container(&o).security_context.as_ref().unwrap().privileged,
            Some(true)
        );

        // with Docker: both devices
        let o = desired(
            &machine(""),
            &profile("image: img:1"),
            &account("{}"),
            &block_cfg(),
        );
        assert_eq!(
            device_paths(&o),
            [
                ("data".into(), DATA_DEVICE.into()),
                ("docker".into(), DOCKER_DEVICE.into())
            ]
        );
        assert_eq!(env_of(&o, "FLEET_DOCKER_DEVICE"), Some(DOCKER_DEVICE));
        assert_eq!(env_of(&o, "FLEET_DATA_DEVICE"), Some(DATA_DEVICE));
    }

    #[test]
    fn data_volume_mode_from_profile_and_existing_volume() {
        // profile override wins over the installation default
        let p = profile("image: img:1\nstorage: {dataVolumeMode: Block}");
        let o = desired(&machine(""), &p, &account("{}"), &cfg());
        assert_eq!(data_pvc(&o).volume_mode.as_deref(), Some("Block"));
        // data class falls back to FLEET_STORAGE_CLASS (unset here)
        assert_eq!(data_pvc(&o).storage_class_name, None);
        let p = profile("image: img:1\nstorage: {dataVolumeMode: Filesystem}");
        let o = desired(&machine(""), &p, &account("{}"), &block_cfg());
        assert_eq!(data_pvc(&o).volume_mode, None);
        assert_eq!(env_of(&o, "FLEET_DATA_DEVICE"), None);

        // installation default Block applies to Kata runtime classes only
        let p = profile("image: img:1\ndocker: {enabled: false}\nruntimeClassName: runc");
        let o = desired(&machine(""), &p, &account("{}"), &block_cfg());
        assert_eq!(data_pvc(&o).volume_mode, None);
        assert_eq!(env_of(&o, "FLEET_KATA_VM"), None);
        assert!(validate_profile(&p, &block_cfg()).is_ok());
        let p = profile(
            "image: img:1\ndocker: {enabled: false}\nruntimeClassName: runc\nstorage: {dataVolumeMode: Block}",
        );
        assert!(validate_profile(&p, &cfg()).is_err());

        // an existing Filesystem volume keeps its mode: same pod as before, mismatch reported
        let p = profile("image: img:1");
        let kept = desired_keeping(
            &machine(""),
            &p,
            &account("{}"),
            &block_cfg(),
            Some(DataVolumeMode::Filesystem),
        );
        let mut fs_cfg = block_cfg();
        fs_cfg.data_volume_mode = DataVolumeMode::Filesystem;
        let plain = desired(&machine(""), &p, &account("{}"), &fs_cfg);
        assert_eq!(kept.statefulset, plain.statefulset);
        assert_eq!(kept.hash, plain.hash);
        assert_eq!(data_pvc(&kept).volume_mode, None);
        let msg = data_mode_mismatch(&p, &block_cfg(), DataVolumeMode::Filesystem).unwrap();
        assert!(msg.contains("Filesystem") && msg.contains("Block"), "{msg}");
        assert_eq!(
            data_mode_mismatch(&p, &block_cfg(), DataVolumeMode::Block),
            None
        );
        assert_eq!(
            data_mode_mismatch(&p, &cfg(), DataVolumeMode::Filesystem),
            None
        );
    }

    #[test]
    fn egress_allows_all_for_the_machine_pods() {
        // Account namespaces deny all egress but DNS; without this rule the daemon never reaches the
        // Multica server and the machine never comes online.
        let o = desired(
            &machine(""),
            &profile("image: img:1"),
            &account("{}"),
            &cfg(),
        );
        let np = &o.egress;
        assert_eq!(np.metadata.name.as_deref(), Some("web-egress"));
        assert_eq!(np.metadata.namespace.as_deref(), Some("fleet-alice"));
        assert_eq!(
            np.metadata.owner_references.as_ref().unwrap()[0].kind,
            "Machine"
        );
        let spec = np.spec.as_ref().unwrap();
        assert_eq!(
            spec.policy_types.as_deref(),
            Some(&["Egress".to_string()][..])
        );
        let selector = spec
            .pod_selector
            .as_ref()
            .unwrap()
            .match_labels
            .as_ref()
            .unwrap();
        assert_eq!(
            selector.get("fleet.multica-community.github.io/machine"),
            Some(&"web".to_string())
        );
        // A rule without `to`/`ports` allows every egress destination.
        let rules = spec.egress.as_ref().unwrap();
        assert_eq!(rules.len(), 1);
        assert!(rules[0].to.is_none() && rules[0].ports.is_none());
    }

    #[test]
    fn backup_marks_selected_and_excluded_volumes() {
        let backup_cfg = Config::from_vars([
            ("FLEET_MULTICA_SERVER_URL", "http://multica:8080"),
            ("FLEET_DOCKER_STORAGE_CLASS", "zvol"),
            ("FLEET_BACKUP_VOLUMES", "home"),
            (
                "FLEET_BACKUP_PVC_LABELS",
                "backup=daily,fleet.multica-community.github.io/machine=evil",
            ),
            ("FLEET_BACKUP_PVC_ANNOTATIONS", "k8up.io/backup=true"),
            (
                "FLEET_BACKUP_EXCLUDE_PVC_ANNOTATIONS",
                "k8up.io/backup=false",
            ),
        ])
        .unwrap();
        let o = desired(
            &machine(""),
            &profile("image: img:1\ndocker: {enabled: true}"),
            &account("{}"),
            &backup_cfg,
        );
        let by_name = |n: &str| {
            o.pvcs
                .iter()
                .find(|p| p.metadata.name.as_deref() == Some(n))
                .unwrap()
        };
        let home = by_name("web-home");
        let labels = home.metadata.labels.as_ref().unwrap();
        assert_eq!(labels["backup"], "daily");
        assert_eq!(labels[MACHINE_LABEL], "web");
        assert_eq!(
            home.metadata.annotations.as_ref().unwrap()["k8up.io/backup"],
            "true"
        );
        for other in ["web-data", "web-docker"] {
            let p = by_name(other);
            assert!(!p.metadata.labels.as_ref().unwrap().contains_key("backup"));
            assert_eq!(
                p.metadata.annotations.as_ref().unwrap()["k8up.io/backup"],
                "false"
            );
        }
        // off by default: no annotations at all
        let plain = desired(
            &machine(""),
            &profile("image: img:1"),
            &account("{}"),
            &cfg(),
        );
        assert!(plain.pvcs.iter().all(|p| p.metadata.annotations.is_none()));
    }

    #[test]
    fn egress_presets_become_network_policy_rules() {
        let p = profile(
            r#"image: img:1
egress:
  - name: multica
    to:
      - ipBlock: {cidr: 10.20.0.0/16}
    ports:
      - {protocol: TCP, port: 8080}
  - name: internet
    to:
      - ipBlock: {cidr: 0.0.0.0/0, except: [10.0.0.0/8]}
      - namespaceSelector: {kubernetes.io/metadata.name: fleet-system}
        podSelector: {app: cache}
    ports:
      - {protocol: TCP, port: 443}
      - {protocol: UDP}
  - name: any
"#,
        );
        let o = desired(&machine(""), &p, &account("{}"), &cfg());
        let rules = o.egress.spec.as_ref().unwrap().egress.as_ref().unwrap();
        assert_eq!(rules.len(), 3);

        let multica = &rules[0];
        let to = multica.to.as_ref().unwrap();
        assert_eq!(to.len(), 1);
        let block = to[0].ip_block.as_ref().unwrap();
        assert_eq!(block.cidr, "10.20.0.0/16");
        assert_eq!(block.except, None);
        assert!(to[0].namespace_selector.is_none() && to[0].pod_selector.is_none());
        let ports = multica.ports.as_ref().unwrap();
        assert_eq!(ports.len(), 1);
        assert_eq!(ports[0].protocol.as_deref(), Some("TCP"));
        assert_eq!(ports[0].port, Some(IntOrString::Int(8080)));

        let internet = &rules[1];
        let to = internet.to.as_ref().unwrap();
        assert_eq!(to.len(), 2);
        let block = to[0].ip_block.as_ref().unwrap();
        assert_eq!(block.cidr, "0.0.0.0/0");
        assert_eq!(
            block.except.as_deref(),
            Some(&["10.0.0.0/8".to_string()][..])
        );
        assert_eq!(
            to[1]
                .namespace_selector
                .as_ref()
                .unwrap()
                .match_labels
                .as_ref()
                .unwrap()["kubernetes.io/metadata.name"],
            "fleet-system"
        );
        assert_eq!(
            to[1]
                .pod_selector
                .as_ref()
                .unwrap()
                .match_labels
                .as_ref()
                .unwrap()["app"],
            "cache"
        );
        let ports = internet.ports.as_ref().unwrap();
        assert_eq!(
            (ports[0].protocol.as_deref(), &ports[0].port),
            (Some("TCP"), &Some(IntOrString::Int(443)))
        );
        assert_eq!(
            (ports[1].protocol.as_deref(), &ports[1].port),
            (Some("UDP"), &None)
        );

        // A preset with no `to`/`ports` is an explicit allow-all rule.
        assert!(rules[2].to.is_none() && rules[2].ports.is_none());
    }

    #[test]
    fn reclaim_delete_makes_machine_own_pvcs() {
        let cfg = Config::from_vars([
            ("FLEET_MULTICA_SERVER_URL", "http://multica:8080"),
            ("FLEET_MACHINE_IMAGE", "img:1"),
            ("FLEET_STORAGE_RECLAIM_POLICY", "Delete"),
        ])
        .unwrap();
        let o = desired(&machine(""), &profile("image: img:1"), &account("{}"), &cfg);
        for p in &o.pvcs {
            assert_eq!(
                p.metadata.owner_references.as_ref().unwrap()[0].kind,
                "Machine"
            );
            assert_eq!(p.metadata.namespace.as_deref(), Some("fleet-alice"));
        }
    }

    #[test]
    fn paused_no_docker_and_overrides() {
        let m = machine("paused: true");
        let p = profile(
            "image: img:1\ndocker: {enabled: false}\nsandbox: off\nenv: {A: b, DIND_MODE: x, AGENT_SANDBOX: off, FLEET_AGENT_MIN_FREE_PERCENT: '50'}\nclis: [claude, pi]\nmaxConcurrentTasks: 2\nminFreeDiskPercent: 10\ndockerPruneUnusedDays: 0\nresources: {memoryLimit: 32Gi}\nstorage: {data: 200Gi}",
        );
        let o = desired(
            &m,
            &p,
            &account("{taskDirs: {completed: 90d, artifacts: 1h}}"),
            &cfg(),
        );
        let sts = o.statefulset.spec.as_ref().unwrap();
        assert_eq!(sts.replicas, Some(0));
        assert_eq!(o.pvcs.len(), 2);
        assert_eq!(
            o.pvcs[1]
                .spec
                .as_ref()
                .unwrap()
                .resources
                .as_ref()
                .unwrap()
                .requests
                .as_ref()
                .unwrap()["storage"]
                .0,
            "200Gi"
        );
        let c = container(&o);
        assert_eq!(c.security_context.as_ref().unwrap().privileged, Some(false));
        assert!(c.volume_devices.is_none());
        assert_eq!(
            c.resources.as_ref().unwrap().limits.as_ref().unwrap()["memory"].0,
            "32Gi"
        );
        assert_eq!(env_of(&o, "DIND_MODE"), Some("off")); // profile env cannot override
        assert_eq!(env_of(&o, "A"), Some("b"));
        assert_eq!(env_of(&o, "AGENT_SANDBOX"), Some("required")); // neither field nor env turns it off
        assert_eq!(env_of(&o, "FLEET_MACHINE_CLIS"), Some("claude,pi"));
        assert_eq!(env_of(&o, "MULTICA_DAEMON_MAX_CONCURRENT_TASKS"), Some("2"));
        assert_eq!(env_of(&o, "FLEET_AGENT_MIN_FREE_PERCENT"), Some("10")); // the field wins over env
        assert_eq!(env_of(&o, "FLEET_AGENT_DOCKER_UNUSED_DAYS"), Some("0"));
        assert_eq!(env_of(&o, "MULTICA_GC_COMPLETED_TASK_TTL"), Some("336h")); // limited to the installation's 14d
        assert_eq!(env_of(&o, "MULTICA_GC_ARTIFACT_TTL"), Some("1h"));
        assert_eq!(
            env_of(&o, "FLEET_LOGIN_COMMANDS"),
            Some("claude,codex,pi,omp,gh")
        );
        assert_eq!(env_of(&o, "FLEET_SHELL_IDLE_TIMEOUT_SECONDS"), Some("1800"));
    }

    #[test]
    fn blocked_account_forces_zero_replicas() {
        let mut a = account("{}");
        a.spec.blocked = true;
        let o = desired(&machine(""), &profile("image: img:1"), &a, &cfg());
        assert_eq!(o.statefulset.spec.as_ref().unwrap().replicas, Some(0));
    }

    #[test]
    fn hash_changes_with_inputs_but_not_with_pause() {
        let a = account("{}");
        let p = profile("image: img:1");
        let h1 = desired(&machine(""), &p, &a, &cfg()).hash;
        assert_eq!(h1, desired(&machine(""), &p, &a, &cfg()).hash);
        assert_eq!(h1, desired(&machine("paused: true"), &p, &a, &cfg()).hash);
        assert_ne!(
            h1,
            desired(&machine(""), &profile("image: img:2"), &a, &cfg()).hash
        );
        assert_ne!(
            h1,
            desired(
                &machine(""),
                &profile("image: img:1\nmaxConcurrentTasks: 8"),
                &a,
                &cfg()
            )
            .hash
        );
    }

    #[test]
    fn profile_files_are_mounted() {
        let p = profile(
            "image: img:1\nfiles: [{configMapRef: {name: pi-models}, path: /home/agent/.pi/agent/models.json}]",
        );
        let o = desired(&machine(""), &p, &account("{}"), &cfg());
        let m = container(&o)
            .volume_mounts
            .as_ref()
            .unwrap()
            .iter()
            .find(|m| m.name == "file-0")
            .unwrap();
        assert_eq!(m.sub_path.as_deref(), Some("models.json"));
        assert_eq!(m.mount_path, "/home/agent/.pi/agent/models.json");
    }

    #[test]
    fn fleet_agent_token() {
        let m = machine("");
        let o = desired(&m, &profile("image: img:1"), &account("{}"), &cfg());
        let pod = o
            .statefulset
            .spec
            .as_ref()
            .unwrap()
            .template
            .spec
            .as_ref()
            .unwrap();
        let vol = pod
            .volumes
            .as_ref()
            .unwrap()
            .iter()
            .find(|v| v.name == "fleet-agent")
            .unwrap();
        assert_eq!(
            vol.secret.as_ref().unwrap().secret_name.as_deref(),
            Some("web-fleet-agent")
        );
        let t = api::agent_token(b"key", "fleet-alice", "web");
        let s = agent_token_secret(&m, &t);
        assert_eq!(s.metadata.namespace.as_deref(), Some("fleet-alice"));
        assert_eq!(s.data.unwrap()["token"].0, t.as_bytes());
    }

    #[test]
    fn profile_validation() {
        let c = cfg();
        assert!(validate_profile(&profile("image: img:1"), &c).is_ok());
        // any image, node selector: profiles are admin-written
        assert!(validate_profile(&profile("image: other\nnodeSelector: {a: b}"), &c).is_ok());
        assert!(validate_profile(&profile("image: ' '"), &c).is_err());
        // Docker needs a Kata class
        assert!(validate_profile(&profile("image: img:1\nruntimeClassName: runc"), &c).is_err());
        assert!(
            validate_profile(
                &profile("image: img:1\nruntimeClassName: runc\ndocker: {enabled: false}"),
                &c
            )
            .is_ok()
        );
    }

    #[test]
    fn restart_request_changes_the_pod_template() {
        let m: Machine = serde_yaml::from_str(
            "metadata: {name: web, namespace: fleet-alice, uid: u}\nspec: {displayName: Web}",
        )
        .unwrap();
        let p = profile("image: img:1");
        let a = account("{}");
        let before = desired(&m, &p, &a, &cfg());
        let mut again = m.clone();
        again.spec.restart_request = Some("2026-12-20T10:00:00Z".into());
        let after = desired(&again, &p, &a, &cfg());
        assert_ne!(before.hash, after.hash);
        let ann = |o: &MachineObjects| {
            o.statefulset
                .spec
                .as_ref()
                .unwrap()
                .template
                .metadata
                .as_ref()
                .unwrap()
                .annotations
                .clone()
                .unwrap()
        };
        assert_eq!(ann(&after)[RESTART_ANNOTATION], "2026-12-20T10:00:00Z");
        assert_eq!(ann(&after)[HASH_ANNOTATION], after.hash);
        assert!(!ann(&before).contains_key(RESTART_ANNOTATION));
    }
}
