//! Full code flow against a mock provider: discovery, PKCE, nonce, RS256 ID token, groups.

use std::collections::HashMap;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use http_body_util::BodyExt;
use openidconnect::core::{CoreJwsSigningAlgorithm, CoreRsaPrivateSigningKey};
use openidconnect::{JsonWebKeyId, PrivateSigningKey};
use portal::session::{self, CookieConfig};
use portal::{Portal, oidc::Oidc, providers, router};
use serde_json::{Value, json};
use tower::ServiceExt;

use crate::common;
use wiremock::matchers::{body_string_contains, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const KEY: &str = include_str!("fixtures/oidc-test-key.pem");

fn signing_key() -> CoreRsaPrivateSigningKey {
    CoreRsaPrivateSigningKey::from_pem(KEY, Some(JsonWebKeyId::new("k1".into()))).unwrap()
}

fn jwt(claims: &Value) -> String {
    let head = B64.encode(json!({"alg": "RS256", "kid": "k1", "typ": "JWT"}).to_string());
    let body = B64.encode(claims.to_string());
    let input = format!("{head}.{body}");
    let sig = signing_key()
        .sign(
            &CoreJwsSigningAlgorithm::RsaSsaPkcs1V15Sha256,
            input.as_bytes(),
        )
        .unwrap();
    format!("{input}.{}", B64.encode(sig))
}

async fn provider() -> MockServer {
    let s = MockServer::start().await;
    provider_reuse(&s).await;
    s
}

fn app(issuer: &str) -> axum::Router {
    app_k(issuer, "http://127.0.0.1:9")
}

fn app_k(issuer: &str, kube: &str) -> axum::Router {
    let yaml = format!(
        "providers:
  - id: mock
    displayName: Mock
    issuer: '{issuer}'
    clientID: fleet
    clientSecretRef: {{name: s, key: k}}
    scopes: [openid, email, groups]
    access: {{anyGroup: [users]}}
    admins: {{anyGroup: [admins]}}"
    );
    router(Portal {
        config: api::Config::from_vars([("FLEET_MULTICA_SERVER_URL", "http://multica")]).unwrap(),
        providers: providers::parse(&yaml).unwrap(),
        cookie: CookieConfig {
            key: session::key_from_bytes(&[9; 64]).unwrap(),
            secure: false,
            ttl: Duration::from_secs(3600),
        },
        oidc: Oidc::new(
            "http://portal.test",
            HashMap::from([("mock".to_string(), "secret".to_string())]),
        ),
        kube: portal::test_kube_client(kube),
        http: common::http(),
        agent_key: b"test-agent-key".to_vec(),
        agent_url_override: None,
        audit: portal::audit::Audit::new(None, Default::default()),
    })
}

async fn send(
    app: &axum::Router,
    req: Request<Body>,
) -> (StatusCode, HashMap<String, String>, String) {
    let r = app.clone().oneshot(req).await.unwrap();
    let status = r.status();
    let mut h = HashMap::new();
    if let Some(l) = r.headers().get(header::LOCATION) {
        h.insert("location".into(), l.to_str().unwrap().to_string());
    }
    // first `name=value` of every Set-Cookie, joined like a browser's Cookie header
    let cookies: Vec<_> = r
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .map(|v| v.to_str().unwrap().split(';').next().unwrap().to_string())
        .collect();
    h.insert("cookie".into(), cookies.join("; "));
    let body = r.into_body().collect().await.unwrap().to_bytes();
    (status, h, String::from_utf8_lossy(&body).into_owned())
}

fn get(uri: &str, cookie: &str) -> Request<Body> {
    Request::get(uri)
        .header(header::COOKIE, cookie)
        .body(Body::empty())
        .unwrap()
}

fn query(url: &str) -> HashMap<String, String> {
    openidconnect::url::Url::parse(url)
        .unwrap()
        .query_pairs()
        .into_owned()
        .collect()
}

/// Starts a login; returns (state cookie, authorize URL query).
async fn start(app: &axum::Router) -> (String, HashMap<String, String>) {
    let (st, h, _) = send(app, get("/auth/mock/login", "")).await;
    assert_eq!(st, StatusCode::SEE_OTHER);
    let q = query(&h["location"]);
    (h["cookie"].clone(), q)
}

async fn token_response(s: &MockServer, claims: Value) {
    s.reset().await;
    provider_reuse(s).await;
    Mock::given(method("POST"))
        .and(path("/token"))
        .and(body_string_contains("code_verifier="))
        .and(body_string_contains("code=the-code"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "access_token": "at", "token_type": "Bearer", "expires_in": 300,
            "id_token": jwt(&claims),
        })))
        .mount(s)
        .await;
}

