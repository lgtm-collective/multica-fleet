//! Linking a Multica key: `/api/me`, email check, one account per identity and Multica user.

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
use wiremock::matchers::{header as hdr, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::common;

const ISSUER: &str = "https://id.example/oauth2/openid/fleet";
const KEY: &str = "mul_good_key_123";

fn cookie_cfg() -> CookieConfig {
    CookieConfig {
        key: session::key_from_bytes(&[3; 64]).unwrap(),
        secure: true,
        ttl: Duration::from_secs(3600),
    }
}

fn app(kube: &str, multica: &str, require_email: bool) -> axum::Router {
    router(app_portal(kube, multica, require_email))
}

fn app_portal(kube: &str, multica: &str, require_email: bool) -> Portal {
    let providers = format!(
        "providers: [{{id: kanidm, displayName: Kanidm, issuer: '{ISSUER}', clientID: c, clientSecretRef: {{name: s, key: k}}}}]"
    );
    Portal {
        config: api::Config::from_vars([
            ("FLEET_MULTICA_SERVER_URL", multica),
            (
                "FLEET_PORTAL_REQUIRE_EMAIL_MATCH",
                if require_email { "true" } else { "false" },
            ),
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
    }
}

fn alice() -> Session {
    Session::new(
        "kanidm",
        "sub-1",
        "Alice@Example.org",
        "Alice",
        false,
        Duration::from_secs(600),
    )
}

fn cookie(s: &Session) -> String {
    let cfg = cookie_cfg();
    let r = (
        session::store(PrivateCookieJar::new(cfg.key.clone()), &cfg, s),
        (),
    )
        .into_response();
    let set = r.headers()[header::SET_COOKIE].to_str().unwrap();
    set.split(';').next().unwrap().to_string()
}

async fn multica(email: &str, id: &str) -> MockServer {
    let s = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/me"))
        .and(hdr("authorization", format!("Bearer {KEY}").as_str()))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"id": id, "name": "A", "email": email})),
        )
        .mount(&s)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/me"))
        .respond_with(ResponseTemplate::new(401).set_body_json(json!({"error": "invalid token"})))
        .mount(&s)
        .await;
    s
}

async fn post_key(app: axum::Router, s: &Session, csrf: &str, key: &str) -> (StatusCode, String) {
    let req = Request::post("/account/key")
        .header(header::COOKIE, cookie(s))
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(format!("csrf={csrf}&key={key}")))
        .unwrap();
    let r = app.oneshot(req).await.unwrap();
    let st = r.status();
    let body = r.into_body().collect().await.unwrap().to_bytes();
    (st, String::from_utf8_lossy(&body).into_owned())
}

