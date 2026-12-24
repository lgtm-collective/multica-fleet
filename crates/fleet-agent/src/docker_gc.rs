//! Automatic Docker prune: removes what Docker holds that nobody used for a while (default 5 days).
//!
//! Runs when a task starts while a disk is short of free space ([`crate::maintenance`]), before
//! the workspace cleanup, and does not stop early once enough is free. Docker's `until` filter
//! compares the *creation* time, which would delete a two-week-old upstream image that ran
//! yesterday, so the last use is worked out here:
//!
//! | Object | Removed when |
//! |---|---|
//! | containers | not running / paused / restarting, and the last of `Created`, `StartedAt`, `FinishedAt` is older than the limit (`docker rm`, volumes kept) |
//! | images | no remaining container uses it and its last use is older than the limit (`docker rmi` per tag, never `-f`) |
//! | build cache | `docker builder prune -f --filter until=<h>h` (BuildKit's `until` is the last use) |
//! | networks | `docker network prune -f --filter until=<h>h` (unused ones only) |
//! | volumes | never (they hold data) |
//!
//! Docker records no last use of an image, so a small ledger file ([`Ledger`], on the data disk)
//! keeps `first_seen` and `last_used` per image ID: [`Gc::observe`] (every few minutes) marks the
//! images of running containers as used now and new images as first seen now. An image's last use
//! is the latest of those two and of the start / finish of any container left that uses it, so a
//! freshly pulled image (and, after the rollout, every existing one) is kept for the full limit.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::clock;

/// One `docker` call (a big `rmi` or `builder prune` can take a while).
const DOCKER_TIMEOUT: Duration = Duration::from_secs(300);
/// At most one automatic prune per this long, so a disk that stays full for other reasons does not
/// run `docker` on every task start.
pub const COOLDOWN: Duration = Duration::from_secs(3600);
/// How often [`spawn_observer`] records the images of running containers.
pub const OBSERVE_EVERY: Duration = Duration::from_secs(300);
pub const DEFAULT_LEDGER: &str = "/data/.fleet-agent/docker-images.json";
pub const DEFAULT_DATA_ROOT: &str = "/data/docker";

/// Unix seconds (whole, so the JSON file round-trips exactly); `last_used` 0 = never seen running.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct Seen {
    pub first_seen: i64,
    #[serde(default)]
    pub last_used: i64,
}

/// Image ID → when fleet-agent first saw it and last saw a running container use it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Ledger {
    #[serde(default)]
    pub images: BTreeMap<String, Seen>,
}

impl Ledger {
    /// A missing or unreadable file is an empty ledger (every image counts as first seen now).
    pub fn load(path: &Path) -> Ledger {
        std::fs::read(path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    /// Writes through a temporary file next to `path`, so a crash never leaves half a file.
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec(self)?)?;
        std::fs::rename(&tmp, path)
    }

    /// `all`: every image Docker has now; `running`: images of running containers. Images that are
    /// gone are dropped.
    pub fn observe(&mut self, all: &[String], running: &[String], now: f64) {
        let now = now as i64;
        for id in all.iter().chain(running) {
            self.images.entry(id.clone()).or_insert(Seen {
                first_seen: now,
                last_used: 0,
            });
        }
        for id in running {
            if let Some(s) = self.images.get_mut(id) {
                s.last_used = now;
            }
        }
        let keep: HashSet<&String> = all.iter().chain(running).collect();
        self.images.retain(|id, _| keep.contains(id));
    }
}

/// What [`pick`] decided: container IDs (with names for the log) and image references.
#[derive(Debug, Default, PartialEq)]
pub struct Plan {
    /// `(id, name)`
    pub containers: Vec<(String, String)>,
    /// `(id, references to pass to docker rmi)`: the tags, or the ID of an untagged image.
    pub images: Vec<(String, Vec<String>)>,
}

fn ts(v: &Value) -> f64 {
    v.as_str()
        .and_then(clock::parse_rfc3339)
        .unwrap_or(f64::NEG_INFINITY)
}

/// Last activity of a container from `docker container inspect`: latest of created, started,
/// finished (a never started container has `0001-01-01` there).
fn container_last(c: &Value) -> f64 {
    ts(&c["Created"])
        .max(ts(&c["State"]["StartedAt"]))
        .max(ts(&c["State"]["FinishedAt"]))
}

