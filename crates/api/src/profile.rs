//! `MachineProfile`: everything a machine runs with — image, VM, Docker, CLIs, parallel tasks,
//! CPU/memory and volume sizes. Declarative only: admins manage them as Kubernetes resources in
//! `fleet-system` (kubectl / GitOps); every account may use every profile and the portal shows them
//! read-only. Profiles in other namespaces are ignored. A user only picks a profile for a machine.

use std::collections::BTreeMap;

use kube::CustomResource;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::common::LocalRef;
use crate::machine::{MachineResources, MachineStorage};

#[derive(CustomResource, Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[kube(
    group = "fleet.multica-community.github.io",
    version = "v1alpha1",
    kind = "MachineProfile",
    namespaced,
    status = "MachineProfileStatus",
    shortname = "fmp",
    category = "fleet",
    printcolumn(name = "Image", type_ = "string", json_path = ".spec.image"),
    printcolumn(name = "Valid", type_ = "boolean", json_path = ".status.valid")
)]
#[serde(rename_all = "camelCase")]
pub struct MachineProfileSpec {
    /// Machine image.
    pub image: String,
    /// Empty: `FLEET_MACHINE_RUNTIME_CLASS`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_class_name: Option<String>,
    #[serde(default)]
    pub docker: DockerSettings,
    /// Extra environment of the machine container.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// Config files mounted into the machine.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<ProfileFile>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub node_selector: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tolerations: Vec<Toleration>,
    /// Named NetworkPolicy egress presets. Empty: allow all egress. Otherwise a machine may send
    /// traffic only to destinations and ports allowed by at least one preset; DNS stays allowed by
    /// the account namespace. Each preset becomes one egress rule of `<machine>-egress`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub egress: Vec<EgressPreset>,
    /// CLIs the daemon offers (`claude`, `codex`, `pi`, `omp`); empty: all CLIs of the
    /// image.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub clis: Vec<String>,
    /// Tasks one machine runs in parallel; empty: `FLEET_DEFAULT_MAX_CONCURRENT_TASKS`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_concurrent_tasks: Option<u32>,
    /// Automatic workspace cleanup: when a task starts and less than this share (percent, 1–90)
    /// of the workspaces disk is free, idle workspaces are deleted until it is free again. Always
    /// on; empty: `FLEET_DEFAULT_MIN_FREE_DISK_PERCENT` (33).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_free_disk_percent: Option<u32>,
    /// Automatic Docker prune at that cleanup: containers, images, build cache and networks not
    /// used for this many days are removed first (0 = off, up to 365); empty:
    /// `FLEET_DEFAULT_DOCKER_PRUNE_UNUSED_DAYS` (5).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub docker_prune_unused_days: Option<u32>,
    /// CPU/memory of the machine pod; empty fields: `FLEET_DEFAULT_MACHINE_{CPU,MEMORY}_*`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resources: Option<MachineResources>,
    /// Volume sizes; empty fields: `FLEET_STORAGE_*_SIZE`. Volumes grow when the size is raised
    /// (if the storage class allows expansion) and are never shrunk.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub storage: Option<MachineStorage>,
    /// One line shown in the portal's profile list and machine form.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// Reserved (all profiles are available to every account).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sharing: Option<ProfileSharing>,
}

/// One named egress preset: a NetworkPolicy egress rule allowing `to` on `ports`.
/// Empty `to` means any destination; empty `ports` means any port.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EgressPreset {
    /// Unique name within the profile, shown in the portal and used in validation messages.
    pub name: String,
    /// Destinations; empty: any destination.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub to: Vec<EgressPeer>,
    /// Ports; empty: any port.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ports: Vec<EgressPort>,
}

/// Destination of an egress preset: one `ipBlock` or a `namespaceSelector`/`podSelector` pair.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EgressPeer {
    /// CIDR (and optional exceptions); cannot be combined with selectors.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ip_block: Option<EgressIpBlock>,
    /// Label selector of namespaces; empty map selects every namespace.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub namespace_selector: Option<BTreeMap<String, String>>,
    /// Label selector of pods; without a `namespaceSelector` it selects pods in the machine's
    /// own namespace. Empty map selects every pod in the selected namespaces.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pod_selector: Option<BTreeMap<String, String>>,
}

/// CIDR of an egress peer, e.g. `140.82.112.0/20` or `2001:db8::/32`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EgressIpBlock {
    pub cidr: String,
    /// CIDRs excluded from `cidr`; each must be inside it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub except: Vec<String>,
}

