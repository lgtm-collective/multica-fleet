//! multica-fleet portal: OIDC login, Multica key linking and the machines UI.
//! Server-rendered with askama + htmx; writes CRs and Secrets, never pods.

pub mod account;
pub mod admin;
pub mod agent;
pub mod agents;
pub mod audit;
pub mod context;
pub mod groups;
pub mod limits;
pub mod machine_stats;
pub mod machines;
pub mod metrics;
pub mod oidc;
pub mod prefetch;
pub mod profiles;
pub mod providers;
pub mod secrets;
pub mod session;
pub mod shared_agent_profiles;
pub mod shared_providers;
pub mod shared_skillsets;
pub mod skills;
pub mod sso;
pub mod subscriptions;
pub mod task_retention;
pub mod terminal;
pub mod usage;
pub mod user_mcp;

use std::sync::{Arc, OnceLock};

use askama::Template;
use axum::Router;
use axum::extract::{FromRef, Path, Query, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Form, middleware};
use axum_extra::extract::PrivateCookieJar;
use axum_extra::extract::cookie::{Cookie, Key, SameSite};
use kube::ResourceExt;
use serde::Deserialize;

use crate::providers::Provider;
use crate::session::{CookieConfig, Session, User};

pub struct Portal {
    pub config: api::Config,
    pub providers: Vec<Provider>,
    pub cookie: CookieConfig,
    pub oidc: oidc::Oidc,
    pub kube: kube::Client,
    /// Shared connection pool for Multica API calls.
    pub http: reqwest::Client,
    /// Installation key for fleet-agent tokens (`FLEET_AGENT_KEY_FILE`).
    pub agent_key: Vec<u8>,
    /// Tests: one fleet-agent URL for every machine.
    pub agent_url_override: Option<String>,
    pub audit: audit::Audit,
}

impl Portal {
    pub fn provider(&self, id: &str) -> Option<&Provider> {
        self.providers.iter().find(|p| p.id == id)
    }

    /// Issuer of the session's provider = first half of the identity.
    pub fn issuer(&self, s: &Session) -> &str {
        self.provider(&s.provider)
            .map(|p| p.issuer.as_str())
            .unwrap_or_default()
    }

    pub async fn account_of(&self, s: &Session) -> Result<Option<api::Account>, AppError> {
        account::find(&self.kube, self.issuer(s), &s.subject)
            .await
            .map_err(AppError::kube)
    }
}

#[derive(Clone)]
pub struct AppState(pub Arc<Portal>);

impl FromRef<AppState> for Key {
    fn from_ref(s: &AppState) -> Key {
        s.0.cookie.key.clone()
    }
}

impl FromRef<AppState> for CookieConfig {
    fn from_ref(s: &AppState) -> CookieConfig {
        s.0.cookie.clone()
    }
}

/// Application name and brand mark shown to users (`FLEET_APP_NAME`), set once by [`router`].
/// Process-wide so every template reaches it as `crate::app_name()` without a field of its own.
static BRAND: OnceLock<(String, String)> = OnceLock::new();

/// The application name shown to users; `multica-fleet` until [`router`] has set it.
pub fn app_name() -> &'static str {
    BRAND
        .get()
        .map_or(api::config::DEFAULT_APP_NAME, |b| b.0.as_str())
}

/// Short mark in front of the name in the brand (`mf` for `multica-fleet`).
pub fn app_mark() -> &'static str {
    BRAND.get().map_or("mf", |b| b.1.as_str())
}

/// Initials of the first two words (`multica-fleet` → `mf`, `Acme Agents` → `AA`), or the first
/// two characters of a single word.
pub fn brand_mark(name: &str) -> String {
    let words: Vec<&str> = name
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    match words.as_slice() {
        [] => name.chars().take(2).collect(),
        [one] => one.chars().take(2).collect(),
        [a, b, ..] => a.chars().take(1).chain(b.chars().take(1)).collect(),
    }
}

