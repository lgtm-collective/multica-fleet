//! Plan limits of Claude subscriptions and OpenCode Go keys: how much of the 5-hour and weekly
//! windows (Go also monthly) is used and when they reset.
//!
//! Shared by the portal (subscriptions, asked with the credential it holds) and `fleet-agent`
//! (the CLI logins found on a machine), so both ask the providers the same way:
//!
//! - Claude: `GET https://api.anthropic.com/api/oauth/usage` with the OAuth access token. The
//!   endpoint is strict (429 for long stretches, 403 for a `claude setup-token` token); then an
//!   optional fallback sends a 1-token Messages API request whose
//!   `anthropic-ratelimit-unified-{5h,7d}-{utilization,reset,status}` response headers carry the
//!   same windows. The usage endpoint is then left alone for its `Retry-After` (429) or
//!   [`SCOPE_BACKOFF`] (403).
//! - OpenCode Go: `GET https://opencode.ai/zen/go/v1/usage` with the key.
//!
//! [`Checker`] caches answers per credential and keeps the last good windows when a request fails
//! (shown as stale).

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// One limit window (`percent` used, 0–100).
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
pub struct Window {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub percent: f64,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub resets_at: Option<f64>,
}

/// The limit windows of one credential: a Claude login (`claude_limits`) or an OpenCode Go key
/// (`opencode_go`).
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
pub struct LimitGroup {
    #[serde(default)]
    pub id: String,
    /// Where the credential was found (`claude`, `pi (agent-x)`, `agent profile sub_max`, …).
    #[serde(default)]
    pub sources: Vec<String>,
    /// Claude plan (`max`, `pro`) when the login file names it.
    #[serde(default)]
    pub subscription: Option<String>,
    #[serde(default)]
    pub key_hint: String,
    #[serde(default)]
    pub checked_at: Option<f64>,
    #[serde(default)]
    pub error: Option<String>,
    /// `error` is set and `windows` are the last good ones.
    #[serde(default)]
    pub stale: bool,
    #[serde(default)]
    pub windows: Vec<Window>,
    #[serde(default)]
    pub windows_checked_at: Option<f64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Kind {
    Claude,
    Go,
}

/// The windows that are shown: Claude 5 hours and week, OpenCode Go 5 hours, week and month.
/// Per-model weekly windows (`seven_day_opus`, `seven_day_sonnet`) are left out.
pub const SHOWN: &[&str] = &["five_hour", "seven_day", "rolling", "weekly", "monthly"];

const CLAUDE_WINDOWS: &[(&str, &str)] = &[("five_hour", "5 hours"), ("seven_day", "Week")];
/// `anthropic-ratelimit-unified-<claim>-*` response headers → window id and label.
const CLAUDE_HEADER_WINDOWS: &[(&str, &str, &str)] =
    &[("5h", "five_hour", "5 hours"), ("7d", "seven_day", "Week")];
const GO_WINDOWS: &[(&str, &str)] = &[
    ("rolling", "5 hours"),
    ("weekly", "Week"),
    ("monthly", "Month"),
];

pub const CLAUDE_USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";
pub const CLAUDE_PROBE_URL: &str = "https://api.anthropic.com/v1/messages";
pub const OPENCODE_GO_URL: &str = "https://opencode.ai/zen/go/v1/usage";

const TIMEOUT: Duration = Duration::from_secs(8);
/// How long the usage endpoint is skipped after a 429 without `Retry-After`.
const RATE_LIMIT_BACKOFF: Duration = Duration::from_secs(900);
/// How long the usage endpoint is skipped for a token it refused (403: missing scope).
pub const SCOPE_BACKOFF: Duration = Duration::from_secs(6 * 3600);
/// Claude Code's identity line: subscription OAuth tokens are accepted on the Messages API only
/// with it as the system prompt.
const CLAUDE_CODE_SYSTEM: &str = "You are Claude Code, Anthropic's official CLI for Claude.";

/// Message of a Claude token the usage endpoint refuses (403); a property of the token.
pub const NO_SCOPE: &str =
    "this token cannot read plan limits (a `claude setup-token` token usually cannot)";
/// Message of a key without an OpenCode Go subscription (403): not a Go login.
pub const NO_GO: &str = "no OpenCode Go subscription for this key";

/// Where to ask; `off` disables an endpoint.
#[derive(Clone, Debug)]
pub struct Endpoints {
    pub claude_usage_url: String,
    /// The Messages API fallback (costs a few tokens per check).
    pub claude_probe_url: String,
    pub claude_probe_model: String,
    pub go_url: String,
    pub user_agent: String,
}

impl Default for Endpoints {
    fn default() -> Self {
        Endpoints {
            claude_usage_url: CLAUDE_USAGE_URL.into(),
            claude_probe_url: CLAUDE_PROBE_URL.into(),
            claude_probe_model: "claude-haiku-5-5".into(),
            go_url: OPENCODE_GO_URL.into(),
            user_agent: "multica-fleet".into(),
        }
    }
}

impl Endpoints {
    pub fn enabled(&self, kind: Kind) -> bool {
        match kind {
            Kind::Claude => self.claude_usage_url != "off" || self.claude_probe_url != "off",
            Kind::Go => self.go_url != "off",
        }
    }
}

pub fn now_secs() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or_default()
}

