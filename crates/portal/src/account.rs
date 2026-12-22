//! Onboarding: the user pastes a Multica personal access key, the
//! portal checks it with `GET /api/me`, stores it in a Secret in the system namespace
//! (`FLEET_SYSTEM_NAMESPACE`) and writes the `Account`. The controller does the rest (namespace,
//! key copy, machines).

use std::collections::BTreeMap;

use api::account::{MulticaLink, Owner};
use api::{ACCOUNT_LABEL, Account, AccountSpec, NamespacedSecretRef};
use k8s_openapi::ByteString;
use k8s_openapi::api::core::v1::Secret;
use kube::api::{ListParams, ObjectMeta, Patch, PatchParams};
use kube::{Api, ResourceExt};

/// Label on `Account`s: hash of `(issuer, subject)`, to find a login's account.
pub const OWNER_LABEL: &str = "fleet.multica-community.github.io/owner";
/// Label on `Account`s: Multica user id (one account per Multica user).
pub const MULTICA_USER_LABEL: &str = "fleet.multica-community.github.io/multica-user";
/// Field manager of everything the portal writes.
pub const MANAGER: &str = "multica-fleet-portal";
/// Key in the key Secret (read by the controller, `KEY_SOURCE_FIELD`).
pub const KEY_FIELD: &str = "token";
/// Annotation on the key Secret: Multica id of the personal access key the portal created itself
/// ("Connect with SSO"). That key is never shown to anyone, so it is revoked once replaced.
pub const TOKEN_ID_ANNOTATION: &str = "fleet.multica-community.github.io/multica-token-id";

fn fnv64(s: &str) -> u64 {
    s.bytes().fold(0xcbf29ce484222325u64, |h, b| {
        (h ^ b as u64).wrapping_mul(0x100000001b3)
    })
}

/// 16 hex chars identifying a login identity (label-safe).
pub fn owner_hash(issuer: &str, subject: &str) -> String {
    format!("{:016x}", fnv64(&format!("{issuer}\n{subject}")))
}

/// DNS-safe account name: readable part from the email (or name) + 6 hex of the identity hash,
/// e.g. `alice-3f9a1c`. The namespace `fleet-<name>` stays well under 63 chars.
pub fn account_name(email: &str, name: &str, issuer: &str, subject: &str) -> String {
    let base = if email.contains('@') {
        email.split('@').next().unwrap_or_default()
    } else if !name.is_empty() {
        name
    } else {
        email
    };
    let mut slug = String::new();
    for c in base.to_lowercase().chars() {
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            slug.push(c);
        } else if !slug.ends_with('-') && !slug.is_empty() {
            slug.push('-');
        }
        if slug.len() >= 20 {
            break;
        }
    }
    let slug = slug.trim_end_matches('-');
    let slug = if slug.is_empty() { "user" } else { slug };
    format!("{slug}-{}", &owner_hash(issuer, subject)[..6])
}

pub fn key_secret_name(account: &str) -> String {
    format!("key-{account}")
}

/// `FLEET_PORTAL_REQUIRE_EMAIL_MATCH`: case-insensitive, both non-empty.
pub fn email_matches(login: &str, multica: &str) -> bool {
    let (a, b) = (login.trim(), multica.trim());
    !a.is_empty() && a.eq_ignore_ascii_case(b)
}

/// Basic shape check before calling Multica (keeps junk out of logs and requests).
pub fn key_looks_valid(key: &str) -> bool {
    let k = key.trim();
    (8..=512).contains(&k.len()) && k.bytes().all(|b| b.is_ascii_graphic())
}

pub struct NewAccount<'a> {
    pub name: &'a str,
    pub issuer: &'a str,
    pub subject: &'a str,
    pub email: &'a str,
    pub multica_user_id: &'a str,
    /// OIDC groups of the current login.
    pub groups: &'a [String],
}

fn labels(n: &NewAccount) -> BTreeMap<String, String> {
    BTreeMap::from([
        (ACCOUNT_LABEL.into(), n.name.into()),
        (OWNER_LABEL.into(), owner_hash(n.issuer, n.subject)),
        (MULTICA_USER_LABEL.into(), n.multica_user_id.into()),
        ("app.kubernetes.io/managed-by".into(), MANAGER.into()),
    ])
}

