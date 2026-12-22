//! Health and Prometheus metrics of the controller (`FLEET_CONTROLLER_LISTEN`).
//!
//! - `GET /healthz` (liveness): both reconcile loops run, and the loops that have objects have
//!   reconciled recently. Machines requeue at least every minute and accounts at least every
//!   10 minutes, so a loop that is silent much longer while it has objects is stuck (a hung watch).
//! - `GET /readyz`: the server is up and both loops started.
//! - `GET /metrics`: Prometheus text format, written by hand (a handful of gauges and counters).

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use api::MachinePhase;

/// Liveness fails when a loop with objects has not reconciled for this long.
pub const MACHINE_STALE: Duration = Duration::from_secs(5 * 60);
pub const ACCOUNT_STALE: Duration = Duration::from_secs(30 * 60);

const PHASES: [MachinePhase; 8] = [
    MachinePhase::Pending,
    MachinePhase::Starting,
    MachinePhase::Online,
    MachinePhase::UpdatePending,
    MachinePhase::Draining,
    MachinePhase::Restarting,
    MachinePhase::Paused,
    MachinePhase::Failed,
];

/// Last known state of one machine.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MachineMetrics {
    pub phase: MachinePhase,
    pub active_tasks: Option<u32>,
    /// Unix seconds since when an update waits for the machine to become idle.
    pub update_waiting_since: Option<u64>,
    /// Unix seconds since when the deletion runs (finalizer not done yet).
    pub deleting_since: Option<u64>,
    /// `(volume, unix seconds of the last successful backup)`.
    pub backups: Vec<(String, u64)>,
}

#[derive(Default)]
pub struct Loop {
    pub running: AtomicBool,
    pub reconciles: AtomicU64,
    pub errors: AtomicU64,
    /// Unix seconds of the last reconcile (ok or failed); the start time before the first one.
    pub last: AtomicU64,
}

impl Loop {
    pub fn start(&self) {
        self.last.store(now(), Ordering::Relaxed);
        self.running.store(true, Ordering::Relaxed);
    }
    pub fn stop(&self) {
        self.running.store(false, Ordering::Relaxed);
    }
    pub fn reconciled(&self, ok: bool) {
        self.reconciles.fetch_add(1, Ordering::Relaxed);
        if !ok {
            self.errors.fetch_add(1, Ordering::Relaxed);
        }
        self.last.store(now(), Ordering::Relaxed);
    }
}

#[derive(Default)]
pub struct Metrics {
    pub machines_loop: Loop,
    pub accounts_loop: Loop,
    pub skillsets_loop: Loop,
    /// `(namespace, name)` → state.
    machines: Mutex<BTreeMap<(String, String), MachineMetrics>>,
    accounts: Mutex<std::collections::BTreeSet<String>>,
    /// Backup objects applied / failed (`FLEET_BACKUP_OBJECTS`).
    pub backup_objects_applied: AtomicU64,
    pub backup_objects_failed: AtomicU64,
}

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Unix seconds of an RFC 3339 timestamp as the controller writes it (`Timestamp::to_string`).
pub fn unix_of(ts: &str) -> Option<u64> {
    ts.parse::<k8s_openapi::jiff::Timestamp>()
        .ok()
        .and_then(|t| u64::try_from(t.as_second()).ok())
}

impl Metrics {
    pub fn set_machine(&self, ns: &str, name: &str, m: MachineMetrics) {
        let mut all = self.machines.lock().unwrap();
        all.insert((ns.into(), name.into()), m);
    }

    /// Marks a machine as being deleted (keeps the time of the first call).
    pub fn machine_deleting(&self, ns: &str, name: &str) {
        let mut all = self.machines.lock().unwrap();
        let m = all.entry((ns.into(), name.into())).or_default();
        m.deleting_since.get_or_insert_with(now);
    }

    pub fn remove_machine(&self, ns: &str, name: &str) {
        self.machines
            .lock()
            .unwrap()
            .remove(&(ns.to_string(), name.to_string()));
    }

