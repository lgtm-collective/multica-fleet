//! Calls to a machine's `fleet-agent` (status, disk, file upload; terminal in P3e2).

use std::time::Duration;

use serde::Deserialize;
use serde_json::Value;

use crate::Portal;

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
pub struct AgentStatus {
    #[serde(default)]
    pub daemon_reachable: bool,
    #[serde(default)]
    pub active_task_count: Option<i64>,
    #[serde(default)]
    pub daemon: Option<Value>,
    #[serde(default)]
    pub error: Option<String>,
}

/// One running agent CLI on a machine (`GET /v1/tasks`, the web UI's process view).
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
pub struct RunningTask {
    #[serde(default)]
    pub cli: String,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub issue_id: String,
    #[serde(default)]
    pub agent_id: String,
    #[serde(default)]
    pub task_id: String,
    #[serde(default)]
    pub workspace_id: String,
    #[serde(default)]
    pub running_seconds: f64,
    /// Percent of one core, summed over the process tree.
    #[serde(default)]
    pub cpu: f64,
    #[serde(default)]
    pub rss: u64,
    #[serde(default)]
    pub process_count: u64,
    /// Commands running below the CLI (`cargo`, `node`, …).
    #[serde(default)]
    pub children: Vec<String>,
    /// Context window usage from the CLI's session (HOME-56); `None` = unknown.
    #[serde(default)]
    pub context: Option<crate::context::TaskContext>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
pub struct RunningTasks {
    #[serde(default)]
    pub tasks: Vec<RunningTask>,
    #[serde(default)]
    pub error: Option<String>,
}

/// A task directory of a workspace (`GET /v1/workspaces`).
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
pub struct WorkspaceTask {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub size_bytes: u64,
    #[serde(default)]
    pub issue_id: String,
    #[serde(default)]
    pub last_activity_seconds: Option<f64>,
    #[serde(default)]
    pub in_use: bool,
    #[serde(default)]
    pub deletable: bool,
    #[serde(default)]
    pub reasons: Vec<String>,
}

/// One workspace's data directory on a machine.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
pub struct WorkspaceData {
    #[serde(default)]
    pub dir: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub size_bytes: u64,
    #[serde(default)]
    pub last_activity_seconds: Option<f64>,
    #[serde(default)]
    pub in_use: bool,
    #[serde(default)]
    pub protected: bool,
    #[serde(default)]
    pub deletable: bool,
    #[serde(default)]
    pub reasons: Vec<String>,
    #[serde(default)]
    pub tasks: Vec<WorkspaceTask>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
pub struct Workspaces {
    #[serde(default)]
    pub workspaces: Vec<WorkspaceData>,
}

/// Result of a delete or maintenance call.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
pub struct DeleteOutcome {
    #[serde(default)]
    pub deleted: Vec<Value>,
    #[serde(default)]
    pub failed: Vec<Value>,
    #[serde(default)]
    pub skipped: Vec<Value>,
}

/// Duration as "3d", "5h", "20m".
pub fn age(seconds: &Option<f64>) -> String {
    match seconds {
        None => "–".into(),
        Some(s) if *s >= 86400.0 => format!("{:.0}d", s / 86400.0),
        Some(s) if *s >= 3600.0 => format!("{:.0}h", s / 3600.0),
        Some(s) => format!("{:.0}m", s / 60.0),
    }
}

/// One shared subscription login file as reported by a machine (`GET /v1/login-files`).
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
pub struct LoginFile {
    #[serde(default)]
    pub subscription: String,
    #[serde(default)]
    pub present: bool,
    #[serde(default)]
    pub modified_at: Option<f64>,
    #[serde(default)]
    pub expires_at: Option<f64>,
    #[serde(default)]
    pub expired: bool,
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
struct LoginFilesResponse {
    #[serde(default)]
    logins: Vec<LoginFile>,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct DiskUsage {
    pub path: String,
    pub size_bytes: u64,
    pub used_bytes: u64,
    pub avail_bytes: u64,
}

impl DiskUsage {
    pub fn percent(&self) -> u64 {
        (self.used_bytes * 100)
            .checked_div(self.size_bytes)
            .unwrap_or(0)
    }
}

/// One meter per volume: older `fleet-agent`s report a mount point once per requested path, so
/// `/data` came twice when Docker data is on the data volume (`home-data` / `single` layouts).
pub fn dedup_disks(disks: Vec<DiskUsage>) -> Vec<DiskUsage> {
    let mut seen = std::collections::HashSet::new();
    disks
        .into_iter()
        .filter(|d| seen.insert(d.path.clone()))
        .collect()
}

/// `1.5 GiB` style sizes.
pub fn human(bytes: &u64) -> String {
    let mut v = *bytes as f64;
    for unit in ["B", "KiB", "MiB", "GiB", "TiB"] {
        if v < 1024.0 || unit == "TiB" {
            return if unit == "B" {
                format!("{v:.0} {unit}")
            } else {
                format!("{v:.1} {unit}")
            };
        }
        v /= 1024.0;
    }
    unreachable!()
}

/// Awaits a fleet-agent request and records it in the portal metrics.
async fn timed(
    method: &str,
    path: &str,
    send: impl std::future::Future<Output = reqwest::Result<reqwest::Response>>,
) -> reqwest::Result<reqwest::Response> {
    let started = std::time::Instant::now();
    let r = send.await;
    let code = match &r {
        Ok(r) => r.status().as_str().to_string(),
        Err(e) => crate::metrics::transport_code(e).to_string(),
    };
    crate::metrics::get().agent_request(method, path, &code, started.elapsed());
    r
}

impl Portal {
    /// Base URL + bearer token of a machine's fleet-agent.
    pub fn agent(&self, namespace: &str, machine: &str) -> (String, String) {
        let url = match &self.agent_url_override {
            Some(u) => u.clone(),
            None => api::agent_url(namespace, machine),
        };
        (url, api::agent_token(&self.agent_key, namespace, machine))
    }

