//! Router-level tests: pages, session cookie, CSRF, headers.

use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum_extra::extract::PrivateCookieJar;
use http_body_util::BodyExt;
use portal::session::{self, CookieConfig, Session};
use portal::{Portal, providers, router};
use tower::ServiceExt;

use crate::common;

const PROVIDERS: &str = "providers:
  - {id: kanidm, displayName: Kanidm, issuer: 'https://id.example/oauth2/openid/fleet', clientID: fleet, clientSecretRef: {name: s, key: k}}
  - {id: entra, displayName: Microsoft, issuer: 'https://login.example/t/v2.0', clientID: app, clientSecretRef: {name: s2, key: k}}";

fn cookie_cfg() -> CookieConfig {
    CookieConfig {
        key: session::key_from_bytes(&[7; 64]).unwrap(),
        secure: true,
        ttl: Duration::from_secs(3600),
    }
}

fn app() -> axum::Router {
    app_with("http://127.0.0.1:9")
}

fn app_with(kube: &str) -> axum::Router {
    router(Portal {
        config: api::Config::from_vars([("FLEET_MULTICA_SERVER_URL", "http://multica")]).unwrap(),
        providers: providers::parse(PROVIDERS).unwrap(),
        cookie: cookie_cfg(),
        oidc: portal::oidc::Oidc::new("https://portal.test", Default::default()),
        kube: portal::test_kube_client(kube),
        http: common::http(),
        agent_key: b"test-agent-key".to_vec(),
        agent_url_override: None,
        audit: portal::audit::Audit::new(None, Default::default()),
    })
}

/// `Cookie:` header value holding an encrypted session, as the portal sets it.
fn session_cookie(s: &Session) -> String {
    let cfg = cookie_cfg();
    let jar = session::store(PrivateCookieJar::new(cfg.key.clone()), &cfg, s);
    let r = (jar, ()).into_response();
    let set = r.headers()[header::SET_COOKIE].to_str().unwrap();
    set.split(';').next().unwrap().to_string()
}

fn alice(ttl: Duration) -> Session {
    Session::new("kanidm", "sub-1", "alice@example.org", "Alice", false, ttl)
}

async fn send(req: Request<Body>) -> (Response, String) {
    send_to(app(), req).await
}

async fn send_to(app: axum::Router, req: Request<Body>) -> (Response, String) {
    let r = app.oneshot(req).await.unwrap();
    let (parts, body) = r.into_parts();
    let bytes = body.collect().await.unwrap().to_bytes();
    (
        Response::from_parts(parts, Body::empty()),
        String::from_utf8_lossy(&bytes).into_owned(),
    )
}

fn get(path: &str, cookie: Option<&str>) -> Request<Body> {
    let mut b = Request::get(path);
    if let Some(c) = cookie {
        b = b.header(header::COOKIE, c);
    }
    b.body(Body::empty()).unwrap()
}

#[tokio::test]
async fn healthz_and_assets() {
    let (r, body) = send(get("/healthz", None)).await;
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(body, "ok");
    let (r, body) = send(get("/static/htmx.min.js", None)).await;
    assert_eq!(r.status(), StatusCode::OK);
    assert!(body.starts_with("var htmx="));
    assert_eq!(r.headers()[header::CONTENT_TYPE], "text/javascript");
}

