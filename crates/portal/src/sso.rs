//! "Connect with SSO" (optional, per provider `multicaLogin`): creates the user's Multica
//! personal access key through Multica's own OAuth login at the same provider, instead of the
//! user pasting one.
//!
//! The browser goes to the provider with **Multica's** OAuth client and comes back to
//! `/account/sso/callback`; the portal hands the code to Multica (`POST /auth/google`, Multica
//! exchanges it with its own client secret), gets a session token of the Multica user, checks it
//! like a pasted key (email always), creates a key with `POST /api/tokens` and stores it like a
//! pasted one. The session token is used only for these calls and never stored.

use axum::Router;
use axum::extract::{Query, State};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::get;
use axum_extra::extract::PrivateCookieJar;
use axum_extra::extract::cookie::{Cookie, SameSite};
use serde::{Deserialize, Serialize};

use crate::session::{self, CookieConfig, Session, User};
use crate::{AppError, AppState, key_failed, multica_unreachable};

/// Lifetime of the state cookie (time to pass the provider).
const PENDING_TTL: u64 = 600;

/// State between `/account/sso` and the callback, in a private cookie.
#[derive(Debug, Deserialize, PartialEq, Serialize)]
pub struct Pending {
    pub provider: String,
    pub subject: String,
    pub state: String,
    pub expires: u64,
}

fn pending_cookie(cfg: &CookieConfig) -> &'static str {
    if cfg.secure {
        "__Host-fleet-sso"
    } else {
        "fleet-sso"
    }
}

/// Set once the onboarding page started the flow by itself (`autoStart`): it does so only once
/// per browser session, so a failing login does not loop.
fn auto_cookie(cfg: &CookieConfig) -> &'static str {
    if cfg.secure {
        "__Host-fleet-sso-auto"
    } else {
        "fleet-sso-auto"
    }
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/account/sso", get(start))
        .route("/account/sso/callback", get(callback))
}

/// Whether the login's provider offers "Connect with SSO".
pub fn enabled(st: &AppState, user: &Session) -> bool {
    st.0.provider(&user.provider)
        .and_then(|p| p.multica_login())
        .is_some()
}

/// The authorization URL to send the browser to, and the state to keep; `Err` = message for
/// the user.
pub async fn begin(st: &AppState, user: &Session) -> Result<(String, Pending), String> {
    let p = &st.0;
    let Some((provider, m)) = p
        .provider(&user.provider)
        .and_then(|pr| pr.multica_login().map(|m| (pr, m)))
    else {
        return Err("Connect with SSO is not enabled for your login.".into());
    };
    let authorize = if m.authorize_url.is_empty() {
        p.oidc.authorization_endpoint(provider).await.map_err(|e| {
            tracing::warn!(provider = %provider.id, error = e.message(), "sso: discovery");
            format!(
                "{} is not reachable right now, try again later.",
                provider.display_name
            )
        })?
    } else {
        m.authorize_url.clone()
    };
    let client_id = if m.client_id.is_empty() {
        match multica_client::login_client_id(&p.http, &p.config.multica_server_url).await {
            Ok(Some(id)) => id,
            Ok(None) => {
                return Err(
                    "Multica has no SSO login configured, so no key can be created this way. \
                     Paste a key instead."
                        .into(),
                );
            }
            Err(e) => {
                tracing::warn!(error = %e, "sso: multica /api/config");
                return Err(multica_unreachable(&p.config.multica_server_url, &e));
            }
        }
    } else {
        m.client_id.clone()
    };
    let mut url = reqwest::Url::parse(&authorize).map_err(|e| {
        tracing::warn!(provider = %provider.id, error = %e, url = %authorize, "sso: authorization endpoint");
        "Connect with SSO is misconfigured; ask an admin.".to_string()
    })?;
    let state = openidconnect::CsrfToken::new_random().secret().clone();
    url.query_pairs_mut()
        .append_pair("response_type", "code")
        .append_pair("client_id", &client_id)
        .append_pair("redirect_uri", &p.oidc.sso_redirect_uri())
        .append_pair("scope", &m.scopes.join(" "))
        .append_pair("state", &state);
    Ok((
        url.to_string(),
        Pending {
            provider: provider.id.clone(),
            subject: user.subject.clone(),
            state,
            expires: session::now() + PENDING_TTL,
        },
    ))
}

