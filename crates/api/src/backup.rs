//! Backup hooks for machine volumes (`FLEET_BACKUP_*`), independent of the backup tool.
//!
//! multica-fleet does not back anything up itself. It marks the machine volumes so that whatever
//! backup controller the cluster runs can pick them up:
//!
//! - **labels / annotations** on the selected PVCs — for tools that select claims themselves
//!   (Velero label selectors, K8up `k8up.io/backup`, Longhorn recurring-job labels,
//!   snapscheduler, Kasten policies, …), and on the other machine PVCs to exclude them;
//! - **objects** rendered from a YAML template per selected PVC — for tools that need one object
//!   per claim (VolSync `ReplicationSource`, a `VolumeSnapshot` schedule CR, …). The controller
//!   applies them next to the PVC with the PVC as owner, so they disappear with the volume.
//!
//! For restic-based tools (VolSync) it can also hand out the credentials (`secret_ref` +
//! `repository`: one Secret per PVC with `RESTIC_REPOSITORY` added) and open the mover pods' egress.

use std::collections::BTreeMap;

use serde_json::Value;

/// Volumes of a machine that can be backed up.
pub const BACKUP_VOLUMES: [&str; 3] = ["home", "data", "docker"];

/// Label on every rendered backup object: the PVC it belongs to.
pub const BACKUP_OF_LABEL: &str = "fleet.multica-community.github.io/backup-of";

/// Name of the per-PVC restic Secret (own repository, owned by the PVC).
pub fn restic_secret(pvc: &str) -> String {
    format!("{pvc}-restic")
}

/// Name of the per-PVC restic Secret a restore reads (restore source's repository, owned by the
/// Machine).
pub fn restore_secret(pvc: &str) -> String {
    format!("{pvc}-restic-restore")
}

/// `Machine.spec.restoreFrom` values with a fixed meaning.
pub const RESTORE_SELF: &str = "self";
pub const RESTORE_NONE: &str = "none";

/// Pod labels of the backup tool's mover pods (VolSync).
pub const DEFAULT_MOVER_POD_LABELS: &str = "app.kubernetes.io/created-by=volsync";

/// Placeholder names a template may use, written `{NAME}` or `${NAME}`.
pub const PLACEHOLDERS: [&str; 11] = [
    "NAMESPACE",
    "PVC",
    "MACHINE",
    "ACCOUNT",
    "VOLUME",
    "SIZE",
    "SOURCE_MACHINE",
    "RESTIC_SECRET",
    "STORAGE_CLASS",
    "REQUEST",
    "RESTORE_AS_OF",
];