    pub fn set_account(&self, name: &str, present: bool) {
        let mut all = self.accounts.lock().unwrap();
        if present {
            all.insert(name.into());
        } else {
            all.remove(name);
        }
    }

    pub fn ready(&self) -> bool {
        self.machines_loop.running.load(Ordering::Relaxed)
            && self.accounts_loop.running.load(Ordering::Relaxed)
            && self.skillsets_loop.running.load(Ordering::Relaxed)
    }

    /// `Err(reason)` when the controller should be restarted.
    pub fn healthy(&self, now: u64) -> Result<(), String> {
        let has_machines = !self.machines.lock().unwrap().is_empty();
        let has_accounts = !self.accounts.lock().unwrap().is_empty();
        let checks = [
            ("machine", &self.machines_loop, has_machines, MACHINE_STALE),
            ("account", &self.accounts_loop, has_accounts, ACCOUNT_STALE),
            ("skillset", &self.skillsets_loop, false, Duration::ZERO),
        ];
        for (what, l, has_objects, stale) in checks {
            if !l.running.load(Ordering::Relaxed) {
                return Err(format!("{what} loop is not running"));
            }
            let silent = now.saturating_sub(l.last.load(Ordering::Relaxed));
            if has_objects && silent > stale.as_secs() {
                return Err(format!("{what} loop has not reconciled for {silent}s"));
            }
        }
        Ok(())
    }

