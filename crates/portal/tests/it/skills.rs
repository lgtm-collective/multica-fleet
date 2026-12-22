//! Skills upload/download routes: ZIP uploads and creating a set from a ZIP.

use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use axum::response::IntoResponse;
use axum_extra::extract::PrivateCookieJar;
use http_body_util::BodyExt;
use portal::session::{self, CookieConfig, Session};
use portal::{Portal, providers, router};
use tower::ServiceExt;

use crate::common;

const PROVIDERS: &str = "providers:
  - {id: kanidm, displayName: Kanidm, issuer: 'https://id.example/oauth2/openid/fleet', clientID: fleet, clientSecretRef: {name: s, key: k}}";

fn cookie_cfg() -> CookieConfig {
    CookieConfig {
        key: session::key_from_bytes(&[9; 64]).unwrap(),
        secure: true,
        ttl: Duration::from_secs(3600),
    }
}

fn session_cookie(s: &Session) -> String {
    let cfg = cookie_cfg();
    let jar = session::store(PrivateCookieJar::new(cfg.key.clone()), &cfg, s);
    let r = (jar, ()).into_response();
    r.headers()[header::SET_COOKIE]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string()
}

#[tokio::test]
async fn upload_zip_creates_a_new_skill_set() {
    let root = std::env::temp_dir().join(format!(
        "portal-skills-it-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let root_str = root.to_str().unwrap();
    // A ZIP shaped like the download button produces: <set>/<skill>.md.
    let seed = portal::skills::Store::new(root_str, "seed").unwrap();
    seed.create_set("devops").unwrap();
    seed.write("devops", "terraform", "# tf\n").unwrap();
    let zip = seed.zip("devops").unwrap();

    let issuer = "https://id.example/oauth2/openid/fleet";
    let kube = common::kube(vec![common::account("alice-1", issuer, "sub-1", "u1")]).await;
    let portal = Portal {
        config: api::Config::from_vars([
            ("FLEET_MULTICA_SERVER_URL", "http://multica"),
            ("FLEET_PORTAL_SKILLS_DIR", root_str),
        ])
        .unwrap(),
        providers: providers::parse(PROVIDERS).unwrap(),
        cookie: cookie_cfg(),
        oidc: portal::oidc::Oidc::new("https://portal.test", Default::default()),
        kube: portal::test_kube_client(&kube.uri()),
        http: common::http(),
        agent_key: b"test-agent-key".to_vec(),
        agent_url_override: None,
        audit: portal::audit::Audit::new(None, Default::default()),
    };
    let app = router(portal);
    let s = Session::new(
        "kanidm",
        "sub-1",
        "alice@example.org",
        "Alice",
        false,
        Duration::from_secs(600),
    );
    let boundary = "----fleet-test";
    let mut body = Vec::new();
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"csrf\"\r\n\r\n{}\r\n\
             --{boundary}\r\nContent-Disposition: form-data; name=\"set\"\r\n\r\n\r\n\
             --{boundary}\r\nContent-Disposition: form-data; name=\"files\"; filename=\"devops.zip\"\r\n\
             Content-Type: application/zip\r\n\r\n",
            s.csrf
        )
        .as_bytes(),
    );
    body.extend_from_slice(&zip);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    let req = Request::post("/skills/upload")
        .header(header::COOKIE, session_cookie(&s))
        .header(
            header::CONTENT_TYPE,
            format!("multipart/form-data; boundary={boundary}"),
        )
        .body(Body::from(body))
        .unwrap();
    let r = app.oneshot(req).await.unwrap();
    let (parts, body) = r.into_parts();
    let bytes = body.collect().await.unwrap().to_bytes();
    let text = String::from_utf8_lossy(&bytes);
    assert_eq!(parts.status, StatusCode::SEE_OTHER, "{text}");
    let loc = parts.headers[header::LOCATION].to_str().unwrap();
    assert!(
        loc.starts_with("/skills?set=devops&skill=terraform"),
        "{loc}"
    );

    let store = portal::skills::Store::new(root_str, "alice-1").unwrap();
    assert_eq!(store.list()[0].name, "devops");
    assert_eq!(store.read("devops", "terraform").unwrap(), "# tf\n");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn shared_skillsets_tab_and_read_only_routes() {
    let root = std::env::temp_dir().join(format!(
        "portal-shared-skills-it-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let root_str = root.to_str().unwrap();
    let issuer = "https://id.example/oauth2/openid/fleet";
    let kube = common::kube(vec![common::account("alice-1", issuer, "sub-1", "u1")]).await;
    let portal = Portal {
        config: api::Config::from_vars([
            ("FLEET_MULTICA_SERVER_URL", "http://multica"),
            ("FLEET_PORTAL_SKILLS_DIR", root_str),
        ])
        .unwrap(),
        providers: providers::parse(PROVIDERS).unwrap(),
        cookie: cookie_cfg(),
        oidc: portal::oidc::Oidc::new("https://portal.test", Default::default()),
        kube: portal::test_kube_client(&kube.uri()),
        http: common::http(),
        agent_key: b"test-agent-key".to_vec(),
        agent_url_override: None,
        audit: portal::audit::Audit::new(None, Default::default()),
    };
    let app = router(portal);
    let s = Session::new(
        "kanidm",
        "sub-1",
        "alice@example.org",
        "Alice",
        false,
        Duration::from_secs(600),
    );
    let get = |uri: &str| {
        Request::get(uri)
            .header(header::COOKIE, session_cookie(&s))
            .body(Body::empty())
            .unwrap()
    };

    let r = app
        .clone()
        .oneshot(get("/skills?tab=shared"))
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let body = r.into_body().collect().await.unwrap().to_bytes();
    let text = String::from_utf8_lossy(&body);
    assert!(
        text.contains("Shared skill sets") && text.contains("team"),
        "{text}"
    );
    assert!(text.contains("Shared team skills"), "{text}");
    assert!(text.contains("read-only"), "{text}");
    assert!(
        text.contains("gitdocs") && text.contains("Git docs"),
        "{text}"
    );
    assert!(text.contains("synced at 0123456789ab"), "{text}");
    // unavailable and invalid shared sets are hidden from normal users
    assert!(
        !text.contains("devops") && !text.contains("broken"),
        "{text}"
    );

    let r = app
        .clone()
        .oneshot(get("/skills?tab=shared&set=team&skill=review"))
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let body = r.into_body().collect().await.unwrap().to_bytes();
    let text = String::from_utf8_lossy(&body);
    assert!(
        text.contains("# Review") && text.contains("Download ZIP"),
        "{text}"
    );
    // read-only: no editor save or delete controls for shared skills
    assert!(
        !text.contains("data-skills-save")
            && !text.contains("/skills/sets/team/skills/review/delete"),
        "{text}"
    );

    let r = app
        .clone()
        .oneshot(get("/skills/shared/sets/team/skills/review"))
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let body = r.into_body().collect().await.unwrap().to_bytes();
    assert!(String::from_utf8_lossy(&body).contains("# Review"));

    let r = app
        .clone()
        .oneshot(get("/skills/shared/sets/gitdocs/skills/guide"))
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let body = r.into_body().collect().await.unwrap().to_bytes();
    assert!(String::from_utf8_lossy(&body).contains("# Guide"));

    let r = app
        .clone()
        .oneshot(get("/skills/shared/sets/team/download"))
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(
        r.headers()[header::CONTENT_TYPE].to_str().unwrap(),
        "application/zip"
    );
    let body = r.into_body().collect().await.unwrap().to_bytes();
    assert!(
        body.windows(b"team/review.md".len())
            .any(|w| w == b"team/review.md")
    );

    // a member of dev sees devops as well
    let mut dev = Session::new(
        "kanidm",
        "sub-1",
        "alice@example.org",
        "Alice",
        false,
        Duration::from_secs(600),
    );
    dev.groups = vec!["dev".into()];
    let r = app
        .clone()
        .oneshot(
            Request::get("/skills?tab=shared")
                .header(header::COOKIE, session_cookie(&dev))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let body = r.into_body().collect().await.unwrap().to_bytes();
    let text = String::from_utf8_lossy(&body);
    assert!(text.contains("team") && text.contains("devops"), "{text}");
    assert!(!text.contains("broken"), "{text}");
    let _ = std::fs::remove_dir_all(&root);
}
