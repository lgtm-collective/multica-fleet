//! "Connect with SSO" (HOME-65): the portal sends the browser to the provider with Multica's
//! OAuth client, hands the code to Multica and stores the key it creates.

use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use axum::response::IntoResponse;
use axum_extra::extract::PrivateCookieJar;
use http_body_util::BodyExt;
use portal::session::{self, CookieConfig, Session};
use portal::{Portal, providers, router};
use serde_json::json;
use tower::ServiceExt;
use wiremock::matchers::{body_json, header as hdr, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::common;

const ISSUER: &str = "https://id.example/oauth2/openid/fleet";
const AUTHORIZE: &str = "https://id.example/ui/oauth2";
const REDIRECT: &str = "https://portal.test/account/sso/callback";
const JWT: &str = "jwt-session-1";
const NEW_KEY: &str = "mul_sso_created_key_1";

fn cookie_cfg() -> CookieConfig {
    CookieConfig {
        key: session::key_from_bytes(&[5; 64]).unwrap(),
        secure: true,
        ttl: Duration::from_secs(3600),
    }
}

fn app(kube: &str, multica: &str, login: &str) -> axum::Router {
    let providers = format!(
        "providers: [{{id: kanidm, displayName: Kanidm, issuer: '{ISSUER}', clientID: c, clientSecretRef: {{name: s, key: k}}{login}}}]"
    );
    router(Portal {
        config: api::Config::from_vars([
            ("FLEET_MULTICA_SERVER_URL", multica),
            ("FLEET_PORTAL_REQUIRE_EMAIL_MATCH", "false"),
        ])
        .unwrap(),
        providers: providers::parse(&providers).unwrap(),
        cookie: cookie_cfg(),
        oidc: portal::oidc::Oidc::new("https://portal.test", Default::default()),
        kube: portal::test_kube_client(kube),
        http: common::http(),
        agent_key: b"test-agent-key".to_vec(),
        agent_url_override: None,
        audit: portal::audit::Audit::new(None, Default::default()),
    })
}

const LOGIN: &str = ", multicaLogin: {authorizeUrl: 'https://id.example/ui/oauth2'}";

fn alice() -> Session {
    Session::new(
        "kanidm",
        "sub-1",
        "alice@example.org",
        "Alice",
        false,
        Duration::from_secs(600),
    )
}

fn session_cookie(s: &Session) -> String {
    let cfg = cookie_cfg();
    let r = (
        session::store(PrivateCookieJar::new(cfg.key.clone()), &cfg, s),
        (),
    )
        .into_response();
    let set = r.headers()[header::SET_COOKIE].to_str().unwrap();
    set.split(';').next().unwrap().to_string()
}

/// `name=value` of every cookie a response sets.
fn set_cookies(r: &axum::response::Response) -> Vec<String> {
    r.headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .map(|v| v.to_str().unwrap().split(';').next().unwrap().to_string())
        .collect()
}

async fn multica(email: &str) -> MockServer {
    let s = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/config"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(
                json!({"server_version": "v0.17.0", "google_client_id": "multica-web"}),
            ),
        )
        .mount(&s)
        .await;
    Mock::given(method("POST"))
        .and(path("/auth/google"))
        .and(body_json(json!({"code": "c0de", "redirect_uri": REDIRECT})))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"token": JWT, "user": {"id": "mu-1"}})),
        )
        .mount(&s)
        .await;
    Mock::given(method("POST"))
        .and(path("/auth/google"))
        .respond_with(
            ResponseTemplate::new(429).set_body_json(json!({"error": "too many requests"})),
        )
        .mount(&s)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/me"))
        .and(hdr("authorization", format!("Bearer {JWT}").as_str()))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"id": "mu-1", "name": "A", "email": email})),
        )
        .mount(&s)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/tokens"))
        .and(hdr("authorization", format!("Bearer {JWT}").as_str()))
        .respond_with(
            ResponseTemplate::new(201)
                .set_body_json(json!({"id": "tok-new", "name": "multica-fleet", "token": NEW_KEY})),
        )
        .mount(&s)
        .await;
    Mock::given(method("DELETE"))
        .and(path("/api/tokens/tok-old"))
        .and(hdr("authorization", format!("Bearer {NEW_KEY}").as_str()))
        .respond_with(ResponseTemplate::new(204))
        .mount(&s)
        .await;
    s
}

