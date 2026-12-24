//! `Machine`: one Multica machine = one 1-replica StatefulSet, namespaced `fleet-<user>`.

use kube::CustomResource;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::common::Condition;

#[derive(CustomResource, Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[kube(
    group = "fleet.multica-community.github.io",
    version = "v1alpha1",
    kind = "Machine",
    namespaced,
    status = "MachineStatus",
    shortname = "fm",
    category = "fleet",
    printcolumn(name = "Phase", type_ = "string", json_path = ".status.phase"),
    printcolumn(name = "Tasks", type_ = "integer", json_path = ".status.activeTasks"),
    printcolumn(name = "Node", type_ = "string", json_path = ".status.node"),
    printcolumn(
        name = "Paused",
        type_ = "boolean",
        json_path = ".spec.paused",
        priority = 1
    ),
    printcolumn(
        name = "Image",
        type_ = "string",
        json_path = ".status.image",
        priority = 1
    )
)]
#[serde(rename_all = "camelCase")]
pub struct MachineSpec {
    /// Runtime name in Multica (`MULTICA_AGENT_RUNTIME_NAME`).
    pub display_name: String,
    /// `MachineProfile` name in `fleet-system`. The profile decides everything else: image, VM,
    /// CLIs, parallel tasks, CPU/memory and volume sizes.
    #[serde(default = "default_profile")]
    pub profile: String,
    /// `true`: 0 replicas, runtimes offline, volumes kept.
    #[serde(default)]
    pub paused: bool,
    /// Where a *new* home (and other backed-up) volume is restored from when the installation
    /// restores on create (`backup.restore`): absent or `self` = this machine's own backup,
    /// `none` = start empty, another machine name of the same account (also a deleted one) =
    /// take over its backup. Existing volumes are never touched.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restore_from: Option<String>,
    /// Restore the existing volumes in place (`backup.restore.inPlaceObjects`): the controller
    /// stops the machine, applies the in-place restore objects, waits for them and starts the
    /// machine again. A new `id` starts a new restore; removing the field cancels a running one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restore_request: Option<RestoreRequest>,
    /// Restart the machine: a new value (the portal writes the request time) drains the daemon
    /// and replaces the pod right away, without waiting for the machine to become idle.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restart_request: Option<String>,
}

/// An in-place restore of the machine's backed-up volumes.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct RestoreRequest {
    /// Unique per request (the portal uses `r-<unix seconds>`); the manual trigger of the restore.
    pub id: String,
    /// RFC 3339: restore the last backup before this time (`{RESTORE_AS_OF}`); empty = latest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub as_of: Option<String>,
    /// Whose backup: `self` (default) or another machine of the account.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
}

/// Progress of the last [`RestoreRequest`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct RestoreStatus {
    pub id: String,
    /// `Stopping`, `Restoring`, `Completed` or `Cancelled`.
    pub phase: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<String>,
}

pub const RESTORE_STOPPING: &str = "Stopping";
pub const RESTORE_RESTORING: &str = "Restoring";
pub const RESTORE_COMPLETED: &str = "Completed";
pub const RESTORE_CANCELLED: &str = "Cancelled";

impl RestoreStatus {
    /// Still running (the machine stays stopped).
    pub fn running(&self) -> bool {
        self.phase == RESTORE_STOPPING || self.phase == RESTORE_RESTORING
    }
}

/// The request still to be carried out: set and not yet completed (or cancelled).
pub fn restore_pending<'a>(
    request: Option<&'a RestoreRequest>,
    status: Option<&RestoreStatus>,
) -> Option<&'a RestoreRequest> {
    let r = request.filter(|r| !r.id.trim().is_empty())?;
    match status {
        Some(s) if s.id == r.id && !s.running() => None,
        _ => Some(r),
    }
}

fn default_profile() -> String {
    "default".into()
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct MachineResources {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_request: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_limit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_request: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_limit: Option<String>,
}

/// Volume sizes (quantities like `100Gi`). Growing works if the storage class allows expansion;
/// the controller never shrinks an existing volume.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct MachineStorage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub home: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub docker: Option<String>,
    /// How `/data` reaches the machine (`FLEET_DATA_VOLUME_MODE` when unset). `Block` needs a Kata
    /// runtime class and a block-capable storage class (`FLEET_DATA_STORAGE_CLASS`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_volume_mode: Option<DataVolumeMode>,
}

/// `volumeMode` of the machine's data PVC. `Filesystem`: the kubelet mounts the volume at `/data`
/// (under Kata through virtio-fs, with a high per-file-operation cost). `Block`: the volume is a raw
/// device (`FLEET_DATA_DEVICE`) that the machine image formats as ext4 and mounts at `/data` inside
/// the guest. Fixed per volume: an existing PVC keeps its mode.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub enum DataVolumeMode {
    #[default]
    Filesystem,
    Block,
}