pub fn router(portal: Portal) -> Router {
    let name = portal.config.app_name.clone();
    // the first portal of the process wins (there is one per process outside of tests)
    let mark = brand_mark(&name);
    let _ = BRAND.set((name, mark));
    let state = AppState(Arc::new(portal));
    Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .route("/login", get(login))
        .route("/logout", post(logout))
        .route("/account", get(account_page))
        .route("/account/key", post(account_key))
        .route("/account/retention", post(task_retention::save))
        .route("/auth/{provider}/login", get(auth_login))
        .route("/auth/{provider}/callback", get(auth_callback))
        .route("/static/htmx.min.js", get(htmx))
        .route("/static/htmx-sse.min.js", get(htmx_sse))
        .route(
            "/static/xterm.js",
            get(|| async { asset(XTERM_JS, "text/javascript") }),
        )
        .route(
            "/static/xterm-addon-fit.js",
            get(|| async { asset(XTERM_FIT, "text/javascript") }),
        )
        .route(
            "/static/xterm.css",
            get(|| async { asset(XTERM_CSS, "text/css") }),
        )
        .route(
            "/static/portal.js",
            get(|| async { asset(PORTAL_JS, "text/javascript") }),
        )
        .route(
            "/static/terminal.js",
            get(|| async { asset(TERMINAL_JS, "text/javascript") }),
        )
        .route(
            "/static/skills.js",
            get(|| async { asset(SKILLS_JS, "text/javascript") }),
        )
        .route(
            "/static/skills-editor.js",
            get(|| async { asset(SKILLS_EDITOR_JS, "text/javascript") }),
        )
        .route("/machines/{name}/terminal", get(terminal::page_handler))
        .route("/machines/{name}/terminal/ws", get(terminal::ws_handler))
        .route("/static/portal.css", get(css))
        .merge(machines::routes())
        .merge(secrets::routes())
        .merge(subscriptions::routes())
        .merge(profiles::routes())
        .merge(skills::routes())
        .merge(sso::routes())
        .merge(user_mcp::routes())
        .merge(groups::routes())
        .merge(agents::routes())
        .merge(admin::routes())
        .merge(audit::routes())
        .merge(usage::routes())
        // Checked on every request: a blocked account gets no page, form action or terminal,
        // even with an existing session cookie. Login/static/health stay reachable.
        .layer(middleware::from_fn_with_state(state.clone(), block_gate))
        .layer(middleware::map_response(security_headers))
        .layer(middleware::from_fn(metrics::track))
        .with_state(state)
}

#[derive(Template)]
#[template(path = "blocked.html")]
struct BlockedPage {
    csrf: Option<String>,
    reason: Option<String>,
}

/// Server-side account block gate for every authenticated route (the cookie itself is stateless).
async fn block_gate(
    State(st): State<AppState>,
    req: axum::extract::Request,
    next: middleware::Next,
) -> Response {
    let path = req.uri().path();
    let exempt = path == "/healthz"
        || path == "/login"
        || path == "/logout"
        || path.starts_with("/static/")
        || path.starts_with("/auth/");
    if exempt {
        return next.run(req).await;
    }
    let cfg = &st.0.cookie;
    let jar = PrivateCookieJar::from_headers(req.headers(), cfg.key.clone());
    let Some(s) = session::load(&jar, cfg) else {
        return next.run(req).await;
    };
    metrics::get().seen(&format!("{}/{}", s.provider, s.subject));
    match st.0.account_of(&s).await {
        Ok(Some(a)) if a.spec.blocked => {
            let reason = a
                .spec
                .blocked_reason
                .clone()
                .map(|r| r.trim().to_string())
                .filter(|r| !r.is_empty());
            let html = match (BlockedPage {
                csrf: Some(s.csrf.clone()),
                reason,
            })
            .render()
            {
                Ok(html) => html,
                Err(e) => {
                    tracing::warn!(error = %e, "blocked page render failed");
                    "This account has been blocked by an administrator.".into()
                }
            };
            let mut res = (StatusCode::FORBIDDEN, Html(html)).into_response();
            let cookie = format!(
                "{}=; Path=/; Max-Age=0; HttpOnly; SameSite=Lax{}",
                cfg.name(),
                if cfg.secure { "; Secure" } else { "" }
            );
            if let Ok(v) = HeaderValue::from_str(&cookie) {
                res.headers_mut().append(header::SET_COOKIE, v);
            }
            res
        }
        Ok(_) => next.run(req).await,
        Err(e) => e.into_response(),
    }
}