/// Unix seconds or milliseconds, or an RFC 3339 timestamp → seconds.
pub fn parse_time(v: &Value) -> Option<f64> {
    if let Some(n) = v.as_f64() {
        return Some(if n > 1e12 { n / 1000.0 } else { n });
    }
    let s = v.as_str()?;
    if let Ok(n) = s.trim().parse::<f64>() {
        return parse_time(&Value::from(n));
    }
    time::OffsetDateTime::parse(s, &time::format_description::well_known::Rfc3339)
        .ok()
        .map(|t| t.unix_timestamp_nanos() as f64 / 1e9)
}

/// Last four characters of a key for display (char-safe for non-ASCII login files).
pub fn key_hint(cred: &str) -> String {
    if cred.chars().count() <= 8 {
        return String::new();
    }
    let tail: String = cred
        .chars()
        .rev()
        .take(4)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    format!("…{tail}")
}

/// The windows of a usage endpoint answer.
pub fn windows(payload: &Value, kind: Kind) -> Vec<Window> {
    let (root, spec, pct, reset) = match kind {
        Kind::Claude => (payload, CLAUDE_WINDOWS, "utilization", "resets_at"),
        Kind::Go => (&payload["usage"], GO_WINDOWS, "percent", "resetsAt"),
    };
    spec.iter()
        .filter_map(|(id, label)| {
            let e = &root[*id];
            let percent = e[pct].as_f64()?.clamp(0.0, 100.0);
            Some(Window {
                id: id.to_string(),
                label: label.to_string(),
                percent,
                status: match kind {
                    Kind::Claude if percent >= 100.0 => "rate-limited".into(),
                    Kind::Claude => "ok".into(),
                    Kind::Go => e["status"].as_str().unwrap_or_default().to_string(),
                },
                resets_at: parse_time(&e[reset]),
            })
        })
        .collect()
}

/// The Claude windows in Messages API response headers (`anthropic-ratelimit-unified-*`;
/// utilization is a fraction, reset a Unix time).
pub fn header_windows(h: &reqwest::header::HeaderMap) -> Vec<Window> {
    let get = |claim: &str, field: &str| {
        h.get(format!("anthropic-ratelimit-unified-{claim}-{field}"))
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|v| !v.is_empty())
    };
    CLAUDE_HEADER_WINDOWS
        .iter()
        .filter_map(|(claim, id, label)| {
            let fraction: f64 = get(claim, "utilization")?.parse().ok()?;
            let percent = (fraction * 100.0).clamp(0.0, 100.0);
            let rejected = get(claim, "status") == Some("rejected");
            Some(Window {
                id: id.to_string(),
                label: label.to_string(),
                percent,
                status: if rejected || percent >= 100.0 {
                    "rate-limited".into()
                } else {
                    "ok".into()
                },
                resets_at: get(claim, "reset").and_then(|v| parse_time(&Value::from(v))),
            })
        })
        .collect()
}

/// A failed request: the message to show, the HTTP status and its `Retry-After`.
#[derive(Debug)]
pub struct Failure {
    pub message: String,
    pub status: Option<u16>,
    pub retry_after: Option<Duration>,
}