#[derive(Clone, Debug, Default, PartialEq)]
pub struct BackupConfig {
    /// Machine volumes to back up (`home`, `data`, `docker`); empty = backups off.
    pub volumes: Vec<String>,
    /// Labels / annotations on the selected PVCs.
    pub labels: BTreeMap<String, String>,
    pub annotations: BTreeMap<String, String>,
    /// Labels / annotations on the machine PVCs that are *not* selected (e.g. `k8up.io/backup: "false"`).
    pub exclude_labels: BTreeMap<String, String>,
    pub exclude_annotations: BTreeMap<String, String>,
    /// YAML template (one or more documents) applied per selected PVC; see [`render`].
    pub objects: Option<String>,
    /// Secret in the system namespace with the restic credentials (`AWS_ACCESS_KEY_ID`,
    /// `AWS_SECRET_ACCESS_KEY`, `RESTIC_PASSWORD`, …); copied per PVC with `RESTIC_REPOSITORY`.
    pub secret_ref: Option<String>,
    /// Template of `RESTIC_REPOSITORY` (placeholders as in [`render`]).
    pub repository: Option<String>,
    /// Egress of the mover pods (NetworkPolicy `allow-backup-egress` in every account namespace).
    pub egress: Vec<crate::profile::EgressPreset>,
    /// Labels selecting the mover pods for [`Self::egress`].
    pub mover_pod_labels: BTreeMap<String, String>,
    /// Restore on create: YAML template applied per selected volume *before* its PVC is created
    /// (owner: the Machine), e.g. a VolSync `ReplicationDestination`.
    pub restore_objects: Option<String>,
    /// `dataSourceRef` template of a new PVC (`{apiGroup, kind, name}`); `None` = the first
    /// restore object.
    pub restore_data_source_ref: Option<String>,
    /// In-place restore (`Machine.spec.restoreRequest`): YAML template applied per selected volume
    /// while the machine is stopped, e.g. a VolSync `ReplicationDestination` with
    /// `copyMethod: Direct`, `destinationPVC: {PVC}` and `trigger.manual: {REQUEST}`. Done when
    /// every object's `status.lastManualSync` equals the request id.
    pub restore_in_place_objects: Option<String>,
    /// Forget and prune a volume's restic repository once the volume is gone (machine deleted
    /// under `Delete`, kept volume expired under `Retain`). Off by default: the repository is what
    /// a new machine restores from.
    pub forget_on_delete: bool,
    /// Image of the forget Job (needs `restic` and `sh`).
    pub forget_image: String,
    /// Room in the account quota (`limits.cpu` / `limits.memory`) for one backup/restore mover pod
    /// per machine, added only while backups are enabled; `0` = none.
    pub quota_headroom_cpu: String,
    pub quota_headroom_memory: String,
}

/// Default quota room per machine for its backup mover pod (CPU, memory).
pub const DEFAULT_QUOTA_HEADROOM: (&str, &str) = ("2", "2Gi");

/// Default image of the forget Job.
pub const DEFAULT_FORGET_IMAGE: &str = "docker.io/restic/restic:0.18.0";

/// Name of the forget Job of a volume.
pub fn forget_job(pvc: &str) -> String {
    format!("{pvc}-forget")
}

/// Shell script of the forget Job: forget every snapshot, prune; an empty or missing repository is
/// fine.
pub const FORGET_SCRIPT: &str = "restic cat config >/dev/null 2>&1 || { echo 'no repository'; exit 0; }; ids=$(restic list snapshots) || exit 1; if [ -n \"$ids\" ]; then restic forget --prune $ids; else echo 'no snapshots'; fi";

/// Placeholders a template may use.
#[derive(Clone, Debug, Default)]
pub struct BackupVars<'a> {
    pub namespace: &'a str,
    pub pvc: &'a str,
    pub machine: &'a str,
    pub account: &'a str,
    pub volume: &'a str,
    /// Effective size of the volume (`20Gi`).
    pub size: &'a str,
    /// Machine whose repository is meant: the machine itself for backups, the restore source for
    /// restores.
    pub source_machine: &'a str,
    /// Name of the restic Secret meant for this object (`<pvc>-restic` for backups).
    pub restic_secret: &'a str,
    /// Storage class of the volume (empty = cluster default).
    pub storage_class: &'a str,
    /// In-place restore: the request id (manual trigger) and its `asOf` (empty = latest).
    pub request: &'a str,
    pub restore_as_of: &'a str,
}