/// Redirect to the provider with the state cookie (and the auto-start marker if `auto`).
pub fn redirect(
    jar: PrivateCookieJar,
    cfg: &CookieConfig,
    url: &str,
    pending: &Pending,
    auto: bool,
) -> Response {
    let cookie = Cookie::build((
        pending_cookie(cfg),
        serde_json::to_string(pending).expect("pending serializes"),
    ))
    .path("/")
    .secure(cfg.secure)
    .http_only(true)
    // Lax: sent on the provider's top-level redirect back to the callback
    .same_site(SameSite::Lax)
    .max_age(time::Duration::seconds(PENDING_TTL as i64));
    let mut jar = jar.add(cookie);
    if auto {
        jar = mark_auto(jar, cfg);
    }
    (jar, Redirect::to(url)).into_response()
}

/// Whether the onboarding page may start the flow by itself.
pub fn may_auto_start(st: &AppState, user: &Session, jar: &PrivateCookieJar) -> bool {
    st.0.provider(&user.provider)
        .and_then(|p| p.multica_login())
        .is_some_and(|m| m.auto_start)
        && jar.get(auto_cookie(&st.0.cookie)).is_none()
}

/// Browser-session cookie: the auto start happened.
pub fn mark_auto(jar: PrivateCookieJar, cfg: &CookieConfig) -> PrivateCookieJar {
    jar.add(
        Cookie::build((auto_cookie(cfg), "1"))
            .path("/")
            .secure(cfg.secure)
            .http_only(true)
            .same_site(SameSite::Lax),
    )
}

/// The "Connect with SSO" button. A GET link like the login buttons: the CSP's
/// `form-action 'self'` would block a form's redirect to the provider. Starting is harmless
/// (it can only link the login's own Multica user); the callback is bound to the state cookie.
async fn start(
    State(st): State<AppState>,
    User(user): User,
    jar: PrivateCookieJar,
) -> Result<Response, AppError> {
    match begin(&st, &user).await {
        Ok((url, pending)) => Ok(redirect(jar, &st.0.cookie, &url, &pending, false)),
        Err(msg) => {
            let existing = st.0.account_of(&user).await?;
            key_failed(&st, user, existing.as_ref(), &msg).await
        }
    }
}

#[derive(Deserialize)]
struct CallbackQuery {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
    error_description: Option<String>,
}

async fn callback(
    State(st): State<AppState>,
    User(user): User,
    Query(q): Query<CallbackQuery>,
    jar: PrivateCookieJar,
) -> Result<Response, AppError> {
    let cfg = &st.0.cookie;
    let pending: Option<Pending> = jar
        .get(pending_cookie(cfg))
        .and_then(|c| serde_json::from_str(c.value()).ok());
    let jar = jar.remove(Cookie::build(pending_cookie(cfg)).path("/"));
    let r = finish(&st, user, q, pending).await?;
    Ok((jar, r).into_response())
}

