//! `Account`: one per user (login identity + Multica server), cluster-scoped, written by the portal.

use kube::CustomResource;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::common::{Condition, NamespacedSecretRef};

#[derive(CustomResource, Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[kube(
    group = "fleet.multica-community.github.io",
    version = "v1alpha1",
    kind = "Account",
    status = "AccountStatus",
    shortname = "fa",
    category = "fleet",
    printcolumn(name = "Email", type_ = "string", json_path = ".spec.owner.email"),
    printcolumn(name = "Namespace", type_ = "string", json_path = ".status.namespace"),
    printcolumn(
        name = "Ready",
        type_ = "string",
        json_path = ".status.conditions[?(@.type==\"Ready\")].status"
    )
)]
#[serde(rename_all = "camelCase")]
pub struct AccountSpec {
    pub owner: Owner,
    pub multica: MulticaLink,
    /// Admin only. Empty: installation defaults (`FLEET_DEFAULT_*`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limits: Option<AccountLimits>,
    /// Admin only. Empty: `FLEET_SHELL_USERS` / `FLEET_SHELL_ADMINS`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shell: Option<ShellSettings>,
    /// Set by the user, clamped to the admin limits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retention: Option<Retention>,
    /// Admin only. `true`: the account is blocked: all its machines are stopped and the portal
    /// refuses access (see `docs/portal.md`).
    #[serde(default, skip_serializing_if = "is_false")]
    pub blocked: bool,
    /// Admin only. Why the account was blocked (shown on the admin page and the blocked page).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked_reason: Option<String>,
    /// Admin only. With `blocked`: skip the graceful drain and stop the machines immediately.
    #[serde(default, skip_serializing_if = "is_false")]
    pub force_stop: bool,
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// How the account's machines share session-handoff data (`FLEET_HANDOFF_MODE`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum HandoffMode {
    /// One ReadWriteMany `handoff` PVC mounted in all machines (any node).
    #[default]
    Rwx,
    /// One ReadWriteOnce `handoff-rwo` PVC; all machines of the account run on one node.
    Rwo,
    /// No shared volume: each machine keeps its own ledger on `/data/handoff`.
    Local,
    /// Handoff disabled (`AGENT_SANDBOX_HANDOFF=off`).
    Off,
}

impl HandoffMode {
    pub const ALL: [HandoffMode; 4] = [Self::Rwx, Self::Rwo, Self::Local, Self::Off];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Rwx => "rwx",
            Self::Rwo => "rwo",
            Self::Local => "local",
            Self::Off => "off",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|m| m.as_str() == s)
    }

    /// Name of the shared PVC this mode uses, if any.
    pub fn pvc(self) -> Option<&'static str> {
        match self {
            Self::Rwx => Some(crate::HANDOFF_PVC),
            Self::Rwo => Some(crate::HANDOFF_PVC_RWO),
            Self::Local | Self::Off => None,
        }
    }
}

/// Login identity: `(issuer, subject)` is the key; email is for display and the email check.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Owner {
    pub issuer: String,
    pub subject: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    /// OIDC groups at the last login (written by the portal); decide which `McpServer`s the
    /// account's agent profiles may use.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub groups: Vec<String>,
}

/// Link to the user's Multica identity.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct MulticaLink {
    /// Multica user id from `GET /api/me`.
    #[serde(rename = "userID")]
    pub user_id: String,
    /// Secret (in `fleet-system`) with key `token`: the personal access key.
    pub key_secret_ref: NamespacedSecretRef,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct AccountLimits {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_machines: Option<u32>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct ShellSettings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Retention {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_dirs: Option<TaskDirRetention>,
    /// How long kept volumes (`storage-reclaim-policy: Retain`) survive a deleted machine; empty =
    /// `FLEET_RETENTION_VOLUMES`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volumes: Option<String>,
}

/// Durations like `14d`, `12h`, `30m`; passed to the daemon's `MULTICA_GC_*` settings.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct TaskDirRetention {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifacts: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_chat: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct AccountStatus {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub namespace: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conditions: Vec<Condition>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_generation: Option<i64>,
}