fn container_active(c: &Value) -> bool {
    let s = &c["State"];
    s["Running"].as_bool().unwrap_or(false)
        || s["Paused"].as_bool().unwrap_or(false)
        || s["Restarting"].as_bool().unwrap_or(false)
        || matches!(
            s["Status"].as_str(),
            Some("running" | "paused" | "restarting" | "removing")
        )
}

/// Decides what to remove. `containers` / `images` are the arrays `docker container inspect` /
/// `docker image inspect` print; `unused`: seconds without use after which an object goes.
/// Anything unclear (no ID, unknown state) is kept.
pub fn pick(
    containers: &[Value],
    images: &[Value],
    ledger: &Ledger,
    now: f64,
    unused: f64,
) -> Plan {
    let cutoff = now - unused;
    let mut plan = Plan::default();
    let mut remaining: Vec<&Value> = vec![];
    for c in containers {
        let Some(id) = c["Id"].as_str().filter(|s| !s.is_empty()) else {
            continue;
        };
        if !container_active(c) && c["State"].is_object() && container_last(c) < cutoff {
            let name = c["Name"].as_str().unwrap_or("").trim_start_matches('/');
            plan.containers.push((id.to_string(), name.to_string()));
        } else {
            remaining.push(c);
        }
    }
    for img in images {
        let Some(id) = img["Id"].as_str().filter(|s| !s.is_empty()) else {
            continue;
        };
        let users: Vec<&&Value> = remaining
            .iter()
            .filter(|c| c["Image"].as_str() == Some(id))
            .collect();
        if !users.is_empty() {
            continue;
        }
        // not in the ledger: appeared since the last observation, i.e. just now
        let Some(seen) = ledger.images.get(id) else {
            continue;
        };
        let used_by_removed = plan
            .containers
            .iter()
            .filter_map(|(cid, _)| containers.iter().find(|c| c["Id"].as_str() == Some(cid)))
            .filter(|c| c["Image"].as_str() == Some(id))
            .map(container_last)
            .fold(f64::NEG_INFINITY, f64::max);
        let last = (seen.first_seen.max(seen.last_used) as f64).max(used_by_removed);
        if last >= cutoff {
            continue;
        }
        let tags: Vec<String> = img["RepoTags"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|t| t.as_str())
            .filter(|t| !t.is_empty() && *t != "<none>:<none>")
            .map(String::from)
            .collect();
        let refs = if tags.is_empty() {
            vec![id.to_string()]
        } else {
            tags
        };
        plan.images.push((id.to_string(), refs));
    }
    plan
}

/// The automatic Docker prune of one machine.
pub struct Gc {
    /// `docker` program (a path in tests).
    pub docker: String,
    /// Remove what was not used for this many seconds.
    pub unused: f64,
    /// Docker's data root: its file system is checked for free space too.
    pub data_root: PathBuf,
    pub ledger_path: PathBuf,
    ledger: tokio::sync::Mutex<Ledger>,
    last_prune: std::sync::Mutex<Option<Instant>>,
}

fn words(text: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    text.split_whitespace()
        .filter(|w| seen.insert(*w))
        .map(String::from)
        .collect()
}

impl Gc {
    pub fn new(docker: String, unused_days: u32, data_root: PathBuf, ledger_path: PathBuf) -> Gc {
        let ledger = Ledger::load(&ledger_path);
        Gc {
            docker,
            unused: f64::from(unused_days) * 86400.0,
            data_root,
            ledger_path,
            ledger: tokio::sync::Mutex::new(ledger),
            last_prune: std::sync::Mutex::new(None),
        }
    }

    async fn run(&self, args: &[String]) -> Result<String, String> {
        let run = tokio::process::Command::new(&self.docker)
            .args(args)
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .output();
        let what = || format!("docker {}", args.join(" "));
        match tokio::time::timeout(DOCKER_TIMEOUT, run).await {
            Ok(Ok(o)) if o.status.success() => Ok(String::from_utf8_lossy(&o.stdout).into_owned()),
            Ok(Ok(o)) => Err(format!(
                "{}: {}",
                what(),
                String::from_utf8_lossy(&o.stderr).trim()
            )),
            Ok(Err(e)) => Err(format!("{}: {e}", what())),
            Err(_) => Err(format!("{}: timed out", what())),
        }
    }

    async fn docker(&self, args: &[&str]) -> Result<String, String> {
        self.run(&args.iter().map(|s| s.to_string()).collect::<Vec<_>>())
            .await
    }

