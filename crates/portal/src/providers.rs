//! OIDC providers file (`FLEET_PORTAL_OIDC_PROVIDERS_FILE`).

use std::collections::HashSet;
use std::fmt;

use serde::Deserialize;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    providers: Vec<Provider>,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Provider {
    /// Used in URLs: `/auth/<id>/login`, `/auth/<id>/callback`.
    pub id: String,
    pub display_name: String,
    pub issuer: String,
    #[serde(rename = "clientID")]
    pub client_id: String,
    pub client_secret_ref: SecretKeyRef,
    #[serde(default = "default_scopes")]
    pub scopes: Vec<String>,
    #[serde(default)]
    pub claims: Claims,
    /// Who may log in at all. Empty `anyGroup` = everyone the provider authenticates.
    #[serde(default)]
    pub access: GroupRule,
    /// Who is an admin. Empty `anyGroup` = nobody.
    #[serde(default)]
    pub admins: GroupRule,
    /// Optional: create the user's Multica key through Multica's own OAuth login at the same
    /// provider instead of pasting one (absent or `enabled: false` = paste only).
    #[serde(default)]
    pub multica_login: Option<MulticaLogin>,
}

/// "Connect with SSO": the portal sends the browser to the provider with **Multica's** OAuth
/// client, hands the code to Multica (`POST /auth/google`) and creates a personal access key with
/// the session it gets back. Multica's client needs the redirect URL
/// `<portal url>/account/sso/callback`.
#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MulticaLogin {
    #[serde(default = "yes")]
    pub enabled: bool,
    /// Authorization endpoint; empty = the provider's discovery `authorization_endpoint`.
    #[serde(default)]
    pub authorize_url: String,
    /// Multica's OAuth client ID; empty = `google_client_id` of Multica's `GET /api/config`.
    #[serde(default, rename = "clientID")]
    pub client_id: String,
    #[serde(default = "default_multica_scopes")]
    pub scopes: Vec<String>,
    /// Onboarding starts the flow right away (once per browser session) instead of waiting for
    /// the button.
    #[serde(default)]
    pub auto_start: bool,
}

fn yes() -> bool {
    true
}

fn default_multica_scopes() -> Vec<String> {
    ["openid", "email", "profile"].map(String::from).to_vec()
}

impl Provider {
    /// The provider's Multica login, if enabled.
    pub fn multica_login(&self) -> Option<&MulticaLogin> {
        self.multica_login.as_ref().filter(|m| m.enabled)
    }
}

/// `https://…`, or `http://` on a loopback host (tests, local dev).
fn https_or_loopback(url: &str) -> bool {
    let Ok(u) = reqwest::Url::parse(url) else {
        return false;
    };
    match u.scheme() {
        "https" => u.host_str().is_some_and(|h| !h.is_empty()),
        "http" => matches!(
            u.host_str(),
            Some("localhost" | "127.0.0.1" | "::1" | "[::1]")
        ),
        _ => false,
    }
}

/// Secret in the portal's namespace (`FLEET_SYSTEM_NAMESPACE`).
#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct SecretKeyRef {
    pub name: String,
    pub key: String,
}

/// Names of the ID token / userinfo claims.
#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct Claims {
    pub subject: String,
    pub email: String,
    pub name: String,
    pub groups: String,
}

impl Default for Claims {
    fn default() -> Self {
        Self {
            subject: "sub".into(),
            email: "email".into(),
            name: "name".into(),
            groups: "groups".into(),
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GroupRule {
    #[serde(default)]
    pub any_group: Vec<String>,
}

impl GroupRule {
    pub fn matches(&self, groups: &[String]) -> bool {
        self.any_group.iter().any(|g| groups.contains(g))
    }
}

fn default_scopes() -> Vec<String> {
    ["openid", "profile", "email"].map(String::from).to_vec()
}

#[derive(Debug, PartialEq)]
pub struct Invalid(pub String);

impl fmt::Display for Invalid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "OIDC providers file: {}", self.0)
    }
}

impl std::error::Error for Invalid {}