impl Failure {
    fn new(message: impl Into<String>) -> Self {
        Failure {
            message: message.into(),
            status: None,
            retry_after: None,
        }
    }
}

fn retry_after(h: &reqwest::header::HeaderMap) -> Option<Duration> {
    h.get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim()
        .parse::<u64>()
        .ok()
        .map(Duration::from_secs)
}

/// One usage endpoint request.
pub async fn fetch(
    http: &reqwest::Client,
    url: &str,
    user_agent: &str,
    kind: Kind,
    cred: &str,
) -> Result<Vec<Window>, Failure> {
    let mut req = http
        .get(url)
        .bearer_auth(cred)
        .header("Accept", "application/json")
        .header("User-Agent", user_agent)
        .timeout(TIMEOUT);
    if kind == Kind::Claude {
        req = req.header("anthropic-beta", "oauth-2025-04-20");
    }
    let r = req.send().await.map_err(|e| {
        tracing::warn!(url = %url, kind = ?kind, error = %e, "plan limits request failed");
        Failure::new("provider not reachable")
    })?;
    let status = r.status().as_u16();
    if !r.status().is_success() {
        let message = match (kind, status) {
            (Kind::Claude, 401) => "token expired or revoked".into(),
            (Kind::Claude, 403) => NO_SCOPE.into(),
            (Kind::Claude, 429) => "rate limited by Anthropic · retrying later".into(),
            (Kind::Go, 401) => "key rejected or missing the usage:read permission".into(),
            (Kind::Go, 403) => NO_GO.into(),
            _ => format!("HTTP {status}"),
        };
        tracing::warn!(url = %url, kind = ?kind, status, message = %message, "plan limits request rejected");
        return Err(Failure {
            message,
            status: Some(status),
            retry_after: retry_after(r.headers()),
        });
    }
    let payload: Value = r.json().await.map_err(|e| {
        tracing::warn!(url = %url, kind = ?kind, status, error = %e, "plan limits response is not JSON");
        Failure::new("unexpected response")
    })?;
    let w = windows(&payload, kind);
    if w.is_empty() {
        tracing::warn!(url = %url, kind = ?kind, status, "plan limits response has no windows");
        return Err(Failure::new("unexpected response"));
    }
    Ok(w)
}

/// The Messages API fallback: one 1-token request, windows from its rate-limit headers (also on
/// a 429 — an exhausted subscription still reports them).
async fn probe(http: &reqwest::Client, ep: &Endpoints, cred: &str) -> Result<Vec<Window>, Failure> {
    let body = serde_json::json!({
        "model": ep.claude_probe_model,
        "max_tokens": 1,
        "system": CLAUDE_CODE_SYSTEM,
        "messages": [{"role": "user", "content": "."}],
    });
    let r = http
        .post(&ep.claude_probe_url)
        .bearer_auth(cred)
        .header("Accept", "application/json")
        .header("User-Agent", &ep.user_agent)
        .header("anthropic-version", "2023-06-01")
        .header("anthropic-beta", "oauth-2025-04-20")
        .json(&body)
        .timeout(TIMEOUT)
        .send()
        .await
        .map_err(|e| {
            tracing::warn!(url = %ep.claude_probe_url, error = %e, "claude rate-limit probe request failed");
            Failure::new("provider not reachable")
        })?;
    let w = header_windows(r.headers());
    if !w.is_empty() {
        return Ok(w);
    }
    let status = r.status().as_u16();
    let message = match status {
        401 => "token expired or revoked".into(),
        429 => "rate limited by Anthropic · retrying later".into(),
        _ if r.status().is_success() => "no rate-limit headers in the answer".into(),
        s => format!("Messages API: HTTP {s}"),
    };
    tracing::warn!(url = %ep.claude_probe_url, status, message = %message, "claude rate-limit probe failed");
    Err(Failure {
        message,
        status: Some(status),
        retry_after: None,
    })
}

struct Cached {
    at: Instant,
    checked_at: f64,
    result: Result<Vec<Window>, String>,
    last_good: Option<(Vec<Window>, f64)>,
}

