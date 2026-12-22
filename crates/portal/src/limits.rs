//! Plan limits of subscriptions, asked by the portal itself (HOME-25).
//!
//! A subscription's limits depend only on its credential, not on a machine: the portal holds the
//! credential (the agent profiles Secret), so it asks the provider directly — the same
//! (undocumented) endpoints the machine image's collectors use (`agents_info.py`):
//!
//! - Claude: `GET https://api.anthropic.com/api/oauth/usage` with the OAuth access token
//!   (`CLAUDE_CODE_OAUTH_TOKEN`, or the `anthropic` OAuth login in a Pi/Oh My Pi login file while
//!   its access token is valid — never refreshed here, that would rotate the CLI's refresh token);
//! - OpenCode Go: `GET https://opencode.ai/zen/go/v1/usage` with the key (`OPENCODE_API_KEY`, or the
//!   `opencode-go` entry of a Pi/Oh My Pi login file).
//!
//! The requests, the Messages API fallback for Anthropic's strict usage endpoint
//! (`FLEET_PORTAL_CLAUDE_PROBE_MODEL`, a Haiku by default) and the per-credential cache live in the
//! `plan-limits` crate, shared with `fleet-agent`.
//!
//! Answers are cached per credential for [`TTL`]; a failed request keeps showing the last good
//! windows (marked stale). Each subscription is therefore shown once, also when no machine runs.
//! `FLEET_PORTAL_CLAUDE_LIMITS_URL` / `FLEET_PORTAL_CLAUDE_PROBE_URL` /
//! `FLEET_PORTAL_OPENCODE_GO_URL` override the endpoints (`off` disables one).

use std::sync::OnceLock;
use std::time::Duration;

use plan_limits::{Checker, Endpoints, Kind, key_hint};
use serde_json::Value;

use crate::subscriptions::{CLAUDE_TOKEN_VAR, Subscription};
use crate::usage::LimitGroup;

/// How long one answer is reused.
pub const TTL: Duration = Duration::from_secs(300);
/// A manual refresh asks again only for answers at least this old: clicking the button over and
/// over must not hammer the providers (Anthropic rate-limits its usage endpoint).
pub const MIN_REFRESH: Duration = Duration::from_secs(30);
pub const CLAUDE_LABEL: &str = "Plan limits";
pub const GO_LABEL: &str = "OpenCode Go";

/// The credentials of a subscription that have limits to ask for.
pub fn credentials(sub: &Subscription, now: f64) -> Vec<(Kind, String)> {
    let mut out = vec![];
    for var in [CLAUDE_TOKEN_VAR, "ANTHROPIC_OAUTH_TOKEN"] {
        if let Some(t) = sub.vars.get(var).filter(|t| !t.trim().is_empty()) {
            out.push((Kind::Claude, t.trim().to_string()));
        }
    }
    if let Some(k) = sub
        .vars
        .get("OPENCODE_API_KEY")
        .filter(|k| !k.trim().is_empty())
    {
        out.push((Kind::Go, k.trim().to_string()));
    }
    for var in ["PI_AUTH_JSON", "OMP_AUTH_JSON"] {
        let Some(file) = sub
            .vars
            .get(var)
            .and_then(|v| serde_json::from_str::<Value>(v).ok())
        else {
            continue;
        };
        if let Some(k) = file["opencode-go"]["key"]
            .as_str()
            .filter(|k| !k.is_empty())
        {
            out.push((Kind::Go, k.to_string()));
        }
        let a = &file["anthropic"];
        let expires = a["expires"]
            .as_f64()
            .map(|e| if e > 1e12 { e / 1000.0 } else { e });
        if a["type"] == "oauth"
            && let Some(t) = a["access"].as_str().filter(|t| !t.is_empty())
            && expires.is_none_or(|e| e > now)
        {
            out.push((Kind::Claude, t.to_string()));
        }
    }
    let mut seen = Vec::new();
    out.retain(|item| {
        if seen.contains(item) {
            false
        } else {
            seen.push(item.clone());
            true
        }
    });
    out
}

fn checker() -> &'static Checker {
    static C: OnceLock<Checker> = OnceLock::new();
    C.get_or_init(Checker::new)
}

pub fn endpoints(cfg: &api::Config) -> Endpoints {
    Endpoints {
        claude_usage_url: cfg.portal_claude_limits_url.clone(),
        claude_probe_url: cfg.portal_claude_probe_url.clone(),
        claude_probe_model: cfg.portal_claude_probe_model.clone(),
        go_url: cfg.portal_opencode_go_url.clone(),
        user_agent: "multica-fleet-portal".into(),
    }
}

/// The limit groups of one subscription (answers are cached for [`TTL`]; `refresh` accepts only
/// answers younger than [`MIN_REFRESH`]): `(label, group)` per credential with limits.
pub async fn of_subscription(
    http: &reqwest::Client,
    cfg: &api::Config,
    sub: &Subscription,
    refresh: bool,
) -> Vec<(&'static str, LimitGroup)> {
    let ep = endpoints(cfg);
    let max_age = if refresh { MIN_REFRESH } else { TTL };
    let mut out = vec![];
    for (kind, cred) in credentials(sub, plan_limits::now_secs()) {
        if !ep.enabled(kind) {
            continue;
        }
        let checked = checker().check(http, &ep, kind, &cred, max_age).await;
        // a long-lived `claude setup-token` token has no profile scope and a Zen key is not a Go
        // login: a property of the credential, not an error to show (the usage page notes it) —
        // with the Messages API fallback on, the setup-token still gets its windows from there
        if checked.nothing_to_show() {
            continue;
        }
        let (label, key_hint) = match kind {
            Kind::Claude => (CLAUDE_LABEL, String::new()),
            Kind::Go => (GO_LABEL, key_hint(&cred)),
        };
        out.push((
            label,
            LimitGroup {
                key_hint,
                ..checked.group()
            },
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn sub(vars: &[(&str, &str)]) -> Subscription {
        Subscription {
            name: "s".into(),
            harness: "pi".into(),
            vars: vars
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect::<BTreeMap<_, _>>(),
            ..Default::default()
        }
    }

    #[test]
    fn credentials_of_tokens_and_login_files() {
        assert_eq!(
            credentials(
                &sub(&[(CLAUDE_TOKEN_VAR, " sk-ant-x "), ("OPENCODE_API_KEY", "k1")]),
                0.0
            ),
            [(Kind::Claude, "sk-ant-x".into()), (Kind::Go, "k1".into())]
        );
        let file = r#"{"opencode-go": {"type": "api_key", "key": "go-1"},
                       "anthropic": {"type": "oauth", "access": "acc", "refresh": "r", "expires": 2000000}}"#;
        assert_eq!(
            credentials(&sub(&[("PI_AUTH_JSON", file)]), 1000.0),
            [(Kind::Go, "go-1".into()), (Kind::Claude, "acc".into())]
        );
        // an expired access token is not used (refreshing it would log the CLI out)
        assert_eq!(
            credentials(&sub(&[("PI_AUTH_JSON", file)]), 3_000_000.0),
            [(Kind::Go, "go-1".into())]
        );
        assert!(
            credentials(&sub(&[("OTHER", "x"), ("OMP_AUTH_JSON", "not json")]), 0.0).is_empty()
        );
    }
}