    /// `docker <first...> <ids...>`, nothing when `ids` is empty.
    async fn with_ids(&self, first: &[&str], ids: &[String]) -> Result<String, String> {
        if ids.is_empty() {
            return Ok(String::new());
        }
        let mut a: Vec<String> = first.iter().map(|s| s.to_string()).collect();
        a.extend(ids.iter().cloned());
        self.run(&a).await
    }

    /// Daemon reachable (`docker info`).
    pub async fn available(&self) -> bool {
        self.docker(&["info", "--format", "{{.ServerVersion}}"])
            .await
            .is_ok()
    }

    /// Records the images of running containers as used now (and new images as first seen now),
    /// then saves the ledger.
    pub async fn observe(&self, now: f64) -> Result<(), String> {
        let running = words(&self.docker(&["ps", "-q", "--no-trunc"]).await?);
        let used = words(
            &self
                .with_ids(
                    &["container", "inspect", "--format", "{{.Image}}"],
                    &running,
                )
                .await?,
        );
        let all = words(&self.docker(&["image", "ls", "-q", "--no-trunc"]).await?);
        let mut ledger = self.ledger.lock().await;
        ledger.observe(&all, &used, now);
        if let Err(e) = ledger.save(&self.ledger_path) {
            tracing::warn!(path = %self.ledger_path.display(), error = %e, "cannot save the Docker image ledger");
        }
        Ok(())
    }

    /// `true` once per [`COOLDOWN`]: the caller may prune now.
    pub fn take_turn(&self) -> bool {
        let mut last = self.last_prune.lock().unwrap_or_else(|e| e.into_inner());
        if last.is_some_and(|t| t.elapsed() < COOLDOWN) {
            return false;
        }
        *last = Some(Instant::now());
        true
    }

    /// Removes every container, image, build cache entry and network unused for [`Self::unused`].
    /// Does not stop when enough space is free. `Err` only when Docker could not be asked at all.
    pub async fn prune(&self, now: f64) -> Result<Value, String> {
        self.observe(now).await?;
        let cids = words(&self.docker(&["ps", "-a", "-q", "--no-trunc"]).await?);
        let containers: Vec<Value> = match self.with_ids(&["container", "inspect"], &cids).await {
            Ok(out) if !out.trim().is_empty() => {
                serde_json::from_str(&out).map_err(|e| format!("docker container inspect: {e}"))?
            }
            Ok(_) => vec![],
            Err(e) => return Err(e),
        };
        let iids = words(&self.docker(&["image", "ls", "-q", "--no-trunc"]).await?);
        let images: Vec<Value> = match self.with_ids(&["image", "inspect"], &iids).await {
            Ok(out) if !out.trim().is_empty() => {
                serde_json::from_str(&out).map_err(|e| format!("docker image inspect: {e}"))?
            }
            Ok(_) => vec![],
            Err(e) => return Err(e),
        };
        let plan = {
            let ledger = self.ledger.lock().await;
            pick(&containers, &images, &ledger, now, self.unused)
        };
        let (mut removed, mut failed) = (vec![], vec![]);
        for (id, name) in &plan.containers {
            let short = &id[..id.len().min(12)];
            let label = if name.is_empty() {
                format!("container {short}")
            } else {
                format!("container {name}")
            };
            match self.docker(&["rm", id]).await {
                Ok(_) => removed.push(label),
                Err(e) => failed.push(json!({"object": label, "error": e})),
            }
        }
        for (_, refs) in &plan.images {
            let label = format!("image {}", refs.join(" "));
            match self.with_ids(&["rmi"], refs).await {
                Ok(_) => removed.push(label),
                Err(e) => failed.push(json!({"object": label, "error": e})),
            }
        }
        let until = format!("until={}h", (self.unused / 3600.0).round() as u64);
        let mut reclaimed = vec![];
        for what in ["builder", "network"] {
            match self
                .docker(&[what, "prune", "-f", "--filter", &until])
                .await
            {
                Ok(out) => {
                    if let Some(line) = out.lines().rev().find(|l| l.contains("reclaimed")) {
                        reclaimed.push(format!("{what}: {}", line.trim()));
                    }
                }
                Err(e) => failed.push(json!({"object": what, "error": e})),
            }
        }
        Ok(json!({"removed": removed, "failed": failed, "reclaimed": reclaimed}))
    }
}

