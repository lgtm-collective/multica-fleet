//! Installation config from `FLEET_*` environment variables tested by the chart and controller.
//! Unset variables use the plan's defaults; only `FLEET_MULTICA_SERVER_URL` is required.

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::time::Duration;

/// Default machine image: the `main` tag CI publishes for this repository (see `.github/workflows/ci.yml`).
pub const DEFAULT_MACHINE_IMAGE: &str = "ghcr.io/lgtm-collective/multica-fleet-machine:main";

/// Default application name shown to users in the portal (`FLEET_APP_NAME`).
pub const DEFAULT_APP_NAME: &str = "multica-fleet";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReclaimPolicy {
    Retain,
    Delete,
}

/// Machine storage layout (`FLEET_STORAGE_LAYOUT`): `split` (default) gives a machine separate
/// `home`, `data` and `docker` PVCs; `home-data` gives it `home` and `data` PVCs with Docker data
/// on `data`; `single` puts home, data and Docker data on one PVC.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StorageLayout {
    #[default]
    Split,
    HomeData,
    Single,
}

impl StorageLayout {
    pub const ALL: [StorageLayout; 3] = [Self::Split, Self::HomeData, Self::Single];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Split => "split",
            Self::HomeData => "home-data",
            Self::Single => "single",
        }
    }

    /// Docker data on its own `docker` block PVC (`split`); otherwise it is `/data/docker`.
    pub fn docker_disk(self) -> bool {
        self == Self::Split
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|l| l.as_str() == s)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Config {
    /// Application name shown to users in the portal (page titles, brand, messages). Display
    /// only: resource names, labels, field managers and paths keep `multica-fleet`.
    pub app_name: String,
    /// Namespace of the installation (portal/controller, Account key Secrets, OIDC client secrets,
    /// declarative profiles/MCP servers/shared providers/skill sets). `FLEET_SYSTEM_NAMESPACE`;
    /// default `fleet-system` (the chart sets it to the release namespace).
    pub system_namespace: String,
    // Multica and login
    pub multica_server_url: String,
    pub multica_app_url: Option<String>,
    pub portal_oidc_providers_file: Option<String>,
    pub portal_require_email_match: bool,
    /// File with ≥32 random bytes; fleet-agent tokens are derived from it (controller + portal).
    pub agent_key_file: Option<String>,
    /// Public base URL of the portal (redirect URIs, `Secure` cookies), e.g. `https://fleet.example`.
    pub portal_url: Option<String>,
    pub portal_listen: String,
    /// Listen address of the portal's `/metrics` (`FLEET_PORTAL_METRICS_LISTEN`); empty turns
    /// it off. A port of its own, so the public ingress never serves the metrics.
    pub portal_metrics_listen: String,
    /// File with ≥64 random bytes; encrypts and signs the session cookie.
    pub portal_session_key_file: Option<String>,
    pub portal_session_ttl: Duration,
    /// Lines shown in the machine Logs tab (`FLEET_PORTAL_MACHINE_LOG_LINES`); the download
    /// still returns the full pod log.
    pub portal_machine_log_lines: u32,
    /// Directory for the audit log (daily JSONL files); unset = log output only.
    pub portal_audit_dir: Option<String>,
    /// Maximum size of one audit JSONL segment before rotating within a day.
    pub portal_audit_max_file_size: u64,
    /// Maximum total size of all audit JSONL files; oldest files are pruned first (`0` = no cap).
    pub portal_audit_max_total_size: u64,
    /// Directory with the users' skill sets (`<dir>/<account>/<set>/<skill>.md`); a mounted volume.
    pub portal_skills_dir: String,
    /// Endpoints the portal asks for subscription plan limits (`off` disables one).
    pub portal_claude_limits_url: String,
    pub portal_opencode_go_url: String,
    /// `{domain}` = the login's GitHub domain (`github.com` or a GHE.com enterprise).
    pub portal_copilot_usage_url: String,
    /// Fallback for Claude plan limits: a 1-token Messages API request whose
    /// `anthropic-ratelimit-unified-*` response headers carry the windows (`off` disables it).
    pub portal_claude_probe_url: String,
    pub portal_claude_probe_model: String,
    // Machines
    pub machine_image: String,
    pub machine_runtime_class: String,
    pub machine_kata_runtime_classes: Vec<String>,
    pub default_max_machines_per_user: u32,
    /// `FLEET_QUOTA_MACHINE_COUNT` (true): the account quota caps `count/statefulsets.apps` at the
    /// account's maximum of machines. Off, only the portal enforces the machine count, so an account
    /// at its limit does not keep the quota at 100 % (`KubeQuotaFullyUsed`).
    pub quota_machine_count: bool,
    pub default_max_concurrent_tasks: u32,
    /// Free share of the workspaces disk (percent, 1–90) below which a machine's fleet-agent
    /// deletes idle workspaces when a task starts (`FLEET_DEFAULT_MIN_FREE_DISK_PERCENT`, 33).
    pub default_min_free_disk_percent: u32,
    /// At that cleanup, Docker data unused for this many days is removed first (0 = off, up to 365;
    /// `FLEET_DEFAULT_DOCKER_PRUNE_UNUSED_DAYS`, 5).
    pub default_docker_prune_unused_days: u32,
    pub default_machine_cpu_request: String,
    pub default_machine_cpu_limit: String,
    pub default_machine_memory_request: String,
    pub default_machine_memory_limit: String,
    /// Highest CPU / memory limit and data volume size a user may pick in the portal; the account
    /// quota caps `limits.cpu` / `limits.memory` at max machines × these.
    pub max_machine_cpu_limit: String,
    pub max_machine_memory_limit: String,
    pub max_storage_data_size: String,
    pub machine_start_timeout: Duration,
    pub machine_update_wait: Duration,
    pub machine_drain_timeout: Duration,
    pub machine_max_parallel_updates: u32,
    // Storage
    pub storage_class: Option<String>,
    pub docker_storage_class: Option<String>,
    /// `FLEET_DATA_STORAGE_CLASS`: class of the data volume; unset = `storage_class`.
    pub data_storage_class: Option<String>,
    /// `FLEET_DATA_VOLUME_MODE` (`Filesystem` | `Block`): default mode of new data volumes.
    pub data_volume_mode: crate::machine::DataVolumeMode,
    pub storage_home_size: String,
    pub storage_data_size: String,
    pub storage_docker_size: String,
    /// `FLEET_STORAGE_LAYOUT` (`split` | `single`): separate `home`/`data`/`docker` PVCs, or one
    /// `<machine>-data` PVC holding all three (size = the sum of the three sizes; see README).
    pub storage_layout: StorageLayout,
    pub storage_reclaim_policy: ReclaimPolicy,
    // Terminal and logins
    pub shell_users: bool,
    pub shell_admins: bool,
    pub shell_idle_timeout: Duration,
    pub login_commands: Vec<String>,
    // Retention
    pub retention_task_dirs_completed: Duration,
    pub retention_task_dirs_artifacts: Duration,
    pub retention_task_dirs_idle_chat: Duration,
    pub retention_audit_log: Duration,
    /// How long volumes kept with `FLEET_STORAGE_RECLAIM_POLICY=Retain` survive a deleted machine
    /// before the controller deletes their PVCs; `0` = keep them forever (and never sweep).
    pub retention_volumes: Duration,
    // Session handoff across agents and machines (HOME-44 follow-up)
    /// Installation-wide handoff mode (`rwx`, `rwo`, `local`, `off`). Fixed for the deployment:
    /// changing it is not a migration and needs a fresh deployment/restore from backup.
    pub handoff_mode: crate::HandoffMode,
    /// StorageClass for the per-account ReadWriteMany handoff volume. Empty = cluster default.
    pub handoff_storage_class: Option<String>,
    /// StorageClass for the ReadWriteOnce handoff volume of mode `rwo`. Empty =
    /// `FLEET_STORAGE_CLASS` (the class of the machines' own volumes).
    pub handoff_rwo_storage_class: Option<String>,
    /// Size of the per-account handoff PVC.
    pub handoff_size: String,
    /// How long shared handoff run records, bundles and transcripts are kept.
    pub handoff_retention: Duration,
    /// Maximum number of runs kept per workspace/issue in the shared ledger.
    pub handoff_max_runs: u32,
    /// Default maximum source context (tokens) that can continue directly in another CLI.
    pub handoff_direct_max_tokens: u64,
    /// Extra labels/annotations on each account's handoff PVC (e.g. backup selectors).
    pub handoff_pvc_labels: BTreeMap<String, String>,
    pub handoff_pvc_annotations: BTreeMap<String, String>,
    // Controller
    /// Address of the controller's health and metrics server (`/healthz`, `/readyz`, `/metrics`).
    pub controller_listen: String,
    /// ClusterRole with the controller's Secret permissions (`FLEET_CONTROLLER_SECRETS_CLUSTERROLE`;
    /// chart: `<release>-controller-secrets`). The controller has no cluster-wide Secret access and
    /// binds this role to its own ServiceAccount (`FLEET_CONTROLLER_SERVICE_ACCOUNT`, in the system
    /// namespace) in each account namespace. Unset: no RoleBinding (Secret access granted otherwise).
    pub controller_secrets_cluster_role: Option<String>,
    pub controller_service_account: Option<String>,
    // Backups
    /// Backup hooks on machine volumes (`FLEET_BACKUP_*`); off by default.
    pub backup: crate::backup::BackupConfig,
    /// Extra labels/annotations on every account namespace (`fleet-<account>`), e.g.
    /// `volsync.backube/privileged-movers: "true"`. The controller's own labels win.
    pub account_namespace_labels: BTreeMap<String, String>,
    pub account_namespace_annotations: BTreeMap<String, String>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum ConfigError {
    Missing(&'static str),
    Invalid {
        var: &'static str,
        value: String,
        expected: &'static str,
    },
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing(var) => write!(f, "{var} is required"),
            Self::Invalid {
                var,
                value,
                expected,
            } => {
                write!(f, "{var}={value:?} is invalid, expected {expected}")
            }
        }
    }
}

