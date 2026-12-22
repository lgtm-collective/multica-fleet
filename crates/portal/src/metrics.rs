//! Prometheus metrics of the portal (`FLEET_PORTAL_METRICS_LISTEN`, default `:8082`).
//!
//! Served on a port of its own so the public ingress of the portal never exposes them. Written by
//! hand like the controller's (`crates/controller/src/metrics.rs`): a few counters and histograms
//! with bounded labels — route templates, provider ids, fixed result words — never user input,
//! account names or IDs.

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::extract::MatchedPath;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};

/// Buckets of the portal's own requests (seconds).
const HTTP_BUCKETS: &[f64] = &[
    0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0,
];
/// Buckets of outgoing calls: some fleet-agent jobs (workspace scan, maintenance) take minutes.
const UPSTREAM_BUCKETS: &[f64] = &[
    0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0, 300.0,
];
/// A user counts as active this long after their last request.
pub const ACTIVE_WINDOW: Duration = Duration::from_secs(15 * 60);

#[derive(Clone, Debug)]
struct Histogram {
    buckets: &'static [f64],
    counts: Vec<u64>,
    sum: f64,
    count: u64,
}

impl Histogram {
    fn new(buckets: &'static [f64]) -> Self {
        Self {
            buckets,
            counts: vec![0; buckets.len()],
            sum: 0.0,
            count: 0,
        }
    }

    fn observe(&mut self, v: f64) {
        for (i, b) in self.buckets.iter().enumerate() {
            if v <= *b {
                self.counts[i] += 1;
            }
        }
        self.sum += v;
        self.count += 1;
    }

    /// `labels` is the inner part of `{…}` without the braces (may be empty).
    fn write(&self, o: &mut String, name: &str, labels: &str) {
        let sep = if labels.is_empty() { "" } else { "," };
        for (b, n) in self.buckets.iter().zip(&self.counts) {
            let _ = writeln!(o, "{name}_bucket{{{labels}{sep}le=\"{b}\"}} {n}");
        }
        let _ = writeln!(
            o,
            "{name}_bucket{{{labels}{sep}le=\"+Inf\"}} {}",
            self.count
        );
        let braces = |s: &str| {
            if s.is_empty() {
                String::new()
            } else {
                format!("{{{s}}}")
            }
        };
        let _ = writeln!(o, "{name}_sum{} {}", braces(labels), self.sum);
        let _ = writeln!(o, "{name}_count{} {}", braces(labels), self.count);
    }
}

type Key3 = (String, String, String);

pub struct Metrics {
    started: u64,
    /// `(method, route, code)`.
    http: Mutex<BTreeMap<Key3, Histogram>>,
    /// `(provider, result)`.
    logins: Mutex<BTreeMap<(String, String), u64>>,
    /// `(method, route, code)`.
    multica: Mutex<BTreeMap<Key3, Histogram>>,
    /// `(method, endpoint, code)`.
    agent: Mutex<BTreeMap<Key3, Histogram>>,
    /// reason → count.
    kube_errors: Mutex<BTreeMap<String, u64>>,
    /// user → last request.
    active: Mutex<HashMap<String, Instant>>,
    terminals_open: AtomicI64,
    terminals_total: AtomicU64,
}

static METRICS: LazyLock<Metrics> = LazyLock::new(Metrics::new);

/// The process-wide metrics.
pub fn get() -> &'static Metrics {
    &METRICS
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Standard methods as they are, anything else `other` (the method is client input).
fn method_label(m: &str) -> &str {
    match m {
        "GET" | "HEAD" | "POST" | "PUT" | "PATCH" | "DELETE" | "OPTIONS" => m,
        _ => "other",
    }
}

/// Fleet-agent path without its query (`/v1/login-file?cli=pi` → `/v1/login-file`).
fn endpoint_label(path: &str) -> &str {
    path.split('?').next().unwrap_or(path)
}

/// `"timeout"` or `"unreachable"` for a request that got no answer.
pub fn transport_code(e: &reqwest::Error) -> &'static str {
    if e.is_timeout() {
        "timeout"
    } else {
        "unreachable"
    }
}

fn key3(a: &str, b: &str, c: &str) -> Key3 {
    (a.to_string(), b.to_string(), c.to_string())
}

impl Default for Metrics {
    fn default() -> Self {
        Self::new()
    }
}

