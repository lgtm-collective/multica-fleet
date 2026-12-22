//! CRD types (`Account`, `Machine`, `MachineProfile`) and shared installation config of multica-fleet.
// clippy reads the repeated `printcolumn(type_ = ...)` arguments of `#[kube]` as duplicated attributes
#![allow(clippy::duplicated_attributes)]

pub mod account;
pub mod backup;
pub mod common;
pub mod config;
pub mod machine;
pub mod mcp;
pub mod pi_shared_provider;
pub mod profile;
pub mod shared_agent_profile;
pub mod shared_skillset;
pub mod shared_user_group;

pub use account::{Account, AccountSpec, AccountStatus, HandoffMode};
pub use common::*;
pub use config::Config;
pub use machine::{Machine, MachinePhase, MachineSpec, MachineStatus};
pub use mcp::{McpServer, McpServerSpec};
pub use pi_shared_provider::{PiSecretKeyRef, PiSharedProvider, PiSharedProviderSpec};
pub use profile::{MachineProfile, MachineProfileSpec};
pub use shared_agent_profile::{SecretVarRef, SharedAgentProfile, SharedAgentProfileSpec};
pub use shared_skillset::{SharedSkillset, SharedSkillsetSpec};
pub use shared_user_group::{SharedUserGroup, SharedUserGroupSpec};

use kube::CustomResourceExt;

/// Agent CLIs the machine image ships (`MachineProfile.spec.clis`).
pub const KNOWN_CLIS: [&str; 4] = ["claude", "codex", "pi", "omp"];

/// Per-account shared session-handoff volume (one RWX PVC in `fleet-<account>`, mode `rwx`).
pub const HANDOFF_PVC: &str = "handoff";
/// Same for mode `rwo` (a ReadWriteOnce PVC; access modes are immutable, so it has its own name).
pub const HANDOFF_PVC_RWO: &str = "handoff-rwo";
/// Per-machine ledger directory in modes `local` and `off` (on the machine's `data` volume).
pub const HANDOFF_LOCAL_DIR: &str = "/data/handoff";
/// Mount point of that volume in every machine pod (invisible inside the task sandbox).
pub const HANDOFF_MOUNT_PATH: &str = "/mnt/fleet-handoff";