impl std::error::Error for ConfigError {}

impl Config {
    /// Reads `FLEET_AGENT_KEY_FILE` (required by controller and portal).
    pub fn read_agent_key(&self) -> Result<Vec<u8>, String> {
        let path = self
            .agent_key_file
            .as_deref()
            .ok_or("FLEET_AGENT_KEY_FILE is required")?;
        let key = std::fs::read(path).map_err(|e| format!("FLEET_AGENT_KEY_FILE: {path}: {e}"))?;
        if key.len() < 32 {
            return Err(format!(
                "FLEET_AGENT_KEY_FILE: {path}: need at least 32 bytes, got {}",
                key.len()
            ));
        }
        Ok(key)
    }

    /// Reads the process environment.
    pub fn from_env() -> Result<Self, ConfigError> {
        Self::from_vars(std::env::vars())
    }

    /// Reads `FLEET_*` variables from any source (tests, files).
    pub fn from_vars<I, K, V>(vars: I) -> Result<Self, ConfigError>
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        let vars: HashMap<String, String> = vars
            .into_iter()
            .map(|(k, v)| (k.into(), v.into()))
            .filter(|(k, v)| k.starts_with("FLEET_") && !v.trim().is_empty())
            .collect();
        let r = Reader(&vars);
        let machine_image = r.string("FLEET_MACHINE_IMAGE", DEFAULT_MACHINE_IMAGE);
        let machine_runtime_class = r.string("FLEET_MACHINE_RUNTIME_CLASS", "kata-qemu");
        Ok(Self {
            app_name: r.string("FLEET_APP_NAME", DEFAULT_APP_NAME),
            system_namespace: {
                let var = "FLEET_SYSTEM_NAMESPACE";
                let ns = r.string(var, crate::SYSTEM_NAMESPACE);
                if !valid_namespace(&ns) {
                    return Err(ConfigError::Invalid {
                        var,
                        value: ns,
                        expected: "a Kubernetes namespace name (DNS label) like fleet-system",
                    });
                }
                ns
            },
            multica_server_url: r
                .opt("FLEET_MULTICA_SERVER_URL")
                .map(|u| u.trim_end_matches('/').to_string())
                .ok_or(ConfigError::Missing("FLEET_MULTICA_SERVER_URL"))?,
            multica_app_url: r
                .opt("FLEET_MULTICA_APP_URL")
                .map(|u| u.trim_end_matches('/').to_string()),
            portal_oidc_providers_file: r.opt("FLEET_PORTAL_OIDC_PROVIDERS_FILE"),
            portal_require_email_match: r.bool("FLEET_PORTAL_REQUIRE_EMAIL_MATCH", true)?,
            agent_key_file: r.opt("FLEET_AGENT_KEY_FILE"),
            portal_url: r
                .opt("FLEET_PORTAL_URL")
                .map(|u| u.trim_end_matches('/').to_string()),
            portal_listen: r.string("FLEET_PORTAL_LISTEN", "0.0.0.0:8080"),
            portal_metrics_listen: r.string("FLEET_PORTAL_METRICS_LISTEN", "0.0.0.0:8082"),
            portal_session_key_file: r.opt("FLEET_PORTAL_SESSION_KEY_FILE"),
            portal_session_ttl: r.duration("FLEET_PORTAL_SESSION_TTL", "8h")?,
            portal_machine_log_lines: {
                let var = "FLEET_PORTAL_MACHINE_LOG_LINES";
                let n = r.u32(var, 500)?;
                if n == 0 {
                    return Err(ConfigError::Invalid {
                        var,
                        value: "0".into(),
                        expected: "a positive integer like 500",
                    });
                }
                n
            },
            portal_audit_dir: r.opt("FLEET_PORTAL_AUDIT_DIR"),
            portal_audit_max_file_size: {
                let var = "FLEET_PORTAL_AUDIT_MAX_FILE_SIZE";
                let n = r.bytes(var, "64Mi")?;
                if n == 0 {
                    return Err(ConfigError::Invalid {
                        var,
                        value: "0".into(),
                        expected: "a positive size like 64Mi",
                    });
                }
                n
            },
            portal_audit_max_total_size: r.bytes("FLEET_PORTAL_AUDIT_MAX_TOTAL_SIZE", "512Mi")?,
            portal_skills_dir: r.string("FLEET_PORTAL_SKILLS_DIR", "/var/lib/multica-fleet/skills"),
            portal_claude_limits_url: r.string(
                "FLEET_PORTAL_CLAUDE_LIMITS_URL",
                "https://api.anthropic.com/api/oauth/usage",
            ),
            portal_opencode_go_url: r.string(
                "FLEET_PORTAL_OPENCODE_GO_URL",
                "https://opencode.ai/zen/go/v1/usage",
            ),
            portal_copilot_usage_url: r.string(
                "FLEET_PORTAL_COPILOT_USAGE_URL",
                "https://api.{domain}/copilot_internal/user",
            ),
            portal_claude_probe_url: r.string(
                "FLEET_PORTAL_CLAUDE_PROBE_URL",
                "https://api.anthropic.com/v1/messages",
            ),
            portal_claude_probe_model: r
                .string("FLEET_PORTAL_CLAUDE_PROBE_MODEL", "claude-haiku-5-5"),
            machine_image,
            machine_kata_runtime_classes: r.list(
                "FLEET_MACHINE_KATA_RUNTIME_CLASSES",
                &[machine_runtime_class.as_str()],
            ),
            machine_runtime_class,
            default_max_machines_per_user: r.u32("FLEET_DEFAULT_MAX_MACHINES_PER_USER", 3)?,
            quota_machine_count: r.bool("FLEET_QUOTA_MACHINE_COUNT", true)?,
            default_max_concurrent_tasks: r.u32("FLEET_DEFAULT_MAX_CONCURRENT_TASKS", 4)?,
            default_min_free_disk_percent: {
                let var = "FLEET_DEFAULT_MIN_FREE_DISK_PERCENT";
                let n = r.u32(var, 33)?;
                if !crate::profile::MIN_FREE_DISK_PERCENT.contains(&n) {
                    return Err(ConfigError::Invalid {
                        var,
                        value: n.to_string(),
                        expected: "a percentage from 1 to 90",
                    });
                }
                n
            },
            default_docker_prune_unused_days: {
                let var = "FLEET_DEFAULT_DOCKER_PRUNE_UNUSED_DAYS";
                let n = r.u32(var, 5)?;
                if !crate::profile::DOCKER_PRUNE_UNUSED_DAYS.contains(&n) {
                    return Err(ConfigError::Invalid {
                        var,
                        value: n.to_string(),
                        expected: "a number of days from 0 (off) to 365",
                    });
                }
                n
            },
            default_machine_cpu_request: r.string("FLEET_DEFAULT_MACHINE_CPU_REQUEST", "1"),
            default_machine_cpu_limit: r.string("FLEET_DEFAULT_MACHINE_CPU_LIMIT", "8"),
            default_machine_memory_request: r.string("FLEET_DEFAULT_MACHINE_MEMORY_REQUEST", "4Gi"),
            default_machine_memory_limit: r.string("FLEET_DEFAULT_MACHINE_MEMORY_LIMIT", "16Gi"),
            max_machine_cpu_limit: r.quantity("FLEET_MAX_MACHINE_CPU_LIMIT", "16")?,
            max_machine_memory_limit: r.quantity("FLEET_MAX_MACHINE_MEMORY_LIMIT", "64Gi")?,
            max_storage_data_size: r.quantity("FLEET_MAX_STORAGE_DATA_SIZE", "1Ti")?,
            machine_start_timeout: r.duration("FLEET_MACHINE_START_TIMEOUT", "10m")?,
            machine_update_wait: r.duration("FLEET_MACHINE_UPDATE_WAIT", "6h")?,
            machine_drain_timeout: r.duration("FLEET_MACHINE_DRAIN_TIMEOUT", "2h")?,
            machine_max_parallel_updates: r.u32("FLEET_MACHINE_MAX_PARALLEL_UPDATES", 2)?,
            storage_class: r.opt("FLEET_STORAGE_CLASS"),
            docker_storage_class: r.opt("FLEET_DOCKER_STORAGE_CLASS"),
            data_storage_class: r.opt("FLEET_DATA_STORAGE_CLASS"),
            data_volume_mode: {
                let v = r.string("FLEET_DATA_VOLUME_MODE", "Filesystem");
                crate::machine::DataVolumeMode::parse(&v).ok_or(ConfigError::Invalid {
                    var: "FLEET_DATA_VOLUME_MODE",
                    value: v,
                    expected: "Filesystem or Block",
                })?
            },
            storage_home_size: r.string("FLEET_STORAGE_HOME_SIZE", "5Gi"),
            storage_data_size: r.string("FLEET_STORAGE_DATA_SIZE", "100Gi"),
            storage_docker_size: r.string("FLEET_STORAGE_DOCKER_SIZE", "50Gi"),
            storage_layout: {
                let v = r.string("FLEET_STORAGE_LAYOUT", "split");
                StorageLayout::parse(&v).ok_or(ConfigError::Invalid {
                    var: "FLEET_STORAGE_LAYOUT",
                    value: v,
                    expected: "split, home-data or single",
                })?
            },
            storage_reclaim_policy: match r
                .string("FLEET_STORAGE_RECLAIM_POLICY", "Retain")
                .as_str()
            {
                "Retain" => ReclaimPolicy::Retain,
                "Delete" => ReclaimPolicy::Delete,
                other => {
                    return Err(ConfigError::Invalid {
                        var: "FLEET_STORAGE_RECLAIM_POLICY",
                        value: other.into(),
                        expected: "Retain or Delete",
                    });
                }
            },
            shell_users: r.bool("FLEET_SHELL_USERS", false)?,
            shell_admins: r.bool("FLEET_SHELL_ADMINS", true)?,
            shell_idle_timeout: r.duration("FLEET_SHELL_IDLE_TIMEOUT", "30m")?,
            login_commands: r.list(
                "FLEET_LOGIN_COMMANDS",
                &["claude", "codex", "pi", "omp", "gh"],
            ),
            retention_task_dirs_completed: r
                .duration("FLEET_RETENTION_TASK_DIRS_COMPLETED", "14d")?,
            retention_task_dirs_artifacts: r
                .duration("FLEET_RETENTION_TASK_DIRS_ARTIFACTS", "12h")?,
            retention_task_dirs_idle_chat: r
                .duration("FLEET_RETENTION_TASK_DIRS_IDLE_CHAT", "7d")?,
            retention_audit_log: r.duration("FLEET_RETENTION_AUDIT_LOG", "90d")?,
            retention_volumes: r.duration("FLEET_RETENTION_VOLUMES", "14d")?,
            handoff_mode: {
                let v = r.string("FLEET_HANDOFF_MODE", "rwx");
                crate::HandoffMode::parse(&v).ok_or(ConfigError::Invalid {
                    var: "FLEET_HANDOFF_MODE",
                    value: v,
                    expected: "rwx, rwo, local or off",
                })?
            },
            handoff_storage_class: r.opt("FLEET_HANDOFF_STORAGE_CLASS"),
            handoff_rwo_storage_class: r.opt("FLEET_HANDOFF_RWO_STORAGE_CLASS"),
            handoff_size: r.quantity("FLEET_HANDOFF_SIZE", "10Gi")?,
            handoff_retention: r.duration("FLEET_RETENTION_HANDOFF", "14d")?,
            handoff_max_runs: r.u32("FLEET_HANDOFF_MAX_RUNS", 50)?,
            handoff_direct_max_tokens: r.u64("FLEET_HANDOFF_DIRECT_MAX_TOKENS", 150_000)?,
            handoff_pvc_labels: r.string_map("FLEET_HANDOFF_PVC_LABELS")?,
            handoff_pvc_annotations: r.string_map("FLEET_HANDOFF_PVC_ANNOTATIONS")?,
            controller_listen: r.string("FLEET_CONTROLLER_LISTEN", "0.0.0.0:8081"),
            controller_secrets_cluster_role: r.opt("FLEET_CONTROLLER_SECRETS_CLUSTERROLE"),
            controller_service_account: r.opt("FLEET_CONTROLLER_SERVICE_ACCOUNT"),
            backup: r.backup()?,
            account_namespace_labels: r.string_map("FLEET_ACCOUNT_NAMESPACE_LABELS")?,
            account_namespace_annotations: r.string_map("FLEET_ACCOUNT_NAMESPACE_ANNOTATIONS")?,
        })
    }

    /// A user's task-directory retention (`14d`, ...): the installation value (`max`, e.g.
    /// `FLEET_RETENTION_TASK_DIRS_COMPLETED`) is both the default and the upper limit, so a user
    /// value only shortens it and lowering the installation value later wins over a longer user
    /// value. Missing, invalid or zero user values give `max`.
    pub fn clamp_retention(&self, user: Option<&str>, max: Duration) -> Duration {
        user.and_then(parse_duration)
            .filter(|d| !d.is_zero())
            .map_or(max, |d| d.min(max))
    }
}