    async fn agent_get<T: serde::de::DeserializeOwned>(
        &self,
        namespace: &str,
        machine: &str,
        path: &str,
    ) -> Result<T, String> {
        self.agent_get_within(namespace, machine, path, Duration::from_secs(5))
            .await
    }

    async fn agent_get_within<T: serde::de::DeserializeOwned>(
        &self,
        namespace: &str,
        machine: &str,
        path: &str,
        timeout: Duration,
    ) -> Result<T, String> {
        let (url, token) = self.agent(namespace, machine);
        let r = timed(
            "GET",
            path,
            self.http
                .get(format!("{url}{path}"))
                .bearer_auth(token)
                .timeout(timeout)
                .send(),
        )
        .await
        .map_err(|e| {
            tracing::warn!(machine, namespace, path, error = %e, "fleet-agent not reachable");
            "machine not available".to_string()
        })?;
        let status = r.status();
        if !status.is_success() {
            let body: String = r
                .text()
                .await
                .unwrap_or_default()
                .chars()
                .take(300)
                .collect();
            tracing::warn!(machine, namespace, path, %status, response = %body, "fleet-agent returned an error");
            return Err(format!("fleet-agent returned {status}"));
        }
        r.json().await.map_err(|e| {
            tracing::warn!(machine, namespace, path, %status, error = %e, "fleet-agent returned an unreadable answer");
            e.to_string()
        })
    }

    pub async fn agent_status(
        &self,
        namespace: &str,
        machine: &str,
    ) -> Result<AgentStatus, String> {
        self.agent_get(namespace, machine, "/v1/status").await
    }

    /// Agent CLIs running on the machine (takes about a second: CPU needs two samples).
    pub async fn agent_tasks(
        &self,
        namespace: &str,
        machine: &str,
    ) -> Result<RunningTasks, String> {
        self.agent_tasks_within(namespace, machine, Duration::from_secs(15))
            .await
    }

    /// [`Self::agent_tasks`] with another timeout (lists that must not stall on one machine).
    pub async fn agent_tasks_within(
        &self,
        namespace: &str,
        machine: &str,
        timeout: Duration,
    ) -> Result<RunningTasks, String> {
        self.agent_get_within(namespace, machine, "/v1/tasks", timeout)
            .await
    }

    /// CPU, memory, processes and network with their recent history (`GET /v1/stats`).
    pub async fn agent_stats(
        &self,
        namespace: &str,
        machine: &str,
    ) -> Result<crate::machine_stats::Stats, String> {
        self.agent_get(namespace, machine, "/v1/stats").await
    }