async fn send(app: axum::Router, req: Request<Body>) -> (StatusCode, Vec<String>, String, String) {
    let r = app.oneshot(req).await.unwrap();
    let st = r.status();
    let cookies = set_cookies(&r);
    let location = r
        .headers()
        .get(header::LOCATION)
        .map(|v| v.to_str().unwrap().to_string())
        .unwrap_or_default();
    let body = r.into_body().collect().await.unwrap().to_bytes();
    (
        st,
        cookies,
        location,
        String::from_utf8_lossy(&body).into_owned(),
    )
}

/// POST /account/sso: the redirect to the provider and the state cookie.
async fn start(app: axum::Router, s: &Session) -> (String, String) {
    let (st, cookies, location, body) = send(
        app,
        Request::get("/account/sso")
            .header(header::COOKIE, session_cookie(s))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::SEE_OTHER, "{body}");
    let pending = cookies
        .into_iter()
        .find(|c| c.starts_with("__Host-fleet-sso="))
        .expect("state cookie");
    (location, pending)
}

fn state_of(location: &str) -> String {
    let u = reqwest::Url::parse(location).unwrap();
    u.query_pairs()
        .find(|(k, _)| k == "state")
        .map(|(_, v)| v.into_owned())
        .unwrap()
}

async fn callback(
    app: axum::Router,
    s: &Session,
    pending: &str,
    query: &str,
) -> (StatusCode, String) {
    let (st, _, _, body) = send(
        app,
        Request::get(format!("/account/sso/callback?{query}"))
            .header(header::COOKIE, format!("{}; {pending}", session_cookie(s)))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    (st, body)
}

#[tokio::test]
async fn connect_with_sso_creates_and_stores_a_key() {
    let k = common::kube(vec![]).await;
    let m = multica("alice@example.org").await;
    let s = alice();

    // the onboarding page offers the button (and still the paste form)
    let (st, _, _, body) = send(
        app(&k.uri(), &m.uri(), LOGIN),
        Request::get("/account")
            .header(header::COOKIE, session_cookie(&s))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(body.contains("Connect with SSO"), "{body}");
    assert!(body.contains("action=\"/account/key\""));

    let (location, pending) = start(app(&k.uri(), &m.uri(), LOGIN), &s).await;
    let u = reqwest::Url::parse(&location).unwrap();
    assert_eq!(
        format!("{}://{}{}", u.scheme(), u.host_str().unwrap(), u.path()),
        AUTHORIZE
    );
    let q: std::collections::HashMap<_, _> = u.query_pairs().into_owned().collect();
    assert_eq!(q["response_type"], "code");
    assert_eq!(q["client_id"], "multica-web"); // from Multica's /api/config
    assert_eq!(q["redirect_uri"], REDIRECT);
    assert_eq!(q["scope"], "openid email profile");
    let state = state_of(&location);

    // a wrong state is refused before Multica is asked
    let (st, body) = callback(
        app(&k.uri(), &m.uri(), LOGIN),
        &s,
        &pending,
        "code=c0de&state=nope",
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(body.contains("expired or was started elsewhere"), "{body}");

    // the provider's refusal is shown
    let (st, body) = callback(
        app(&k.uri(), &m.uri(), LOGIN),
        &s,
        &pending,
        &format!("error=access_denied&state={state}"),
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(body.contains("Kanidm refused the Multica login"), "{body}");

    // Multica's rate limit
    let (st, body) = callback(
        app(&k.uri(), &m.uri(), LOGIN),
        &s,
        &pending,
        &format!("code=other&state={state}"),
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(body.contains("RATE_LIMIT_AUTH"), "{body}");
    assert!(common::applied(&k).await.is_empty());

    let (st, body) = callback(
        app(&k.uri(), &m.uri(), LOGIN),
        &s,
        &pending,
        &format!("code=c0de&state={state}"),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert!(body.contains("key is saved"), "{body}");
    let applied = common::applied(&k).await;
    assert_eq!(applied.len(), 2, "{applied:?}");
    let (secret_path, secret) = &applied[0];
    assert!(secret_path.starts_with("PATCH /api/v1/namespaces/fleet-system/secrets/key-alice-"));
    use base64::Engine;
    assert_eq!(
        secret["data"]["token"],
        json!(base64::engine::general_purpose::STANDARD.encode(NEW_KEY))
    );
    assert_eq!(
        secret["metadata"]["annotations"]["fleet.multica-community.github.io/multica-token-id"],
        json!("tok-new")
    );
    assert_eq!(applied[1].1["spec"]["multica"]["userID"], json!("mu-1"));
}

#[tokio::test]
async fn sso_always_checks_the_email() {
    // FLEET_PORTAL_REQUIRE_EMAIL_MATCH is off in this app, the SSO path checks anyway
    let k = common::kube(vec![]).await;
    let m = multica("bob@example.org").await;
    let s = alice();
    let (location, pending) = start(app(&k.uri(), &m.uri(), LOGIN), &s).await;
    let (st, body) = callback(
        app(&k.uri(), &m.uri(), LOGIN),
        &s,
        &pending,
        &format!("code=c0de&state={}", state_of(&location)),
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(body.contains("bob@example.org"), "{body}");
    assert!(common::applied(&k).await.is_empty());
    // no key was created in Multica
    let created = m
        .received_requests()
        .await
        .unwrap()
        .iter()
        .any(|r| r.url.path() == "/api/tokens");
    assert!(!created);
}

#[tokio::test]
async fn renewal_revokes_the_key_the_portal_created_before() {
    let k = common::kube(vec![common::account("alice-1", ISSUER, "sub-1", "mu-1")]).await;
    Mock::given(method("GET"))
        .and(path("/api/v1/namespaces/fleet-system/secrets/key-alice-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "apiVersion": "v1", "kind": "Secret",
            "metadata": {"name": "key-alice-1", "namespace": "fleet-system",
                "annotations": {"fleet.multica-community.github.io/multica-token-id": "tok-old"}},
            "data": {"token": "eA=="}
        })))
        .with_priority(1) // before the harness' 404 for every Secret
        .mount(&k)
        .await;
    let m = multica("alice@example.org").await;
    let s = alice();
    let (location, pending) = start(app(&k.uri(), &m.uri(), LOGIN), &s).await;
    let (st, body) = callback(
        app(&k.uri(), &m.uri(), LOGIN),
        &s,
        &pending,
        &format!("code=c0de&state={}", state_of(&location)),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    let revoked = m
        .received_requests()
        .await
        .unwrap()
        .iter()
        .any(|r| r.method.as_str() == "DELETE" && r.url.path() == "/api/tokens/tok-old");
    assert!(revoked);
}

#[tokio::test]
async fn auto_start_once_and_off_without_config() {
    let k = common::kube(vec![]).await;
    let m = multica("alice@example.org").await;
    let s = alice();
    let auto = ", multicaLogin: {authorizeUrl: 'https://id.example/ui/oauth2', clientID: mc, autoStart: true}";
    let (st, cookies, location, _) = send(
        app(&k.uri(), &m.uri(), auto),
        Request::get("/account")
            .header(header::COOKIE, session_cookie(&s))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::SEE_OTHER);
    assert!(location.starts_with(AUTHORIZE) && location.contains("client_id=mc"));
    let marker = cookies
        .iter()
        .find(|c| c.starts_with("__Host-fleet-sso-auto="))
        .expect("auto-start marker");
    // second visit in the same browser session: the page, with the button
    let (st, _, _, body) = send(
        app(&k.uri(), &m.uri(), auto),
        Request::get("/account")
            .header(header::COOKIE, format!("{}; {marker}", session_cookie(&s)))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(body.contains("Connect with SSO"));

    // without multicaLogin: no button, and the endpoint refuses
    let (st, _, _, body) = send(
        app(&k.uri(), &m.uri(), ""),
        Request::get("/account")
            .header(header::COOKIE, session_cookie(&s))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(!body.contains("Connect with SSO"));
    let (st, _, _, body) = send(
        app(&k.uri(), &m.uri(), ""),
        Request::get("/account/sso")
            .header(header::COOKIE, session_cookie(&s))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(body.contains("not enabled"), "{body}");
}