/// Records the images of running containers every [`OBSERVE_EVERY`] (quietly nothing while the
/// daemon is not reachable).
pub fn spawn_observer(gc: std::sync::Arc<Gc>) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(OBSERVE_EVERY);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            if let Err(e) = gc.observe(clock::now()).await {
                tracing::debug!(error = %e, "Docker image ledger not updated");
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: f64 = 86400.0;
    const NOW: f64 = 1_800_000_000.0;
    const NEVER: &str = "0001-01-01T00:00:00Z";

    fn at(days_ago: f64) -> String {
        clock::utc_z(NOW - days_ago * DAY)
    }

    fn container(id: &str, image: &str, status: &str, created: &str, finished: &str) -> Value {
        json!({
            "Id": id, "Name": format!("/{id}"), "Image": image, "Created": created,
            "State": {"Status": status, "Running": status == "running", "Paused": false,
                      "Restarting": false, "StartedAt": created, "FinishedAt": finished}
        })
    }

    fn image(id: &str, tags: &[&str]) -> Value {
        json!({"Id": id, "RepoTags": tags, "Created": at(30.0)})
    }

    fn ledger(entries: &[(&str, f64, f64)]) -> Ledger {
        Ledger {
            images: entries
                .iter()
                .map(|(id, first, last)| {
                    (
                        id.to_string(),
                        Seen {
                            first_seen: (NOW - first * DAY) as i64,
                            last_used: if *last < 0.0 {
                                0
                            } else {
                                (NOW - last * DAY) as i64
                            },
                        },
                    )
                })
                .collect(),
        }
    }

    #[test]
    fn picks_only_what_was_unused_for_the_limit() {
        let containers = [
            container("run", "sha256:a", "running", &at(20.0), NEVER),
            container("old", "sha256:b", "exited", &at(20.0), &at(6.0)),
            container("young", "sha256:c", "exited", &at(20.0), &at(1.0)),
            container("never", "sha256:d", "created", &at(7.0), NEVER),
        ];
        let images = [
            image("sha256:a", &["postgres:16"]),
            image("sha256:b", &["app:old", "app:latest"]),
            image("sha256:c", &["redis:7"]),
            image("sha256:d", &[]),
            image("sha256:fresh", &["new:1"]),
            image("sha256:stale", &["stale:1"]),
            image("sha256:unknown", &["x:1"]),
            image("sha256:usedlately", &["y:1"]),
        ];
        let l = ledger(&[
            ("sha256:a", 20.0, 0.0),
            ("sha256:b", 20.0, 6.0),
            ("sha256:c", 20.0, -1.0),
            ("sha256:d", 8.0, -1.0),
            ("sha256:fresh", 1.0, -1.0),
            ("sha256:stale", 10.0, -1.0),
            ("sha256:usedlately", 10.0, 2.0),
        ]);
        let plan = pick(&containers, &images, &l, NOW, 5.0 * DAY);
        assert_eq!(
            plan.containers,
            vec![
                ("old".to_string(), "old".to_string()),
                ("never".to_string(), "never".to_string())
            ],
            "running and recently stopped containers stay"
        );
        assert_eq!(
            plan.images,
            vec![
                (
                    "sha256:b".to_string(),
                    vec!["app:old".to_string(), "app:latest".to_string()]
                ),
                ("sha256:d".to_string(), vec!["sha256:d".to_string()]),
                ("sha256:stale".to_string(), vec!["stale:1".to_string()]),
            ],
            "kept: a (running), c (young container), fresh pull, unknown, used lately"
        );
    }

    #[test]
    fn a_removed_container_that_ran_lately_keeps_its_image() {
        // the container is old enough (6 days), its image was last seen by the ledger 10 days ago
        // but the container finished 6 days ago: the image's last use is that finish, still old
        let containers = [container("c", "sha256:i", "exited", &at(9.0), &at(6.0))];
        let images = [image("sha256:i", &["i:1"])];
        let l = ledger(&[("sha256:i", 10.0, -1.0)]);
        let plan = pick(&containers, &images, &l, NOW, 5.0 * DAY);
        assert_eq!(plan.images.len(), 1);
        // with a 7-day limit the container stays and so does the image
        let plan = pick(&containers, &images, &l, NOW, 7.0 * DAY);
        assert_eq!(plan, Plan::default());
    }

    #[test]
    fn ledger_observes_and_forgets() {
        let mut l = Ledger::default();
        let ids = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        l.observe(&ids(&["a", "b"]), &ids(&["a"]), 100.0);
        assert_eq!(
            l.images["a"],
            Seen {
                first_seen: 100,
                last_used: 100
            }
        );
        assert_eq!(l.images["b"].last_used, 0);
        l.observe(&ids(&["a", "c"]), &[], 200.0);
        assert_eq!(l.images["a"].first_seen, 100, "first_seen is kept");
        assert_eq!(l.images["a"].last_used, 100);
        assert_eq!(l.images["c"].first_seen, 200);
        assert!(!l.images.contains_key("b"), "gone images are dropped");

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub/ledger.json");
        l.save(&path).unwrap();
        assert_eq!(Ledger::load(&path), l);
        assert_eq!(Ledger::load(&dir.path().join("missing")), Ledger::default());
    }

    #[tokio::test]
    async fn prune_runs_docker() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let now = clock::now();
        let ago = |d: f64| clock::utc_z(now - d * DAY);
        let containers = json!([
            {"Id": "c1", "Name": "/web", "Image": "sha256:img1", "Created": ago(20.0),
             "State": {"Status": "running", "Running": true, "StartedAt": ago(20.0), "FinishedAt": NEVER}},
            {"Id": "c2", "Name": "/job", "Image": "sha256:img2", "Created": ago(9.0),
             "State": {"Status": "exited", "Running": false, "StartedAt": ago(9.0), "FinishedAt": ago(6.0)}}
        ]);
        let images = json!([
            {"Id": "sha256:img1", "RepoTags": ["web:1"]},
            {"Id": "sha256:img2", "RepoTags": ["job:1"]}
        ]);
        std::fs::write(dir.path().join("containers.json"), containers.to_string()).unwrap();
        std::fs::write(dir.path().join("images.json"), images.to_string()).unwrap();
        let d = dir.path().display();
        let script = format!(
            r#"#!/bin/sh
echo "$*" >> {d}/calls
case "$*" in
  "info "*) echo 27.0 ;;
  "ps -q --no-trunc") echo c1 ;;
  "ps -a -q --no-trunc") printf 'c1\nc2\n' ;;
  "container inspect --format {{{{.Image}}}} c1") echo sha256:img1 ;;
  "container inspect c1 c2") cat {d}/containers.json ;;
  "image ls -q --no-trunc") printf 'sha256:img1\nsha256:img2\nsha256:img1\n' ;;
  "image inspect sha256:img1 sha256:img2") cat {d}/images.json ;;
  "builder prune"*) echo "Total reclaimed space: 1.5GB" ;;
  "network prune"*) ;;
  "rm c2"|"rmi job:1") ;;
  *) echo "unexpected: $*" >&2; exit 1 ;;