/// Errors shown to the user as a plain page; details go to the log.
pub struct AppError(StatusCode, String);

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        if self.0.is_server_error() {
            tracing::error!(status = self.0.as_u16(), message = %self.1, "portal request failed");
        } else if self.0.is_client_error() {
            tracing::debug!(status = self.0.as_u16(), message = %self.1, "portal request rejected");
        }
        (self.0, self.1).into_response()
    }
}

impl AppError {
    pub fn kube(e: kube::Error) -> Self {
        tracing::error!(error = %e, "kubernetes API");
        // A quota refusal is a user-visible limit, not a broken cluster: say what happened
        // instead of showing the raw API error (cluster test R4).
        if let kube::Error::Api(api) = &e
            && api.code == 403
            && api.message.contains("exceeded quota")
        {
            metrics::get().kube_error("quota");
            return AppError(
                StatusCode::CONFLICT,
                format!(
                    "A limit of your account is reached ({}). Delete a machine or ask an admin \
                     to raise the limit or clean up kept volumes.",
                    quota_hint(&api.message)
                ),
            );
        }
        metrics::get().kube_error("unavailable");
        AppError(
            StatusCode::SERVICE_UNAVAILABLE,
            "The cluster API is not available right now; please try again.".into(),
        )
    }
}

impl From<askama::Error> for AppError {
    fn from(e: askama::Error) -> Self {
        tracing::error!(error = %e, "template");
        AppError(StatusCode::INTERNAL_SERVER_ERROR, "template error".into())
    }
}

/// The quota name and its numbers from "exceeded quota: fleet, requested: …, used: …, limited: …".
fn quota_hint(message: &str) -> String {
    let after = message
        .split("exceeded quota:")
        .nth(1)
        .map(str::trim)
        .unwrap_or(message);
    after.chars().take(200).collect()
}

fn page(t: impl Template) -> Result<Html<String>, AppError> {
    Ok(Html(t.render()?))
}

#[derive(Template)]
#[template(path = "login.html")]
struct LoginPage<'a> {
    csrf: Option<String>,
    providers: &'a [Provider],
    error: Option<String>,
}

/// Linked account: the account page in the app layout.
#[derive(Template)]
#[template(path = "account.html")]
struct AccountPage {
    csrf: Option<String>,
    user: Session,
    machine_usage: Option<crate::machines::NavUsage>,
    account_name: String,
    multica_user: String,
    /// Task-directory retention (own values, installation maxima).
    retention: Vec<task_retention::TaskDirField>,
    retention_saved: bool,
    retention_error: Option<String>,
    error: Option<String>,
    saved: bool,
    /// "Connect with SSO" is offered (provider `multicaLogin`).
    sso: bool,
}

/// No account yet: only the key dialog, without the app's navigation (nothing else works
/// before a Multica user is linked).
#[derive(Template)]
#[template(path = "onboarding.html")]
struct OnboardingPage {
    csrf: Option<String>,
    user: Session,
    require_email_match: bool,
    error: Option<String>,
    /// "Connect with SSO" is offered (provider `multicaLogin`).
    sso: bool,
}

#[derive(Deserialize, Default)]
struct AccountQuery {
    /// `saved` after the task-directory retention was saved.
    #[serde(default)]
    retention: Option<String>,
    #[serde(default)]
    retention_error: Option<String>,
}