struct Reader<'a>(&'a HashMap<String, String>);

impl Reader<'_> {
    fn opt(&self, var: &str) -> Option<String> {
        self.0.get(var).map(|v| v.trim().to_string())
    }
    fn string(&self, var: &str, default: &str) -> String {
        self.opt(var).unwrap_or_else(|| default.to_string())
    }
    fn list(&self, var: &str, default: &[&str]) -> Vec<String> {
        match self.opt(var) {
            Some(v) => v
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
                .collect(),
            None => default.iter().map(|s| s.to_string()).collect(),
        }
    }
    fn bool(&self, var: &'static str, default: bool) -> Result<bool, ConfigError> {
        match self.opt(var).map(|v| v.to_ascii_lowercase()) {
            None => Ok(default),
            Some(v) => match v.as_str() {
                "true" | "1" | "yes" | "on" => Ok(true),
                "false" | "0" | "no" | "off" => Ok(false),
                _ => Err(ConfigError::Invalid {
                    var,
                    value: v,
                    expected: "true or false",
                }),
            },
        }
    }
    fn u32(&self, var: &'static str, default: u32) -> Result<u32, ConfigError> {
        match self.opt(var) {
            None => Ok(default),
            Some(v) => v.parse().map_err(|_| ConfigError::Invalid {
                var,
                value: v,
                expected: "a non-negative integer",
            }),
        }
    }
    fn u64(&self, var: &'static str, default: u64) -> Result<u64, ConfigError> {
        match self.opt(var) {
            None => Ok(default),
            Some(v) => v.parse().map_err(|_| ConfigError::Invalid {
                var,
                value: v,
                expected: "a non-negative integer",
            }),
        }
    }
    fn duration(&self, var: &'static str, default: &str) -> Result<Duration, ConfigError> {
        let v = self.string(var, default);
        parse_duration(&v).ok_or(ConfigError::Invalid {
            var,
            value: v,
            expected: "a duration like 30s, 10m, 6h, 14d",
        })
    }
    fn string_map(
        &self,
        var: &'static str,
    ) -> Result<std::collections::BTreeMap<String, String>, ConfigError> {
        match self.opt(var) {
            None => Ok(Default::default()),
            Some(v) => crate::backup::parse_string_map(&v).ok_or(ConfigError::Invalid {
                var,
                value: v,
                expected: "a JSON object of strings or key=value,key2=value2",
            }),
        }
    }
    fn backup(&self) -> Result<crate::backup::BackupConfig, ConfigError> {
        use crate::backup::{BACKUP_VOLUMES, BackupVars, render};
        let volumes = self.list("FLEET_BACKUP_VOLUMES", &[]);
        if let Some(bad) = volumes
            .iter()
            .find(|v| !BACKUP_VOLUMES.contains(&v.as_str()))
        {
            return Err(ConfigError::Invalid {
                var: "FLEET_BACKUP_VOLUMES",
                value: bad.clone(),
                expected: "a list of home, data, docker",
            });
        }
        // `opt` trims, which would also eat the template's indentation of its first line
        let objects = self
            .0
            .get("FLEET_BACKUP_OBJECTS")
            .filter(|t| !t.trim().is_empty())
            .cloned();
        if let Some(t) = &objects
            && let Err(e) = render(t, &BackupVars::sample())
        {
            return Err(ConfigError::Invalid {
                var: "FLEET_BACKUP_OBJECTS",
                value: e,
                expected: "YAML documents with apiVersion, kind and metadata.name",
            });
        }
        let restore_objects = self
            .0
            .get("FLEET_BACKUP_RESTORE_OBJECTS")
            .filter(|t| !t.trim().is_empty())
            .cloned();
        let restore_data_source_ref = self
            .opt("FLEET_BACKUP_RESTORE_DATA_SOURCE_REF")
            .filter(|v| !v.is_empty());
        let check = crate::backup::BackupConfig {
            restore_objects: restore_objects.clone(),
            restore_data_source_ref: restore_data_source_ref.clone(),
            ..Default::default()
        };
        if restore_objects.is_some() {
            if let Err(e) = check.render_restore(&BackupVars::sample()) {
                return Err(ConfigError::Invalid {
                    var: "FLEET_BACKUP_RESTORE_OBJECTS",
                    value: e,
                    expected: "YAML documents with apiVersion, kind and metadata.name",
                });
            }
            if let Err(e) = check.data_source_ref(&BackupVars::sample()) {
                return Err(ConfigError::Invalid {
                    var: "FLEET_BACKUP_RESTORE_DATA_SOURCE_REF",
                    value: e,
                    expected: "a mapping {apiGroup, kind, name}",
                });
            }
        }
        let restore_in_place_objects = self
            .0
            .get("FLEET_BACKUP_RESTORE_IN_PLACE_OBJECTS")
            .filter(|t| !t.trim().is_empty())
            .cloned();
        if let Some(t) = &restore_in_place_objects
            && let Err(e) = render(t, &BackupVars::sample())
        {
            return Err(ConfigError::Invalid {
                var: "FLEET_BACKUP_RESTORE_IN_PLACE_OBJECTS",
                value: e,
                expected: "YAML documents with apiVersion, kind and metadata.name",
            });
        }
        Ok(crate::backup::BackupConfig {
            forget_on_delete: self.bool("FLEET_BACKUP_FORGET_ON_DELETE", false)?,
            forget_image: self
                .opt("FLEET_BACKUP_FORGET_IMAGE")
                .filter(|v| !v.is_empty())
                .unwrap_or_else(|| crate::backup::DEFAULT_FORGET_IMAGE.into()),
            quota_headroom_cpu: self.headroom(
                "FLEET_BACKUP_QUOTA_HEADROOM_CPU",
                crate::backup::DEFAULT_QUOTA_HEADROOM.0,
            )?,
            quota_headroom_memory: self.headroom(
                "FLEET_BACKUP_QUOTA_HEADROOM_MEMORY",
                crate::backup::DEFAULT_QUOTA_HEADROOM.1,
            )?,
            restore_in_place_objects,
            restore_objects,
            restore_data_source_ref,
            volumes,
            labels: self.string_map("FLEET_BACKUP_PVC_LABELS")?,
            annotations: self.string_map("FLEET_BACKUP_PVC_ANNOTATIONS")?,
            exclude_labels: self.string_map("FLEET_BACKUP_EXCLUDE_PVC_LABELS")?,
            exclude_annotations: self.string_map("FLEET_BACKUP_EXCLUDE_PVC_ANNOTATIONS")?,
            objects,
            secret_ref: self
                .opt("FLEET_BACKUP_SECRET_REF")
                .filter(|v| !v.is_empty()),
            repository: self
                .opt("FLEET_BACKUP_REPOSITORY")
                .filter(|v| !v.is_empty()),
            egress: self.backup_egress()?,
            mover_pod_labels: match self.opt("FLEET_BACKUP_MOVER_POD_LABELS") {
                Some(v) if !v.is_empty() => self.string_map("FLEET_BACKUP_MOVER_POD_LABELS")?,
                _ => crate::backup::parse_string_map(crate::backup::DEFAULT_MOVER_POD_LABELS)
                    .unwrap_or_default(),
            },
        })
    }
    /// `FLEET_BACKUP_EGRESS`: JSON list of egress presets (as in a `MachineProfile`).
    fn backup_egress(&self) -> Result<Vec<crate::profile::EgressPreset>, ConfigError> {
        let var = "FLEET_BACKUP_EGRESS";
        let Some(v) = self.opt(var).filter(|v| !v.is_empty()) else {
            return Ok(vec![]);
        };
        let invalid = |e: String| ConfigError::Invalid {
            var,
            value: e,
            expected: "a JSON list of egress presets ({name, to, ports})",
        };
        let presets: Vec<crate::profile::EgressPreset> =
            serde_json::from_str(&v).map_err(|e| invalid(e.to_string()))?;
        crate::profile::validate_egress(&presets).map_err(invalid)?;
        Ok(presets)
    }
    fn quantity(&self, var: &'static str, default: &str) -> Result<String, ConfigError> {
        let v = self.string(var, default);
        match parse_quantity(&v) {
            Some(_) => Ok(v),
            None => Err(ConfigError::Invalid {
                var,
                value: v,
                expected: "a quantity like 16, 500m, 64Gi, 1Ti",
            }),
        }
    }
    /// A quantity like [`Self::quantity`], or `0` for none.
    fn headroom(&self, var: &'static str, default: &str) -> Result<String, ConfigError> {
        let v = self.string(var, default);
        if v == "0" {
            return Ok(v);
        }
        self.quantity(var, default)
    }
    fn bytes(&self, var: &'static str, default: &str) -> Result<u64, ConfigError> {
        let v = self.string(var, default);
        let n = if v.trim() == "0" {
            Some(0.0)
        } else {
            parse_quantity(&v)
        };
        n.map(|n| n.round() as u64).ok_or(ConfigError::Invalid {
            var,
            value: v,
            expected: "a size like 64Mi, 512Mi, 1Gi (0 disables the cap where allowed)",
        })
    }
}