#[tokio::test]
async fn new_user_links_key_and_gets_an_account() {
    let k = common::kube(vec![]).await;
    let m = multica("alice@example.org", "mu-1").await;
    let s = alice();

    // onboarding page first
    let r = app(&k.uri(), &m.uri(), true)
        .oneshot(
            Request::get("/account")
                .header(header::COOKIE, cookie(&s))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let body =
        String::from_utf8_lossy(&r.into_body().collect().await.unwrap().to_bytes()).into_owned();
    assert!(body.contains("Link your Multica user"), "{body}");
    assert!(
        !body.contains("class=\"sidebar\""),
        "onboarding has no app navigation"
    );

    let (st, body) = post_key(app(&k.uri(), &m.uri(), true), &s, &s.csrf, KEY).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert!(body.contains("key is saved"));

    let applied = common::applied(&k).await;
    assert_eq!(applied.len(), 2, "{applied:?}");
    let (secret_path, secret) = &applied[0];
    let (account_path, account) = &applied[1];
    assert!(secret_path.starts_with("PATCH /api/v1/namespaces/fleet-system/secrets/key-alice-"));
    assert_eq!(secret["data"]["token"], json!("bXVsX2dvb2Rfa2V5XzEyMw==")); // base64(KEY)
    assert!(account_path.starts_with(&format!("PATCH {}/alice-", common::ACCOUNTS)));
    assert_eq!(account["spec"]["owner"]["issuer"], json!(ISSUER));
    assert_eq!(account["spec"]["owner"]["subject"], json!("sub-1"));
    assert_eq!(account["spec"]["multica"]["userID"], json!("mu-1"));
    assert_eq!(
        account["metadata"]["labels"]["fleet.multica-community.github.io/multica-user"],
        json!("mu-1")
    );
    assert!(account["spec"].get("limits").is_none());
}

#[tokio::test]
async fn refusals() {
    let s = alice();

    // Multica rejects the key
    let k = common::kube(vec![]).await;
    let m = multica("alice@example.org", "mu-1").await;
    let (st, body) = post_key(
        app(&k.uri(), &m.uri(), true),
        &s,
        &s.csrf,
        "mul_wrong_key_1",
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(body.contains("did not accept"));

    // junk input never reaches Multica
    let (st, body) = post_key(app(&k.uri(), &m.uri(), true), &s, &s.csrf, "x").await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(body.contains("does not look like"));

    // CSRF
    let (st, _) = post_key(app(&k.uri(), &m.uri(), true), &s, "nope", KEY).await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    // email mismatch, unless the check is off
    let m2 = multica("bob@example.org", "mu-2").await;
    let (st, body) = post_key(app(&k.uri(), &m2.uri(), true), &s, &s.csrf, KEY).await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(body.contains("bob@example.org"), "{body}");
    let (st, _) = post_key(app(&k.uri(), &m2.uri(), false), &s, &s.csrf, KEY).await;
    assert_eq!(st, StatusCode::OK);
    assert!(common::applied(&k).await.len() == 2);

    // the Multica user is linked to another login
    let k = common::kube(vec![common::account("eve-1", ISSUER, "sub-9", "mu-1")]).await;
    let (st, body) = post_key(app(&k.uri(), &m.uri(), true), &s, &s.csrf, KEY).await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(body.contains("already linked"));
    assert!(common::applied(&k).await.is_empty());

    // key replacement must keep the Multica user
    let k = common::kube(vec![common::account(
        "alice-1", ISSUER, "sub-1", "mu-other",
    )])
    .await;
    let (st, body) = post_key(app(&k.uri(), &m.uri(), true), &s, &s.csrf, KEY).await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(body.contains("different Multica user"));

    // same user: replacement writes to the existing account name
    let k = common::kube(vec![common::account("alice-1", ISSUER, "sub-1", "mu-1")]).await;
    let (st, body) = post_key(app(&k.uri(), &m.uri(), true), &s, &s.csrf, KEY).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    let applied = common::applied(&k).await;
    assert!(applied[0].0.ends_with("/secrets/key-alice-1"));
    assert!(applied[1].0.ends_with("/accounts/alice-1"));
}

#[tokio::test]
async fn slow_or_unreachable_multica_shows_an_error_instead_of_hanging() {
    let s = alice();
    let k = common::kube(vec![]).await;

    // connection refused
    let (st, body) = post_key(app(&k.uri(), "http://127.0.0.1:9", true), &s, &s.csrf, KEY).await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        body.contains("not reachable at http://127.0.0.1:9"),
        "{body}"
    );
    assert!(body.contains("could not connect"), "{body}");

    // a server that never answers: the portal's client timeout ends the request
    let m = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/me"))
        .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(30)))
        .mount(&m)
        .await;
    let mut a = app_portal(&k.uri(), &m.uri(), true);
    a.http = multica_client::http_client(Duration::from_millis(200), Duration::from_millis(300));
    let start = std::time::Instant::now();
    let (st, body) = post_key(router(a), &s, &s.csrf, KEY).await;
    assert!(start.elapsed() < Duration::from_secs(5));
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(body.contains("timed out"), "{body}");
    assert!(common::applied(&k).await.is_empty());
}
