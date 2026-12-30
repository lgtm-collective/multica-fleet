//! Types shared by the custom resources.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// API group of all multica-fleet resources.
pub const GROUP: &str = "fleet.multica-community.github.io";
/// API version of all multica-fleet resources.
pub const VERSION: &str = "v1alpha1";
/// Label on `fleet-<user>` namespaces and owned objects, value = account name.
pub const ACCOUNT_LABEL: &str = "fleet.multica-community.github.io/account";
/// Label on machine-owned objects, value = machine name.
pub const MACHINE_LABEL: &str = "fleet.multica-community.github.io/machine";
/// Default namespace of the installation (portal, controller, key Secrets, shared profiles);
/// `FLEET_SYSTEM_NAMESPACE` overrides it at runtime.
pub const SYSTEM_NAMESPACE: &str = "fleet-system";

/// Label on Secrets in `fleet-system` the controller copies into the account namespace
/// (value `"true"`; with [`ACCOUNT_LABEL`] and the [`COPY_AS_ANNOTATION`] target name).
pub const COPY_LABEL: &str = "fleet.multica-community.github.io/copy";
/// Name of the copy in `fleet-<account>`.
pub const COPY_AS_ANNOTATION: &str = "fleet.multica-community.github.io/copy-as";
/// Label on copies; copies without a source are deleted.
pub const COPIED_LABEL: &str = "fleet.multica-community.github.io/copied";
/// Secret (in `fleet-<account>`) with env profiles (`<name>.json`), mounted into every machine at
/// `/etc/multica-agent-runtime/profiles`.
pub const ENV_PROFILES_SECRET: &str = "env-profiles";
/// Key in the env profiles Secret that maps Multica agent ids to what their tasks get:
/// `{"<agent id>": {"subscription": "<name>", "profiles": ["a", "b"]}}`. The machine looks the
/// task's `MULTICA_AGENT_ID` (set by the daemon) up there; not a `.json` key, so it is never
/// read as a profile.
pub const AGENTS_MAP_KEY: &str = "agents.map";
/// Key in the env profiles Secret with the generated Pi `models.json` document
/// (`{"providers": {...}}`), merged from the `PiSharedProvider`s the account's groups may use.
/// Not a `.json` key, so it is never read as a profile.
pub const PI_PROVIDERS_KEY: &str = "pi-providers";
/// Key in the env profiles Secret with the generated OMP `models.yml` document. Same shape as
/// [`PI_PROVIDERS_KEY`], but with OMP's API-key syntax (bare environment variable names).
pub const OMP_PROVIDERS_KEY: &str = "omp-providers";
/// Key in the env profiles Secret with the `SharedSkillset`s the account's groups may use:
/// `{"<set>": {"description": "...", "skills": {"<skill>": "<markdown>"}}}`. Not a `.json` key,
/// so it is never read as a profile; the machine's profile shim installs picked shared sets.
pub const SHARED_SKILLSETS_KEY: &str = "shared-skillsets";

/// Namespace of an account's machines.
pub fn account_namespace(account: &str) -> String {
    format!("fleet-{account}")
}

/// Reference to a Secret in a given namespace.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct NamespacedSecretRef {
    pub namespace: String,
    pub name: String,
}

/// Reference to an object in the same namespace.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct LocalRef {
    pub name: String,
}

/// Status condition (subset of `metav1.Condition`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Condition {
    /// e.g. `Ready`
    #[serde(rename = "type")]
    pub type_: String,
    /// `True`, `False` or `Unknown`
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// RFC 3339 time of the last status change
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_transition_time: Option<String>,
}

impl Condition {
    pub fn new(type_: &str, ok: bool, reason: &str, message: impl Into<String>) -> Self {
        Self {
            type_: type_.into(),
            status: if ok { "True" } else { "False" }.into(),
            reason: Some(reason.into()),
            message: Some(message.into()),
            last_transition_time: None,
        }
    }
}

/// Bearer token of a machine's `fleet-agent`: HMAC-SHA256(installation key, `<namespace>/<machine>`),
/// hex. Controller and portal derive it from the same key (`FLEET_AGENT_KEY_FILE`), so the portal
/// never reads Secrets in user namespaces.
pub fn agent_token(key: &[u8], namespace: &str, machine: &str) -> String {
    use hmac::{Hmac, KeyInit, Mac};
    let mut mac = Hmac::<sha2::Sha256>::new_from_slice(key).expect("HMAC takes any key length");
    mac.update(format!("{namespace}/{machine}").as_bytes());
    mac.finalize()
        .into_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Short keyed fingerprint of a secret value (HMAC-SHA256, 16 hex): lets a browser compare two
/// values (the agent profile collision check) without ever seeing them. The portal keys it per
/// session, so fingerprints cannot be compared across sessions.
pub fn fingerprint(key: &[u8], value: &str) -> String {
    use hmac::{Hmac, KeyInit, Mac};
    let mut mac = Hmac::<sha2::Sha256>::new_from_slice(key).expect("HMAC takes any key length");
    mac.update(value.as_bytes());
    mac.finalize().into_bytes()[..8]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// In-cluster URL of a machine's `fleet-agent` (pod 0 of its StatefulSet, headless Service).
pub fn agent_url(namespace: &str, machine: &str) -> String {
    format!("http://{machine}-0.{machine}.{namespace}.svc:8443")
}

#[cfg(test)]
mod agent_token_tests {
    use super::*;

    #[test]
    fn fingerprints() {
        let a = fingerprint(b"k1", "secret");
        assert_eq!(a.len(), 16);
        assert_eq!(a, fingerprint(b"k1", "secret"));
        assert_ne!(a, fingerprint(b"k2", "secret"));
        assert_ne!(a, fingerprint(b"k1", "other"));
    }

    #[test]
    fn derived_per_machine() {
        let t = agent_token(b"k", "fleet-a", "web");
        assert_eq!(t.len(), 64);
        assert_eq!(t, agent_token(b"k", "fleet-a", "web"));
        assert_ne!(t, agent_token(b"k", "fleet-a", "web2"));
        assert_ne!(t, agent_token(b"k", "fleet-b", "web"));
        assert_ne!(t, agent_token(b"other", "fleet-a", "web"));
        assert_eq!(
            agent_url("fleet-a", "web"),
            "http://web-0.web.fleet-a.svc:8443"
        );
    }
}