impl BackupVars<'_> {
    fn get(&self, name: &str) -> &str {
        match name {
            "NAMESPACE" => self.namespace,
            "PVC" => self.pvc,
            "MACHINE" => self.machine,
            "ACCOUNT" => self.account,
            "VOLUME" => self.volume,
            "SIZE" => self.size,
            "SOURCE_MACHINE" => self.source_machine,
            "RESTIC_SECRET" => self.restic_secret,
            "STORAGE_CLASS" => self.storage_class,
            "REQUEST" => self.request,
            "RESTORE_AS_OF" => self.restore_as_of,
            _ => "",
        }
    }

    /// Replaces `${NAME}` and `{NAME}` of every [`PLACEHOLDERS`] entry. `{…}` needs no escaping
    /// under Flux post-build substitution, which rewrites `${…}` before Helm sees the values.
    pub fn substitute(&self, text: &str) -> String {
        let mut out = text.to_string();
        for name in PLACEHOLDERS {
            let v = self.get(name);
            out = out
                .replace(&format!("${{{name}}}"), v)
                .replace(&format!("{{{name}}}"), v);
        }
        out
    }

    /// Sample values for validating templates at config load.
    pub fn sample() -> BackupVars<'static> {
        BackupVars {
            namespace: "fleet-account",
            pvc: "machine-home",
            machine: "machine",
            account: "account",
            volume: "home",
            size: "20Gi",
            source_machine: "machine",
            restic_secret: "machine-home-restic",
            storage_class: "standard",
            request: "r-1",
            restore_as_of: "",
        }
    }
}

impl BackupConfig {
    pub fn enabled(&self) -> bool {
        !self.volumes.is_empty()
    }

    pub fn selects(&self, volume: &str) -> bool {
        self.volumes.iter().any(|v| v == volume)
    }

    /// Labels and annotations a machine volume gets.
    pub fn metadata_for(
        &self,
        volume: &str,
    ) -> (&BTreeMap<String, String>, &BTreeMap<String, String>) {
        if self.selects(volume) {
            (&self.labels, &self.annotations)
        } else if self.enabled() {
            (&self.exclude_labels, &self.exclude_annotations)
        } else {
            static EMPTY: BTreeMap<String, String> = BTreeMap::new();
            (&EMPTY, &EMPTY)
        }
    }

    /// The template's objects for one PVC (empty without a template).
    pub fn render(&self, vars: &BackupVars) -> Result<Vec<Value>, String> {
        match &self.objects {
            Some(t) => render(t, vars),
            None => Ok(vec![]),
        }
    }

    /// Whether new volumes are populated from a backup.
    pub fn restore_enabled(&self) -> bool {
        self.enabled() && self.restore_objects.is_some()
    }

    /// The restore objects for one new PVC (empty without a restore template). Fields that render
    /// to an empty string are dropped (`storageClassName: "{STORAGE_CLASS}"` → cluster default).
    pub fn render_restore(&self, vars: &BackupVars) -> Result<Vec<Value>, String> {
        match &self.restore_objects {
            Some(t) => render(t, vars).map(prune_empty),
            None => Ok(vec![]),
        }
    }

    /// Whether in-place restores (`Machine.spec.restoreRequest`) are configured.
    pub fn in_place_enabled(&self) -> bool {
        self.enabled() && self.restore_in_place_objects.is_some()
    }

    /// The in-place restore objects for one volume; empty-string fields dropped as in
    /// [`Self::render_restore`] (`restoreAsOf: "{RESTORE_AS_OF}"` → latest backup).
    pub fn render_in_place(&self, vars: &BackupVars) -> Result<Vec<Value>, String> {
        match &self.restore_in_place_objects {
            Some(t) => render(t, vars).map(prune_empty),
            None => Ok(vec![]),
        }
    }

    /// `dataSourceRef` of a new PVC: the configured template, or the first restore object.
    pub fn data_source_ref(&self, vars: &BackupVars) -> Result<Option<Value>, String> {
        if let Some(t) = &self.restore_data_source_ref {
            let v: Value = serde_yaml::from_str(&vars.substitute(t))
                .map_err(|e| format!("restore dataSourceRef: {e}"))?;
            for field in ["kind", "name"] {
                if !v.get(field).is_some_and(Value::is_string) {
                    return Err(format!("restore dataSourceRef: {field} missing"));
                }
            }
            return Ok(Some(v));
        }
        let objs = self.render_restore(vars)?;
        Ok(objs.first().map(|o| {
            let api_version = o["apiVersion"].as_str().unwrap_or_default();
            let mut r = serde_json::json!({
                "kind": o["kind"],
                "name": o["metadata"]["name"],
            });
            if let Some((group, _)) = api_version.split_once('/') {
                r["apiGroup"] = Value::String(group.into());
            }
            r
        }))
    }