/// The answer for one credential: when it was asked, its result and the last good windows.
#[derive(Clone, Debug, PartialEq)]
pub struct Checked {
    pub checked_at: f64,
    pub result: Result<Vec<Window>, String>,
    pub last_good: Option<(Vec<Window>, f64)>,
}

impl Checked {
    /// The group to show (identity fields are filled in by the caller).
    pub fn group(&self) -> LimitGroup {
        LimitGroup {
            checked_at: Some(self.checked_at),
            stale: self.result.is_err() && self.last_good.is_some(),
            error: self.result.as_ref().err().cloned(),
            windows: self
                .last_good
                .as_ref()
                .map(|(w, _)| w.clone())
                .unwrap_or_default(),
            windows_checked_at: self.last_good.as_ref().map(|(_, t)| *t),
            ..Default::default()
        }
    }

    /// The error is a property of the credential, not a failure to show (setup-token without
    /// the profile scope, a key without Go subscription), and nothing good was seen before.
    pub fn nothing_to_show(&self) -> bool {
        self.last_good.is_none()
            && self
                .result
                .as_ref()
                .is_err_and(|e| e == NO_SCOPE || e == NO_GO)
    }
}

/// Asks the providers with a per-credential cache and usage-endpoint backoff.
#[derive(Default)]
pub struct Checker {
    cache: Mutex<HashMap<(Kind, String), Cached>>,
    /// Usage endpoints skipped per Claude credential: until when, and the message it gave.
    backoff: Mutex<HashMap<String, (Instant, String)>>,
}