async fn account_page(
    State(st): State<AppState>,
    User(user): User,
    Query(q): Query<AccountQuery>,
    jar: PrivateCookieJar,
) -> Result<Response, AppError> {
    let account = st.0.account_of(&user).await?;
    let mut error = None;
    // onboarding with `multicaLogin.autoStart`: straight to the provider, once per browser session
    if account.is_none() && sso::may_auto_start(&st, &user, &jar) {
        match sso::begin(&st, &user).await {
            Ok((url, pending)) => {
                return Ok(sso::redirect(jar, &st.0.cookie, &url, &pending, true));
            }
            Err(msg) => error = Some(msg),
        }
    }
    let machine_usage = match &account {
        Some(a) => Some(crate::machines::usage_for(&st, a).await?),
        None => None,
    };
    let jar = if error.is_some() {
        sso::mark_auto(jar, &st.0.cookie)
    } else {
        jar
    };
    let html = account_view(
        &st,
        user,
        linked(account.as_ref()),
        error,
        false,
        machine_usage,
        &q,
    )?;
    Ok((jar, html).into_response())
}

/// `(account name, Multica user id, task-directory retention)` of a linked account.
type Linked = (String, String, Option<api::account::TaskDirRetention>);

fn linked(a: Option<&api::Account>) -> Option<Linked> {
    a.map(|a| {
        (
            a.name_any(),
            a.spec.multica.user_id.clone(),
            a.spec.retention.as_ref().and_then(|r| r.task_dirs.clone()),
        )
    })
}

fn account_view(
    st: &AppState,
    user: Session,
    linked: Option<Linked>,
    error: Option<String>,
    saved: bool,
    machine_usage: Option<crate::machines::NavUsage>,
    q: &AccountQuery,
) -> Result<Html<String>, AppError> {
    let sso = sso::enabled(st, &user);
    match linked {
        Some((account_name, multica_user, retention)) => page(AccountPage {
            csrf: Some(user.csrf.clone()),
            user,
            machine_usage,
            account_name,
            multica_user,
            retention: task_retention::fields(retention.as_ref(), &st.0.config),
            retention_saved: q.retention.as_deref() == Some("saved"),
            retention_error: q.retention_error.clone(),
            error,
            saved,
            sso,
        }),
        None => page(OnboardingPage {
            csrf: Some(user.csrf.clone()),
            user,
            require_email_match: st.0.config.portal_require_email_match,
            error,
            sso,
        }),
    }
}

#[derive(Deserialize)]
struct KeyForm {
    csrf: String,
    key: String,
}

/// Links a Multica key (onboarding) or replaces it (key rotation).
async fn account_key(
    State(st): State<AppState>,
    User(user): User,
    Form(f): Form<KeyForm>,
) -> Result<Response, AppError> {
    if !user.csrf_ok(&f.csrf) {
        return Err(AppError(StatusCode::FORBIDDEN, "invalid CSRF token".into()));
    }
    let p = &st.0;
    let existing = p.account_of(&user).await?;
    let key = f.key.trim();
    if !account::key_looks_valid(key) {
        return key_failed(
            &st,
            user,
            existing.as_ref(),
            "That does not look like a Multica personal access key.",
        )
        .await;
    }
    let me = match multica_client::Client::with_http(
        p.http.clone(),
        &p.config.multica_server_url,
        key,
    )
    .me()
    .await
    {
        Ok(me) => me,
        Err(e) if matches!(e.status().map(|s| s.as_u16()), Some(401 | 403)) => {
            return key_failed(
                &st,
                user,
                existing.as_ref(),
                "Multica did not accept this key.",
            )
            .await;
        }
        Err(e) => {
            tracing::warn!(error = %e, server = %p.config.multica_server_url, "multica /api/me");
            let msg = multica_unreachable(&p.config.multica_server_url, &e);
            return key_failed(&st, user, existing.as_ref(), &msg).await;
        }
    };
    let name = match check_link(
        &st,
        &user,
        existing.as_ref(),
        &me,
        p.config.portal_require_email_match,
    )
    .await?
    {
        Ok(name) => name,
        Err(msg) => return key_failed(&st, user, existing.as_ref(), &msg).await,
    };
    store_link(&st, user, existing.is_some(), &name, &me, key, None, "").await
}