    /// Prometheus text exposition format 0.0.4.
    pub fn render(&self, now: u64) -> String {
        let mut o = String::new();
        let machines = self.machines.lock().unwrap().clone();
        let accounts = self.accounts.lock().unwrap().len();

        help(
            &mut o,
            "fleet_accounts",
            "gauge",
            "Accounts known to the controller.",
        );
        let _ = writeln!(o, "fleet_accounts {accounts}");

        help(&mut o, "fleet_machines", "gauge", "Machines per phase.");
        for p in PHASES {
            let n = machines.values().filter(|m| m.phase == p).count();
            let _ = writeln!(o, "fleet_machines{{phase=\"{p:?}\"}} {n}");
        }

        help(
            &mut o,
            "fleet_machine_phase",
            "gauge",
            "Current phase of a machine (1 for the current phase).",
        );
        for ((ns, name), m) in &machines {
            let _ = writeln!(
                o,
                "fleet_machine_phase{{namespace=\"{}\",machine=\"{}\",phase=\"{:?}\"}} 1",
                esc(ns),
                esc(name),
                m.phase
            );
        }

        help(
            &mut o,
            "fleet_machine_active_tasks",
            "gauge",
            "Tasks running on a machine (as reported by its daemon).",
        );
        for ((ns, name), m) in &machines {
            if let Some(n) = m.active_tasks {
                let _ = writeln!(
                    o,
                    "fleet_machine_active_tasks{{namespace=\"{}\",machine=\"{}\"}} {n}",
                    esc(ns),
                    esc(name)
                );
            }
        }

        help(
            &mut o,
            "fleet_machine_update_waiting_seconds",
            "gauge",
            "How long a pending update has waited for the machine to become idle.",
        );
        for ((ns, name), m) in &machines {
            if let Some(since) = m.update_waiting_since {
                let _ = writeln!(
                    o,
                    "fleet_machine_update_waiting_seconds{{namespace=\"{}\",machine=\"{}\"}} {}",
                    esc(ns),
                    esc(name),
                    now.saturating_sub(since)
                );
            }
        }

        help(
            &mut o,
            "fleet_machine_deleting_seconds",
            "gauge",
            "How long the deletion of a machine has been running (drain, pod stop, runtimes).",
        );
        for ((ns, name), m) in &machines {
            if let Some(since) = m.deleting_since {
                let _ = writeln!(
                    o,
                    "fleet_machine_deleting_seconds{{namespace=\"{}\",machine=\"{}\"}} {}",
                    esc(ns),
                    esc(name),
                    now.saturating_sub(since)
                );
            }
        }

        help(
            &mut o,
            "fleet_backup_last_success_timestamp",
            "gauge",
            "Unix time of the last successful backup of a machine volume (backup object status).",
        );
        for ((ns, name), m) in &machines {
            for (volume, t) in &m.backups {
                let _ = writeln!(
                    o,
                    "fleet_backup_last_success_timestamp{{namespace=\"{}\",account=\"{}\",machine=\"{}\",volume=\"{}\"}} {t}",
                    esc(ns),
                    esc(ns.strip_prefix("fleet-").unwrap_or(ns)),
                    esc(name),
                    esc(volume)
                );
            }
        }

        let loops = [
            ("machine", &self.machines_loop),
            ("account", &self.accounts_loop),
            ("skillset", &self.skillsets_loop),
        ];
        help(
            &mut o,
            "fleet_reconciles_total",
            "counter",
            "Reconciles per controller loop.",
        );
        for (c, l) in loops {
            let n = l.reconciles.load(Ordering::Relaxed);
            let _ = writeln!(o, "fleet_reconciles_total{{controller=\"{c}\"}} {n}");
        }
        help(
            &mut o,
            "fleet_reconcile_errors_total",
            "counter",
            "Failed reconciles per controller loop (pending deletion steps not counted).",
        );
        for (c, l) in loops {
            let n = l.errors.load(Ordering::Relaxed);
            let _ = writeln!(o, "fleet_reconcile_errors_total{{controller=\"{c}\"}} {n}");
        }
        help(
            &mut o,
            "fleet_last_reconcile_timestamp_seconds",
            "gauge",
            "Unix time of the last reconcile per controller loop.",
        );
        for (c, l) in loops {
            let n = l.last.load(Ordering::Relaxed);
            let _ = writeln!(
                o,
                "fleet_last_reconcile_timestamp_seconds{{controller=\"{c}\"}} {n}"
            );
        }

        help(
            &mut o,
            "fleet_backup_objects_applied_total",
            "counter",
            "Backup objects (FLEET_BACKUP_OBJECTS) applied.",
        );
        let n = self.backup_objects_applied.load(Ordering::Relaxed);
        let _ = writeln!(o, "fleet_backup_objects_applied_total {n}");
        help(
            &mut o,
            "fleet_backup_objects_failed_total",
            "counter",
            "Backup objects (FLEET_BACKUP_OBJECTS) that could not be applied.",
        );
        let n = self.backup_objects_failed.load(Ordering::Relaxed);
        let _ = writeln!(o, "fleet_backup_objects_failed_total {n}");
        o
    }
}

fn help(o: &mut String, name: &str, kind: &str, text: &str) {
    let _ = writeln!(o, "# HELP {name} {text}\n# TYPE {name} {kind}");
}

/// Label value escaping (`\`, `"`, newline).
fn esc(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}