/// Re-mounts discovery + JWKS after a reset.
async fn provider_reuse(s: &MockServer) {
    let iss = s.uri();
    Mock::given(method("GET"))
        .and(path("/.well-known/openid-configuration"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "issuer": iss,
            "authorization_endpoint": format!("{iss}/authorize"),
            "token_endpoint": format!("{iss}/token"),
            "jwks_uri": format!("{iss}/jwks"),
            "response_types_supported": ["code"],
            "subject_types_supported": ["public"],
            "id_token_signing_alg_values_supported": ["RS256", "ES256"],
        })))
        .mount(s)
        .await;
    Mock::given(method("GET"))
        .and(path("/jwks"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"keys": [signing_key().as_verification_key()]})),
        )
        .mount(s)
        .await;
}

fn claims(s: &MockServer, nonce: &str, groups: &[&str]) -> Value {
    let now = session::now();
    json!({
        "iss": s.uri(), "aud": "fleet", "sub": "user-1", "nonce": nonce,
        "iat": now, "exp": now + 300,
        "email": "alice@example.org", "name": "Alice", "groups": groups,
    })
}

#[tokio::test]
async fn login_flow_creates_a_session() {
    let s = provider().await;
    let k = common::kube(vec![common::account("alice-1", &s.uri(), "user-1", "u1")]).await;
    let app = app_k(&s.uri(), &k.uri());
    let (cookie, q) = start(&app).await;
    assert_eq!(q["response_type"], "code");
    assert_eq!(q["client_id"], "fleet");
    assert_eq!(q["code_challenge_method"], "S256");
    assert_eq!(q["redirect_uri"], "http://portal.test/auth/mock/callback");
    assert!(q["scope"].contains("openid") && q["scope"].contains("groups"));
    assert!(cookie.starts_with("fleet-oidc="));

    token_response(&s, claims(&s, &q["nonce"], &["users", "admins"])).await;
    let (st, h, body) = send(
        &app,
        get(
            &format!("/auth/mock/callback?code=the-code&state={}", q["state"]),
            &cookie,
        ),
    )
    .await;
    assert_eq!(st, StatusCode::SEE_OTHER, "{body}");
    assert_eq!(h["location"], "/");
    let session_cookie = h["cookie"]
        .split("; ")
        .find(|c| c.starts_with("fleet-session="))
        .unwrap()
        .to_string();
    // the login state cookie is removed
    assert!(h["cookie"].contains("fleet-oidc="));

    let (st, _, body) = send(&app, get("/", &session_cookie)).await;
    assert_eq!(st, StatusCode::OK);
    assert!(
        body.contains("Alice") && body.contains("(admin)") && body.contains("No machines yet"),
        "{body}"
    );
}

#[tokio::test]
async fn wrong_state_nonce_or_group_is_refused() {
    let s = provider().await;
    let app = app(&s.uri());

    // state mismatch
    let (cookie, q) = start(&app).await;
    token_response(&s, claims(&s, &q["nonce"], &["users"])).await;
    let (st, _, body) = send(
        &app,
        get("/auth/mock/callback?code=the-code&state=forged", &cookie),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert!(body.contains("try again"));

    // no state cookie (login started in another browser)
    let (st, _, _) = send(
        &app,
        get(
            &format!("/auth/mock/callback?code=the-code&state={}", q["state"]),
            "",
        ),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    // nonce mismatch → ID token rejected
    let (cookie, q) = start(&app).await;
    token_response(&s, claims(&s, "other-nonce", &["users"])).await;
    let (st, _, _) = send(
        &app,
        get(
            &format!("/auth/mock/callback?code=the-code&state={}", q["state"]),
            &cookie,
        ),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_GATEWAY);

    // not in the access group
    let (cookie, q) = start(&app).await;
    token_response(&s, claims(&s, &q["nonce"], &["guests"])).await;
    let (st, h, body) = send(
        &app,
        get(
            &format!("/auth/mock/callback?code=the-code&state={}", q["state"]),
            &cookie,
        ),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    assert!(body.contains("not in a group"), "{body}");
    assert!(!h["cookie"].contains("fleet-session="));

    // provider error parameter
    let (st, _, body) = send(
        &app,
        get("/auth/mock/callback?error=access_denied", &cookie),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    assert!(body.contains("access_denied"));
}

#[tokio::test]
async fn unreachable_provider_and_unknown_id() {
    let app = app("http://127.0.0.1:9");
    let (st, _, body) = send(&app, get("/auth/mock/login", "")).await;
    assert_eq!(st, StatusCode::BAD_GATEWAY);
    assert!(body.contains("not reachable"));
    let (st, _, _) = send(&app, get("/auth/nope/login", "")).await;
    assert_eq!(st, StatusCode::NOT_FOUND);
}