impl Metrics {
    pub fn new() -> Self {
        Self {
            started: unix_now(),
            http: Default::default(),
            logins: Default::default(),
            multica: Default::default(),
            agent: Default::default(),
            kube_errors: Default::default(),
            active: Default::default(),
            terminals_open: AtomicI64::new(0),
            terminals_total: AtomicU64::new(0),
        }
    }

    pub fn http_request(&self, method: &str, route: &str, code: u16, elapsed: Duration) {
        let mut all = self.http.lock().unwrap();
        all.entry(key3(method_label(method), route, &code.to_string()))
            .or_insert_with(|| Histogram::new(HTTP_BUCKETS))
            .observe(elapsed.as_secs_f64());
    }

    /// One finished login callback of a configured provider. `result`: `success`, `denied`,
    /// `blocked`, `provider_error`, `expired`, `failed`.
    pub fn login(&self, provider: &str, result: &str) {
        *self
            .logins
            .lock()
            .unwrap()
            .entry((provider.into(), result.into()))
            .or_default() += 1;
    }

    pub fn multica_request(&self, method: &str, route: &str, code: &str, elapsed: Duration) {
        let mut all = self.multica.lock().unwrap();
        all.entry(key3(method, route, code))
            .or_insert_with(|| Histogram::new(UPSTREAM_BUCKETS))
            .observe(elapsed.as_secs_f64());
    }

    /// One call to a machine's fleet-agent; `path` is the code's literal path (query dropped).
    pub fn agent_request(&self, method: &str, path: &str, code: &str, elapsed: Duration) {
        let mut all = self.agent.lock().unwrap();
        all.entry(key3(method, endpoint_label(path), code))
            .or_insert_with(|| Histogram::new(UPSTREAM_BUCKETS))
            .observe(elapsed.as_secs_f64());
    }

    /// A Kubernetes API call failed (`quota` or `unavailable`).
    pub fn kube_error(&self, reason: &str) {
        *self
            .kube_errors
            .lock()
            .unwrap()
            .entry(reason.into())
            .or_default() += 1;
    }

    /// A request with a valid session of `user` (an opaque key, never exported).
    pub fn seen(&self, user: &str) {
        let mut all = self.active.lock().unwrap();
        let now = Instant::now();
        if let Some(t) = all.get_mut(user) {
            *t = now;
        } else {
            all.insert(user.to_string(), now);
        }
    }

    fn active_users(&self, now: Instant) -> usize {
        let mut all = self.active.lock().unwrap();
        all.retain(|_, t| now.saturating_duration_since(*t) < ACTIVE_WINDOW);
        all.len()
    }

    /// Counts an open terminal until the guard is dropped.
    pub fn terminal_opened(&'static self) -> TerminalGuard {
        self.terminals_open.fetch_add(1, Ordering::Relaxed);
        self.terminals_total.fetch_add(1, Ordering::Relaxed);
        TerminalGuard(self)
    }

    /// Prometheus text exposition format 0.0.4.
    pub fn render(&self) -> String {
        self.render_at(Instant::now())
    }