/// The fields of an `Account` the portal owns (server-side apply; admin fields stay untouched).
/// `system_namespace`: namespace holding the key Secret (`FLEET_SYSTEM_NAMESPACE`).
pub fn desired_account(n: &NewAccount, system_namespace: &str) -> Account {
    let mut a = Account::new(
        n.name,
        AccountSpec {
            owner: Owner {
                issuer: n.issuer.into(),
                subject: n.subject.into(),
                email: (!n.email.is_empty()).then(|| n.email.to_string()),
                groups: n.groups.to_vec(),
            },
            multica: MulticaLink {
                user_id: n.multica_user_id.into(),
                key_secret_ref: NamespacedSecretRef {
                    namespace: system_namespace.into(),
                    name: key_secret_name(n.name),
                },
            },
            ..Default::default()
        },
    );
    a.metadata.labels = Some(labels(n));
    a
}

/// `token_id`: Multica id of the key if the portal created it ([`TOKEN_ID_ANNOTATION`]).
pub fn key_secret(
    n: &NewAccount,
    key: &str,
    token_id: Option<&str>,
    system_namespace: &str,
) -> Secret {
    Secret {
        metadata: ObjectMeta {
            name: Some(key_secret_name(n.name)),
            namespace: Some(system_namespace.into()),
            labels: Some(labels(n)),
            annotations: token_id
                .map(|id| BTreeMap::from([(TOKEN_ID_ANNOTATION.into(), id.into())])),
            ..Default::default()
        },
        type_: Some("Opaque".into()),
        data: Some(BTreeMap::from([(
            KEY_FIELD.into(),
            ByteString(key.trim().as_bytes().to_vec()),
        )])),
        ..Default::default()
    }
}

fn ssa() -> PatchParams {
    PatchParams::apply(MANAGER).force()
}

/// Records the login's groups on its account (server-side apply of the portal's fields, built
/// from the account itself), when they changed. The controller resolves the account's MCP
/// servers with them.
pub async fn sync_groups(
    client: &kube::Client,
    account: &Account,
    groups: &[String],
    system_namespace: &str,
) -> Result<bool, kube::Error> {
    let mut sorted = groups.to_vec();
    sorted.sort();
    sorted.dedup();
    if account.spec.owner.groups == sorted {
        return Ok(false);
    }
    let name = account.name_any();
    let o = &account.spec.owner;
    let n = NewAccount {
        name: &name,
        issuer: &o.issuer,
        subject: &o.subject,
        email: o.email.as_deref().unwrap_or_default(),
        multica_user_id: &account.spec.multica.user_id,
        groups: &sorted,
    };
    Api::<Account>::all(client.clone())
        .patch(
            &name,
            &ssa(),
            &Patch::Apply(&desired_account(&n, system_namespace)),
        )
        .await?;
    Ok(true)
}

/// The account of a login identity, if any.
pub async fn find(
    client: &kube::Client,
    issuer: &str,
    subject: &str,
) -> Result<Option<Account>, kube::Error> {
    let api: Api<Account> = Api::all(client.clone());
    let lp =
        ListParams::default().labels(&format!("{OWNER_LABEL}={}", owner_hash(issuer, subject)));
    Ok(api
        .list(&lp)
        .await?
        .items
        .into_iter()
        // the label is a hash: compare the real identity
        .find(|a| a.spec.owner.issuer == issuer && a.spec.owner.subject == subject))
}

/// Another account already linked to this Multica user?
pub async fn linked_elsewhere(
    client: &kube::Client,
    multica_user_id: &str,
    own: Option<&str>,
) -> Result<bool, kube::Error> {
    let api: Api<Account> = Api::all(client.clone());
    let lp = ListParams::default().labels(&format!("{MULTICA_USER_LABEL}={multica_user_id}"));
    Ok(api
        .list(&lp)
        .await?
        .items
        .iter()
        .any(|a| Some(a.name_any().as_str()) != own && a.spec.multica.user_id == multica_user_id))
}