/// Kubernetes namespace name: DNS label (lowercase alphanumerics and `-`, starts/ends with an
/// alphanumeric, at most 63 characters).
pub fn valid_namespace(n: &str) -> bool {
    (1..=63).contains(&n.len())
        && n.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        && n.ends_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        && n.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Value of a Kubernetes quantity in base units (cores, bytes): `2`, `500m`, `16Gi`, `1.5T`.
/// Only the plain decimal and binary suffixes; `None` for anything else or values ≤ 0.
pub fn parse_quantity(q: &str) -> Option<f64> {
    let q = q.trim();
    let digits = q.trim_end_matches(|c: char| c.is_ascii_alphabetic());
    let unit = &q[digits.len()..];
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
        return None;
    }
    let v: f64 = digits.parse().ok()?;
    let k = 1024f64;
    let mult = match unit {
        "" => 1.0,
        "m" => 1e-3,
        "k" => 1e3,
        "M" => 1e6,
        "G" => 1e9,
        "T" => 1e12,
        "Ki" => k,
        "Mi" => k * k,
        "Gi" => k * k * k,
        "Ti" => k * k * k * k,
        _ => return None,
    };
    (v > 0.0).then_some(v * mult)
}

/// Sums Kubernetes quantities (e.g. the three machine volume sizes of the single-disk layout) and
/// formats the total, preferring an exact binary suffix (`155Gi`, `105Gi`).
pub fn sum_quantities<'a>(quantities: impl IntoIterator<Item = &'a str>) -> String {
    let total: f64 = quantities.into_iter().filter_map(parse_quantity).sum();
    if total <= 0.0 {
        return "0".into();
    }
    for (suffix, unit) in [
        ("Ti", 1024f64.powi(4)),
        ("Gi", 1024f64.powi(3)),
        ("Mi", 1024f64.powi(2)),
        ("Ki", 1024f64),
    ] {
        if total >= unit && (total / unit).fract().abs() < 1e-9 {
            return format!("{}{suffix}", (total / unit).round() as u64);
        }
    }
    format!("{}", total.round() as u64)
}

