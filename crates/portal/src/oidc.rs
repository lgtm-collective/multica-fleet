//! OIDC login: discovery, code flow with PKCE S256 + nonce, ID token check
//! against the provider's JWKS (RS256, ES256), claim mapping, `access` / `admins` groups.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::time::{Duration, Instant};

use base64::Engine;
use openidconnect::core::{
    CoreAuthenticationFlow, CoreClient, CoreJwsSigningAlgorithm, CoreProviderMetadata,
};
use openidconnect::{
    AuthorizationCode, ClientId, ClientSecret, CsrfToken, HttpRequest, HttpResponse, IssuerUrl,
    Nonce, PkceCodeChallenge, PkceCodeVerifier, RedirectUrl, Scope,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::Mutex;

use crate::providers::Provider;

/// Discovery documents (incl. JWKS) are re-read after this, so key rotation is picked up.
const DISCOVERY_TTL: Duration = Duration::from_secs(600);

/// What the portal knows about a logged-in person.
#[derive(Clone, Debug, PartialEq)]
pub struct Identity {
    pub subject: String,
    pub email: String,
    pub name: String,
    pub groups: Vec<String>,
    pub admin: bool,
}

/// State kept in a short-lived cookie between `/auth/<id>/login` and the callback.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Pending {
    pub provider: String,
    pub state: String,
    pub nonce: String,
    pub verifier: String,
    pub expires: u64,
}

#[derive(Debug)]
pub enum LoginError {
    /// Provider unreachable or misbehaving.
    Provider(String),
    /// The person is not allowed in, or the response does not fit (shown to the user).
    Denied(String),
}

impl LoginError {
    pub fn message(&self) -> &str {
        match self {
            Self::Provider(m) | Self::Denied(m) => m,
        }
    }
}

/// HTTP client for the OIDC library: no redirects (token endpoint must answer directly).
#[derive(Clone)]
pub struct Http(reqwest::Client);

#[derive(Debug)]
pub struct HttpError(String);

impl std::fmt::Display for HttpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for HttpError {}

impl Http {
    pub fn new() -> Self {
        Self(
            reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(15))
                .build()
                .expect("reqwest client"),
        )
    }

    async fn send(&self, req: HttpRequest) -> Result<HttpResponse, HttpError> {
        let req = reqwest::Request::try_from(req).map_err(|e| HttpError(e.to_string()))?;
        let resp = self
            .0
            .execute(req)
            .await
            .map_err(|e| HttpError(e.to_string()))?;
        let mut out = HttpResponse::new(Vec::new());
        *out.status_mut() = resp.status();
        *out.headers_mut() = resp.headers().clone();
        *out.body_mut() = resp
            .bytes()
            .await
            .map_err(|e| HttpError(e.to_string()))?
            .to_vec();
        Ok(out)
    }
}

impl<'c> openidconnect::AsyncHttpClient<'c> for Http {
    type Error = HttpError;
    type Future = Pin<Box<dyn Future<Output = Result<HttpResponse, HttpError>> + Send + 'c>>;

    fn call(&'c self, request: HttpRequest) -> Self::Future {
        Box::pin(self.send(request))
    }
}

impl Default for Http {
    fn default() -> Self {
        Self::new()
    }
}

/// Provider metadata cache + secrets.
pub struct Oidc {
    http: Http,
    /// `<portal url>/auth/<id>/callback`
    portal_url: String,
    secrets: HashMap<String, String>,
    cache: Mutex<HashMap<String, (Instant, CoreProviderMetadata)>>,
}

impl Oidc {
    pub fn new(portal_url: &str, secrets: HashMap<String, String>) -> Self {
        Self {
            http: Http::new(),
            portal_url: portal_url.trim_end_matches('/').to_string(),
            secrets,
            cache: Mutex::new(HashMap::new()),
        }
    }

    pub fn redirect_uri(&self, provider: &str) -> String {
        format!("{}/auth/{provider}/callback", self.portal_url)
    }

    /// Public base URL of the portal (no trailing slash).
    pub fn portal_url(&self) -> &str {
        &self.portal_url
    }

    /// Redirect URI of "Connect with SSO" (registered at **Multica's** OAuth client).
    pub fn sso_redirect_uri(&self) -> String {
        format!("{}/account/sso/callback", self.portal_url)
    }

