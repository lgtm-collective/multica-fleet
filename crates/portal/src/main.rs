use std::time::Duration;

use portal::session::{CookieConfig, key_from_bytes};
use std::collections::HashMap;

use k8s_openapi::api::core::v1::Secret;
use kube::Api;
use portal::oidc::Oidc;
use portal::providers::Provider;
use portal::{Portal, providers, router};
use tracing::info;

fn fail(msg: impl std::fmt::Display) -> ! {
    tracing::error!(error = %msg, "portal startup failed");
    std::process::exit(1);
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();

    let config = api::Config::from_env().unwrap_or_else(|e| fail(e));
    let read = |var: &str, path: &Option<String>| -> Vec<u8> {
        let path = path
            .as_deref()
            .unwrap_or_else(|| fail(format!("{var} is required")));
        std::fs::read(path).unwrap_or_else(|e| fail(format!("{var}: {path}: {e}")))
    };
    let providers_yaml = read(
        "FLEET_PORTAL_OIDC_PROVIDERS_FILE",
        &config.portal_oidc_providers_file,
    );
    let providers =
        providers::parse(&String::from_utf8_lossy(&providers_yaml)).unwrap_or_else(|e| fail(e));
    let key = key_from_bytes(&read(
        "FLEET_PORTAL_SESSION_KEY_FILE",
        &config.portal_session_key_file,
    ))
    .unwrap_or_else(|e| fail(format!("FLEET_PORTAL_SESSION_KEY_FILE: {e}")));
    let url = config
        .portal_url
        .clone()
        .unwrap_or_else(|| fail("FLEET_PORTAL_URL is required"));
    let cookie = CookieConfig {
        key,
        secure: url.starts_with("https://"),
        ttl: config.portal_session_ttl,
    };
    let secrets = client_secrets(&providers, &config.system_namespace)
        .await
        .unwrap_or_else(|e| fail(format!("OIDC client secrets: {e}")));
    let oidc = Oidc::new(&url, secrets);
    // bounded waits: a slow API server shows up as an error page, not as a page that never loads
    // (the portal makes no watch requests)
    let mut kube_cfg = kube::Config::infer()
        .await
        .unwrap_or_else(|e| fail(format!("kube config: {e}")));
    kube_cfg.connect_timeout = Some(std::time::Duration::from_secs(10));
    kube_cfg.read_timeout = Some(std::time::Duration::from_secs(20));
    kube_cfg.write_timeout = Some(std::time::Duration::from_secs(20));
    let kube =
        kube::Client::try_from(kube_cfg).unwrap_or_else(|e| fail(format!("kube client: {e}")));
    let agent_key = config.read_agent_key().unwrap_or_else(|e| fail(e));
    let audit = portal::audit::Audit::with_limits(
        config.portal_audit_dir.clone().map(Into::into),
        config.retention_audit_log,
        config.portal_audit_max_file_size,
        config.portal_audit_max_total_size,
    );
    let http = multica_client::http_client(
        multica_client::CONNECT_TIMEOUT,
        multica_client::REQUEST_TIMEOUT,
    );
    if let Some(w) = multica_client::check_server_version(&http, &config.multica_server_url).await {
        tracing::warn!("{w}");
    }
    let listen = config.portal_listen.clone();
    portal::metrics::install();
    if !config.portal_metrics_listen.is_empty() {
        let metrics_listen = config.portal_metrics_listen.clone();
        tokio::spawn(async move {
            if let Err(e) = portal::metrics::serve(metrics_listen.clone()).await {
                fail(format!("metrics listen {metrics_listen}: {e}"));
            }
        });
    }
    let app = router(Portal {
        config,
        providers,
        cookie,
        oidc,
        kube,
        http,
        agent_key,
        agent_url_override: None,
        audit,
    });

    let listener = tokio::net::TcpListener::bind(&listen)
        .await
        .unwrap_or_else(|e| fail(format!("listen {listen}: {e}")));
    info!(%listen, %url, "portal listening");
    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let mut term =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                    .expect("SIGTERM handler");
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = term.recv() => {}
            }
            // let the Service drop the endpoint before closing
            tokio::time::sleep(Duration::from_secs(1)).await;
        })
        .await
        .unwrap_or_else(|e| fail(e));
}

/// Reads each provider's `clientSecretRef` from the portal's namespace
/// (`FLEET_SYSTEM_NAMESPACE`).
async fn client_secrets(
    providers: &[Provider],
    system_namespace: &str,
) -> Result<HashMap<String, String>, String> {
    let client = kube::Client::try_default()
        .await
        .map_err(|e| format!("kube client: {e}"))?;
    let api: Api<Secret> = Api::namespaced(client, system_namespace);
    let mut out = HashMap::new();
    for p in providers {
        let r = &p.client_secret_ref;
        let secret = api
            .get(&r.name)
            .await
            .map_err(|e| format!("{}: Secret {}: {e}", p.id, r.name))?;
        let value = secret
            .data
            .and_then(|d| d.get(&r.key).cloned())
            .ok_or_else(|| format!("{}: Secret {} has no key {}", p.id, r.name, r.key))?;
        let value = String::from_utf8(value.0)
            .map_err(|_| format!("{}: Secret {} key {} is not UTF-8", p.id, r.name, r.key))?;
        out.insert(p.id.clone(), value.trim().to_string());
    }
    Ok(out)
}