    /// Whose repository a new volume of `machine` is restored from: `restoreFrom` absent or
    /// `self` → the machine itself, `none` or empty → nobody (fresh volume), another name → that
    /// machine of the same account (alive or deleted). `Ok(None)` also when restore is off.
    pub fn restore_source(
        &self,
        machine: &str,
        restore_from: Option<&str>,
    ) -> Result<Option<String>, String> {
        if !self.restore_enabled() {
            return Ok(None);
        }
        match restore_from.map(str::trim) {
            None => Ok(Some(machine.to_string())),
            Some(RESTORE_SELF) => Ok(Some(machine.to_string())),
            Some("") | Some(RESTORE_NONE) => Ok(None),
            Some(other) if valid_machine_name(other) => Ok(Some(other.to_string())),
            Some(other) => Err(format!(
                "restoreFrom {other:?}: not self, none or a machine name"
            )),
        }
    }

    /// Whether the controller hands out per-PVC restic Secrets.
    pub fn restic(&self) -> bool {
        self.secret_ref.is_some() && self.repository.is_some()
    }

    /// `RESTIC_REPOSITORY` for one PVC (`None` without `repository`).
    pub fn repository_for(&self, vars: &BackupVars) -> Option<String> {
        self.repository.as_ref().map(|r| vars.substitute(r))
    }
}

/// Backup state of a volume from an applied backup object's status; `None` when the object has no
/// sync state (not a VolSync-like source, or never run).
pub fn volume_backup(volume: &str, obj: &Value) -> Option<crate::machine::VolumeBackup> {
    let st = obj.get("status")?;
    let s = |v: &Value| v.as_str().map(String::from);
    let last_sync_time = st.get("lastSyncTime").and_then(s);
    let result = st
        .get("latestMoverStatus")
        .and_then(|m| m.get("result"))
        .and_then(s);
    if last_sync_time.is_none() && result.is_none() {
        return None;
    }
    Some(crate::machine::VolumeBackup {
        volume: volume.into(),
        kind: obj["kind"].as_str().unwrap_or_default().into(),
        name: obj["metadata"]["name"].as_str().unwrap_or_default().into(),
        last_sync_time,
        last_sync_duration: st.get("lastSyncDuration").and_then(s),
        next_sync_time: st.get("nextSyncTime").and_then(s),
        result,
        restored_from: None,
    })
}

/// Drops mapping entries whose value is an empty string, recursively.
pub fn prune_empty(objs: Vec<Value>) -> Vec<Value> {
    fn prune(v: &mut Value) {
        match v {
            Value::Object(m) => {
                m.retain(|_, v| v.as_str() != Some(""));
                m.values_mut().for_each(prune);
            }
            Value::Array(a) => a.iter_mut().for_each(prune),
            _ => {}
        }
    }
    objs.into_iter()
        .map(|mut o| {
            prune(&mut o);
            o
        })
        .collect()
}

/// An in-place restore object is done for `request` (VolSync: `status.lastManualSync`).
pub fn in_place_done(obj: &Value, request: &str) -> bool {
    obj["status"]["lastManualSync"].as_str() == Some(request)
}