/// Multica id of the portal-created key currently in an account's key Secret, if any (best
/// effort: `None` when the Secret is missing or unreadable).
pub async fn created_token_id(
    client: &kube::Client,
    account: &str,
    system_namespace: &str,
) -> Option<String> {
    let secrets: Api<Secret> = Api::namespaced(client.clone(), system_namespace);
    match secrets.get_opt(&key_secret_name(account)).await {
        Ok(s) => s?.annotations().get(TOKEN_ID_ANNOTATION).cloned(),
        Err(e) => {
            tracing::debug!(error = %e, "reading the key Secret");
            None
        }
    }
}

/// Writes the key Secret, then the Account (the controller needs the Secret to exist).
pub async fn save(
    client: &kube::Client,
    n: &NewAccount<'_>,
    key: &str,
    token_id: Option<&str>,
    system_namespace: &str,
) -> Result<(), kube::Error> {
    let secrets: Api<Secret> = Api::namespaced(client.clone(), system_namespace);
    let secret = key_secret(n, key, token_id, system_namespace);
    secrets
        .patch(&key_secret_name(n.name), &ssa(), &Patch::Apply(&secret))
        .await?;
    let accounts: Api<Account> = Api::all(client.clone());
    accounts
        .patch(
            n.name,
            &ssa(),
            &Patch::Apply(&desired_account(n, system_namespace)),
        )
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        let n = account_name("Alice.Smith+x@example.org", "", "https://i", "s1");
        assert!(n.starts_with("alice-smith-x-"), "{n}");
        assert_eq!(n.len(), "alice-smith-x-".len() + 6);
        assert_ne!(
            n,
            account_name("Alice.Smith+x@example.org", "", "https://i", "s2")
        );
        assert_eq!(
            n,
            account_name("Alice.Smith+x@example.org", "", "https://i", "s1")
        );
        assert!(account_name("", "", "i", "s").starts_with("user-"));
        assert!(account_name("", "Bob Ä", "i", "s").starts_with("bob-"));
        let long = account_name(&format!("{}@x", "a".repeat(80)), "", "i", "s");
        assert!(long.len() <= 27);
        assert!(api::account_namespace(&long).len() <= 63);
        assert!(
            account_name("--@x", "", "i", "s")
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        );
    }

    #[test]
    fn email_and_key_checks() {
        assert!(email_matches("Alice@Example.org", " alice@example.org"));
        assert!(!email_matches("", ""));
        assert!(!email_matches("a@x", "b@x"));
        assert!(key_looks_valid(" mul_0123456789abcdef "));
        assert!(!key_looks_valid("short"));
        assert!(!key_looks_valid("has space inside"));
    }

    #[test]
    fn account_and_secret() {
        let n = NewAccount {
            name: "alice-abc123",
            issuer: "https://id",
            subject: "s1",
            email: "a@x",
            multica_user_id: "u-1",
            groups: &["dev".to_string()],
        };
        let a = desired_account(&n, "fleet-system");
        assert_eq!(a.spec.multica.key_secret_ref.name, "key-alice-abc123");
        assert_eq!(a.spec.multica.key_secret_ref.namespace, "fleet-system");
        assert_eq!(
            desired_account(&n, "agents-system")
                .spec
                .multica
                .key_secret_ref
                .namespace,
            "agents-system"
        );
        assert!(a.spec.limits.is_none() && a.spec.shell.is_none());
        assert_eq!(a.spec.owner.groups, ["dev"]);
        let l = a.metadata.labels.as_ref().unwrap();
        assert_eq!(l[OWNER_LABEL], owner_hash("https://id", "s1"));
        assert_eq!(l[MULTICA_USER_LABEL], "u-1");
        // admin-owned fields are not in the applied object at all
        let json = serde_json::to_value(&a).unwrap();
        assert!(json["spec"].get("limits").is_none(), "{json}");
        let s = key_secret(&n, " key\n", None, "fleet-system");
        assert!(s.metadata.annotations.is_none());
        assert_eq!(s.metadata.namespace.as_deref(), Some("fleet-system"));
        assert_eq!(s.data.unwrap()["token"].0, b"key");
        let s = key_secret(&n, "key", Some("t-1"), "agents-system");
        assert_eq!(s.metadata.namespace.as_deref(), Some("agents-system"));
        assert_eq!(s.metadata.annotations.unwrap()[TOKEN_ID_ANNOTATION], "t-1");
    }
}
