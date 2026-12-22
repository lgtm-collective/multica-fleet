//! Session in an encrypted, signed cookie (`axum-extra` private cookies, AES-GCM).
//!
//! The cookie holds the login identity and a CSRF token; it expires after `FLEET_PORTAL_SESSION_TTL`
//! (checked on the server, not only by the browser).

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::extract::{FromRef, FromRequestParts};
use axum::http::request::Parts;
use axum::response::{IntoResponse, Redirect, Response};
use axum_extra::extract::PrivateCookieJar;
use axum_extra::extract::cookie::{Cookie, Key, SameSite};
use serde::{Deserialize, Serialize};

/// `__Host-` = Secure, Path=/, no Domain: a sibling subdomain cannot set or read it.
pub const COOKIE_SECURE: &str = "__Host-fleet-session";
/// Plain-HTTP development (`FLEET_PORTAL_URL=http://...`) cannot use the `__Host-` prefix.
pub const COOKIE_DEV: &str = "fleet-session";

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Session {
    /// OIDC provider id + subject = the identity (`Account` owner).
    pub provider: String,
    pub subject: String,
    pub email: String,
    pub name: String,
    pub admin: bool,
    /// OIDC groups of the login (decide which MCP servers the user may pick).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub groups: Vec<String>,
    pub csrf: String,
    /// Unix seconds.
    pub expires: u64,
}

/// How the portal writes its cookie.
#[derive(Clone)]
pub struct CookieConfig {
    pub key: Key,
    pub secure: bool,
    pub ttl: Duration,
}

impl CookieConfig {
    pub fn name(&self) -> &'static str {
        if self.secure {
            COOKIE_SECURE
        } else {
            COOKIE_DEV
        }
    }
}

/// Reads the cookie key: at least 64 bytes; the first 64 are used (signing + encryption).
pub fn key_from_bytes(bytes: &[u8]) -> Result<Key, String> {
    if bytes.len() < 64 {
        return Err(format!(
            "session key has {} bytes, need at least 64 (e.g. `head -c 64 /dev/urandom`)",
            bytes.len()
        ));
    }
    Ok(Key::from(bytes))
}

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// 32 random bytes, hex.
pub fn random_token() -> String {
    let mut b = [0u8; 32];
    getrandom::fill(&mut b).expect("OS random source");
    b.iter().map(|x| format!("{x:02x}")).collect()
}

impl Session {
    /// A new session for a logged-in identity, with a fresh CSRF token.
    pub fn new(
        provider: &str,
        subject: &str,
        email: &str,
        name: &str,
        admin: bool,
        ttl: Duration,
    ) -> Self {
        Self {
            provider: provider.into(),
            subject: subject.into(),
            email: email.into(),
            name: name.into(),
            admin,
            groups: vec![],
            csrf: random_token(),
            expires: now() + ttl.as_secs(),
        }
    }

    /// Constant-time comparison of a submitted CSRF token.
    pub fn csrf_ok(&self, token: &str) -> bool {
        let (a, b) = (self.csrf.as_bytes(), token.as_bytes());
        a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
    }
}

pub fn store(jar: PrivateCookieJar, cfg: &CookieConfig, s: &Session) -> PrivateCookieJar {
    let value = serde_json::to_string(s).expect("session serializes");
    jar.add(
        Cookie::build((cfg.name(), value))
            .path("/")
            .secure(cfg.secure)
            .http_only(true)
            .same_site(SameSite::Lax)
            .max_age(time::Duration::seconds(cfg.ttl.as_secs() as i64)),
    )
}

pub fn clear(jar: PrivateCookieJar, cfg: &CookieConfig) -> PrivateCookieJar {
    remove(jar, cfg, cfg.name())
}

/// Removes one of the portal's cookies. The removal needs the same `Secure` attribute as the
/// cookie: browsers ignore a `__Host-` Set-Cookie without it, which would leave e.g. the session
/// in place after logout.
pub fn remove(jar: PrivateCookieJar, cfg: &CookieConfig, name: &'static str) -> PrivateCookieJar {
    jar.remove(
        Cookie::build(name)
            .path("/")
            .secure(cfg.secure)
            .http_only(true)
            .same_site(SameSite::Lax),
    )
}

pub fn load(jar: &PrivateCookieJar, cfg: &CookieConfig) -> Option<Session> {
    let s: Session = serde_json::from_str(jar.get(cfg.name())?.value()).ok()?;
    (s.expires > now()).then_some(s)
}

/// Extractor for pages that need a login: no (valid) session → redirect to `/login`.
pub struct User(pub Session);

impl<S> FromRequestParts<S> for User
where
    S: Send + Sync,
    CookieConfig: FromRef<S>,
    Key: FromRef<S>,
{
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let cfg = CookieConfig::from_ref(state);
        let jar = PrivateCookieJar::<Key>::from_request_parts(parts, state)
            .await
            .map_err(IntoResponse::into_response)?;
        load(&jar, &cfg)
            .map(User)
            .ok_or_else(|| Redirect::to("/login").into_response())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_needs_64_bytes() {
        assert!(key_from_bytes(&[1; 63]).is_err());
        assert!(key_from_bytes(&[1; 64]).is_ok());
    }

    #[test]
    fn csrf_compare() {
        let s = Session::new("p", "s", "e", "n", false, Duration::from_secs(60));
        assert_eq!(s.csrf.len(), 64);
        assert!(s.csrf_ok(&s.csrf.clone()));
        assert!(!s.csrf_ok(""));
        assert!(!s.csrf_ok(&s.csrf[1..]));
        assert_ne!(s.csrf, random_token());
    }
}