/// A machine name as the portal allows it (DNS label, at most 30 characters).
pub fn valid_machine_name(n: &str) -> bool {
    (1..=30).contains(&n.len())
        && n.starts_with(|c: char| c.is_ascii_lowercase())
        && !n.ends_with('-')
        && n.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Renders a template: replaces the [`PLACEHOLDERS`] (`{PVC}` or `${PVC}`, …), parses every YAML document and checks `apiVersion`, `kind` and `metadata.name`. The namespace
/// is always the PVC's (an owner reference cannot cross namespaces).
pub fn render(template: &str, v: &BackupVars) -> Result<Vec<Value>, String> {
    let text = v.substitute(template);
    let mut out = vec![];
    for (i, doc) in serde_yaml::Deserializer::from_str(&text).enumerate() {
        let value: Value =
            serde::Deserialize::deserialize(doc).map_err(|e| format!("document {}: {e}", i + 1))?;
        if value.is_null() {
            continue; // empty document (`---` at the end)
        }
        let Value::Object(mut obj) = value else {
            return Err(format!("document {}: not a mapping", i + 1));
        };
        for field in ["apiVersion", "kind"] {
            if !obj.get(field).is_some_and(Value::is_string) {
                return Err(format!("document {}: {field} missing", i + 1));
            }
        }
        let meta = obj
            .entry("metadata")
            .or_insert_with(|| Value::Object(Default::default()));
        let Value::Object(meta) = meta else {
            return Err(format!("document {}: metadata is not a mapping", i + 1));
        };
        if !meta.get("name").is_some_and(Value::is_string) {
            return Err(format!("document {}: metadata.name missing", i + 1));
        }
        meta.insert("namespace".into(), Value::String(v.namespace.into()));
        let labels = meta
            .entry("labels")
            .or_insert_with(|| Value::Object(Default::default()));
        if let Value::Object(labels) = labels {
            labels.insert(BACKUP_OF_LABEL.into(), Value::String(v.pvc.into()));
        }
        out.push(Value::Object(obj));
    }
    Ok(out)
}

/// Parses a `FLEET_BACKUP_*_LABELS` / `_ANNOTATIONS` value: a JSON object of strings, or
/// `key=value,key2=value2`.
pub fn parse_string_map(v: &str) -> Option<BTreeMap<String, String>> {
    let v = v.trim();
    if v.starts_with('{') {
        let map: serde_json::Map<String, Value> = serde_json::from_str(v).ok()?;
        return map
            .into_iter()
            .map(|(k, v)| match v {
                Value::String(s) => Some((k, s)),
                Value::Bool(b) => Some((k, b.to_string())),
                Value::Number(n) => Some((k, n.to_string())),
                _ => None,
            })
            .collect();
    }
    v.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|kv| {
            let (k, v) = kv.split_once('=')?;
            let k = k.trim();
            (!k.is_empty()).then(|| (k.to_string(), v.trim().to_string()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vars() -> BackupVars<'static> {
        BackupVars {
            namespace: "fleet-alice",
            pvc: "web-home",
            machine: "web",
            account: "alice",
            volume: "home",
            size: "20Gi",
            source_machine: "old",
            restic_secret: "web-home-restic",
            storage_class: "zfs",
            request: "r-9",
            restore_as_of: "",
        }
    }

    #[test]
    fn in_place_template_drops_empty_fields() {
        let c = BackupConfig {
            volumes: vec!["home".into()],
            restore_in_place_objects: Some("apiVersion: volsync.backube/v1alpha1\nkind: ReplicationDestination\nmetadata: {name: \"{PVC}-restore-now\"}\nspec:\n  trigger: {manual: \"{REQUEST}\"}\n  restic: {destinationPVC: \"{PVC}\", copyMethod: Direct, restoreAsOf: \"{RESTORE_AS_OF}\"}\n".into()),
            ..Default::default()
        };
        assert!(c.in_place_enabled());
        let o = &c.render_in_place(&vars()).unwrap()[0];
        assert_eq!(o["spec"]["trigger"]["manual"], "r-9");
        assert_eq!(o["spec"]["restic"]["destinationPVC"], "web-home");
        assert!(o["spec"]["restic"].get("restoreAsOf").is_none());
        let v = BackupVars {
            restore_as_of: "2026-12-18T00:00:00Z",
            ..vars()
        };
        let o = &c.render_in_place(&v).unwrap()[0];
        assert_eq!(o["spec"]["restic"]["restoreAsOf"], "2026-12-18T00:00:00Z");
        assert!(!in_place_done(o, "r-9"));
        assert!(in_place_done(
            &serde_json::json!({"status": {"lastManualSync": "r-9"}}),
            "r-9"
        ));
    }

    #[test]
    fn both_placeholder_syntaxes() {
        let t = "apiVersion: v1\nkind: X\nmetadata: {name: \"{PVC}-r\"}\nspec: {a: \"${PVC}\", s: \"{SIZE}\", m: \"{SOURCE_MACHINE}\", r: \"{RESTIC_SECRET}\", c: \"{STORAGE_CLASS}\", n: \"{NAMESPACE}/{ACCOUNT}/{MACHINE}/{VOLUME}\"}";
        let o = &render(t, &vars()).unwrap()[0];
        assert_eq!(o["metadata"]["name"], "web-home-r");
        assert_eq!(o["spec"]["a"], "web-home");
        assert_eq!(o["spec"]["s"], "20Gi");
        assert_eq!(o["spec"]["m"], "old");
        assert_eq!(o["spec"]["r"], "web-home-restic");
        assert_eq!(o["spec"]["c"], "zfs");
        assert_eq!(o["spec"]["n"], "fleet-alice/alice/web/home");
    }

    const RD: &str = "apiVersion: volsync.backube/v1alpha1\nkind: ReplicationDestination\nmetadata: {name: \"{PVC}-restore\"}\nspec:\n  trigger: {manual: restore-once}\n  restic: {repository: \"{RESTIC_SECRET}\", capacity: \"{SIZE}\"}\n";

    fn restore_cfg() -> BackupConfig {
        BackupConfig {
            volumes: vec!["home".into()],
            restore_objects: Some(RD.into()),
            ..Default::default()
        }
    }

    #[test]
    fn volume_backup_from_status() {
        let o = serde_json::json!({
            "kind": "ReplicationSource",
            "metadata": {"name": "web-home"},
            "status": {"lastSyncTime": "2026-12-19T06:00:00Z", "lastSyncDuration": "1m2s",
                "nextSyncTime": "2026-12-19T12:00:00Z",
                "latestMoverStatus": {"result": "Successful", "logs": "..."}},
        });
        let b = volume_backup("home", &o).unwrap();
        assert_eq!(b.kind, "ReplicationSource");
        assert_eq!(b.last_sync_time.as_deref(), Some("2026-12-19T06:00:00Z"));
        assert_eq!(b.last_sync_duration.as_deref(), Some("1m2s"));
        assert_eq!(b.result.as_deref(), Some("Successful"));
        assert!(volume_backup("home", &serde_json::json!({"kind": "X", "status": {}})).is_none());
        assert!(volume_backup("home", &serde_json::json!({"kind": "X"})).is_none());
    }

    #[test]
    fn restore_source_resolution() {
        let c = restore_cfg();
        assert_eq!(c.restore_source("web", None), Ok(Some("web".into())));
        assert_eq!(
            c.restore_source("web", Some("self")),
            Ok(Some("web".into()))
        );
        assert_eq!(c.restore_source("web", Some("old")), Ok(Some("old".into())));
        assert_eq!(c.restore_source("web", Some("none")), Ok(None));
        assert_eq!(c.restore_source("web", Some("")), Ok(None));
        assert!(c.restore_source("web", Some("../x")).is_err());
        assert_eq!(
            BackupConfig::default().restore_source("web", Some("old")),
            Ok(None)
        );
    }

    #[test]
    fn data_source_ref_from_first_restore_object_or_template() {
        let mut c = restore_cfg();
        let r = c.data_source_ref(&vars()).unwrap().unwrap();
        assert_eq!(r["apiGroup"], "volsync.backube");
        assert_eq!(r["kind"], "ReplicationDestination");
        assert_eq!(r["name"], "web-home-restore");
        let o = &c.render_restore(&vars()).unwrap()[0];
        assert_eq!(o["spec"]["restic"]["capacity"], "20Gi");
        assert_eq!(o["spec"]["restic"]["repository"], "web-home-restic");
        c.restore_data_source_ref = Some(
            "{apiGroup: volsync.backube, kind: ReplicationDestination, name: \"{PVC}-x\"}".into(),
        );
        assert_eq!(
            c.data_source_ref(&vars()).unwrap().unwrap()["name"],
            "web-home-x"
        );
        c.restore_data_source_ref = Some("{apiGroup: a}".into());
        assert!(c.data_source_ref(&vars()).is_err());
        assert_eq!(BackupConfig::default().data_source_ref(&vars()), Ok(None));
    }

    #[test]
    fn repository_per_pvc() {
        let c = BackupConfig {
            secret_ref: Some("volsync-restic".into()),
            repository: Some(
                "s3:http://s3:3900/volsync/fleet/{ACCOUNT}/{SOURCE_MACHINE}-{VOLUME}".into(),
            ),
            ..Default::default()
        };
        assert!(c.restic());
        assert_eq!(
            c.repository_for(&vars()).unwrap(),
            "s3:http://s3:3900/volsync/fleet/alice/old-home"
        );
        assert!(!BackupConfig::default().restic());
        assert_eq!(restic_secret("web-home"), "web-home-restic");
    }

    #[test]
    fn string_maps_as_json_or_pairs() {
        let want = BTreeMap::from([
            ("k8up.io/backup".to_string(), "true".to_string()),
            ("a".to_string(), "1".to_string()),
        ]);
        assert_eq!(
            parse_string_map(r#"{"k8up.io/backup": true, "a": 1}"#),
            Some(want.clone())
        );
        assert_eq!(parse_string_map("k8up.io/backup=true, a=1"), Some(want));
        assert_eq!(parse_string_map(""), Some(BTreeMap::new()));
        assert_eq!(parse_string_map("novalue"), None);
        assert_eq!(parse_string_map(r#"{"a": {"b": 1}}"#), None);
    }

    #[test]
    fn template_renders_per_pvc() {
        let t = "apiVersion: volsync.backube/v1alpha1\nkind: ReplicationSource\nmetadata:\n  name: ${PVC}-backup\n  namespace: elsewhere\nspec:\n  sourcePVC: ${PVC}\n  restic: {repository: restic-${ACCOUNT}-${MACHINE}-${VOLUME}}\n---\n";
        let objs = render(t, &vars()).unwrap();
        assert_eq!(objs.len(), 1);
        let o = &objs[0];
        assert_eq!(o["metadata"]["name"], "web-home-backup");
        assert_eq!(o["metadata"]["namespace"], "fleet-alice");
        assert_eq!(o["metadata"]["labels"][BACKUP_OF_LABEL], "web-home");
        assert_eq!(o["spec"]["sourcePVC"], "web-home");
        assert_eq!(o["spec"]["restic"]["repository"], "restic-alice-web-home");
    }

    #[test]
    fn template_errors() {
        assert!(render("kind: X\nmetadata: {name: a}", &vars()).is_err());
        assert!(render("apiVersion: v1\nkind: X", &vars()).is_err());
        assert!(render("- a", &vars()).is_err());
        assert!(render("a: [", &vars()).is_err());
    }

    #[test]
    fn metadata_for_selected_and_other_volumes() {
        let c = BackupConfig {
            volumes: vec!["home".into()],
            annotations: BTreeMap::from([("k8up.io/backup".into(), "true".into())]),
            exclude_annotations: BTreeMap::from([("k8up.io/backup".into(), "false".into())]),
            ..Default::default()
        };
        assert_eq!(c.metadata_for("home").1["k8up.io/backup"], "true");
        assert_eq!(c.metadata_for("data").1["k8up.io/backup"], "false");
        let off = BackupConfig {
            exclude_annotations: c.exclude_annotations.clone(),
            ..Default::default()
        };
        assert!(off.metadata_for("data").1.is_empty());
    }
}