/// Parses `0`, `30s`, `10m`, `6h`, `14d`, `1w` and combinations like `1h30m`.
pub fn parse_duration(s: &str) -> Option<Duration> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    if s == "0" {
        return Some(Duration::ZERO); // Go's time.ParseDuration accepts 0 too
    }
    let mut total: u64 = 0;
    let mut num = String::new();
    for c in s.chars() {
        if c.is_ascii_digit() {
            num.push(c);
            continue;
        }
        let n: u64 = num.parse().ok()?;
        num.clear();
        let unit = match c {
            's' => 1,
            'm' => 60,
            'h' => 3600,
            'd' => 86_400,
            'w' => 604_800,
            _ => return None,
        };
        total = total.checked_add(n.checked_mul(unit)?)?;
    }
    if !num.is_empty() {
        return None; // a number without unit
    }
    Some(Duration::from_secs(total))
}

/// Formats a duration for Go's `time.ParseDuration` (the daemon's `MULTICA_GC_*`): `336h`, `90m`, `45s`.
pub fn go_duration(d: Duration) -> String {
    let s = d.as_secs();
    if s.is_multiple_of(3600) {
        format!("{}h", s / 3600)
    } else if s.is_multiple_of(60) {
        format!("{}m", s / 60)
    } else {
        format!("{s}s")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(vars: &[(&str, &str)]) -> Result<Config, ConfigError> {
        let mut all = vec![("FLEET_MULTICA_SERVER_URL", "http://multica:8080/")];
        all.extend_from_slice(vars);
        Config::from_vars(all.iter().map(|(k, v)| (k.to_string(), v.to_string())))
    }

    #[test]
    fn app_name_is_configurable_and_falls_back_when_empty() {
        assert_eq!(
            cfg(&[("FLEET_APP_NAME", " Acme Agents ")])
                .unwrap()
                .app_name,
            "Acme Agents"
        );
        assert_eq!(
            cfg(&[("FLEET_APP_NAME", "  ")]).unwrap().app_name,
            "multica-fleet"
        );
    }

    #[test]
    fn system_namespace_is_configurable_and_validated() {
        assert_eq!(
            cfg(&[("FLEET_SYSTEM_NAMESPACE", " agents ")])
                .unwrap()
                .system_namespace,
            "agents"
        );
        assert_eq!(
            cfg(&[("FLEET_SYSTEM_NAMESPACE", "  ")])
                .unwrap()
                .system_namespace,
            "fleet-system"
        );
        for bad in ["Bad_NS", "-fleet", "fleet-", "a.b", &"a".repeat(64)] {
            assert!(
                matches!(
                    cfg(&[("FLEET_SYSTEM_NAMESPACE", bad)]),
                    Err(ConfigError::Invalid {
                        var: "FLEET_SYSTEM_NAMESPACE",
                        ..
                    })
                ),
                "{bad}"
            );
        }
    }

    #[test]
    fn defaults_match_the_plan() {
        let c = cfg(&[]).unwrap();
        assert_eq!(c.app_name, "multica-fleet");
        assert_eq!(c.system_namespace, "fleet-system");
        assert_eq!(c.multica_server_url, "http://multica:8080");
        assert!(c.portal_require_email_match);
        assert_eq!(c.portal_listen, "0.0.0.0:8080");
        assert_eq!(c.portal_metrics_listen, "0.0.0.0:8082");
        assert_eq!(c.portal_session_ttl, Duration::from_secs(8 * 3600));
        assert_eq!(c.portal_machine_log_lines, 500);
        assert_eq!(c.portal_audit_max_file_size, 64 * 1024 * 1024);
        assert_eq!(c.portal_audit_max_total_size, 512 * 1024 * 1024);
        assert_eq!(c.machine_runtime_class, "kata-qemu");
        assert_eq!(c.machine_kata_runtime_classes, ["kata-qemu"]);
        assert_eq!(c.default_max_machines_per_user, 3);
        assert!(c.quota_machine_count);
        assert_eq!(c.default_max_concurrent_tasks, 4);
        assert_eq!(c.default_min_free_disk_percent, 33);
        assert_eq!(c.default_docker_prune_unused_days, 5);
        assert_eq!(
            (
                c.default_machine_cpu_request.as_str(),
                c.default_machine_memory_limit.as_str()
            ),
            ("1", "16Gi")
        );
        assert_eq!(c.machine_update_wait, Duration::from_secs(6 * 3600));
        assert_eq!(c.machine_drain_timeout, Duration::from_secs(2 * 3600));
        assert_eq!(c.storage_data_size, "100Gi");
        assert_eq!(c.storage_layout, StorageLayout::Split);
        assert_eq!(
            (
                c.max_machine_cpu_limit.as_str(),
                c.max_machine_memory_limit.as_str(),
                c.max_storage_data_size.as_str()
            ),
            ("16", "64Gi", "1Ti")
        );
        assert!(cfg(&[("FLEET_MAX_MACHINE_CPU_LIMIT", "lots")]).is_err());
        assert_eq!(c.storage_reclaim_policy, ReclaimPolicy::Retain);
        assert!(!c.shell_users && c.shell_admins);
        assert_eq!(c.login_commands, ["claude", "codex", "pi", "omp", "gh"]);
        assert_eq!(
            c.retention_task_dirs_completed,
            Duration::from_secs(14 * 86_400)
        );
        assert_eq!(c.retention_audit_log, Duration::from_secs(90 * 86_400));
        assert_eq!(c.retention_volumes, Duration::from_secs(14 * 86_400));
        assert_eq!(c.handoff_size, "10Gi");
        assert_eq!(c.handoff_mode, crate::HandoffMode::Rwx);
        assert_eq!(c.handoff_retention, Duration::from_secs(14 * 86_400));
        assert_eq!(c.handoff_max_runs, 50);
        assert_eq!(c.handoff_direct_max_tokens, 150_000);
        assert!(c.handoff_storage_class.is_none());
        assert_eq!(c.controller_listen, "0.0.0.0:8081");
        assert!(!c.backup.enabled());
    }

    #[test]
    fn storage_layout_and_quantity_sums() {
        assert_eq!(
            cfg(&[("FLEET_STORAGE_LAYOUT", "single")])
                .unwrap()
                .storage_layout,
            StorageLayout::Single
        );
        assert_eq!(
            cfg(&[("FLEET_STORAGE_LAYOUT", "split")])
                .unwrap()
                .storage_layout,
            StorageLayout::Split
        );
        assert_eq!(
            cfg(&[("FLEET_STORAGE_LAYOUT", "home-data")])
                .unwrap()
                .storage_layout,
            StorageLayout::HomeData
        );
        assert!(matches!(
            cfg(&[("FLEET_STORAGE_LAYOUT", "raid5")]),
            Err(ConfigError::Invalid {
                var: "FLEET_STORAGE_LAYOUT",
                ..
            })
        ));
        assert_eq!(sum_quantities(["5Gi", "100Gi", "50Gi"]), "155Gi");
        assert_eq!(sum_quantities(["5Gi", "100Gi"]), "105Gi");
        assert_eq!(sum_quantities(["512Mi", "1536Mi"]), "2Gi");
    }

    #[test]
    fn backup_settings() {
        let c = cfg(&[
            ("FLEET_BACKUP_VOLUMES", "home, data"),
            ("FLEET_BACKUP_PVC_LABELS", r#"{"backup": "daily"}"#),
            (
                "FLEET_BACKUP_EXCLUDE_PVC_ANNOTATIONS",
                "k8up.io/backup=false",
            ),
            (
                "FLEET_BACKUP_OBJECTS",
                "apiVersion: v1\nkind: ConfigMap\nmetadata: {name: ${PVC}-b}\n",
            ),
        ])
        .unwrap();
        assert_eq!(c.backup.volumes, ["home", "data"]);
        assert_eq!(c.backup.labels["backup"], "daily");
        assert_eq!(c.backup.exclude_annotations["k8up.io/backup"], "false");
        assert!(c.backup.objects.is_some());
        assert_eq!(
            c.backup.mover_pod_labels["app.kubernetes.io/created-by"],
            "volsync"
        );
        assert!(c.backup.egress.is_empty() && !c.backup.restic());
        let c = Config::from_vars([
            ("FLEET_MULTICA_SERVER_URL", "http://m"),
            ("FLEET_BACKUP_VOLUMES", "home"),
            ("FLEET_BACKUP_SECRET_REF", "volsync-restic"),
            ("FLEET_BACKUP_REPOSITORY", "s3:http://s3/volsync/{ACCOUNT}/{SOURCE_MACHINE}-{VOLUME}"),
            (
                "FLEET_BACKUP_EGRESS",
                r#"[{"name":"s3","to":[{"namespaceSelector":{"kubernetes.io/metadata.name":"storage"}}],"ports":[{"port":3900,"protocol":"TCP"}]}]"#,
            ),
            ("FLEET_BACKUP_MOVER_POD_LABELS", "app=mover"),
            ("FLEET_ACCOUNT_NAMESPACE_ANNOTATIONS", "volsync.backube/privileged-movers=true"),
        ])
        .unwrap();
        assert!(c.backup.restic());
        assert_eq!(c.backup.egress[0].name, "s3");
        assert_eq!(c.backup.mover_pod_labels["app"], "mover");
        assert_eq!(
            c.account_namespace_annotations["volsync.backube/privileged-movers"],
            "true"
        );
        let c = Config::from_vars([
            ("FLEET_MULTICA_SERVER_URL", "http://m"),
            ("FLEET_BACKUP_VOLUMES", "home"),
            (
                "FLEET_BACKUP_RESTORE_OBJECTS",
                "apiVersion: volsync.backube/v1alpha1\nkind: ReplicationDestination\nmetadata: {name: \"{PVC}-restore\"}",
            ),
        ])
        .unwrap();
        assert!(c.backup.restore_enabled());
        assert!(!c.backup.forget_on_delete);
        assert_eq!(c.backup.forget_image, crate::backup::DEFAULT_FORGET_IMAGE);
        assert_eq!(
            (
                c.backup.quota_headroom_cpu.as_str(),
                c.backup.quota_headroom_memory.as_str()
            ),
            crate::backup::DEFAULT_QUOTA_HEADROOM
        );
        let c = cfg(&[
            ("FLEET_BACKUP_QUOTA_HEADROOM_CPU", "0"),
            ("FLEET_BACKUP_QUOTA_HEADROOM_MEMORY", "512Mi"),
        ])
        .unwrap();
        assert_eq!(c.backup.quota_headroom_cpu, "0");
        assert_eq!(c.backup.quota_headroom_memory, "512Mi");
        assert!(cfg(&[("FLEET_BACKUP_QUOTA_HEADROOM_CPU", "lots")]).is_err());
        for (var, bad) in [
            ("FLEET_BACKUP_RESTORE_OBJECTS", "kind: X"),
            ("FLEET_BACKUP_RESTORE_IN_PLACE_OBJECTS", "kind: X"),
            ("FLEET_BACKUP_EGRESS", "[{\"name\": 1}]"),
            ("FLEET_BACKUP_EGRESS", r#"[{"name":"a"},{"name":"a"}]"#),
        ] {
            assert!(
                Config::from_vars([("FLEET_MULTICA_SERVER_URL", "http://m"), (var, bad)]).is_err(),
                "{bad}"
            );
        }
        for bad in [
            ("FLEET_BACKUP_VOLUMES", "home,tmp"),
            ("FLEET_BACKUP_PVC_LABELS", "novalue"),
            ("FLEET_BACKUP_OBJECTS", "kind: X"),
        ] {
            assert!(
                matches!(cfg(&[bad]), Err(ConfigError::Invalid { var, .. }) if var == bad.0),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn quantities() {
        assert_eq!(parse_quantity("2"), Some(2.0));
        assert_eq!(parse_quantity("500m"), Some(0.5));
        assert_eq!(parse_quantity("16Gi"), Some(16.0 * 1024f64.powi(3)));
        assert_eq!(parse_quantity("1T"), Some(1e12));
        assert_eq!(parse_quantity("0"), None);
        assert_eq!(parse_quantity("4X"), None);
        assert_eq!(parse_quantity("-1"), None);
        assert_eq!(parse_quantity(""), None);
    }

    #[test]
    fn server_url_required() {
        let e = Config::from_vars(Vec::<(String, String)>::new()).unwrap_err();
        assert_eq!(e, ConfigError::Missing("FLEET_MULTICA_SERVER_URL"));
    }

    #[test]
    fn overrides_and_errors() {
        let c = cfg(&[
            ("FLEET_MACHINE_IMAGE", "img:2"),
            ("FLEET_SHELL_USERS", "TRUE"),
            ("FLEET_STORAGE_RECLAIM_POLICY", "Delete"),
            ("FLEET_STORAGE_CLASS", "  "),
            ("FLEET_PORTAL_AUDIT_MAX_FILE_SIZE", "32Mi"),
            ("FLEET_PORTAL_AUDIT_MAX_TOTAL_SIZE", "0"),
            ("FLEET_PORTAL_MACHINE_LOG_LINES", "1200"),
        ])
        .unwrap();
        assert_eq!(c.machine_image, "img:2");
        assert!(c.shell_users);
        assert_eq!(c.storage_reclaim_policy, ReclaimPolicy::Delete);
        assert_eq!(c.storage_class, None);
        assert_eq!(c.portal_audit_max_file_size, 32 * 1024 * 1024);
        assert_eq!(c.portal_audit_max_total_size, 0);
        assert_eq!(c.portal_machine_log_lines, 1200);
        assert!(cfg(&[("FLEET_PORTAL_AUDIT_MAX_FILE_SIZE", "0")]).is_err());
        assert!(cfg(&[("FLEET_PORTAL_MACHINE_LOG_LINES", "0")]).is_err());
        assert!(cfg(&[("FLEET_PORTAL_MACHINE_LOG_LINES", "many")]).is_err());
        assert!(matches!(
            cfg(&[("FLEET_MACHINE_UPDATE_WAIT", "6 hours")]),
            Err(ConfigError::Invalid {
                var: "FLEET_MACHINE_UPDATE_WAIT",
                ..
            })
        ));
        assert!(cfg(&[("FLEET_DEFAULT_MAX_CONCURRENT_TASKS", "-1")]).is_err());
        assert_eq!(
            cfg(&[("FLEET_DEFAULT_MIN_FREE_DISK_PERCENT", "15")])
                .unwrap()
                .default_min_free_disk_percent,
            15
        );
        assert!(cfg(&[("FLEET_DEFAULT_MIN_FREE_DISK_PERCENT", "0")]).is_err());
        assert!(cfg(&[("FLEET_DEFAULT_MIN_FREE_DISK_PERCENT", "95")]).is_err());
        assert_eq!(
            cfg(&[("FLEET_DEFAULT_DOCKER_PRUNE_UNUSED_DAYS", "0")])
                .unwrap()
                .default_docker_prune_unused_days,
            0
        );
        assert!(cfg(&[("FLEET_DEFAULT_DOCKER_PRUNE_UNUSED_DAYS", "366")]).is_err());
        assert_eq!(
            cfg(&[("FLEET_HANDOFF_MODE", "rwo")]).unwrap().handoff_mode,
            crate::HandoffMode::Rwo
        );
        assert!(cfg(&[("FLEET_HANDOFF_MODE", "RWO")]).is_err());
        let d = cfg(&[]).unwrap();
        assert_eq!(
            (d.data_volume_mode, d.data_storage_class),
            (crate::machine::DataVolumeMode::Filesystem, None)
        );
        let b = cfg(&[
            ("FLEET_DATA_VOLUME_MODE", "Block"),
            ("FLEET_DATA_STORAGE_CLASS", "zvol"),
        ])
        .unwrap();
        assert_eq!(b.data_volume_mode, crate::machine::DataVolumeMode::Block);
        assert_eq!(b.data_storage_class.as_deref(), Some("zvol"));
        assert!(cfg(&[("FLEET_DATA_VOLUME_MODE", "block")]).is_err());
        let h = cfg(&[
            ("FLEET_HANDOFF_STORAGE_CLASS", " cephfs "),
            ("FLEET_HANDOFF_SIZE", "25Gi"),
            ("FLEET_RETENTION_HANDOFF", "7d"),
            ("FLEET_HANDOFF_MAX_RUNS", "12"),
            ("FLEET_HANDOFF_DIRECT_MAX_TOKENS", "90000"),
            ("FLEET_HANDOFF_PVC_LABELS", "backup=daily"),
            ("FLEET_HANDOFF_PVC_ANNOTATIONS", "k8up.io/backup=true"),
        ])
        .unwrap();
        assert_eq!(h.handoff_storage_class.as_deref(), Some("cephfs"));
        assert_eq!(h.handoff_size, "25Gi");
        assert_eq!(h.handoff_retention, Duration::from_secs(7 * 86_400));
        assert_eq!(h.handoff_max_runs, 12);
        assert_eq!(h.handoff_direct_max_tokens, 90_000);
        assert_eq!(h.handoff_pvc_labels["backup"], "daily");
        assert_eq!(h.handoff_pvc_annotations["k8up.io/backup"], "true");
        assert!(cfg(&[("FLEET_HANDOFF_SIZE", "many")]).is_err());
        assert!(cfg(&[("FLEET_HANDOFF_DIRECT_MAX_TOKENS", "-1")]).is_err());
    }

    #[test]
    fn durations() {
        assert_eq!(parse_duration("0"), Some(Duration::ZERO));
        assert_eq!(parse_duration("0s"), Some(Duration::ZERO));
        assert_eq!(parse_duration("1h30m"), Some(Duration::from_secs(5400)));
        assert_eq!(parse_duration("2w"), Some(Duration::from_secs(14 * 86_400)));
        assert!(parse_duration("10").is_none());
        assert!(parse_duration("h").is_none());
        assert!(parse_duration("5x").is_none());
        assert_eq!(go_duration(Duration::from_secs(14 * 86_400)), "336h");
        assert_eq!(go_duration(Duration::from_secs(5400)), "90m");
        assert_eq!(go_duration(Duration::from_secs(61)), "61s");
    }

    #[test]
    fn retention_is_clamped() {
        let c = cfg(&[]).unwrap();
        let d = c.retention_task_dirs_completed;
        assert_eq!(c.clamp_retention(None, d), d);
        assert_eq!(
            c.clamp_retention(Some("3d"), d),
            Duration::from_secs(3 * 86_400)
        );
        assert_eq!(c.clamp_retention(Some("90d"), d), d); // the installation value is the limit
        assert_eq!(c.clamp_retention(Some("bad"), d), d);
        assert_eq!(c.clamp_retention(Some("0"), d), d);
    }
}