/// The onboarding / account page with an error about the key (422).
pub(crate) async fn key_failed(
    st: &AppState,
    user: Session,
    existing: Option<&api::Account>,
    msg: &str,
) -> Result<Response, AppError> {
    let machine_usage = match existing {
        Some(a) => Some(crate::machines::usage_for(st, a).await?),
        None => None,
    };
    Ok((
        StatusCode::UNPROCESSABLE_ENTITY,
        account_view(
            st,
            user,
            linked(existing),
            Some(msg.to_string()),
            false,
            machine_usage,
            &AccountQuery::default(),
        )?,
    )
        .into_response())
}

/// May the login link (or keep) the Multica user `me`? `Ok(account name)` or the refusal
/// shown to the user.
pub(crate) async fn check_link(
    st: &AppState,
    user: &Session,
    existing: Option<&api::Account>,
    me: &multica_client::Me,
    require_email_match: bool,
) -> Result<Result<String, String>, AppError> {
    let p = &st.0;
    if require_email_match && !account::email_matches(&user.email, &me.email) {
        return Ok(Err(format!(
            "This key belongs to the Multica user {}, but you are logged in as {}. Use a key of your own Multica account.",
            if me.email.is_empty() {
                "without an email"
            } else {
                &me.email
            },
            if user.email.is_empty() {
                "a login without an email"
            } else {
                &user.email
            },
        )));
    }
    if let Some(a) = existing
        && a.spec.multica.user_id != me.id
    {
        return Ok(Err(
            "This key belongs to a different Multica user than the one linked to your account."
                .into(),
        ));
    }
    let name = existing.map(|a| a.name_any()).unwrap_or_else(|| {
        account::account_name(&user.email, &user.name, p.issuer(user), &user.subject)
    });
    if account::linked_elsewhere(&p.kube, &me.id, Some(&name))
        .await
        .map_err(AppError::kube)?
    {
        return Ok(Err(
            "This Multica user is already linked to another login. Ask an admin if this is wrong."
                .into(),
        ));
    }
    Ok(Ok(name))
}

/// Saves a checked key (key Secret + `Account`), revokes the portal-created key it replaces and
/// shows the account page. `token_id`: Multica id of the key if the portal created it;
/// `detail`: audit detail (`sso` for "Connect with SSO").
#[allow(clippy::too_many_arguments)]
pub(crate) async fn store_link(
    st: &AppState,
    user: Session,
    replace: bool,
    name: &str,
    me: &multica_client::Me,
    key: &str,
    token_id: Option<&str>,
    detail: &str,
) -> Result<Response, AppError> {
    let p = &st.0;
    let system_ns = &p.config.system_namespace;
    let previous = if replace {
        account::created_token_id(&p.kube, name, system_ns).await
    } else {
        None
    };
    let new = account::NewAccount {
        name,
        issuer: p.issuer(&user),
        subject: &user.subject,
        email: &user.email,
        multica_user_id: &me.id,
        groups: &user.groups,
    };
    account::save(&p.kube, &new, key, token_id, system_ns)
        .await
        .map_err(AppError::kube)?;
    // The replaced key was created by the portal and never shown to anyone: nothing else uses it.
    if let Some(old) = previous.filter(|old| Some(old.as_str()) != token_id) {
        let c =
            multica_client::Client::with_http(p.http.clone(), &p.config.multica_server_url, key);
        match c.revoke_token(&old).await {
            Ok(()) => {
                tracing::info!(account = %name, token = %old, "revoked the replaced Multica key")
            }
            Err(e) => {
                tracing::warn!(account = %name, token = %old, error = %e, "revoking the replaced Multica key failed")
            }
        }
    }
    p.audit
        .record(audit::Audit::event(
            &user,
            if replace {
                "account.key.replace"
            } else {
                "account.create"
            },
            name,
            detail,
        ))
        .await;
    // the account was just written: show it even if a list does not return it yet
    let me_link = Some((name.to_string(), me.id.clone(), None));
    let machine_usage = crate::machines::nav_usage(st, &user).await?;
    Ok(account_view(
        st,
        user,
        me_link,
        None,
        true,
        machine_usage,
        &AccountQuery::default(),
    )?
    .into_response())
}