impl Checker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Claude plan limits: the usage endpoint, else (429, 403, …) the Messages API headers.
    pub async fn fetch_claude(
        &self,
        http: &reqwest::Client,
        ep: &Endpoints,
        cred: &str,
    ) -> Result<Vec<Window>, String> {
        let skipped = {
            let mut b = self.backoff.lock().expect("usage backoff");
            match b.get(cred) {
                Some((until, msg)) if *until > Instant::now() => Some(msg.clone()),
                Some(_) => {
                    b.remove(cred);
                    None
                }
                None => None,
            }
        };
        let usage_err = match skipped {
            Some(msg) => msg,
            None if ep.claude_usage_url == "off" => String::new(),
            None => match fetch(
                http,
                &ep.claude_usage_url,
                &ep.user_agent,
                Kind::Claude,
                cred,
            )
            .await
            {
                Ok(w) => return Ok(w),
                // a revoked token fails on the Messages API as well
                Err(f) if f.status == Some(401) => return Err(f.message),
                Err(f) => {
                    let backoff = match f.status {
                        Some(429) => Some(
                            f.retry_after
                                .unwrap_or(RATE_LIMIT_BACKOFF)
                                .clamp(Duration::from_secs(60), SCOPE_BACKOFF),
                        ),
                        Some(403) => Some(SCOPE_BACKOFF),
                        _ => None,
                    };
                    if let Some(d) = backoff {
                        self.backoff
                            .lock()
                            .expect("usage backoff")
                            .insert(cred.to_string(), (Instant::now() + d, f.message.clone()));
                    }
                    f.message
                }
            },
        };
        if ep.claude_probe_url == "off" {
            return Err(if usage_err.is_empty() {
                "unexpected response".into()
            } else {
                usage_err
            });
        }
        probe(http, ep, cred).await.map_err(|f| f.message)
    }

    /// The answer for one credential, asked again only when the cached one is older than
    /// `max_age`.
    pub async fn check(
        &self,
        http: &reqwest::Client,
        ep: &Endpoints,
        kind: Kind,
        cred: &str,
        max_age: Duration,
    ) -> Checked {
        let key = (kind, cred.to_string());
        if let Some(e) = self
            .cache
            .lock()
            .expect("limits cache")
            .get(&key)
            .filter(|e| e.at.elapsed() < max_age)
        {
            return Checked {
                checked_at: e.checked_at,
                result: e.result.clone(),
                last_good: e.last_good.clone(),
            };
        }
        let now = now_secs();
        let result = match kind {
            Kind::Claude => self.fetch_claude(http, ep, cred).await,
            Kind::Go => fetch(http, &ep.go_url, &ep.user_agent, kind, cred)
                .await
                .map_err(|f| f.message),
        };
        self.record(kind, cred, now, result)
    }

    /// Stores an answer that was not asked (e.g. a token known to be expired) like a fetched one.
    pub fn record(
        &self,
        kind: Kind,
        cred: &str,
        now: f64,
        result: Result<Vec<Window>, String>,
    ) -> Checked {
        let mut c = self.cache.lock().expect("limits cache");
        let key = (kind, cred.to_string());
        let prev = c.get(&key).and_then(|e| e.last_good.clone());
        let last_good = match &result {
            Ok(w) => Some((w.clone(), now)),
            Err(_) => prev,
        };
        c.insert(
            key,
            Cached {
                at: Instant::now(),
                checked_at: now,
                result: result.clone(),
                last_good: last_good.clone(),
            },
        );
        Checked {
            checked_at: now,
            result,
            last_good,
        }
    }

    /// Drops cached answers and usage-endpoint backoffs of credentials that are gone (OAuth
    /// access tokens rotate, so both maps would otherwise grow with every refresh).
    pub fn retain(&self, keep: &[(Kind, String)]) {
        self.cache
            .lock()
            .expect("limits cache")
            .retain(|k, _| keep.contains(k));
        self.backoff
            .lock()
            .expect("usage backoff")
            .retain(|cred, _| keep.iter().any(|(k, c)| *k == Kind::Claude && c == cred));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_hints_are_char_safe() {
        assert_eq!(key_hint("short"), "");
        assert_eq!(key_hint("sk-abcdefgh"), "…efgh");
        assert_eq!(key_hint("sk-αβγδεζη"), "…δεζη");
    }

    #[test]
    fn windows_of_both_providers() {
        let c = serde_json::json!({"five_hour": {"utilization": 42.5, "resets_at": "2026-12-15T20:00:00Z"},
                                   "seven_day": {"utilization": 100},
                                   "seven_day_opus": {"utilization": 5}});
        let w = windows(&c, Kind::Claude);
        assert_eq!(w.len(), 2, "per-model windows are left out");
        assert_eq!(w[0].label, "5 hours");
        assert_eq!(w[0].resets_at, Some(1797364800.0));
        assert_eq!(w[1].status, "rate-limited");
        let g = serde_json::json!({"usage": {
            "rolling": {"percent": 3, "status": "ok", "resetsAt": 1797364800000u64},
            "weekly": {"percent": 30},
            "monthly": {"percent": 60, "resetsAt": "2027-01-01T00:00:00Z"}}});
        let w = windows(&g, Kind::Go);
        assert_eq!(
            (w[0].label.as_str(), w[0].resets_at),
            ("5 hours", Some(1797364800.0))
        );
        assert_eq!(w.len(), 3, "the monthly cap stays");
        assert_eq!(w[2].label, "Month");
    }

    #[test]
    fn windows_from_rate_limit_headers() {
        let mut h = reqwest::header::HeaderMap::new();
        for (k, v) in [
            ("anthropic-ratelimit-unified-5h-utilization", "0.425"),
            ("anthropic-ratelimit-unified-5h-reset", "1797364800"),
            ("anthropic-ratelimit-unified-7d-utilization", "0.9"),
            (
                "anthropic-ratelimit-unified-7d-reset",
                "2026-12-15T20:00:00Z",
            ),
            ("anthropic-ratelimit-unified-7d-status", "allowed_warning"),
            ("anthropic-ratelimit-unified-7d_opus-utilization", "0.1"),
        ] {
            h.insert(k, v.parse().unwrap());
        }
        let w = header_windows(&h);
        assert_eq!(w.len(), 2);
        assert_eq!(
            (w[0].id.as_str(), w[0].label.as_str(), w[0].resets_at),
            ("five_hour", "5 hours", Some(1797364800.0))
        );
        assert!((w[0].percent - 42.5).abs() < 1e-9);
        assert_eq!(
            (w[1].label.as_str(), w[1].status.as_str(), w[1].resets_at),
            ("Week", "ok", Some(1797364800.0))
        );
        assert!(header_windows(&reqwest::header::HeaderMap::new()).is_empty());
    }

    fn endpoints(server: &str, usage: bool) -> Endpoints {
        Endpoints {
            claude_usage_url: if usage {
                format!("{server}/api/oauth/usage")
            } else {
                "off".into()
            },
            claude_probe_url: format!("{server}/v1/messages"),
            go_url: format!("{server}/zen/go/v1/usage"),
            ..Default::default()
        }
    }

    fn probe_answer(status: u16) -> wiremock::ResponseTemplate {
        wiremock::ResponseTemplate::new(status)
            .insert_header("anthropic-ratelimit-unified-status", "allowed")
            .insert_header("anthropic-ratelimit-unified-5h-utilization", "0.37")
            .insert_header("anthropic-ratelimit-unified-5h-reset", "1797364800")
            .insert_header("anthropic-ratelimit-unified-5h-status", "allowed")
            .insert_header("anthropic-ratelimit-unified-7d-utilization", "1.0")
            .insert_header("anthropic-ratelimit-unified-7d-reset", "1797796800")
            .insert_header("anthropic-ratelimit-unified-7d-status", "rejected")
    }

    #[tokio::test]
    async fn rate_limited_usage_endpoint_falls_back_to_headers_and_backs_off() {
        use wiremock::matchers::{body_partial_json, header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/oauth/usage"))
            .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "120"))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .and(header("authorization", "Bearer tok-429"))
            .and(header("anthropic-beta", "oauth-2025-04-20"))
            .and(body_partial_json(
                serde_json::json!({"model": "claude-haiku-5-5", "max_tokens": 1}),
            ))
            .respond_with(probe_answer(200))
            .expect(2)
            .mount(&server)
            .await;
        let http = reqwest::Client::new();
        let ep = endpoints(&server.uri(), true);
        let c = Checker::new();
        let w = c.fetch_claude(&http, &ep, "tok-429").await.unwrap();
        assert_eq!(w.len(), 2);
        assert!((w[0].percent - 37.0).abs() < 1e-9);
        assert_eq!(w[0].resets_at, Some(1797364800.0));
        assert_eq!(
            (w[1].percent, w[1].status.as_str()),
            (100.0, "rate-limited")
        );
        // within Retry-After the usage endpoint is not asked again (expect(1) above)
        assert_eq!(c.fetch_claude(&http, &ep, "tok-429").await.unwrap(), w);
        // a rotated token's backoff goes with its cache entry
        c.retain(&[(Kind::Claude, "tok-429".into())]);
        assert_eq!(c.backoff.lock().unwrap().len(), 1);
        c.retain(&[(Kind::Go, "tok-429".into())]);
        assert!(c.backoff.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn probe_reads_headers_of_a_429_and_reports_errors() {
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .and(header("authorization", "Bearer tok-full"))
            .respond_with(probe_answer(429))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .and(header("authorization", "Bearer tok-bad"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&server)
            .await;
        let http = reqwest::Client::new();
        let ep = endpoints(&server.uri(), false);
        let c = Checker::new();
        assert_eq!(
            c.fetch_claude(&http, &ep, "tok-full").await.unwrap().len(),
            2
        );
        assert_eq!(
            c.fetch_claude(&http, &ep, "tok-bad").await.unwrap_err(),
            "token expired or revoked"
        );
    }

    #[tokio::test]
    async fn check_caches_and_keeps_the_last_good_windows() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/zen/go/v1/usage"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"usage": {"rolling": {"percent": 12, "status": "ok"}}}),
            ))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/zen/go/v1/usage"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        let http = reqwest::Client::new();
        let ep = endpoints(&server.uri(), false);
        let c = Checker::new();
        let long = Duration::from_secs(300);
        let first = c.check(&http, &ep, Kind::Go, "key", long).await;
        assert_eq!(first.result.as_ref().unwrap()[0].percent, 12.0);
        // cached: no second request
        assert_eq!(c.check(&http, &ep, Kind::Go, "key", long).await, first);
        // asked again: the error is shown with the last good windows
        let again = c.check(&http, &ep, Kind::Go, "key", Duration::ZERO).await;
        let g = again.group();
        assert_eq!(g.error.as_deref(), Some("HTTP 500"));
        assert!(g.stale);
        assert_eq!(g.windows[0].percent, 12.0);
        assert!(!again.nothing_to_show());
        let refused = c.record(Kind::Go, "zen", 0.0, Err(NO_GO.into()));
        assert!(refused.nothing_to_show());
    }
}
