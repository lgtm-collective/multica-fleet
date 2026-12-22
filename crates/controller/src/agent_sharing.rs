//! Agent sharing: an agent assigned to a user group (`group` in its agents map entry, see
//! `api::shared_user_group`) may be invoked in Multica by the group's members. On every account
//! reconcile the controller sets each such agent's invocation permission to `public_to` with one
//! `member` target per group member found in the agent's workspace, or back to `private` when
//! the group is gone, not allowed or has nobody in the workspace. Agents without a group are left
//! alone (the portal makes an agent private when its group is removed).

use std::collections::BTreeMap;

use api::Condition;
use api::shared_user_group::{self, SharedUserGroup, UserGroup};
use multica_client::{Agent, Client, member_permission};
use serde_json::Value;
use tracing::{info, warn};

/// Group per agent id from the agents map (agents without a group are not listed).
pub fn grouped_agents(agents_map: &Value) -> BTreeMap<String, String> {
    agents_map
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(id, e)| {
            let g = e.get("group")?.as_str()?.trim();
            (!g.is_empty()).then(|| (id.clone(), g.to_string()))
        })
        .collect()
}

/// What to change for one agent: its new member targets (empty = private), and the group
/// members not found in its workspace.
#[derive(Debug, PartialEq)]
pub struct Change {
    pub members: Vec<String>,
    pub missing: Vec<String>,
}

/// The wanted member targets of a grouped agent, and whether its current permission differs.
pub fn plan(
    agent: &Agent,
    group: &str,
    own: &BTreeMap<String, UserGroup>,
    shared: &[SharedUserGroup],
    owner_groups: &[String],
    workspace: &[(String, String)],
) -> (Change, bool) {
    let members = shared_user_group::members_of(group, own, shared, owner_groups);
    let (ids, missing) = match &members {
        Some(m) => shared_user_group::resolve_targets(m, workspace, agent.owner_id()),
        None => (Vec::new(), Vec::new()),
    };
    let differs = if ids.is_empty() {
        agent.permission_mode() != "private"
    } else {
        agent.permission_mode() != "public_to"
            || agent.has_other_targets()
            || agent.member_targets() != ids
    };
    (
        Change {
            members: ids,
            missing,
        },
        differs,
    )
}

/// Applies the groups of the account's agents in Multica; the result as the `AgentSharing`
/// condition (`None` when no agent has a group).
pub async fn sync(
    account: &str,
    client: &Client,
    profiles: &BTreeMap<String, String>,
    shared: &[SharedUserGroup],
    owner_groups: &[String],
) -> Option<Condition> {
    let agents_map = profiles
        .get(api::AGENTS_MAP_KEY)
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or(Value::Null);
    let grouped = grouped_agents(&agents_map);
    if grouped.is_empty() {
        return None;
    }
    let own = profiles
        .get(shared_user_group::USER_GROUPS_KEY)
        .and_then(|s| serde_json::from_str(s).ok())
        .map(|v| shared_user_group::parse_user_map(&v))
        .unwrap_or_default();
    let failed = |reason: &str, msg: String| {
        warn!(%account, %msg, "agent sharing");
        Some(Condition::new("AgentSharing", false, reason, msg))
    };
    let workspaces = match client.workspaces().await {
        Ok(w) => w,
        Err(e) => return failed("MulticaError", format!("listing workspaces: {e}")),
    };
    let mut changed = 0;
    let mut found = 0;
    let mut missing: Vec<String> = Vec::new();
    let mut private: Vec<String> = Vec::new();
    for ws in &workspaces {
        let agents = match client.agents(&ws.id).await {
            Ok(a) => a,
            Err(e) => {
                return failed(
                    "MulticaError",
                    format!("listing agents of {}: {e}", ws.slug),
                );
            }
        };
        let mine: Vec<_> = agents
            .iter()
            .filter_map(|a| grouped.get(&a.id).map(|g| (a, g)))
            .collect();
        if mine.is_empty() {
            continue;
        }
        let members = match client.workspace_members(&ws.id).await {
            Ok(m) => m,
            Err(e) => {
                return failed(
                    "MulticaError",
                    format!("listing members of {}: {e}", ws.slug),
                );
            }
        };
        let pairs: Vec<(String, String)> =
            members.into_iter().map(|m| (m.email, m.user_id)).collect();
        for (agent, group) in mine {
            found += 1;
            let (change, differs) = plan(agent, group, &own, shared, owner_groups, &pairs);
            missing.extend(change.missing.iter().cloned());
            if change.members.is_empty() {
                private.push(format!("{} ({group})", agent.name));
            }
            if !differs {
                continue;
            }
            let patch = member_permission(&change.members);
            if let Err(e) = client.update_agent(&ws.id, &agent.id, &patch).await {
                return failed(
                    "MulticaError",
                    format!("sharing agent {} with {group}: {e}", agent.name),
                );
            }
            info!(%account, agent = %agent.name, %group, members = change.members.len(), "agent sharing updated");
            changed += 1;
        }
    }
    Some(summary(found, changed, private, missing))
}