/// Serves `/healthz`, `/readyz` and `/metrics` until the process ends.
pub async fn serve(listen: String, metrics: std::sync::Arc<Metrics>) -> std::io::Result<()> {
    use axum::extract::State;
    use axum::http::StatusCode;
    use axum::routing::get;
    type S = State<std::sync::Arc<Metrics>>;

    async fn healthz(State(m): S) -> (StatusCode, String) {
        match m.healthy(now()) {
            Ok(()) => (StatusCode::OK, "ok".into()),
            Err(e) => {
                tracing::warn!("liveness check failed: {e}");
                (StatusCode::SERVICE_UNAVAILABLE, e)
            }
        }
    }
    async fn readyz(State(m): S) -> (StatusCode, &'static str) {
        if m.ready() {
            (StatusCode::OK, "ok")
        } else {
            (StatusCode::SERVICE_UNAVAILABLE, "starting")
        }
    }
    async fn prometheus(State(m): S) -> impl axum::response::IntoResponse {
        (
            [(
                axum::http::header::CONTENT_TYPE,
                "text/plain; version=0.0.4; charset=utf-8",
            )],
            m.render(now()),
        )
    }

    let app = axum::Router::new()
        .route("/healthz", get(healthz))
        .route("/readyz", get(readyz))
        .route("/metrics", get(prometheus))
        .with_state(metrics);
    let listener = tokio::net::TcpListener::bind(&listen).await?;
    tracing::info!(%listen, "health and metrics server listening");
    axum::serve(listener, app).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn started() -> Metrics {
        let m = Metrics::default();
        m.machines_loop.start();
        m.accounts_loop.start();
        m.skillsets_loop.start();
        m
    }

    #[test]
    fn health_needs_running_loops_and_recent_reconciles() {
        let m = Metrics::default();
        assert!(!m.ready());
        assert!(m.healthy(now()).is_err());
        let m = started();
        assert!(m.ready());
        // no objects: silence is fine
        assert!(m.healthy(now() + 3600).is_ok());
        m.set_machine("fleet-a", "web", MachineMetrics::default());
        assert!(m.healthy(now() + 60).is_ok());
        let err = m.healthy(now() + MACHINE_STALE.as_secs() + 5).unwrap_err();
        assert!(err.contains("machine loop"), "{err}");
        m.machines_loop.reconciled(false);
        assert!(m.healthy(now() + 60).is_ok());
        m.set_account("a", true);
        assert!(m.healthy(now() + ACCOUNT_STALE.as_secs() + 5).is_err());
        m.accounts_loop.stop();
        assert_eq!(m.healthy(now()).unwrap_err(), "account loop is not running");
    }

    #[test]
    fn renders_prometheus_text() {
        let m = started();
        m.set_account("a", true);
        m.set_machine(
            "fleet-a",
            "web",
            MachineMetrics {
                phase: MachinePhase::UpdatePending,
                active_tasks: Some(2),
                update_waiting_since: Some(1000),
                deleting_since: None,
                backups: vec![("home".into(), 1_766_124_000)],
            },
        );
        m.set_machine("fleet-a", "old", MachineMetrics::default());
        m.machine_deleting("fleet-a", "old");
        m.machines_loop.reconciled(true);
        m.machines_loop.reconciled(false);
        let t = m.render(1600);
        for line in [
            "# TYPE fleet_machines gauge",
            "fleet_accounts 1",
            "fleet_machines{phase=\"UpdatePending\"} 1",
            "fleet_machines{phase=\"Pending\"} 1",
            "fleet_machines{phase=\"Online\"} 0",
            "fleet_machine_phase{namespace=\"fleet-a\",machine=\"web\",phase=\"UpdatePending\"} 1",
            "fleet_machine_active_tasks{namespace=\"fleet-a\",machine=\"web\"} 2",
            "fleet_backup_last_success_timestamp{namespace=\"fleet-a\",account=\"a\",machine=\"web\",volume=\"home\"} 1766124000",
            "fleet_machine_update_waiting_seconds{namespace=\"fleet-a\",machine=\"web\"} 600",
            "fleet_reconciles_total{controller=\"machine\"} 2",
            "fleet_reconcile_errors_total{controller=\"machine\"} 1",
            "fleet_reconcile_errors_total{controller=\"account\"} 0",
            "fleet_backup_objects_failed_total 0",
        ] {
            assert!(t.lines().any(|l| l == line), "missing {line:?} in\n{t}");
        }
        assert!(
            t.contains("fleet_machine_deleting_seconds{namespace=\"fleet-a\",machine=\"old\"}")
        );
        m.remove_machine("fleet-a", "old");
        assert!(!m.render(1600).contains("machine=\"old\""));
    }

    #[test]
    fn label_values_are_escaped() {
        assert_eq!(esc("a\"b\\c\nd"), "a\\\"b\\\\c\\nd");
    }

    #[test]
    fn timestamps_parse() {
        assert_eq!(unix_of("1970-01-01T00:16:40Z"), Some(1000));
        assert_eq!(unix_of("nope"), None);
    }
}