#[tokio::test]
async fn login_page_lists_providers_with_security_headers() {
    let (r, body) = send(get("/login", None)).await;
    assert_eq!(r.status(), StatusCode::OK);
    assert!(
        body.contains(r#"href="/auth/kanidm/login">Continue with Kanidm<"#),
        "{body}"
    );
    assert!(body.contains(r#"href="/auth/entra/login">Continue with Microsoft<"#));
    assert!(!body.contains("hx-headers"));
    // FLEET_APP_NAME unset: the default name (tests/app_name.rs covers a configured one)
    assert!(
        body.contains("<title>Sign in · multica-fleet</title>"),
        "{body}"
    );
    assert!(body.contains(r#"<span class="brand-mark">mf</span> multica-fleet</a>"#));
    let csp = r.headers()[header::CONTENT_SECURITY_POLICY]
        .to_str()
        .unwrap();
    assert!(csp.contains("default-src 'self'") && csp.contains("frame-ancestors 'none'"));
    assert_eq!(r.headers()[header::CACHE_CONTROL], "no-store");
}

#[tokio::test]
async fn home_needs_a_valid_session() {
    let (r, _) = send(get("/", None)).await;
    assert_eq!(r.status(), StatusCode::SEE_OTHER);
    assert_eq!(r.headers()[header::LOCATION], "/login");

    let s = alice(Duration::from_secs(600));
    let issuer = "https://id.example/oauth2/openid/fleet";
    let k = common::kube(vec![common::account("alice-1", issuer, "sub-1", "u1")]).await;
    let (r, body) = send_to(app_with(&k.uri()), get("/", Some(&session_cookie(&s)))).await;
    assert_eq!(r.status(), StatusCode::OK, "{body}");
    // no account yet → onboarding
    let k = common::kube(vec![common::account("bob-1", issuer, "sub-2", "u2")]).await;
    let (r, _) = send_to(app_with(&k.uri()), get("/", Some(&session_cookie(&s)))).await;
    assert_eq!(r.headers()[header::LOCATION], "/account");
    assert!(body.contains("Alice") && body.contains("No machines yet"));
    assert!(body.contains(&format!(r#"{{"X-CSRF-Token": "{}"}}"#, s.csrf)));

    // expired on the server side even if the browser still sends it
    let mut old = alice(Duration::ZERO);
    old.expires -= 1;
    let (r, _) = send(get("/", Some(&session_cookie(&old)))).await;
    assert_eq!(r.status(), StatusCode::SEE_OTHER);

    // forged / plain cookie value
    let (r, _) = send(get("/", Some("__Host-fleet-session={\"provider\":\"x\"}"))).await;
    assert_eq!(r.status(), StatusCode::SEE_OTHER);
}

#[tokio::test]
async fn logout_checks_csrf_and_clears_cookie() {
    let s = alice(Duration::from_secs(600));
    let cookie = session_cookie(&s);
    let post = |token: &str| {
        Request::post("/logout")
            .header(header::COOKIE, &cookie)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(format!("csrf={token}")))
            .unwrap()
    };
    let (r, _) = send(post("wrong")).await;
    assert_eq!(r.status(), StatusCode::FORBIDDEN);

    let (r, _) = send(post(&s.csrf)).await;
    assert_eq!(r.status(), StatusCode::SEE_OTHER);
    let set = r.headers()[header::SET_COOKIE].to_str().unwrap();
    assert!(set.starts_with("__Host-fleet-session=;"), "{set}");
    assert!(set.contains("Max-Age=0"), "{set}");
    // browsers ignore a `__Host-` cookie without Secure: the removal would not log out
    for attr in ["Secure", "Path=/", "HttpOnly"] {
        assert!(set.contains(attr), "{attr} missing in {set}");
    }
}

#[test]
fn set_cookie_attributes() {
    let cfg = cookie_cfg();
    let jar = session::store(
        PrivateCookieJar::new(cfg.key.clone()),
        &cfg,
        &alice(cfg.ttl),
    );
    let r = (jar, ()).into_response();
    let set = r.headers()[header::SET_COOKIE].to_str().unwrap();
    for attr in [
        "HttpOnly",
        "SameSite=Lax",
        "Secure",
        "Path=/",
        "Max-Age=3600",
    ] {
        assert!(set.contains(attr), "{attr} missing in {set}");
    }
    assert!(!set.contains("alice"), "cookie must be encrypted: {set}");
}

#[tokio::test]
async fn metrics_record_route_templates_and_logins() {
    for uri in [
        "/healthz",
        "/machines/web-42/terminal",
        "/no-such-page-9f3",
        "/auth/kanidm/callback?state=x&code=y",
    ] {
        let _ = send(Request::get(uri).body(Body::empty()).unwrap()).await;
    }
    let o = portal::metrics::get().render();
    let count = |route: &str| {
        format!(
            "fleet_portal_http_request_duration_seconds_count{{method=\"GET\",route=\"{route}\""
        )
    };
    assert!(o.contains(&count("/healthz")), "{o}");
    assert!(o.contains(&count("/machines/{name}/terminal")), "{o}");
    assert!(o.contains(&count("unmatched")), "{o}");
    assert!(!o.contains("web-42") && !o.contains("no-such-page"), "{o}");
    assert!(
        o.contains("fleet_portal_logins_total{provider=\"kanidm\",result=\"expired\"}"),
        "{o}"
    );
}
