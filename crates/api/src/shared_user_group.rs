//! User groups: named lists of Multica users (by email) an agent can be shared with.
//!
//! - `SharedUserGroup`: defined by the admins in `fleet-system`, offered to the OIDC groups it
//!   lists (empty: everyone), like `SharedSkillset`.
//! - Personal groups: made by a user in the portal, stored in the account's profiles Secret under
//!   [`USER_GROUPS_KEY`] and only visible to that user; agents refer to them as `user-<name>`.
//!
//! An agent is private (no group) or shared with exactly one group (`group` in its agents map
//! entry). The account controller turns the group into the agent's Multica invocation allow-list
//! (`permission_mode: public_to`, one `member` target per member found in the agent's workspace).

use std::collections::BTreeMap;

use kube::{CustomResource, ResourceExt};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use crate::shared_skillset::{USER_PREFIX, user_name, valid_name, valid_user_name};

/// Most members of one group.
pub const MAX_MEMBERS: usize = 200;

/// Key in the profiles Secret with the account's own groups:
/// `{"<name>": {"description": "...", "members": ["a@example.com"]}}`.
pub const USER_GROUPS_KEY: &str = "user-groups.map";

#[derive(CustomResource, Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[kube(
    group = "fleet.multica-community.github.io",
    version = "v1alpha1",
    kind = "SharedUserGroup",
    namespaced,
    shortname = "fug",
    category = "fleet",
    printcolumn(
        name = "Description",
        type_ = "string",
        json_path = ".spec.description"
    ),
    printcolumn(name = "Groups", type_ = "string", json_path = ".spec.groups")
)]
#[serde(rename_all = "camelCase")]
pub struct SharedUserGroupSpec {
    /// One line shown to users.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// OIDC groups whose members may share agents with this group; empty: every user.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub groups: Vec<String>,
    /// Multica users (email addresses) agents shared with this group are offered to.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub members: Vec<String>,
}

/// A personal group (one entry of [`USER_GROUPS_KEY`]).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct UserGroup {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    #[serde(default)]
    pub members: Vec<String>,
}

/// A plausible email address (Multica identifies users by it).
pub fn valid_member(m: &str) -> bool {
    let m = m.trim();
    m.len() <= 254
        && !m.chars().any(char::is_whitespace)
        && m.split_once('@')
            .is_some_and(|(local, domain)| !local.is_empty() && domain.contains('.'))
}

fn validate_members(members: &[String]) -> Result<(), String> {
    if members.len() > MAX_MEMBERS {
        return Err(format!("at most {MAX_MEMBERS} members per group"));
    }
    match members.iter().find(|m| !valid_member(m)) {
        Some(m) => Err(format!("member {m:?} is not an email address")),
        None => Ok(()),
    }
}

/// Consistency check of an admin group; an invalid one is never offered or applied.
pub fn validate(name: &str, s: &SharedUserGroupSpec) -> Result<(), String> {
    if !valid_name(name) {
        return Err("name: letters, digits, `_`, `-` and `.` (at most 64 characters)".into());
    }
    if name.starts_with(USER_PREFIX) {
        return Err(format!(
            "name: the prefix `{USER_PREFIX}` is reserved for users' own groups"
        ));
    }
    validate_members(&s.members)
}

/// Consistency check of a personal group (short name, without `user-`).
pub fn validate_user(name: &str, g: &UserGroup) -> Result<(), String> {
    if !valid_user_name(name) {
        return Err(format!(
            "name: letters, digits, `_`, `-` and `.` (at most {} characters)",
            64 - USER_PREFIX.len()
        ));
    }
    validate_members(&g.members)
}

/// A user in one of `groups` may use the group (no groups: everyone).
pub fn allowed(s: &SharedUserGroupSpec, groups: &[String]) -> bool {
    s.groups.is_empty() || s.groups.iter().any(|g| groups.contains(g))
}

/// The personal groups stored under [`USER_GROUPS_KEY`]; invalid entries are skipped.
pub fn parse_user_map(raw: &Value) -> BTreeMap<String, UserGroup> {
    raw.as_object()
        .into_iter()
        .flatten()
        .filter_map(|(n, v)| {
            let g = serde_json::from_value::<UserGroup>(v.clone()).ok()?;
            validate_user(n, &g).is_ok().then(|| (n.clone(), g))
        })
        .collect()
}