/// The `AgentSharing` condition after a sync: `Applied`, `MembersMissing` (some members are not
/// in the agent's workspace) or `NobodyToShareWith` (an agent stays private: its group is gone,
/// not allowed, or has nobody but the owner in the agent's workspace).
pub fn summary(
    found: usize,
    changed: usize,
    mut private: Vec<String>,
    mut missing: Vec<String>,
) -> Condition {
    missing.sort();
    missing.dedup();
    private.sort();
    let mut msg = format!("{found} shared agent(s) in sync");
    if changed > 0 {
        msg.push_str(&format!(", {changed} updated"));
    }
    if !private.is_empty() {
        msg.push_str(&format!(
            "; still private, no one else to share with: {}",
            private.join(", ")
        ));
    }
    if !missing.is_empty() {
        msg.push_str(&format!(
            "; not members of the agent's Multica workspace (guests count as not members): {}",
            missing.join(", ")
        ));
    }
    let reason = if !private.is_empty() {
        "NobodyToShareWith"
    } else if !missing.is_empty() {
        "MembersMissing"
    } else {
        "Applied"
    };
    Condition::new("AgentSharing", true, reason, msg)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn agent(mode: &str, targets: Value) -> Agent {
        serde_json::from_value(json!({
            "id": "a1", "workspace_id": "ws", "name": "bot", "owner_id": "u-me",
            "permission_mode": mode, "invocation_targets": targets,
        }))
        .unwrap()
    }

    fn ws() -> Vec<(String, String)> {
        vec![
            ("a@x.io".into(), "u-a".into()),
            ("me@x.io".into(), "u-me".into()),
        ]
    }

    #[test]
    fn summary_names_agents_that_stay_private() {
        let c = summary(
            2,
            0,
            vec!["haiku (owners)".into()],
            vec!["b@x.io".into(), "b@x.io".into()],
        );
        assert_eq!(c.reason.as_deref(), Some("NobodyToShareWith"));
        let m = c.message.unwrap();
        assert!(
            m.contains("haiku (owners)") && m.matches("b@x.io").count() == 1,
            "{m}"
        );
        let c = summary(1, 1, vec![], vec!["b@x.io".into()]);
        assert_eq!(c.reason.as_deref(), Some("MembersMissing"));
        assert_eq!(
            summary(1, 0, vec![], vec![]).reason.as_deref(),
            Some("Applied")
        );
    }

    #[test]
    fn lists_only_agents_with_a_group() {
        let m = json!({"a1": {"group": "user-team"}, "a2": {"profiles": []}, "a3": {"group": " "}});
        assert_eq!(
            grouped_agents(&m),
            BTreeMap::from([("a1".to_string(), "user-team".to_string())])
        );
    }

    #[test]
    fn plans_member_targets_and_private_fallback() {
        let own = BTreeMap::from([(
            "team".to_string(),
            UserGroup {
                description: String::new(),
                members: vec!["A@x.io".into(), "me@x.io".into(), "z@x.io".into()],
            },
        )]);
        let private = agent("private", json!([]));
        let (c, differs) = plan(&private, "user-team", &own, &[], &[], &ws());
        assert_eq!(
            c,
            Change {
                members: vec!["u-a".into()],
                missing: vec!["z@x.io".into()]
            }
        );
        assert!(differs);
        let shared = agent(
            "public_to",
            json!([{"target_type": "member", "target_id": "u-a"}]),
        );
        assert!(!plan(&shared, "user-team", &own, &[], &[], &ws()).1);
        let workspace = agent(
            "public_to",
            json!([{"target_type": "member", "target_id": "u-a"}, {"target_type": "workspace", "target_id": "ws"}]),
        );
        assert!(plan(&workspace, "user-team", &own, &[], &[], &ws()).1);
        // a group that does not exist (or is not allowed) makes the agent private
        let (c, differs) = plan(&shared, "gone", &own, &[], &[], &ws());
        assert!(c.members.is_empty() && differs);
        assert!(!plan(&private, "gone", &own, &[], &[], &ws()).1);
    }
}