/// Protocol and optional port of an egress preset; no port means every port of the protocol.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct EgressPort {
    #[serde(default)]
    pub protocol: EgressProtocol,
    /// Port number (1 to 65535); empty: every port of the protocol.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "UPPERCASE")]
pub enum EgressProtocol {
    #[default]
    Tcp,
    Udp,
    Sctp,
}

impl EgressProtocol {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Tcp => "TCP",
            Self::Udp => "UDP",
            Self::Sctp => "SCTP",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct DockerSettings {
    /// Rootful `dockerd` inside the VM; needs a Kata runtime class.
    #[serde(default = "yes")]
    pub enabled: bool,
}

impl Default for DockerSettings {
    fn default() -> Self {
        Self { enabled: true }
    }
}

fn yes() -> bool {
    true
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ProfileFile {
    pub config_map_ref: LocalRef,
    /// Absolute path in the machine, e.g. `/home/agent/.pi/agent/models.json`.
    pub path: String,
    /// Key in the ConfigMap; empty: the file name of `path`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Toleration {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operator: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effect: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub toleration_seconds: Option<i64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ProfileSharing {
    #[serde(default)]
    pub all_accounts: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct MachineProfileStatus {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub valid: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// Environment variable names the machine runtime sets itself; a profile must not override them
/// (in particular `MULTICA_TOKEN` from the key Secret, which container `env` would override over
/// `envFrom`).
pub fn reserved_env(name: &str) -> bool {
    [
        "MULTICA_",
        "FLEET_",
        "ENV_PROFILE_NEXT_",
        "AGENT_SANDBOX_",
        "COLD_RESUME_",
        "HANDOFF_",
    ]
    .iter()
    .any(|p| name.starts_with(p))
        || [
            "HOME",
            "PATH",
            "PWD",
            "OLDPWD",
            "SHLVL",
            "USER",
            "DIND_MODE",
            "AGENT_PROFILES_DIR",
            "LD_PRELOAD",
            "LD_AUDIT",
            "_",
        ]
        .contains(&name)
}

/// Kubernetes container env name (`[-._a-zA-Z][-._a-zA-Z0-9]*`), bounded for sanity.
pub fn valid_env_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    (1..=128).contains(&name.len())
        && bytes
            .next()
            .is_some_and(|b| b.is_ascii_alphabetic() || matches!(b, b'_' | b'.' | b'-'))
        && bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

fn valid_mount_path(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= 1024
        && !path.contains('\0')
        && path.starts_with('/')
        && path != "/"
        && !path.ends_with('/')
        && path[1..]
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
}

fn valid_config_map_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 253
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

/// Checks a profile before machines use it (profiles are admin-written, so only consistency).
pub fn validate(profile: &MachineProfileSpec, cfg: &crate::Config) -> Result<(), String> {
    if profile.image.trim().is_empty() {
        return Err("image is empty".into());
    }
    validate_egress(&profile.egress)?;
    for (name, value) in &profile.env {
        if !valid_env_name(name) {
            return Err(format!(
                "env.{name}: not a valid environment variable name (letters, digits, _ . -)"
            ));
        }
        if reserved_env(name) {
            return Err(format!("env.{name}: reserved by the machine runtime"));
        }
        if value.contains('\0') {
            return Err(format!("env.{name}: NUL is not allowed"));
        }
    }
    let mut mounts = std::collections::BTreeSet::new();
    for (i, file) in profile.files.iter().enumerate() {
        if file.config_map_ref.name.trim().is_empty() {
            return Err(format!("files[{i}].configMapRef.name is empty"));
        }
        if !valid_mount_path(&file.path) {
            return Err(format!(
                "files[{i}].path: {:?} is not an absolute normalized mount path",
                file.path
            ));
        }
        let default_key = file.path.rsplit('/').next().unwrap_or_default();
        let key = file.key.as_deref().unwrap_or(default_key);
        if !valid_config_map_key(key) {
            return Err(format!(
                "files[{i}].key: {key:?} is not a ConfigMap key (letters, digits, _ . -)"
            ));
        }
        if !mounts.insert(file.path.as_str()) {
            return Err(format!("files[{i}].path: {:?} is mounted twice", file.path));
        }
    }
    for c in &profile.clis {
        if !crate::KNOWN_CLIS.contains(&c.as_str()) {
            return Err(format!(
                "clis: unknown CLI {c:?} (known: {})",
                crate::KNOWN_CLIS.join(", ")
            ));
        }
    }
    if let Some(n) = profile.max_concurrent_tasks
        && !(1..=64).contains(&n)
    {
        return Err("maxConcurrentTasks: 1 to 64".into());
    }
    if let Some(n) = profile.min_free_disk_percent
        && !MIN_FREE_DISK_PERCENT.contains(&n)
    {
        return Err("minFreeDiskPercent: 1 to 90".into());
    }
    if let Some(n) = profile.docker_prune_unused_days
        && !DOCKER_PRUNE_UNUSED_DAYS.contains(&n)
    {
        return Err("dockerPruneUnusedDays: 0 (off) to 365".into());
    }
    let r = profile.resources.clone().unwrap_or_default();
    for (field, value, max) in [
        ("resources.cpuRequest", &r.cpu_request, None),
        (
            "resources.cpuLimit",
            &r.cpu_limit,
            Some(&cfg.max_machine_cpu_limit),
        ),
        ("resources.memoryRequest", &r.memory_request, None),
        (
            "resources.memoryLimit",
            &r.memory_limit,
            Some(&cfg.max_machine_memory_limit),
        ),
    ] {
        check_quantity(field, value, max)?;
    }
    // Requests must fit under the effective limits (profile value or installation default),
    // otherwise Kubernetes rejects the pod while the controller keeps the profile applied.
    let eff = effective(profile, cfg);
    for (what, request, limit) in [
        ("cpu", &eff.cpu_request, &eff.cpu_limit),
        ("memory", &eff.memory_request, &eff.memory_limit),
    ] {
        if let (Some(req), Some(lim)) = (
            crate::config::parse_quantity(request),
            crate::config::parse_quantity(limit),
        ) && req > lim
        {
            return Err(format!(
                "resources.{what}Request {request} is above resources.{what}Limit {limit}"
            ));
        }
    }
    let st = profile.storage.clone().unwrap_or_default();
    for (field, value, max) in [
        ("storage.home", &st.home, None),
        ("storage.data", &st.data, Some(&cfg.max_storage_data_size)),
        ("storage.docker", &st.docker, None),
    ] {
        check_quantity(field, value, max)?;
    }
    let class = runtime_class(profile, cfg);
    if profile.docker.enabled && !cfg.machine_kata_runtime_classes.contains(&class) {
        return Err(format!(
            "Docker needs a Kata runtime class ({}), not {class:?}",
            cfg.machine_kata_runtime_classes.join(", ")
        ));
    }
    if st.data_volume_mode == Some(crate::machine::DataVolumeMode::Block)
        && !cfg.machine_kata_runtime_classes.contains(&class)
    {
        return Err(format!(
            "storage.dataVolumeMode Block needs a Kata runtime class ({}), not {class:?}",
            cfg.machine_kata_runtime_classes.join(", ")
        ));
    }
    Ok(())
}

/// Checks the egress presets before the controller turns them into a NetworkPolicy: unique names,
/// valid peers/CIDRs and ports, and CIDRs Kubernetes accepts.
pub fn validate_egress(presets: &[EgressPreset]) -> Result<(), String> {
    let mut names = std::collections::BTreeSet::new();
    for (i, preset) in presets.iter().enumerate() {
        let at = if preset.name.trim().is_empty() {
            format!("egress[{i}]")
        } else {
            format!("egress[{i}] ({})", preset.name)
        };
        if preset.name.trim().is_empty() {
            return Err(format!("{at}.name is empty"));
        }
        if !names.insert(preset.name.trim()) {
            return Err(format!("{at}: duplicate preset name {:?}", preset.name));
        }
        for (j, peer) in preset.to.iter().enumerate() {
            validate_egress_peer(peer, &format!("{at}.to[{j}]"))?;
        }
        for (j, port) in preset.ports.iter().enumerate() {
            if port.port == Some(0) {
                return Err(format!("{at}.ports[{j}]: port must be between 1 and 65535"));
            }
        }
    }
    Ok(())
}

fn validate_egress_peer(peer: &EgressPeer, at: &str) -> Result<(), String> {
    match (&peer.ip_block, &peer.namespace_selector, &peer.pod_selector) {
        (Some(_), Some(_), _) | (Some(_), _, Some(_)) => {
            Err(format!("{at}: ipBlock cannot be combined with selectors"))
        }
        (None, None, None) => Err(format!(
            "{at}: needs ipBlock, namespaceSelector or podSelector"
        )),
        (Some(block), None, None) => {
            let Some(outer) = parse_cidr(&block.cidr) else {
                return Err(format!(
                    "{at}.ipBlock.cidr: {:?} is not a CIDR like 192.0.2.0/24 or 2001:db8::/32",
                    block.cidr
                ));
            };
            for (k, except) in block.except.iter().enumerate() {
                let Some(inner) = parse_cidr(except) else {
                    return Err(format!(
                        "{at}.ipBlock.except[{k}]: {except:?} is not a CIDR like 192.0.2.0/24 or 2001:db8::/32"
                    ));
                };
                if !cidr_contains(outer, inner) {
                    return Err(format!(
                        "{at}.ipBlock.except[{k}]: {except:?} is not inside {}",
                        block.cidr
                    ));
                }
            }
            Ok(())
        }
        (None, ns, pod) => {
            if ns
                .as_ref()
                .is_some_and(|m| m.iter().any(|(k, _)| k.trim().is_empty()))
                || pod
                    .as_ref()
                    .is_some_and(|m| m.iter().any(|(k, _)| k.trim().is_empty()))
            {
                return Err(format!("{at}: selector label keys cannot be empty"));
            }
            Ok(())
        }
    }
}

#[derive(Clone, Copy)]
struct Cidr {
    v4: bool,
    addr: u128,
    prefix: u8,
}

fn parse_cidr(s: &str) -> Option<Cidr> {
    let (addr, prefix) = s.split_once('/')?;
    if prefix.is_empty() || !prefix.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let prefix: u8 = prefix.parse().ok()?;
    match addr.parse::<std::net::IpAddr>().ok()? {
        std::net::IpAddr::V4(ip) if prefix <= 32 => Some(Cidr {
            v4: true,
            addr: u32::from(ip) as u128,
            prefix,
        }),
        std::net::IpAddr::V6(ip) if prefix <= 128 => Some(Cidr {
            v4: false,
            addr: u128::from(ip),
            prefix,
        }),
        _ => None,
    }
}

fn cidr_contains(outer: Cidr, inner: Cidr) -> bool {
    if outer.v4 != inner.v4 || outer.prefix > inner.prefix {
        return false;
    }
    let bits = if outer.v4 { 32 } else { 128 };
    let mask = if outer.prefix == 0 {
        0
    } else {
        u128::MAX << (bits - u32::from(outer.prefix))
    };
    (outer.addr & mask) == (inner.addr & mask)
}

fn check_quantity(field: &str, value: &Option<String>, max: Option<&String>) -> Result<(), String> {
    let Some(v) = value else { return Ok(()) };
    let Some(n) = crate::config::parse_quantity(v) else {
        return Err(format!(
            "{field}: {v:?} is not a quantity like 4, 500m, 16Gi"
        ));
    };
    if let Some(max) = max
        && crate::config::parse_quantity(max).is_some_and(|m| n > m)
    {
        return Err(format!(
            "{field}: {v} is above the installation maximum {max}"
        ));
    }
    Ok(())
}

/// Allowed values of `minFreeDiskPercent` / `FLEET_DEFAULT_MIN_FREE_DISK_PERCENT`.
pub const MIN_FREE_DISK_PERCENT: std::ops::RangeInclusive<u32> = 1..=90;
/// Allowed values of `dockerPruneUnusedDays` / `FLEET_DEFAULT_DOCKER_PRUNE_UNUSED_DAYS` (0 = off).
pub const DOCKER_PRUNE_UNUSED_DAYS: std::ops::RangeInclusive<u32> = 0..=365;

/// Effective settings of a profile's machines (profile value or installation default).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Effective {
    pub clis: Vec<String>,
    pub max_concurrent_tasks: u32,
    pub min_free_disk_percent: u32,
    pub docker_prune_unused_days: u32,
    pub cpu_request: String,
    pub cpu_limit: String,
    pub memory_request: String,
    pub memory_limit: String,
    pub home_size: String,
    pub data_size: String,
    pub docker_size: String,
    /// Mode of a new data volume: the profile's `storage.dataVolumeMode`, else
    /// `FLEET_DATA_VOLUME_MODE` — the installation default applies to Kata runtime classes only
    /// (the guest mounts the block device; other runtimes keep `Filesystem`).
    pub data_volume_mode: crate::machine::DataVolumeMode,
}

impl Effective {
    /// Size of the one PVC in `FLEET_STORAGE_LAYOUT=single`: the home, data and (while Docker is
    /// enabled) docker sizes added up, so existing profile and installation size settings keep
    /// describing the same total capacity.
    pub fn single_disk_size(&self, docker: bool) -> String {
        let mut parts = vec![self.home_size.as_str(), self.data_size.as_str()];
        if docker {
            parts.push(self.docker_size.as_str());
        }
        crate::config::sum_quantities(parts)
    }

    /// Size of the `data` PVC in `layout`: `data` (split), data + docker while Docker is enabled
    /// (home-data, Docker data on that volume), or the whole [`Self::single_disk_size`] (single).
    pub fn data_pvc_size(&self, layout: crate::config::StorageLayout, docker: bool) -> String {
        use crate::config::StorageLayout::*;
        match layout {
            Split => self.data_size.clone(),
            HomeData if docker => {
                crate::config::sum_quantities([self.data_size.as_str(), self.docker_size.as_str()])
            }
            HomeData => self.data_size.clone(),
            Single => self.single_disk_size(docker),
        }
    }
}

pub fn effective(profile: &MachineProfileSpec, cfg: &crate::Config) -> Effective {
    let r = profile.resources.clone().unwrap_or_default();
    let s = profile.storage.clone().unwrap_or_default();
    let or = |v: Option<String>, d: &String| v.unwrap_or_else(|| d.clone());
    Effective {
        clis: profile.clis.clone(),
        max_concurrent_tasks: profile
            .max_concurrent_tasks
            .unwrap_or(cfg.default_max_concurrent_tasks),
        min_free_disk_percent: profile
            .min_free_disk_percent
            .unwrap_or(cfg.default_min_free_disk_percent),
        docker_prune_unused_days: profile
            .docker_prune_unused_days
            .unwrap_or(cfg.default_docker_prune_unused_days),
        cpu_request: or(r.cpu_request, &cfg.default_machine_cpu_request),
        cpu_limit: or(r.cpu_limit, &cfg.default_machine_cpu_limit),
        memory_request: or(r.memory_request, &cfg.default_machine_memory_request),
        memory_limit: or(r.memory_limit, &cfg.default_machine_memory_limit),
        home_size: or(s.home, &cfg.storage_home_size),
        data_size: or(s.data, &cfg.storage_data_size),
        docker_size: or(s.docker, &cfg.storage_docker_size),
        data_volume_mode: s.data_volume_mode.unwrap_or_else(|| {
            if cfg
                .machine_kata_runtime_classes
                .contains(&runtime_class(profile, cfg))
            {
                cfg.data_volume_mode
            } else {
                crate::machine::DataVolumeMode::Filesystem
            }
        }),
    }
}

/// Runtime class of a profile's machines (profile value or `FLEET_MACHINE_RUNTIME_CLASS`).
pub fn runtime_class(profile: &MachineProfileSpec, cfg: &crate::Config) -> String {
    profile
        .runtime_class_name
        .clone()
        .unwrap_or_else(|| cfg.machine_runtime_class.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn preset(yaml: &str) -> EgressPreset {
        serde_yaml::from_str(yaml).unwrap()
    }

    #[test]
    fn egress_presets_accept_ips_selectors_and_ports() {
        let presets = vec![
            preset("name: multica\nto: [{ipBlock: {cidr: 10.20.0.0/16}}]\nports: [{port: 8080}]"),
            preset(
                "name: internet\nto: [{ipBlock: {cidr: 0.0.0.0/0, except: [10.0.0.0/8, 192.168.0.0/16]}}]\nports: [{protocol: TCP, port: 443}, {protocol: UDP}]",
            ),
            preset(
                "name: cache\nto: [{namespaceSelector: {kubernetes.io/metadata.name: fleet-system}, podSelector: {app: cache}}]",
            ),
            preset("name: local\nto: [{podSelector: {app: redis}}]\nports: [{protocol: SCTP}]"),
            preset("name: ipv6\nto: [{ipBlock: {cidr: 2001:db8::/32, except: [2001:db8:1::/48]}}]"),
        ];
        assert_eq!(validate_egress(&presets), Ok(()));
        let p = preset("name: dns\nports: [{port: 53}]");
        assert_eq!(p.ports[0].protocol, EgressProtocol::Tcp);
        assert_eq!(p.ports[0].port, Some(53));
    }

    #[test]
    fn egress_presets_reject_broken_rules() {
        let err = |yaml: &str| validate_egress(&[preset(yaml)]).unwrap_err();
        assert!(err("name: ' '").contains("name is empty"));
        assert!(err("name: p\nto: [{}]").contains("needs ipBlock"));
        assert!(
            err("name: p\nto: [{ipBlock: {cidr: 10.0.0.0/8}, podSelector: {a: b}}]")
                .contains("cannot be combined")
        );
        assert!(err("name: p\nto: [{ipBlock: {cidr: 10.0.0.1/33}}]").contains("not a CIDR"));
        assert!(err("name: p\nto: [{ipBlock: {cidr: 2001:db8::/129}}]").contains("not a CIDR"));
        assert!(err("name: p\nto: [{ipBlock: {cidr: example.com/24}}]").contains("not a CIDR"));
        assert!(
            err("name: p\nto: [{ipBlock: {cidr: 10.0.0.0/8, except: [11.0.0.0/8]}}]")
                .contains("not inside")
        );
        assert!(
            err("name: p\nto: [{ipBlock: {cidr: 10.0.0.0/8, except: [2001:db8::/32]}}]")
                .contains("not inside")
        );
        assert!(err("name: p\nports: [{port: 0}]").contains("between 1 and 65535"));
        assert!(err("name: p\nto: [{podSelector: {'': x}}]").contains("cannot be empty"));
        let dup = [preset("name: git"), preset("name: ' git '")];
        assert!(
            validate_egress(&dup)
                .unwrap_err()
                .contains("duplicate preset name")
        );
    }

    #[test]
    fn validates_env_and_profile_files() {
        let cfg = crate::Config::from_vars([("FLEET_MULTICA_SERVER_URL", "http://m")]).unwrap();
        let p = |yaml: &str| -> MachineProfileSpec { serde_yaml::from_str(yaml).unwrap() };
        assert!(validate(&p("image: i\nenv: {A: b}"), &cfg).is_ok());
        assert!(validate(&p("image: i\nenv: {MULTICA_TOKEN: x}"), &cfg).is_err());
        assert!(validate(&p("image: i\nenv: {FLEET_X: x}"), &cfg).is_err());
        assert!(validate(&p("image: i\nenv: {DIND_MODE: x}"), &cfg).is_err());
        assert!(validate(&p("image: i\nenv: {'bad name': x}"), &cfg).is_err());
        assert!(validate(&p("image: i\nminFreeDiskPercent: 40"), &cfg).is_ok());
        assert!(validate(&p("image: i\nminFreeDiskPercent: 0"), &cfg).is_err());
        assert!(validate(&p("image: i\nminFreeDiskPercent: 91"), &cfg).is_err());
        assert_eq!(effective(&p("image: i"), &cfg).min_free_disk_percent, 33);
        assert_eq!(
            effective(&p("image: i\nminFreeDiskPercent: 40"), &cfg).min_free_disk_percent,
            40
        );
        assert!(validate(&p("image: i\ndockerPruneUnusedDays: 0"), &cfg).is_ok());
        assert!(validate(&p("image: i\ndockerPruneUnusedDays: 400"), &cfg).is_err());
        assert_eq!(effective(&p("image: i"), &cfg).docker_prune_unused_days, 5);
        assert_eq!(
            effective(&p("image: i\ndockerPruneUnusedDays: 14"), &cfg).docker_prune_unused_days,
            14
        );
        let mut nul = p("image: i");
        nul.env.insert("X".into(), "a\0b".into());
        assert!(validate(&nul, &cfg).is_err());
        let ok = "image: i\nfiles:\n  - {configMapRef: {name: cm}, path: /home/agent/.pi/agent/models.json}\n";
        assert!(validate(&p(ok), &cfg).is_ok());
        for bad in [
            "image: i\nfiles:\n  - {configMapRef: {name: cm}, path: relative.json}\n",
            "image: i\nfiles:\n  - {configMapRef: {name: cm}, path: /a/../b}\n",
            "image: i\nfiles:\n  - {configMapRef: {name: cm}, path: /a/./b}\n",
            "image: i\nfiles:\n  - {configMapRef: {name: ''}, path: /a}\n",
            "image: i\nfiles:\n  - {configMapRef: {name: cm}, path: /a, key: bad/key}\n",
            "image: i\nfiles:\n  - {configMapRef: {name: cm}, path: /a}\n  - {configMapRef: {name: cm2}, path: /a}\n",
        ] {
            assert!(validate(&p(bad), &cfg).is_err(), "{bad}");
        }
    }
}