    fn render_at(&self, now: Instant) -> String {
        let mut o = String::new();
        help(
            &mut o,
            "fleet_portal_build_info",
            "gauge",
            "Version of the running portal (always 1).",
        );
        let _ = writeln!(
            o,
            "fleet_portal_build_info{{version=\"{}\"}} 1",
            esc(env!("CARGO_PKG_VERSION"))
        );
        help(
            &mut o,
            "fleet_portal_start_time_seconds",
            "gauge",
            "Unix time the portal process started.",
        );
        let _ = writeln!(o, "fleet_portal_start_time_seconds {}", self.started);

        let http = self.http.lock().unwrap().clone();
        help(
            &mut o,
            "fleet_portal_http_request_duration_seconds",
            "histogram",
            "Portal HTTP requests by route template and status code (time until the response \
             headers; streams and terminals not included).",
        );
        for ((m, r, c), h) in &http {
            let labels = format!(
                "method=\"{}\",route=\"{}\",code=\"{}\"",
                esc(m),
                esc(r),
                esc(c)
            );
            h.write(
                &mut o,
                "fleet_portal_http_request_duration_seconds",
                &labels,
            );
        }

        let logins = self.logins.lock().unwrap().clone();
        help(
            &mut o,
            "fleet_portal_logins_total",
            "counter",
            "Finished OIDC logins by provider and result.",
        );
        for ((p, r), n) in &logins {
            let _ = writeln!(
                o,
                "fleet_portal_logins_total{{provider=\"{}\",result=\"{}\"}} {n}",
                esc(p),
                esc(r)
            );
        }

        help(
            &mut o,
            "fleet_portal_active_users",
            "gauge",
            "Users with a portal request in the last 15 minutes.",
        );
        let _ = writeln!(o, "fleet_portal_active_users {}", self.active_users(now));

        let multica = self.multica.lock().unwrap().clone();
        help(
            &mut o,
            "fleet_portal_multica_request_duration_seconds",
            "histogram",
            "Multica API calls of the portal by route (IDs replaced by {id}) and status code \
             (timeout/unreachable without an answer).",
        );
        for ((m, r, c), h) in &multica {
            let labels = format!(
                "method=\"{}\",route=\"{}\",code=\"{}\"",
                esc(m),
                esc(r),
                esc(c)
            );
            h.write(
                &mut o,
                "fleet_portal_multica_request_duration_seconds",
                &labels,
            );
        }

        let agent = self.agent.lock().unwrap().clone();
        help(
            &mut o,
            "fleet_portal_agent_request_duration_seconds",
            "histogram",
            "Calls of the portal to machine fleet-agents by endpoint and status code \
             (timeout/unreachable without an answer).",
        );
        for ((m, e, c), h) in &agent {
            let labels = format!(
                "method=\"{}\",endpoint=\"{}\",code=\"{}\"",
                esc(m),
                esc(e),
                esc(c)
            );
            h.write(
                &mut o,
                "fleet_portal_agent_request_duration_seconds",
                &labels,
            );
        }

        let kube = self.kube_errors.lock().unwrap().clone();
        help(
            &mut o,
            "fleet_portal_kube_errors_total",
            "counter",
            "Failed Kubernetes API calls shown to users (quota: an account limit, unavailable: \
             any other error).",
        );
        for reason in ["quota", "unavailable"] {
            let n = kube.get(reason).copied().unwrap_or(0);
            let _ = writeln!(
                o,
                "fleet_portal_kube_errors_total{{reason=\"{reason}\"}} {n}"
            );
        }

        help(
            &mut o,
            "fleet_portal_terminal_sessions",
            "gauge",
            "Open browser terminals (WebSockets proxied to fleet-agent).",
        );
        let _ = writeln!(
            o,
            "fleet_portal_terminal_sessions {}",
            self.terminals_open.load(Ordering::Relaxed)
        );
        help(
            &mut o,
            "fleet_portal_terminal_sessions_total",
            "counter",
            "Browser terminals opened.",
        );
        let _ = writeln!(
            o,
            "fleet_portal_terminal_sessions_total {}",
            self.terminals_total.load(Ordering::Relaxed)
        );
        o
    }
}