    pub async fn agent_disk(
        &self,
        namespace: &str,
        machine: &str,
    ) -> Result<Vec<DiskUsage>, String> {
        let disks: Vec<DiskUsage> = self.agent_get(namespace, machine, "/v1/disk").await?;
        Ok(dedup_disks(disks))
    }

    /// Usage statistics of the machine (`GET /v1/usage` on `fleet-agent`): Claude Code usage
    /// computed from its transcripts plus plan limits, and OpenCode Go windows. The machine may
    /// query the providers' endpoints, so this waits longer than the other agent calls.
    pub async fn agent_usage(
        &self,
        namespace: &str,
        machine: &str,
    ) -> Result<serde_json::Value, String> {
        let (url, token) = self.agent(namespace, machine);
        let r = timed(
            "GET",
            "/v1/usage",
            self.http
                .get(format!("{url}/v1/usage"))
                .bearer_auth(token)
                .timeout(Duration::from_secs(30))
                .send(),
        )
        .await
        .map_err(|e| {
            tracing::warn!(machine, namespace, error = %e, "fleet-agent /v1/usage not reachable");
            "machine not available".to_string()
        })?;
        let status = r.status();
        let body: serde_json::Value = r.json().await.map_err(|e| {
            tracing::warn!(machine, namespace, %status, error = %e, "fleet-agent /v1/usage returned unreadable JSON");
            format!("fleet-agent returned {status}: {e}")
        })?;
        if !status.is_success() {
            let msg = body
                .get("error")
                .and_then(|v| v.as_str())
                .map(String::from)
                .unwrap_or_else(|| format!("fleet-agent returned {status}"));
            tracing::warn!(machine, namespace, %status, error = %msg, "fleet-agent /v1/usage returned an error");
            return Err(msg);
        }
        Ok(body)
    }

    /// A CLI's login file on the machine (`GET /v1/login-file`), e.g. Pi's `auth.json` after a
    /// login terminal ran there.
    pub async fn agent_login_file(
        &self,
        namespace: &str,
        machine: &str,
        cli: &str,
        sub: Option<&str>,
    ) -> Result<String, String> {
        let (url, token) = self.agent(namespace, machine);
        let mut params = vec![("cli", cli)];
        if let Some(s) = sub.filter(|s| !s.is_empty()) {
            params.push(("sub", s));
        }
        let target = reqwest::Url::parse_with_params(&format!("{url}/v1/login-file"), &params)
            .map_err(|e| {
                tracing::warn!(machine, namespace, cli, error = %e, "building fleet-agent login-file URL failed");
                e.to_string()
            })?;
        let r = timed(
            "GET",
            "/v1/login-file",
            self.http
            .get(target)
            .bearer_auth(token)
            .timeout(Duration::from_secs(10))
            .send(),
        )
            .await
            .map_err(|e| {
                tracing::warn!(machine, namespace, cli, error = %e, "fleet-agent /v1/login-file not reachable");
                "machine not available".to_string()
            })?;
        let status = r.status();
        let body: Value = r.json().await.map_err(|e| {
            tracing::warn!(machine, namespace, cli, %status, error = %e, "fleet-agent /v1/login-file returned unreadable JSON");
            format!("fleet-agent returned {status}")
        })?;
        if !status.is_success() {
            let msg = body
                .get("error")
                .and_then(Value::as_str)
                .map(String::from)
                .unwrap_or_else(|| format!("fleet-agent returned {status}"));
            tracing::warn!(machine, namespace, cli, %status, error = %msg, "fleet-agent /v1/login-file returned an error");
            return Err(msg);
        }
        body.get("content")
            .and_then(Value::as_str)
            .map(String::from)
            .ok_or_else(|| {
                tracing::warn!(
                    machine,
                    namespace,
                    cli,
                    "fleet-agent /v1/login-file returned no content"
                );
                "fleet-agent returned no content".into()
            })
    }

    /// Shared login files of the machine's subscriptions: last refresh and expiry.
    pub async fn agent_login_files(
        &self,
        namespace: &str,
        machine: &str,
    ) -> Result<Vec<LoginFile>, String> {
        let r: LoginFilesResponse = self
            .agent_get(namespace, machine, "/v1/login-files")
            .await?;
        Ok(r.logins)
    }

