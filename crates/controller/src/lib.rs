//! multica-fleet controller: reconciles `Account`, `Machine` and `MachineProfile`.

pub mod account;
pub mod account_controller;
pub mod agent_sharing;
pub mod backup;
pub mod machine;
pub mod machine_controller;
pub mod machine_state;
pub mod metrics;
pub mod overhead;
pub mod skillset_controller;

/// Shared state of the reconcile loops.
pub struct Ctx {
    pub client: kube::Client,
    pub config: api::Config,
    /// HTTP client for the machines' fleet-agents.
    pub http: reqwest::Client,
    /// Installation key for fleet-agent tokens (`api::agent_token`).
    pub agent_key: Vec<u8>,
    /// Health and Prometheus metrics (`metrics::serve`).
    pub metrics: std::sync::Arc<metrics::Metrics>,
    /// API resources of the backup template's kinds, discovered once.
    pub backup_kinds: backup::KindCache,
}

/// Shared controller settings: a short debounce collapses event bursts (object creation, own
/// status writes, owned objects) into one reconcile.
pub fn controller_config() -> kube::runtime::controller::Config {
    kube::runtime::controller::Config::default().debounce(std::time::Duration::from_secs(1))
}