impl DataVolumeMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Filesystem => "Filesystem",
            Self::Block => "Block",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        [Self::Filesystem, Self::Block]
            .into_iter()
            .find(|m| m.as_str() == s)
    }

    /// Mode of an existing PVC (`spec.volumeMode`; unset = `Filesystem`).
    pub fn of_volume_mode(v: Option<&str>) -> Self {
        if v == Some("Block") {
            Self::Block
        } else {
            Self::Filesystem
        }
    }
}

/// Set on the volumes of a deleted machine when they are kept (`storage-reclaim-policy: Retain`):
/// RFC 3339 time of the release, so the retention sweep knows when to delete them and the portal
/// can show them with their expiry.
pub const RELEASED_ANNOTATION: &str = "fleet.multica-community.github.io/released-at";
/// Label next to [`RELEASED_ANNOTATION`], so the sweep and the portal can list kept volumes cheaply.
pub const RELEASED_LABEL: &str = "fleet.multica-community.github.io/released";
/// Volume suffix → the machine name it belonged to (`web-home` → `web`).
pub const VOLUMES: [&str; 3] = ["home", "data", "docker"];

/// Machine name of a volume claim (`<machine>-home`, `-data`, `-docker`).
pub fn machine_of_pvc(claim: &str) -> Option<&str> {
    claim.rsplit_once('-').and_then(|(machine, volume)| {
        VOLUMES
            .contains(&volume)
            .then_some(machine)
            .filter(|m| !m.is_empty())
    })
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub enum MachinePhase {
    #[default]
    Pending,
    Starting,
    Online,
    UpdatePending,
    Draining,
    Restarting,
    Paused,
    Failed,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeRef {
    /// CLI provider (`claude`, `codex`, ...); empty until looked up in Multica.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub provider: String,
    /// Multica runtime ID, as reported by the daemon's `/health`.
    pub id: String,
    /// Multica workspace the runtime is registered in.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub workspace_id: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct MachineStatus {
    #[serde(default)]
    pub phase: MachinePhase,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub runtimes: Vec<RuntimeRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_tasks: Option<u32>,
    /// What a pending restart would change, e.g. `image`, `resources`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_changes: Vec<String>,
    /// Hash of the applied pod template inputs (detects pending changes).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applied_hash: Option<String>,
    /// RFC 3339 time since when an update waits for the machine to become idle.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub update_waiting_since: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conditions: Vec<Condition>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_generation: Option<i64>,
    /// State of the backed-up volumes, read from the backup objects' status (VolSync
    /// `ReplicationSource`: `lastSyncTime`, `lastSyncDuration`, `latestMoverStatus.result`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub backups: Vec<VolumeBackup>,
    /// The last in-place restore (`spec.restoreRequest`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restore: Option<RestoreStatus>,
    /// The pod the controller last deleted because its pod overhead differed from its
    /// RuntimeClass; kept until a pod has the current overhead (one deletion per pod and value).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overhead_recreate: Option<OverheadRecreate>,
}

/// A machine pod deleted to apply a changed RuntimeClass overhead (`overhead.podFixed`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct OverheadRecreate {
    /// UID of the deleted pod.
    pub pod_uid: String,
    /// The overhead the new pod should get, e.g. `cpu=1, memory=2560Mi`.
    pub overhead: String,
}

/// Backup state of one machine volume.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct VolumeBackup {
    /// `home`, `data` or `docker`.
    pub volume: String,
    /// Kind and name of the backup object the state comes from.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub kind: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
    /// RFC 3339 time of the last successful backup.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_sync_time: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_sync_duration: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_sync_time: Option<String>,
    /// Result of the last mover run (`Successful`, `Failed`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<String>,
    /// Machine whose backup the volume was populated from on create.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restored_from: Option<String>,
}

#[cfg(test)]
mod restore_tests {
    use super::*;

    #[test]
    fn pending_until_completed() {
        let r = RestoreRequest {
            id: "r-1".into(),
            ..Default::default()
        };
        let st = |id: &str, phase: &str| RestoreStatus {
            id: id.into(),
            phase: phase.into(),
            ..Default::default()
        };
        assert!(restore_pending(Some(&r), None).is_some());
        assert!(restore_pending(Some(&r), Some(&st("r-1", RESTORE_RESTORING))).is_some());
        assert!(restore_pending(Some(&r), Some(&st("r-0", RESTORE_COMPLETED))).is_some());
        assert!(restore_pending(Some(&r), Some(&st("r-1", RESTORE_COMPLETED))).is_none());
        assert!(restore_pending(None, Some(&st("r-1", RESTORE_RESTORING))).is_none());
        let empty = RestoreRequest::default();
        assert!(restore_pending(Some(&empty), None).is_none());
    }
}