    /// Workspace data directories with size and in-use state (scans the disk: can take a while).
    pub async fn agent_workspaces(
        &self,
        namespace: &str,
        machine: &str,
    ) -> Result<Workspaces, String> {
        self.agent_get_within(
            namespace,
            machine,
            "/v1/workspaces",
            Duration::from_secs(160),
        )
        .await
    }

    /// POSTs JSON to fleet-agent and returns the JSON answer (`error` of a failed call as `Err`).
    pub async fn agent_post<T: serde::de::DeserializeOwned>(
        &self,
        namespace: &str,
        machine: &str,
        path: &str,
        body: &Value,
        timeout: Duration,
    ) -> Result<T, String> {
        let (url, token) = self.agent(namespace, machine);
        let r = timed(
            "POST",
            path,
            self.http
            .post(format!("{url}{path}"))
            .bearer_auth(token)
            .timeout(timeout)
            .json(body)
            .send(),
        )
            .await
            .map_err(|e| {
                tracing::warn!(machine, namespace, path, timeout = ?timeout, error = %e, "fleet-agent POST not reachable");
                if e.is_timeout() {
                    "the machine did not answer in time (the job may still be running)".to_string()
                } else {
                    "machine not available".to_string()
                }
            })?;
        let status = r.status();
        if !status.is_success() {
            let msg = r
                .json::<Value>()
                .await
                .ok()
                .and_then(|v| v.get("error").and_then(Value::as_str).map(String::from))
                .unwrap_or_else(|| status.to_string());
            tracing::warn!(machine, namespace, path, %status, error = %msg, "fleet-agent POST returned an error");
            return Err(msg);
        }
        r.json().await.map_err(|e| {
            tracing::warn!(machine, namespace, path, %status, error = %e, "fleet-agent POST returned unreadable JSON");
            e.to_string()
        })
    }

    /// Writes a file below the agent's home (≤ 1 MiB, mode 0600).
    pub async fn agent_upload(
        &self,
        namespace: &str,
        machine: &str,
        path: &str,
        body: Vec<u8>,
    ) -> Result<(), String> {
        let (url, token) = self.agent(namespace, machine);
        let target = reqwest::Url::parse_with_params(&format!("{url}/v1/files"), &[("path", path)])
            .map_err(|e| {
                tracing::warn!(machine, namespace, path, error = %e, "building fleet-agent upload URL failed");
                e.to_string()
            })?;
        let r = timed(
            "PUT",
            "/v1/files",
            self.http
            .put(target)
            .bearer_auth(token)
            .timeout(Duration::from_secs(15))
            .body(body)
            .send(),
        )
            .await
            .map_err(|e| {
                tracing::warn!(machine, namespace, path, error = %e, "fleet-agent /v1/files not reachable");
                "machine not available".to_string()
            })?;
        if r.status().is_success() {
            return Ok(());
        }
        let status = r.status();
        let msg = r
            .json::<Value>()
            .await
            .ok()
            .and_then(|v| v.get("error").and_then(Value::as_str).map(String::from))
            .unwrap_or_else(|| status.to_string());
        tracing::warn!(machine, namespace, path, %status, error = %msg, "fleet-agent /v1/files returned an error");
        Err(msg)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes() {
        assert_eq!(human(&512), "512 B");
        assert_eq!(human(&(3 * 1024 * 1024 / 2)), "1.5 MiB");
        assert_eq!(human(&(5 * 1024u64.pow(4))), "5.0 TiB");
        let d = DiskUsage {
            path: "/".into(),
            size_bytes: 200,
            used_bytes: 50,
            avail_bytes: 150,
        };
        assert_eq!(d.percent(), 25);
    }

    #[test]
    fn same_volume_is_one_meter() {
        let d = |path: &str| DiskUsage {
            path: path.into(),
            size_bytes: 200,
            used_bytes: 50,
            avail_bytes: 150,
        };
        let out = dedup_disks(vec![d("/home/agent"), d("/data"), d("/data")]);
        let paths: Vec<&str> = out.iter().map(|d| d.path.as_str()).collect();
        assert_eq!(paths, ["/home/agent", "/data"]);
    }
}