/// Decrements the open terminal gauge when dropped.
pub struct TerminalGuard(&'static Metrics);

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        self.0.terminals_open.fetch_sub(1, Ordering::Relaxed);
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

/// `multica_client` observer: records every Multica call.
fn observe_multica(method: &str, route: &str, code: &str, elapsed: Duration) {
    get().multica_request(method, route, code, elapsed);
}

/// Hooks the Multica client into the metrics (idempotent).
pub fn install() {
    multica_client::set_observer(observe_multica);
}

/// Middleware: times every request by its route template (`/machines/{name}`); requests that
/// match no route count as `unmatched`, so scanners cannot create label values.
pub async fn track(req: axum::extract::Request, next: Next) -> Response {
    let method = req.method().as_str().to_string();
    let route = req
        .extensions()
        .get::<MatchedPath>()
        .map(|p| p.as_str().to_string())
        .unwrap_or_else(|| "unmatched".into());
    let started = Instant::now();
    let res = next.run(req).await;
    get().http_request(&method, &route, res.status().as_u16(), started.elapsed());
    res
}

/// Serves `GET /metrics` until the process ends.
pub async fn serve(listen: String) -> std::io::Result<()> {
    async fn prometheus() -> impl IntoResponse {
        (
            [(
                axum::http::header::CONTENT_TYPE,
                "text/plain; version=0.0.4; charset=utf-8",
            )],
            get().render(),
        )
    }
    let app = axum::Router::new()
        .route("/metrics", axum::routing::get(prometheus))
        .route("/healthz", axum::routing::get(|| async { "ok" }));
    let listener = tokio::net::TcpListener::bind(&listen).await?;
    tracing::info!(%listen, "metrics server listening");
    axum::serve(listener, app).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn histogram_buckets_are_cumulative() {
        let mut h = Histogram::new(&[0.1, 1.0]);
        h.observe(0.05);
        h.observe(0.5);
        h.observe(5.0);
        let mut o = String::new();
        h.write(&mut o, "x", "a=\"b\"");
        assert!(o.contains("x_bucket{a=\"b\",le=\"0.1\"} 1\n"), "{o}");
        assert!(o.contains("x_bucket{a=\"b\",le=\"1\"} 2\n"), "{o}");
        assert!(o.contains("x_bucket{a=\"b\",le=\"+Inf\"} 3\n"), "{o}");
        assert!(o.contains("x_sum{a=\"b\"} 5.55\n"), "{o}");
        assert!(o.contains("x_count{a=\"b\"} 3\n"), "{o}");
        let mut o = String::new();
        h.write(&mut o, "y", "");
        assert!(o.contains("y_bucket{le=\"+Inf\"} 3\n"), "{o}");
        assert!(o.contains("y_count 3\n"), "{o}");
    }

    #[test]
    fn render_has_bounded_labels() {
        let m = Metrics::new();
        m.http_request("GET", "/machines/{name}", 200, Duration::from_millis(20));
        m.http_request("BREW", "unmatched", 404, Duration::from_millis(1));
        m.login("dex", "success");
        m.login("dex", "success");
        m.login("dex", "denied");
        m.multica_request("GET", "/api/me", "200", Duration::from_millis(80));
        m.agent_request(
            "GET",
            "/v1/login-file?cli=pi",
            "unreachable",
            Duration::from_secs(5),
        );
        m.kube_error("quota");
        let o = m.render();
        assert!(o.contains(
            "fleet_portal_http_request_duration_seconds_count{method=\"GET\",route=\"/machines/{name}\",code=\"200\"} 1\n"
        ), "{o}");
        assert!(
            o.contains("method=\"other\",route=\"unmatched\",code=\"404\""),
            "{o}"
        );
        assert!(o.contains("fleet_portal_logins_total{provider=\"dex\",result=\"success\"} 2\n"));
        assert!(o.contains("fleet_portal_logins_total{provider=\"dex\",result=\"denied\"} 1\n"));
        assert!(o.contains(
            "fleet_portal_multica_request_duration_seconds_count{method=\"GET\",route=\"/api/me\",code=\"200\"} 1\n"
        ));
        assert!(o.contains(
            "fleet_portal_agent_request_duration_seconds_count{method=\"GET\",endpoint=\"/v1/login-file\",code=\"unreachable\"} 1\n"
        ), "{o}");
        assert!(o.contains("fleet_portal_kube_errors_total{reason=\"quota\"} 1\n"));
        assert!(o.contains("fleet_portal_kube_errors_total{reason=\"unavailable\"} 0\n"));
        assert!(o.contains("# TYPE fleet_portal_http_request_duration_seconds histogram\n"));
    }

    #[test]
    fn active_users_expire() {
        let m = Metrics::new();
        m.seen("dex/alice");
        m.seen("dex/bob");
        m.seen("dex/alice");
        let now = Instant::now();
        assert_eq!(m.active_users(now), 2);
        assert_eq!(
            m.active_users(now + ACTIVE_WINDOW + Duration::from_secs(1)),
            0
        );
    }

    #[test]
    fn terminal_gauge_follows_guards() {
        static M: LazyLock<Metrics> = LazyLock::new(Metrics::new);
        let a = M.terminal_opened();
        let b = M.terminal_opened();
        drop(a);
        let o = M.render();
        assert!(o.contains("fleet_portal_terminal_sessions 1\n"), "{o}");
        assert!(
            o.contains("fleet_portal_terminal_sessions_total 2\n"),
            "{o}"
        );
        drop(b);
        assert!(M.render().contains("fleet_portal_terminal_sessions 0\n"));
    }
}