/// Parses and checks the providers file.
pub fn parse(yaml: &str) -> Result<Vec<Provider>, Invalid> {
    let file: File = serde_yaml::from_str(yaml).map_err(|e| Invalid(e.to_string()))?;
    if file.providers.is_empty() {
        return Err(Invalid("no providers".into()));
    }
    let mut ids = HashSet::new();
    for p in &file.providers {
        let id_ok = !p.id.is_empty()
            && p.id.len() <= 32
            && p.id
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
        if !id_ok {
            return Err(Invalid(format!(
                "provider id {:?}: use 1–32 of a-z, 0-9, -",
                p.id
            )));
        }
        if !ids.insert(p.id.as_str()) {
            return Err(Invalid(format!("provider id {:?} twice", p.id)));
        }
        if !https_or_loopback(&p.issuer) {
            return Err(Invalid(format!(
                "{}: issuer must be an https URL (or http for localhost only)",
                p.id
            )));
        }
        if let Some(m) = p.multica_login() {
            if !m.authorize_url.is_empty() && !https_or_loopback(&m.authorize_url) {
                return Err(Invalid(format!(
                    "{}: multicaLogin.authorizeUrl must be an https URL (or http for localhost only)",
                    p.id
                )));
            }
            if m.scopes.is_empty() {
                return Err(Invalid(format!("{}: multicaLogin.scopes is empty", p.id)));
            }
        }
        if !p.scopes.iter().any(|s| s == "openid") {
            return Err(Invalid(format!("{}: scopes must contain openid", p.id)));
        }
        if p.client_id.trim().is_empty()
            || p.client_secret_ref.name.trim().is_empty()
            || p.client_secret_ref.key.trim().is_empty()
        {
            return Err(Invalid(format!(
                "{}: clientID and clientSecretRef are required",
                p.id
            )));
        }
    }
    Ok(file.providers)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PLAN_EXAMPLE: &str = r#"
providers:
  - id: kanidm
    displayName: Kanidm
    issuer: https://id.example/oauth2/openid/multica-fleet
    clientID: multica-fleet
    clientSecretRef: {name: portal-oidc-kanidm, key: client-secret}
    scopes: [openid, profile, email, groups]
    claims: {subject: sub, email: email, name: preferred_username, groups: groups}
    access: {anyGroup: ["apps@id.example"]}
    admins: {anyGroup: ["admins@id.example"]}
  - id: entra
    displayName: Microsoft
    issuer: https://login.microsoftonline.com/<tenant-id>/v2.0
    clientID: "<app id>"
    clientSecretRef: {name: portal-oidc-entra, key: client-secret}
    scopes: [openid, profile, email]
    claims: {subject: oid, email: preferred_username, name: name, groups: roles}
    access: {anyGroup: ["Multica.User"]}     # app roles, avoids the 200-group overage
    admins: {anyGroup: ["Multica.Admin"]}
"#;

    #[test]
    fn plan_example_parses() {
        let ps = parse(PLAN_EXAMPLE).unwrap();
        assert_eq!(ps.len(), 2);
        assert_eq!(ps[0].claims.name, "preferred_username");
        assert_eq!(ps[1].claims.subject, "oid");
        assert_eq!(ps[1].client_secret_ref.name, "portal-oidc-entra");
        assert!(ps[1].admins.matches(&["x".into(), "Multica.Admin".into()]));
        assert!(!ps[1].access.matches(&["Multica.Admin".into()]));
    }

    #[test]
    fn defaults() {
        let ps = parse(
            "providers: [{id: dex, displayName: Dex, issuer: 'https://dex', clientID: c, clientSecretRef: {name: s, key: k}}]",
        )
        .unwrap();
        assert_eq!(ps[0].scopes, ["openid", "profile", "email"]);
        assert_eq!(ps[0].claims, Claims::default());
        assert!(ps[0].access.any_group.is_empty());
        assert!(!ps[0].admins.matches(&["admins".into()]));
    }

    #[test]
    fn rejects_bad_files() {
        let one = |extra: &str| {
            format!(
                "providers: [{{id: a, displayName: A, issuer: 'https://i', clientID: c, clientSecretRef: {{name: s, key: k}}{extra}}}]"
            )
        };
        assert!(parse("providers: []").is_err());
        assert!(parse(&one(", scopes: [email]")).is_err());
        assert!(parse(&one(", typo: 1")).is_err());
        assert!(
            parse(&one("").replace("id: a", "id: A/b"))
                .unwrap_err()
                .0
                .contains("provider id")
        );
        assert!(parse(&one("").replace("https://i", "http://i")).is_err());
        assert!(parse(&one("").replace("https://i", "http://localhost.evil")).is_err());
        assert!(parse(&one("").replace("https://i", "http://127.0.0.1.evil")).is_err());
        assert!(parse(&one("").replace("https://i", "http://127.0.0.1:8080")).is_ok());
        assert!(parse(&one("").replace("https://i", "http://localhost:8080")).is_ok());
        assert!(parse(&one("").replace("https://i", "https://")).is_err());
        let twice = format!(
            "{}\n  - {{id: a, displayName: A, issuer: 'https://i', clientID: c, clientSecretRef: {{name: s, key: k}}}}",
            one("")
                .replace("providers: [", "providers:\n  - ")
                .trim_end_matches(']')
        );
        assert!(parse(&twice).unwrap_err().0.contains("twice"));
    }

    #[test]
    fn multica_login() {
        let one = |extra: &str| {
            parse(&format!(
                "providers: [{{id: a, displayName: A, issuer: 'https://i', clientID: c, clientSecretRef: {{name: s, key: k}}{extra}}}]"
            ))
        };
        assert_eq!(one("").unwrap()[0].multica_login(), None);
        let p = one(", multicaLogin: {}").unwrap();
        let m = p[0].multica_login().unwrap();
        assert!(m.enabled && !m.auto_start);
        assert_eq!(m.scopes, ["openid", "email", "profile"]);
        assert!(m.authorize_url.is_empty() && m.client_id.is_empty());
        assert_eq!(
            one(", multicaLogin: {enabled: false}").unwrap()[0].multica_login(),
            None
        );
        let p = one(
            ", multicaLogin: {authorizeUrl: 'https://id/ui/oauth2', clientID: multica, autoStart: true}",
        )
        .unwrap();
        let m = p[0].multica_login().unwrap();
        assert_eq!(
            (m.authorize_url.as_str(), m.client_id.as_str(), m.auto_start),
            ("https://id/ui/oauth2", "multica", true)
        );
        assert!(one(", multicaLogin: {authorizeUrl: 'http://id/x'}").is_err());
        assert!(one(", multicaLogin: {scopes: []}").is_err());
        assert!(one(", multicaLogin: {typo: 1}").is_err());
    }
}