/// User-facing message for a Multica call that got no usable answer.
pub fn multica_unreachable(server: &str, e: &multica_client::Error) -> String {
    if e.is_unreachable() {
        format!(
            "Multica is not reachable at {server} ({}). Please try again later or tell an admin.",
            e.reason()
        )
    } else {
        format!("Multica answered with an error ({}).", e.reason())
    }
}

async fn login(State(st): State<AppState>) -> Result<Html<String>, AppError> {
    login_page(&st, None)
}

fn login_page(st: &AppState, error: Option<String>) -> Result<Html<String>, AppError> {
    page(LoginPage {
        csrf: None,
        providers: &st.0.providers,
        error,
    })
}

/// Login failures go back to the login page with a message (details in the log).
fn login_failed(st: &AppState, status: StatusCode, msg: &str) -> Response {
    match login_page(st, Some(msg.to_string())) {
        Ok(html) => (status, html).into_response(),
        Err(e) => e.into_response(),
    }
}

/// Lifetime of the login state cookie (time to log in at the provider).
const PENDING_TTL: u64 = 600;

fn pending_cookie_name(cfg: &CookieConfig) -> &'static str {
    if cfg.secure {
        "__Host-fleet-oidc"
    } else {
        "fleet-oidc"
    }
}

async fn auth_login(
    State(st): State<AppState>,
    Path(id): Path<String>,
    jar: PrivateCookieJar,
) -> Response {
    let Some(p) = st.0.providers.iter().find(|p| p.id == id) else {
        return (StatusCode::NOT_FOUND, "unknown provider").into_response();
    };
    match st.0.oidc.begin(p, session::now() + PENDING_TTL).await {
        Ok((url, pending)) => {
            let cfg = &st.0.cookie;
            let cookie = Cookie::build((
                pending_cookie_name(cfg),
                serde_json::to_string(&pending).expect("pending serializes"),
            ))
            .path("/")
            .secure(cfg.secure)
            .http_only(true)
            // Lax: sent on the provider's top-level redirect back to the callback
            .same_site(SameSite::Lax)
            .max_age(time::Duration::seconds(PENDING_TTL as i64));
            (jar.add(cookie), Redirect::to(&url)).into_response()
        }
        Err(e) => {
            tracing::warn!(provider = %id, error = e.message(), "login start failed");
            login_failed(
                &st,
                StatusCode::BAD_GATEWAY,
                &format!(
                    "{} is not reachable right now, try again later.",
                    p.display_name
                ),
            )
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

async fn auth_callback(
    State(st): State<AppState>,
    Path(id): Path<String>,
    Query(q): Query<CallbackQuery>,
    jar: PrivateCookieJar,
) -> Response {
    let cfg = &st.0.cookie;
    let pending: Option<oidc::Pending> = jar
        .get(pending_cookie_name(cfg))
        .and_then(|c| serde_json::from_str(c.value()).ok());
    let jar = session::remove(jar, cfg, pending_cookie_name(cfg));
    let Some(p) = st.0.providers.iter().find(|p| p.id == id) else {
        return (StatusCode::NOT_FOUND, "unknown provider").into_response();
    };
    if let Some(e) = q.error {
        tracing::info!(provider = %id, error = %e, description = ?q.error_description, "provider returned an error");
        metrics::get().login(&id, "provider_error");
        return (
            jar,
            login_failed(
                &st,
                StatusCode::FORBIDDEN,
                &format!("{} refused the login ({e}).", p.display_name),
            ),
        )
            .into_response();
    }
    let valid = pending.filter(|pd| {
        pd.provider == id
            && pd.expires > session::now()
            && q.state
                .as_deref()
                .is_some_and(|s| constant_eq(s, &pd.state))
    });
    let (Some(pending), Some(code)) = (valid, q.code) else {
        metrics::get().login(&id, "expired");
        return (
            jar,
            login_failed(
                &st,
                StatusCode::BAD_REQUEST,
                "The login expired or was started elsewhere; please try again.",
            ),
        )
            .into_response();
    };
    match st.0.oidc.finish(p, pending, code).await {
        Ok(who) => {
            tracing::info!(provider = %id, subject = %who.subject, admin = who.admin, "login");
            let mut s = Session::new(&id, &who.subject, &who.email, &who.name, who.admin, cfg.ttl);
            s.groups = who.groups.clone();
            s.groups.sort();
            s.groups.dedup();
            // keep the account's groups current: they decide its MCP servers
            match st.0.account_of(&s).await {
                Ok(Some(a)) if a.spec.blocked => {
                    tracing::info!(provider = %id, subject = %s.subject, "blocked account login denied");
                    metrics::get().login(&id, "blocked");
                    st.0.audit
                        .record(audit::Audit::event(
                            &s,
                            "login.blocked",
                            &id,
                            a.spec.blocked_reason.clone().unwrap_or_default(),
                        ))
                        .await;
                    let jar = session::clear(jar, cfg);
                    return (
                        jar,
                        login_failed(
                            &st,
                            StatusCode::FORBIDDEN,
                            "This account has been blocked by an administrator.",
                        ),
                    )
                        .into_response();
                }
                Ok(Some(a)) => {
                    if let Err(e) = account::sync_groups(
                        &st.0.kube,
                        &a,
                        &s.groups,
                        &st.0.config.system_namespace,
                    )
                    .await
                    {
                        tracing::warn!(error = %e, "recording the login's groups failed");
                    }
                }
                Ok(None) => {}
                Err(e) => {
                    tracing::warn!(status = e.0.as_u16(), error = %e.1, "account lookup at login failed")
                }
            }
            st.0.audit
                .record(audit::Audit::event(
                    &s,
                    "login",
                    &id,
                    if who.admin { "admin" } else { "" },
                ))
                .await;
            metrics::get().login(&id, "success");
            (session::store(jar, cfg, &s), Redirect::to("/")).into_response()
        }
        Err(oidc::LoginError::Denied(m)) => {
            tracing::info!(provider = %id, reason = %m, "login denied");
            metrics::get().login(&id, "denied");
            (jar, login_failed(&st, StatusCode::FORBIDDEN, &m)).into_response()
        }
        Err(oidc::LoginError::Provider(m)) => {
            tracing::warn!(provider = %id, error = %m, "login failed");
            metrics::get().login(&id, "failed");
            (
                jar,
                login_failed(
                    &st,
                    StatusCode::BAD_GATEWAY,
                    "The login could not be completed; please try again.",
                ),
            )
                .into_response()
        }
    }
}

pub(crate) fn constant_eq(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .fold(0u8, |acc, (x, y)| acc | (x ^ y))
            == 0
}

#[derive(Deserialize)]
struct CsrfForm {
    csrf: String,
}

async fn logout(
    State(st): State<AppState>,
    User(user): User,
    jar: PrivateCookieJar,
    Form(f): Form<CsrfForm>,
) -> Result<(PrivateCookieJar, Redirect), AppError> {
    if !user.csrf_ok(&f.csrf) {
        return Err(AppError(StatusCode::FORBIDDEN, "invalid CSRF token".into()));
    }
    Ok((session::clear(jar, &st.0.cookie), Redirect::to("/login")))
}

const HTMX: &[u8] = include_bytes!("../static/htmx.min.js");
const CSS: &[u8] = include_bytes!("../static/portal.css");
const HTMX_SSE: &[u8] = include_bytes!("../static/htmx-sse.min.js");
const XTERM_JS: &[u8] = include_bytes!("../static/xterm.js");
const XTERM_FIT: &[u8] = include_bytes!("../static/xterm-addon-fit.js");
const XTERM_CSS: &[u8] = include_bytes!("../static/xterm.css");
const TERMINAL_JS: &[u8] = include_bytes!("../static/terminal.js");
const PORTAL_JS: &[u8] = include_bytes!("../static/portal.js");
const SKILLS_JS: &[u8] = include_bytes!("../static/skills.js");
const SKILLS_EDITOR_JS: &[u8] = include_bytes!("../static/skills-editor.js");

/// Content hash of all embedded static assets; templates append it to asset URLs (?v=...).
/// The HTML itself is not cached, so a new binary always points at fresh JS/CSS URLs.
pub fn asset_version() -> u64 {
    static V: OnceLock<u64> = OnceLock::new();
    *V.get_or_init(|| {
        let mut h = 0xcbf29ce484222325u64;
        for asset in [
            HTMX,
            HTMX_SSE,
            CSS,
            XTERM_JS,
            XTERM_FIT,
            XTERM_CSS,
            TERMINAL_JS,
            PORTAL_JS,
            SKILLS_JS,
            SKILLS_EDITOR_JS,
        ] {
            for &b in asset {
                h ^= u64::from(b);
                h = h.wrapping_mul(0x100000001b3);
            }
            h ^= 0xff;
            h = h.wrapping_mul(0x100000001b3);
        }
        h
    })
}

fn asset(body: &'static [u8], ty: &'static str) -> Response {
    (
        [
            (header::CONTENT_TYPE, ty),
            (header::CACHE_CONTROL, "public, max-age=31536000, immutable"),
        ],
        body,
    )
        .into_response()
}

async fn htmx() -> Response {
    asset(HTMX, "text/javascript")
}

async fn htmx_sse() -> Response {
    asset(HTMX_SSE, "text/javascript")
}

async fn css() -> Response {
    asset(CSS, "text/css")
}

async fn security_headers(mut r: Response) -> Response {
    let h = r.headers_mut();
    if !h.contains_key(header::CONTENT_SECURITY_POLICY) {
        h.insert(
            header::CONTENT_SECURITY_POLICY,
            HeaderValue::from_static(
                "default-src 'self'; connect-src 'self'; img-src 'self' data:; object-src 'none'; \
                 base-uri 'none'; form-action 'self'; frame-ancestors 'none'",
            ),
        );
    }
    for (k, v) in [
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (header::REFERRER_POLICY, "same-origin"),
    ] {
        h.insert(k, HeaderValue::from_static(v));
    }
    if !h.contains_key(header::CACHE_CONTROL) {
        h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }
    r
}

/// A kube client talking to `url` without auth (tests, against a mock API server).
pub fn test_kube_client(url: &str) -> kube::Client {
    let cfg = kube::Config::new(url.parse().expect("url"));
    kube::Client::try_from(cfg).expect("kube client")
}

#[cfg(test)]
mod brand_tests {
    use super::brand_mark;

    #[test]
    fn brand_mark_uses_initials() {
        assert_eq!(brand_mark("multica-fleet"), "mf");
        assert_eq!(brand_mark("Acme Agents Cloud"), "AA");
        assert_eq!(brand_mark("Forge"), "Fo");
        assert_eq!(brand_mark("Über Büro"), "ÜB");
        assert_eq!(brand_mark("--"), "--");
    }
}