esac
"#
        );
        let docker = dir.path().join("docker");
        std::fs::write(&docker, script).unwrap();
        std::fs::set_permissions(&docker, std::fs::Permissions::from_mode(0o755)).unwrap();
        let ledger_path = dir.path().join("ledger.json");
        Ledger {
            images: [(
                "sha256:img2".to_string(),
                Seen {
                    first_seen: (now - 10.0 * DAY) as i64,
                    last_used: 0,
                },
            )]
            .into(),
        }
        .save(&ledger_path)
        .unwrap();
        let gc = Gc::new(
            docker.display().to_string(),
            5,
            dir.path().into(),
            ledger_path.clone(),
        );
        assert!(gc.available().await);
        let r = gc.prune(now).await.unwrap();
        assert_eq!(r["failed"], json!([]), "{r}");
        assert_eq!(r["removed"], json!(["container job", "image job:1"]));
        assert_eq!(
            r["reclaimed"],
            json!(["builder: Total reclaimed space: 1.5GB"])
        );
        let calls = std::fs::read_to_string(dir.path().join("calls")).unwrap();
        assert!(
            calls.contains("builder prune -f --filter until=120h"),
            "{calls}"
        );
        assert!(
            calls.contains("network prune -f --filter until=120h"),
            "{calls}"
        );
        assert!(!calls.contains("volume"), "{calls}");
        assert!(
            !calls.contains("-f sha256") && !calls.contains("rmi -f"),
            "{calls}"
        );
        let l = Ledger::load(&ledger_path);
        assert_eq!(
            l.images["sha256:img1"].last_used, now as i64,
            "running image marked used"
        );
        assert_eq!(
            l.images["sha256:img2"].first_seen,
            (now - 10.0 * DAY) as i64
        );

        assert!(gc.take_turn());
        assert!(!gc.take_turn(), "cooldown");
    }
}
