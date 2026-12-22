//! `FLEET_APP_NAME` replaces the name users see. Its own test binary: the name is process-wide.

use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use portal::session::{self, CookieConfig};
use portal::{Portal, providers, router};
use tower::ServiceExt;

#[path = "it/common/mod.rs"]
mod common;

#[tokio::test]
async fn login_page_shows_the_configured_name() {
    let app = router(Portal {
        config: api::Config::from_vars([
            ("FLEET_MULTICA_SERVER_URL", "http://multica"),
            ("FLEET_APP_NAME", "Acme <Agents>"),
        ])
        .unwrap(),
        providers: providers::parse(
            "providers:
  - {id: kanidm, displayName: Kanidm, issuer: 'https://id.example', clientID: fleet, clientSecretRef: {name: s, key: k}}",
        )
        .unwrap(),
        cookie: CookieConfig {
            key: session::key_from_bytes(&[7; 64]).unwrap(),
            secure: true,
            ttl: Duration::from_secs(3600),
        },
        oidc: portal::oidc::Oidc::new("https://portal.test", Default::default()),
        kube: portal::test_kube_client("http://127.0.0.1:9"),
        http: common::http(),
        agent_key: b"test-agent-key".to_vec(),
        agent_url_override: None,
        audit: portal::audit::Audit::new(None, Default::default()),
    });
    let r = app
        .oneshot(Request::get("/login").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let body =
        String::from_utf8(r.into_body().collect().await.unwrap().to_bytes().to_vec()).unwrap();
    // escaped like any other value
    assert!(
        body.contains("<title>Sign in · Acme &#60;Agents&#62;</title>"),
        "{body}"
    );
    assert!(
        body.contains(r#"<span class="brand-mark">AA</span> Acme &#60;Agents&#62;</a>"#),
        "{body}"
    );
    assert!(!body.contains("multica-fleet"), "{body}");
    assert_eq!(portal::app_name(), "Acme <Agents>");
    assert!(
        portal::agents::agent_description(None, "ws", None).ends_with("done in Acme <Agents>."),
    );
}