    /// The provider's authorization endpoint from its discovery document.
    pub async fn authorization_endpoint(&self, p: &Provider) -> Result<String, LoginError> {
        Ok(self
            .metadata(p)
            .await?
            .authorization_endpoint()
            .url()
            .to_string())
    }

    async fn metadata(&self, p: &Provider) -> Result<CoreProviderMetadata, LoginError> {
        if let Some((at, m)) = self.cache.lock().await.get(&p.id)
            && at.elapsed() < DISCOVERY_TTL
        {
            return Ok(m.clone());
        }
        let issuer = IssuerUrl::new(p.issuer.clone())
            .map_err(|e| LoginError::Provider(format!("{}: issuer: {e}", p.id)))?;
        let m = CoreProviderMetadata::discover_async(issuer, &self.http)
            .await
            .map_err(|e| LoginError::Provider(format!("{}: discovery: {e}", p.id)))?;
        self.cache
            .lock()
            .await
            .insert(p.id.clone(), (Instant::now(), m.clone()));
        Ok(m)
    }

    async fn client(
        &self,
        p: &Provider,
    ) -> Result<
        CoreClient<
            openidconnect::EndpointSet,
            openidconnect::EndpointNotSet,
            openidconnect::EndpointNotSet,
            openidconnect::EndpointNotSet,
            openidconnect::EndpointMaybeSet,
            openidconnect::EndpointMaybeSet,
        >,
        LoginError,
    > {
        let meta = self.metadata(p).await?;
        let secret = self.secrets.get(&p.id).cloned().map(ClientSecret::new);
        let redirect = RedirectUrl::new(self.redirect_uri(&p.id))
            .map_err(|e| LoginError::Provider(format!("redirect URI: {e}")))?;
        Ok(
            CoreClient::from_provider_metadata(meta, ClientId::new(p.client_id.clone()), secret)
                .set_redirect_uri(redirect),
        )
    }

    /// Start of the login: URL to send the browser to, and the state to keep in a cookie.
    pub async fn begin(&self, p: &Provider, expires: u64) -> Result<(String, Pending), LoginError> {
        let client = self.client(p).await?;
        let (challenge, verifier) = PkceCodeChallenge::new_random_sha256();
        let mut req = client.authorize_url(
            CoreAuthenticationFlow::AuthorizationCode,
            CsrfToken::new_random,
            Nonce::new_random,
        );
        for s in p.scopes.iter().filter(|s| *s != "openid") {
            req = req.add_scope(Scope::new(s.clone()));
        }
        let (url, state, nonce) = req.set_pkce_challenge(challenge).url();
        Ok((
            url.to_string(),
            Pending {
                provider: p.id.clone(),
                state: state.secret().clone(),
                nonce: nonce.secret().clone(),
                verifier: verifier.secret().clone(),
                expires,
            },
        ))
    }

    /// Callback: exchanges the code, checks the ID token and maps the claims.
    pub async fn finish(
        &self,
        p: &Provider,
        pending: Pending,
        code: String,
    ) -> Result<Identity, LoginError> {
        let client = self.client(p).await?;
        let token = client
            .exchange_code(AuthorizationCode::new(code))
            .map_err(|e| LoginError::Provider(format!("{}: {e}", p.id)))?
            .set_pkce_verifier(PkceCodeVerifier::new(pending.verifier))
            .request_async(&self.http)
            .await
            .map_err(|e| LoginError::Provider(format!("{}: token exchange: {e}", p.id)))?;
        let id_token = openidconnect::TokenResponse::id_token(&token)
            .ok_or_else(|| LoginError::Provider(format!("{}: no ID token", p.id)))?;
        let verifier = client.id_token_verifier().set_allowed_algs([
            CoreJwsSigningAlgorithm::RsaSsaPkcs1V15Sha256,
            CoreJwsSigningAlgorithm::EcdsaP256Sha256,
        ]);
        id_token
            .claims(&verifier, &Nonce::new(pending.nonce))
            .map_err(|e| LoginError::Provider(format!("{}: ID token: {e}", p.id)))?;
        // Verified above; read the raw claims for the configurable claim names.
        let claims = jwt_payload(&id_token.to_string())
            .ok_or_else(|| LoginError::Provider(format!("{}: ID token payload", p.id)))?;
        identity(p, &claims)
    }
}