/// Members of the group an agent refers to (`user-<name>` or an admin group's name), or `None`
/// when it does not exist, is invalid or the owner's OIDC groups do not allow it (the agent is
/// then treated as private).
pub fn members_of(
    group: &str,
    own: &BTreeMap<String, UserGroup>,
    shared: &[SharedUserGroup],
    owner_groups: &[String],
) -> Option<Vec<String>> {
    if let Some(short) = group.strip_prefix(USER_PREFIX) {
        return own.get(short).map(|g| g.members.clone());
    }
    shared
        .iter()
        .find(|s| s.name_any() == group)
        .filter(|s| allowed(&s.spec, owner_groups) && validate(group, &s.spec).is_ok())
        .map(|s| s.spec.members.clone())
}

/// Multica user ids for `members` (emails, case-insensitive) among the workspace's
/// `(email, user_id)` pairs, without the agent's owner, sorted; and the emails not found.
pub fn resolve_targets(
    members: &[String],
    workspace: &[(String, String)],
    owner_id: &str,
) -> (Vec<String>, Vec<String>) {
    let mut ids = Vec::new();
    let mut missing = Vec::new();
    for m in members {
        let m = m.trim();
        match workspace.iter().find(|(e, _)| e.eq_ignore_ascii_case(m)) {
            Some((_, id)) if id == owner_id => {}
            Some((_, id)) => ids.push(id.clone()),
            None => missing.push(m.to_string()),
        }
    }
    ids.sort();
    ids.dedup();
    (ids, missing)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn shared(name: &str, yaml: &str) -> SharedUserGroup {
        SharedUserGroup::new(name, serde_yaml::from_str(yaml).unwrap())
    }

    #[test]
    fn validates_names_and_members() {
        let ok = shared(
            "team",
            "groups: [dev]\nmembers: [a@example.com, B@Example.org]",
        );
        assert_eq!(validate("team", &ok.spec), Ok(()));
        assert!(validate("user-team", &ok.spec).is_err());
        assert!(validate("Bad Name", &ok.spec).is_err());
        let bad = shared("team", "members: [nobody]");
        assert!(validate("team", &bad.spec).is_err());
        let many = SharedUserGroupSpec {
            members: (0..=MAX_MEMBERS).map(|i| format!("u{i}@x.io")).collect(),
            ..Default::default()
        };
        assert!(validate("team", &many).is_err());
        assert!(valid_member(" a@b.c "));
        assert!(!valid_member("a b@c.d") && !valid_member("@c.d") && !valid_member("a@local"));
        assert!(allowed(&ok.spec, &["dev".into()]) && !allowed(&ok.spec, &[]));
    }

    #[test]
    fn finds_members_of_own_and_allowed_shared_groups() {
        let own = parse_user_map(&json!({
            "mine": {"members": ["a@x.io"]},
            "bad name": {"members": []},
            "broken": {"members": ["no"]},
        }));
        assert_eq!(own.keys().collect::<Vec<_>>(), ["mine"]);
        let all = [
            shared("team", "groups: [dev]\nmembers: [b@x.io]"),
            shared("open", "members: [c@x.io]"),
        ];
        let dev = ["dev".to_string()];
        assert_eq!(
            members_of("user-mine", &own, &all, &[]),
            Some(vec!["a@x.io".into()])
        );
        assert_eq!(members_of("user-nope", &own, &all, &[]), None);
        assert_eq!(
            members_of("team", &own, &all, &dev),
            Some(vec!["b@x.io".into()])
        );
        assert_eq!(members_of("team", &own, &all, &[]), None);
        assert_eq!(
            members_of("open", &own, &all, &[]),
            Some(vec!["c@x.io".into()])
        );
        assert_eq!(members_of("gone", &own, &all, &dev), None);
    }

    #[test]
    fn resolves_targets_by_email_without_owner() {
        let ws = [
            ("A@x.io".to_string(), "u-a".to_string()),
            ("b@x.io".to_string(), "u-b".to_string()),
            ("me@x.io".to_string(), "u-me".to_string()),
        ];
        let members = ["b@x.io", "a@X.io", "me@x.io", "z@x.io", "B@x.io"].map(String::from);
        let (ids, missing) = resolve_targets(&members, &ws, "u-me");
        assert_eq!(ids, ["u-a", "u-b"]);
        assert_eq!(missing, ["z@x.io"]);
    }
}