/// All CRDs as one multi-document YAML (used by `crdgen` and the Helm chart).
pub fn crds_yaml() -> String {
    [
        Account::crd(),
        Machine::crd(),
        MachineProfile::crd(),
        McpServer::crd(),
        PiSharedProvider::crd(),
        SharedSkillset::crd(),
        SharedAgentProfile::crd(),
        SharedUserGroup::crd(),
    ]
    .iter()
    .map(|crd| serde_yaml::to_string(crd).expect("CRD serializes"))
    .collect::<Vec<_>>()
    .join("---\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crd_names_and_scopes() {
        let a = Account::crd();
        assert_eq!(
            a.metadata.name.as_deref(),
            Some("accounts.fleet.multica-community.github.io")
        );
        assert_eq!(a.spec.scope, "Cluster");
        assert_eq!(Machine::crd().spec.scope, "Namespaced");
        assert_eq!(MachineProfile::crd().spec.scope, "Namespaced");
        assert_eq!(MachineProfile::crd().spec.names.plural, "machineprofiles");
        let mcp = McpServer::crd();
        assert_eq!(mcp.spec.names.plural, "mcpservers");
        assert_eq!(
            (mcp.spec.group.as_str(), mcp.spec.scope.as_str()),
            (GROUP, "Namespaced")
        );
        let provider = PiSharedProvider::crd();
        assert_eq!(provider.spec.names.kind, "PiSharedProvider");
        assert_eq!(provider.spec.names.plural, "pisharedproviders");
        let shared = SharedSkillset::crd();
        assert_eq!(shared.spec.names.kind, "SharedSkillset");
        assert_eq!(shared.spec.names.plural, "sharedskillsets");
        let fap = SharedAgentProfile::crd();
        assert_eq!(fap.spec.names.plural, "sharedagentprofiles");
        assert_eq!(fap.spec.scope, "Namespaced");
        assert_eq!(
            (shared.spec.group.as_str(), shared.spec.scope.as_str()),
            (GROUP, "Namespaced")
        );
        for crd in [Account::crd(), Machine::crd(), MachineProfile::crd()] {
            assert_eq!(crd.spec.group, GROUP);
            assert_eq!(crd.spec.versions[0].name, VERSION);
            assert!(
                crd.spec.versions[0]
                    .subresources
                    .as_ref()
                    .unwrap()
                    .status
                    .is_some()
            );
        }
    }

    #[test]
    fn crds_yaml_has_eight_documents() {
        let docs = crds_yaml();
        assert_eq!(docs.matches("kind: CustomResourceDefinition").count(), 8);
    }

    // The example CustomResource manifests must parse.
    #[test]
    fn plan_examples_parse() {
        let account: Account = serde_yaml::from_str(
            r#"
apiVersion: fleet.multica-community.github.io/v1alpha1
kind: Account
metadata: {name: alice}
spec:
  owner: {issuer: "https://id.example/oauth2/openid/multica-fleet", subject: "4b1c", email: "a@example"}
  multica: {userID: "8e0f", keySecretRef: {namespace: fleet-system, name: account-alice-key}}
  limits: {maxMachines: 3}
  shell: {enabled: false}
  retention:
    taskDirs: {completed: 14d, artifacts: 12h, idleChat: 7d}
status:
  namespace: fleet-alice
  conditions: [{type: Ready, status: "True"}]
"#,
        )
        .unwrap();
        assert_eq!(account.spec.multica.user_id, "8e0f");
        assert_eq!(account.spec.limits.unwrap().max_machines, Some(3));
        let ret = account.spec.retention.unwrap().task_dirs.unwrap();
        assert_eq!(ret.idle_chat.as_deref(), Some("7d"));

        let machine: Machine = serde_yaml::from_str(
            r#"
apiVersion: fleet.multica-community.github.io/v1alpha1
kind: Machine
metadata: {name: web, namespace: fleet-alice}
spec:
  displayName: "alice · web"
  profile: default
  paused: false
status:
  phase: Online
  node: supermicro-k3s
  runtimes: [{provider: claude, id: "x"}]
  activeTasks: 1
  pendingChanges: [image]
"#,
        )
        .unwrap();
        assert_eq!(machine.spec.profile, "default");
        assert_eq!(machine.status.unwrap().phase, MachinePhase::Online);

        let profile: MachineProfile = serde_yaml::from_str(
            r#"
apiVersion: fleet.multica-community.github.io/v1alpha1
kind: MachineProfile
metadata: {name: default, namespace: fleet-system}
spec:
  image: ghcr.io/lgtm-collective/multica-fleet-machine:main
  runtimeClassName: kata-qemu
  docker: {enabled: true}
  sandbox: required   # ignored: machines always sandbox their tasks
  clis: [claude, codex, pi, omp]
  maxConcurrentTasks: 4
  resources: {cpuLimit: "8", memoryLimit: 16Gi}
  storage: {home: 5Gi, data: 100Gi, docker: 50Gi}
  env: {CLAUDE_CODE_AUTO_COMPACT_WINDOW: "460000"}
  files:
    - {configMapRef: {name: pi-models}, path: /home/agent/.pi/agent/models.json}
  nodeSelector: {}
  tolerations: []
  egress:
    - name: llm-gateway
      to: [{ipBlock: {cidr: 10.20.0.0/16}}]
      ports: [{protocol: TCP, port: 4000}]
    - name: git
      to: [{ipBlock: {cidr: 140.82.112.0/20}}]
      ports: [{protocol: TCP, port: 443}]
  sharing: {allAccounts: true}
"#,
        )
        .unwrap();
        assert!(profile.spec.sharing.as_ref().unwrap().all_accounts);
        assert_eq!(profile.spec.max_concurrent_tasks, Some(4));
        let egress: Vec<_> = profile
            .spec
            .egress
            .iter()
            .map(|e| e.name.as_str())
            .collect();
        assert_eq!(egress, ["llm-gateway", "git"]);
        let cfg = Config::from_vars([("FLEET_MULTICA_SERVER_URL", "http://m")]).unwrap();
        assert_eq!(profile::validate(&profile.spec, &cfg), Ok(()));
        let eff = profile::effective(&profile.spec, &cfg);
        assert_eq!(eff.cpu_limit, "8");
        assert_eq!(eff.data_size, "100Gi");
        assert_eq!(eff.cpu_request, cfg.default_machine_cpu_request);
    }

    #[test]
    fn profile_validation_rejects_requests_above_limits() {
        let cfg = Config::from_vars([("FLEET_MULTICA_SERVER_URL", "http://m")]).unwrap();
        let p = |yaml: &str| -> MachineProfileSpec { serde_yaml::from_str(yaml).unwrap() };
        assert!(profile::validate(&p("image: i"), &cfg).is_ok());
        let err =
            profile::validate(&p("image: i\nresources: {cpuRequest: '16'}"), &cfg).unwrap_err();
        assert!(
            err.contains("cpuRequest 16") && err.contains("cpuLimit 8"),
            "{err}"
        );
        let err =
            profile::validate(&p("image: i\nresources: {memoryRequest: 32Gi}"), &cfg).unwrap_err();
        assert!(
            err.contains("memoryRequest 32Gi") && err.contains("memoryLimit 16Gi"),
            "{err}"
        );
        assert!(
            profile::validate(
                &p("image: i\nresources: {cpuRequest: '16', cpuLimit: '16'}"),
                &cfg
            )
            .is_ok()
        );
    }

    #[test]
    fn machine_defaults() {
        let m: MachineSpec = serde_json::from_str(r#"{"displayName": "x"}"#).unwrap();
        assert_eq!(m.profile, "default");
        assert!(!m.paused);
        let p: MachineProfileSpec = serde_json::from_str(r#"{"image": "i"}"#).unwrap();
        assert!(p.docker.enabled);
    }
}

#[cfg(test)]
mod chart_tests {
    /// The chart's CRDs are generated: `cargo run -p api --bin crdgen > charts/multica-fleet/crds/crds.yaml`.
    #[test]
    fn chart_crds_up_to_date() {
        let file = include_str!("../../../charts/multica-fleet/crds/crds.yaml");
        assert!(
            file == super::crds_yaml(),
            "charts/multica-fleet/crds/crds.yaml is stale: run crdgen"
        );
    }
}