/// Payload of a (verified) compact JWT.
fn jwt_payload(jwt: &str) -> Option<Value> {
    let part = jwt.split('.').nth(1)?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(part.trim_end_matches('='))
        .ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn string_claim(claims: &Value, name: &str) -> Option<String> {
    match claims.get(name)? {
        Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_string()),
        _ => None,
    }
}

/// Maps the provider's claims and applies `access` / `admins`.
pub fn identity(p: &Provider, claims: &Value) -> Result<Identity, LoginError> {
    let subject = string_claim(claims, &p.claims.subject).ok_or_else(|| {
        LoginError::Denied(format!(
            "the login has no {:?} claim; ask an admin to check the provider settings",
            p.claims.subject
        ))
    })?;
    // Entra: `email` may be empty → `preferred_username`.
    let email = string_claim(claims, &p.claims.email)
        .or_else(|| string_claim(claims, "preferred_username"))
        .unwrap_or_default();
    let name = string_claim(claims, &p.claims.name).unwrap_or_else(|| email.clone());
    let groups: Vec<String> = match claims.get(&p.claims.groups) {
        Some(Value::Array(a)) => a
            .iter()
            .filter_map(|g| g.as_str().map(String::from))
            .collect(),
        Some(Value::String(s)) => vec![s.clone()],
        _ => vec![],
    };
    if !p.access.any_group.is_empty() && !p.access.matches(&groups) {
        return Err(LoginError::Denied(format!(
            "{} is not in a group that may use {}",
            if email.is_empty() { &subject } else { &email },
            crate::app_name()
        )));
    }
    let admin = p.admins.matches(&groups);
    Ok(Identity {
        subject,
        email,
        name,
        groups,
        admin,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::parse;
    use serde_json::json;

    fn providers() -> Vec<Provider> {
        parse(
            r#"
providers:
  - id: kanidm
    displayName: Kanidm
    issuer: https://id.example/oauth2/openid/fleet
    clientID: fleet
    clientSecretRef: {name: s, key: k}
    claims: {subject: sub, email: email, name: preferred_username, groups: groups}
    access: {anyGroup: ["apps@id.example"]}
    admins: {anyGroup: ["admins@id.example"]}
  - id: entra
    displayName: Microsoft
    issuer: https://login.example/t/v2.0
    clientID: app
    clientSecretRef: {name: s, key: k}
    claims: {subject: oid, email: email, name: name, groups: roles}
    admins: {anyGroup: ["Multica.Admin"]}
"#,
        )
        .unwrap()
    }

    #[test]
    fn kanidm_mapping_and_access() {
        let p = &providers()[0];
        let id = identity(
            p,
            &json!({"sub": "u1", "email": "a@x", "preferred_username": "alice",
                    "groups": ["apps@id.example", "admins@id.example"]}),
        )
        .unwrap();
        assert_eq!(
            (id.subject.as_str(), id.email.as_str(), id.name.as_str()),
            ("u1", "a@x", "alice")
        );
        assert!(id.admin);

        let user = identity(
            p,
            &json!({"sub": "u2", "email": "b@x", "groups": ["apps@id.example"]}),
        )
        .unwrap();
        assert!(!user.admin);
        assert_eq!(user.name, "b@x");

        let denied = identity(
            p,
            &json!({"sub": "u3", "email": "c@x", "groups": ["other"]}),
        );
        assert!(matches!(denied, Err(LoginError::Denied(m)) if m.contains("c@x")));
        assert!(matches!(
            identity(p, &json!({"email": "d@x", "groups": ["apps@id.example"]})),
            Err(LoginError::Denied(_))
        ));
    }

    #[test]
    fn entra_fallbacks_and_empty_access() {
        let p = &providers()[1];
        // no access rule = everyone the provider authenticates; email falls back
        let id = identity(
            p,
            &json!({"oid": "o1", "email": "", "preferred_username": "e@corp", "name": "Eve",
                    "roles": "Multica.Admin"}),
        )
        .unwrap();
        assert_eq!(id.email, "e@corp");
        assert_eq!(id.groups, ["Multica.Admin"]);
        assert!(id.admin);
        assert!(!identity(p, &json!({"oid": "o2"})).unwrap().admin);
    }

    #[test]
    fn payload_decoding() {
        let body = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(br#"{"sub":"x"}"#);
        assert_eq!(
            jwt_payload(&format!("h.{body}.s")).unwrap()["sub"],
            json!("x")
        );
        assert!(jwt_payload("nodots").is_none());
    }
}