async fn finish(
    st: &AppState,
    user: Session,
    q: CallbackQuery,
    pending: Option<Pending>,
) -> Result<Response, AppError> {
    let p = &st.0;
    let existing = p.account_of(&user).await?;
    let provider_name = p
        .provider(&user.provider)
        .map_or("The login provider", |pr| pr.display_name.as_str());
    if let Some(e) = q.error {
        tracing::info!(provider = %user.provider, error = %e, description = ?q.error_description, "sso: provider returned an error");
        let msg = format!("{provider_name} refused the Multica login ({e}).");
        return key_failed(st, user, existing.as_ref(), &msg).await;
    }
    let valid = pending.filter(|pd| {
        pd.provider == user.provider
            && pd.subject == user.subject
            && pd.expires > session::now()
            && q.state
                .as_deref()
                .is_some_and(|s| crate::constant_eq(s, &pd.state))
    });
    let (Some(_), Some(code)) = (valid, q.code) else {
        return key_failed(
            st,
            user,
            existing.as_ref(),
            "The SSO login expired or was started elsewhere; please try again.",
        )
        .await;
    };
    let server = &p.config.multica_server_url;
    let jwt = match multica_client::oauth_login(&p.http, server, &code, &p.oidc.sso_redirect_uri())
        .await
    {
        Ok(t) => t,
        Err(e) => {
            tracing::warn!(error = %e, "sso: multica /auth/google");
            let msg = login_error(server, &e);
            return key_failed(st, user, existing.as_ref(), &msg).await;
        }
    };
    let multica = multica_client::Client::with_http(p.http.clone(), server, jwt);
    let me = match multica.me().await {
        Ok(me) => me,
        Err(e) => {
            tracing::warn!(error = %e, "sso: multica /api/me");
            let msg = multica_unreachable(server, &e);
            return key_failed(st, user, existing.as_ref(), &msg).await;
        }
    };
    // always: the key must be the login's own Multica user
    let name = match crate::check_link(st, &user, existing.as_ref(), &me, true).await? {
        Ok(name) => name,
        Err(msg) => return key_failed(st, user, existing.as_ref(), &msg).await,
    };
    let token = match multica.create_token(&token_name(p.oidc.portal_url())).await {
        Ok(t) if account_key_ok(&t.token) => t,
        Ok(t) => {
            tracing::warn!(token = %t.id, "sso: multica created an unusable key");
            let msg = "Multica created an unusable key; paste a key instead.";
            return key_failed(st, user, existing.as_ref(), msg).await;
        }
        Err(e) => {
            tracing::warn!(error = %e, "sso: multica POST /api/tokens");
            let msg = multica_unreachable(server, &e);
            return key_failed(st, user, existing.as_ref(), &msg).await;
        }
    };
    tracing::info!(account = %name, token = %token.id, "sso: created a Multica key");
    crate::store_link(
        st,
        user,
        existing.is_some(),
        &name,
        &me,
        &token.token,
        Some(&token.id),
        "sso",
    )
    .await
}

fn account_key_ok(key: &str) -> bool {
    crate::account::key_looks_valid(key)
}

/// Name of the created key in Multica's token list: `multica-fleet (fleet.example)`.
pub fn token_name(portal_url: &str) -> String {
    let host = reqwest::Url::parse(portal_url)
        .ok()
        .and_then(|u| u.host_str().map(String::from))
        .unwrap_or_default();
    if host.is_empty() {
        crate::app_name().to_string()
    } else {
        format!("{} ({host})", crate::app_name())
    }
}

/// User-facing message for a failed `POST /auth/google`.
fn login_error(server: &str, e: &multica_client::Error) -> String {
    match (e.status().map(|s| s.as_u16()), e) {
        (Some(429), _) => {
            "Multica refused: too many logins in the last minute (its RATE_LIMIT_AUTH). \
                           Please try again in a minute."
                .into()
        }
        (Some(400), _) => {
            "Multica could not use the login (code rejected or expired). Please try again.".into()
        }
        // also "login is not configured" (GOOGLE_CLIENT_ID / _SECRET unset) and disabled users
        (Some(403), multica_client::Error::Api { message, .. }) => {
            format!("Multica refused the login: {message}")
        }
        _ => multica_unreachable(server, e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_names() {
        assert_eq!(
            token_name("https://fleet.example/"),
            format!("{} (fleet.example)", crate::app_name())
        );
        assert_eq!(token_name("nope"), crate::app_name());
    }
}
