//! How long the Multica daemon keeps task directories on the user's machines
//! (`Account.spec.retention.taskDirs`, passed to the daemon's `MULTICA_GC_*`). The installation's
//! values (`FLEET_RETENTION_TASK_DIRS_*`) are the defaults and the maximum: users may only shorten
//! them, and the controller always uses the lower of both (`Config::clamp_retention`).

use std::time::Duration;

use api::account::TaskDirRetention;
use api::config::parse_duration;
use axum::extract::{Form, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use kube::ResourceExt;
use kube::api::{Api, Patch, PatchParams};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::session::User;
use crate::{AppError, AppState};

/// One retention setting as the Account page shows it.
#[derive(Clone, Debug, PartialEq)]
pub struct TaskDirField {
    /// Form field and `taskDirs` key.
    pub key: &'static str,
    pub label: &'static str,
    pub hint: &'static str,
    /// The user's own value (empty: the installation value).
    pub value: String,
    /// The installation value: default and maximum.
    pub max: String,
    /// What the machines use.
    pub effective: String,
}

/// `14d`, `12h`, `90m` or `45s`.
pub fn human(d: Duration) -> String {
    let s = d.as_secs();
    if s > 0 && s.is_multiple_of(86_400) {
        format!("{}d", s / 86_400)
    } else if s > 0 && s.is_multiple_of(3600) {
        format!("{}h", s / 3600)
    } else if s > 0 && s.is_multiple_of(60) {
        format!("{}m", s / 60)
    } else {
        format!("{s}s")
    }
}

fn kinds(cfg: &api::Config) -> [(&'static str, &'static str, &'static str, Duration); 3] {
    [
        (
            "completed",
            "Completed task directories",
            "workdirs of finished tasks",
            cfg.retention_task_dirs_completed,
        ),
        (
            "artifacts",
            "Build artifacts",
            "dependency and build caches inside finished task directories",
            cfg.retention_task_dirs_artifacts,
        ),
        (
            "idleChat",
            "Idle chat checkouts",
            "repository checkouts of chats nobody used since",
            cfg.retention_task_dirs_idle_chat,
        ),
    ]
}

fn stored<'a>(r: &'a TaskDirRetention, key: &str) -> &'a Option<String> {
    match key {
        "completed" => &r.completed,
        "artifacts" => &r.artifacts,
        _ => &r.idle_chat,
    }
}

/// The three settings with the user's values, the installation maxima and the effective values.
pub fn fields(r: Option<&TaskDirRetention>, cfg: &api::Config) -> Vec<TaskDirField> {
    let empty = TaskDirRetention::default();
    let r = r.unwrap_or(&empty);
    kinds(cfg)
        .into_iter()
        .map(|(key, label, hint, max)| {
            let value = stored(r, key).clone().unwrap_or_default();
            TaskDirField {
                key,
                label,
                hint,
                effective: human(cfg.clamp_retention(Some(&value), max)),
                max: human(max),
                value,
            }
        })
        .collect()
}

/// The `taskDirs` merge patch for the submitted values: empty fields are removed (installation
/// value); others must be durations above zero and at most the installation value.
pub fn patch_of(
    completed: &str,
    artifacts: &str,
    idle_chat: &str,
    cfg: &api::Config,
) -> Result<Value, String> {
    let mut out = serde_json::Map::new();
    for ((key, label, _, max), raw) in kinds(cfg)
        .into_iter()
        .zip([completed, artifacts, idle_chat])
    {
        let raw = raw.trim();
        if raw.is_empty() {
            out.insert(key.into(), Value::Null);
            continue;
        }
        let Some(d) = parse_duration(raw).filter(|d| !d.is_zero()) else {
            return Err(format!(
                "{label}: write a duration like 7d, 12h or 30m (above zero)."
            ));
        };
        if d > max {
            return Err(format!(
                "{label}: at most {} (the installation's limit).",
                human(max)
            ));
        }
        out.insert(key.into(), json!(human(d)));
    }
    Ok(json!({"spec": {"retention": {"taskDirs": out}}}))
}

#[derive(Deserialize)]
pub struct RetentionForm {
    csrf: String,
    #[serde(default)]
    completed: String,
    #[serde(default)]
    artifacts: String,
    #[serde(default, rename = "idleChat")]
    idle_chat: String,
}

/// Saves the user's task-directory retention on their account (merge patch, so the portal's
/// server-side apply of owner fields at login keeps it). Machines pick it up with their next update.
pub async fn save(
    State(st): State<AppState>,
    User(user): User,
    Form(f): Form<RetentionForm>,
) -> Result<Response, AppError> {
    if !user.csrf_ok(&f.csrf) {
        return Err(AppError(StatusCode::FORBIDDEN, "invalid CSRF token".into()));
    }
    let Some(a) = st.0.account_of(&user).await? else {
        return Ok(Redirect::to("/account").into_response());
    };
    let patch = match patch_of(&f.completed, &f.artifacts, &f.idle_chat, &st.0.config) {
        Ok(p) => p,
        Err(e) => {
            let q = format!("retention_error={}", crate::agents::urlencode(&e));
            return Ok(Redirect::to(&format!("/account?{q}#retention")).into_response());
        }
    };
    Api::<api::Account>::all(st.0.kube.clone())
        .patch(
            &a.name_any(),
            &PatchParams::default(),
            &Patch::Merge(&patch),
        )
        .await
        .map_err(AppError::kube)?;
    st.0.audit
        .record(crate::audit::Audit::event(
            &user,
            "account.retention",
            &a.name_any(),
            patch["spec"]["retention"]["taskDirs"].to_string(),
        ))
        .await;
    Ok(Redirect::to("/account?retention=saved#retention").into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> api::Config {
        api::Config::from_vars([(
            "FLEET_MULTICA_SERVER_URL".to_string(),
            "http://m".to_string(),
        )])
        .unwrap()
    }

    #[test]
    fn installation_values_are_defaults_and_maxima() {
        let c = cfg();
        let f = fields(None, &c);
        assert_eq!(
            f.iter()
                .map(|f| (f.key, f.max.as_str(), f.effective.as_str()))
                .collect::<Vec<_>>(),
            [
                ("completed", "14d", "14d"),
                ("artifacts", "12h", "12h"),
                ("idleChat", "7d", "7d")
            ]
        );
        // a stored value above a (later lowered) installation value is limited to it
        let r = TaskDirRetention {
            completed: Some("3d".into()),
            artifacts: Some("2d".into()),
            idle_chat: None,
        };
        let f = fields(Some(&r), &c);
        assert_eq!((f[0].value.as_str(), f[0].effective.as_str()), ("3d", "3d"));
        assert_eq!(f[1].effective, "12h");
        assert_eq!(human(Duration::from_secs(5400)), "90m");
    }

    #[test]
    fn form_values_are_checked_against_the_maxima() {
        let c = cfg();
        let p = patch_of("3d", "", " 6h ", &c).unwrap();
        assert_eq!(
            p,
            json!({"spec": {"retention": {"taskDirs": {"completed": "3d", "artifacts": null, "idleChat": "6h"}}}})
        );
        assert!(
            patch_of("15d", "", "", &c)
                .unwrap_err()
                .contains("at most 14d")
        );
        assert!(patch_of("0", "", "", &c).is_err());
        assert!(patch_of("soon", "", "", &c).is_err());
    }
}
