//! The few Multica REST calls multica-fleet makes with a user's personal access key
//! (shapes from Multica v0.15.0
//! `server/internal/handler`). Workspace-scoped calls send `X-Workspace-ID`.

use std::collections::BTreeMap;
use std::error::Error as _;
use std::fmt;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use reqwest::{Method, RequestBuilder, StatusCode};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug)]
pub enum Error {
    /// Network or decoding error.
    Http(reqwest::Error),
    /// Non-success status with the server's `error` message if any.
    Api { status: StatusCode, message: String },
}

impl Error {
    pub fn status(&self) -> Option<StatusCode> {
        match self {
            Self::Http(e) => e.status(),
            Self::Api { status, .. } => Some(*status),
        }
    }
    /// The key is invalid or expired.
    pub fn is_unauthorized(&self) -> bool {
        self.status() == Some(StatusCode::UNAUTHORIZED)
    }

    /// No HTTP answer at all: connect failure, timeout, connection reset.
    pub fn is_unreachable(&self) -> bool {
        matches!(self, Self::Http(e) if e.status().is_none() && !e.is_decode())
    }

    /// Short, user-facing reason for an unreachable server ("timed out", "connection refused", …).
    pub fn reason(&self) -> String {
        match self {
            Self::Http(e) if e.is_timeout() => "no answer in time (timed out)".into(),
            Self::Http(e) => {
                // reqwest's own message is "error sending request"; the cause is in the chain
                let mut cause: Option<&dyn std::error::Error> = e.source();
                let mut last = None;
                while let Some(c) = cause {
                    last = Some(c.to_string());
                    cause = c.source();
                }
                let kind = if e.is_connect() {
                    "could not connect"
                } else {
                    "request failed"
                };
                match last {
                    Some(l) => format!("{kind}: {l}"),
                    None => kind.to_string(),
                }
            }
            Self::Api { status, message } => format!("{status}: {message}"),
        }
    }
}

/// Multica version whose handlers this client follows (and whose daemon the machine image ships).
pub const MULTICA_VERSION: &str = "0.15.0";

#[derive(Deserialize)]
struct ServerConfig {
    #[serde(default)]
    server_version: Option<String>,
    #[serde(default)]
    google_client_id: Option<String>,
}

/// `GET /api/config` (no key needed): the OAuth client ID of Multica's own "Continue with
/// Google/SSO" login, `None` if that login is not configured.
pub async fn login_client_id(http: &reqwest::Client, base_url: &str) -> Result<Option<String>> {
    let url = format!("{}/api/config", base_url.trim_end_matches('/'));
    let resp = Client::send(http.get(url)).await?;
    let c: ServerConfig = resp.json().await?;
    Ok(c.google_client_id.filter(|v| !v.trim().is_empty()))
}

#[derive(Serialize)]
struct OAuthLogin<'a> {
    code: &'a str,
    redirect_uri: &'a str,
}

#[derive(Deserialize)]
struct LoginResponse {
    token: String,
}

/// `POST /auth/google` (Multica's OAuth login, generic OAuth2 in multica-selfhosted): Multica
/// exchanges the authorization `code` of its own OAuth client with the provider and answers with
/// a session token (JWT) of the user. Rate limited by Multica (`RATE_LIMIT_AUTH` per minute).
pub async fn oauth_login(
    http: &reqwest::Client,
    base_url: &str,
    code: &str,
    redirect_uri: &str,
) -> Result<String> {
    let url = format!("{}/auth/google", base_url.trim_end_matches('/'));
    let rb = http.post(url).json(&OAuthLogin { code, redirect_uri });
    let r: LoginResponse = Client::json(rb).await?;
    if r.token.trim().is_empty() {
        return Err(Error::Api {
            status: StatusCode::BAD_GATEWAY,
            message: "login answer without a token".into(),
        });
    }
    Ok(r.token)
}

/// Answer of `POST /api/tokens`: the new personal access key (shown only once) and its id.
#[derive(Clone, Deserialize, PartialEq, Eq)]
pub struct NewToken {
    pub id: String,
    pub token: String,
}

impl fmt::Debug for NewToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NewToken")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

#[derive(Serialize)]
struct CreateToken<'a> {
    name: &'a str,
}

/// `GET /api/config` (no key needed): the server's version, `None` if it does not say (dev build).
pub async fn server_version(http: &reqwest::Client, base_url: &str) -> Result<Option<String>> {
    let url = format!("{}/api/config", base_url.trim_end_matches('/'));
    let resp = Client::send(http.get(url)).await?;
    let c: ServerConfig = resp.json().await?;
    Ok(c.server_version.filter(|v| !v.trim().is_empty()))
}

/// `a < b` for versions like `v0.14.3` / `0.15.0` (leading `v`, pre-release suffix ignored;
/// missing parts count as 0, so `0.15` equals `0.15.0`).
pub fn version_older(a: &str, b: &str) -> bool {
    let parts = |v: &str| -> Vec<u64> {
        v.trim()
            .trim_start_matches('v')
            .split(['-', '+'])
            .next()
            .unwrap_or_default()
            .split('.')
            .map(|p| p.parse().unwrap_or(0))
            .collect()
    };
    let (mut a, mut b) = (parts(a), parts(b));
    let n = a.len().max(b.len());
    a.resize(n, 0);
    b.resize(n, 0);
    a < b
}

/// Startup check: warns when the server is older than [`MULTICA_VERSION`] or unreachable.
/// Returns the message it logged (tests).
pub async fn check_server_version(http: &reqwest::Client, base_url: &str) -> Option<String> {
    let msg = match server_version(http, base_url).await {
        Ok(Some(v)) if version_older(&v, MULTICA_VERSION) => format!(
            "Multica server at {base_url} is {v}, older than {MULTICA_VERSION} that multica-fleet \
             and its machine image need: upgrade the server"
        ),
        Ok(_) => return None,
        Err(e) => format!("Multica server at {base_url}: version check failed: {e}"),
    };
    Some(msg)
}

/// Connect timeout for [`http_client`].
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
/// Whole-request timeout for [`http_client`].
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// A `reqwest::Client` with connect and request timeouts, so a dropped connection (e.g. a
/// NetworkPolicy silently dropping the SYN) fails fast instead of hanging the caller.
pub fn http_client(connect: Duration, request: Duration) -> reqwest::Client {
    reqwest::Client::builder()
        .connect_timeout(connect)
        .timeout(request)
        .build()
        .expect("reqwest client")
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Http(_) => write!(f, "multica request failed: {}", self.reason()),
            Self::Api { status, message } => write!(f, "multica returned {status}: {message}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<reqwest::Error> for Error {
    fn from(e: reqwest::Error) -> Self {
        Self::Http(e)
    }
}

pub type Result<T> = std::result::Result<T, Error>;

/// Called after every Multica request with `(method, route, code, elapsed)`: `route` is the path
/// with its IDs replaced by `{id}` ([`route_of`]), `code` the HTTP status (`"200"`) or `"timeout"`
/// / `"unreachable"` when no answer came. The portal records these as Prometheus metrics.
pub type Observer = fn(&str, &str, &str, Duration);

static OBSERVER: OnceLock<Observer> = OnceLock::new();

/// Sets the process-wide [`Observer`] (the first call wins).
pub fn set_observer(f: Observer) {
    let _ = OBSERVER.set(f);
}

/// Path segments of the Multica API that are names, not IDs.
const ROUTE_WORDS: &[&str] = &[
    "api",
    "auth",
    "google",
    "config",
    "me",
    "tokens",
    "workspaces",
    "members",
    "runtimes",
    "models",
    "agents",
    "tasks",
    "messages",
    "archive",
];

/// The path with every segment that is not a known API word replaced by `{id}`, so metric labels
/// stay bounded (`/api/agents/a1/tasks` → `/api/agents/{id}/tasks`).
pub fn route_of(path: &str) -> String {
    let parts: Vec<&str> = path
        .split('/')
        .filter(|p| !p.is_empty())
        .map(|p| if ROUTE_WORDS.contains(&p) { p } else { "{id}" })
        .collect();
    format!("/{}", parts.join("/"))
}

fn observe(method: &Method, route: &str, code: &str, elapsed: Duration) {
    if let Some(f) = OBSERVER.get() {
        f(method.as_str(), route, code, elapsed);
    }
}

/// `GET /api/me`
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct Me {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub email: String,
}

/// Element of `GET /api/workspaces`
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct Workspace {
    pub id: String,
    pub name: String,
    pub slug: String,
}

/// Element of `GET /api/runtimes` (`AgentRuntimeResponse`)
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub struct Runtime {
    pub id: String,
    pub workspace_id: String,
    #[serde(default)]
    pub daemon_id: Option<String>,
    pub name: String,
    #[serde(default)]
    pub custom_name: Option<String>,
    #[serde(default)]
    pub provider: String,
    /// The daemon's device name (`MULTICA_DAEMON_DEVICE_NAME`).
    #[serde(default)]
    pub device_info: String,
    /// `online` / `offline`
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub owner_id: Option<String>,
    /// `private` / `public`
    #[serde(default)]
    pub visibility: String,
    #[serde(default)]
    pub shared_with: Vec<String>,
    #[serde(default)]
    pub max_concurrent_tasks: Option<i32>,
    #[serde(default)]
    pub last_seen_at: Option<String>,
}

/// `PATCH /api/runtimes/{id}`: only set fields change.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct RuntimeUpdate {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub visibility: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shared_with: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub custom_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_concurrent_tasks: Option<i32>,
}

/// Element of `GET /api/agents` (`AgentResponse`); fields the portal does not model stay in `extra`.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub struct Agent {
    pub id: String,
    pub workspace_id: String,
    pub name: String,
    #[serde(default)]
    pub runtime_id: String,
    #[serde(default)]
    pub model: String,
    /// Runtime-native reasoning/effort token (empty: runtime default).
    #[serde(default)]
    pub thinking_level: String,
    #[serde(default)]
    pub description: String,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}

impl Agent {
    /// Multica user id of the agent's owner (empty when not sent).
    pub fn owner_id(&self) -> &str {
        self.extra
            .get("owner_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
    }

    /// The invocation permission: `private` (owner only) or `public_to` (allow-list).
    pub fn permission_mode(&self) -> &str {
        self.extra
            .get("permission_mode")
            .and_then(Value::as_str)
            .unwrap_or("private")
    }

    /// User ids of the `member` invocation targets, sorted.
    pub fn member_targets(&self) -> Vec<String> {
        let mut ids: Vec<String> = self
            .extra
            .get("invocation_targets")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|t| t["target_type"] == "member")
            .filter_map(|t| t["target_id"].as_str().map(String::from))
            .collect();
        ids.sort();
        ids
    }

    /// `true` when the agent has invocation targets other than members (workspace or teams).
    pub fn has_other_targets(&self) -> bool {
        self.extra
            .get("invocation_targets")
            .and_then(Value::as_array)
            .is_some_and(|a| a.iter().any(|t| t["target_type"] != "member"))
    }
}

/// `PUT /api/agents/{id}` body that limits invocation to the owner (no members) or to the owner
/// and the given members.
pub fn member_permission(members: &[String]) -> Value {
    if members.is_empty() {
        return serde_json::json!({"permission_mode": "private"});
    }
    let targets: Vec<Value> = members
        .iter()
        .map(|id| serde_json::json!({"target_type": "member", "target_id": id}))
        .collect();
    serde_json::json!({"permission_mode": "public_to", "invocation_targets": targets})
}

/// Element of `GET /api/workspaces/{id}/members` (`MemberWithUserResponse`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct WorkspaceMember {
    pub user_id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub email: String,
    #[serde(default)]
    pub role: String,
}

/// Element of `GET /api/agents/{id}/tasks` (subset of `AgentTaskResponse`): one run of an agent.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
pub struct AgentTask {
    pub id: String,
    #[serde(default)]
    pub agent_id: String,
    #[serde(default)]
    pub runtime_id: String,
    #[serde(default)]
    pub issue_id: String,
    #[serde(default)]
    pub workspace_slug: String,
    #[serde(default)]
    pub issue_identifier: String,
    #[serde(default)]
    pub issue_title: String,
    /// `queued`, `deferred`, `dispatched`, `waiting_local_directory`, `running`, `completed`,
    /// `failed`, `cancelled`
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub started_at: Option<String>,
    #[serde(default)]
    pub completed_at: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
    /// Chat runs etc. carry a thread name instead of an issue.
    #[serde(default)]
    pub thread_name: String,
}

impl AgentTask {
    /// The task is being worked on or waits for the machine.
    pub fn is_active(&self) -> bool {
        matches!(
            self.status.as_str(),
            "running" | "dispatched" | "waiting_local_directory"
        )
    }

    pub fn is_queued(&self) -> bool {
        matches!(self.status.as_str(), "queued" | "deferred")
    }
}

/// Element of `GET /api/tasks/{id}/messages` (`TaskMessagePayload`): what an agent did.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
pub struct TaskMessage {
    #[serde(default)]
    pub seq: i64,
    /// `text`, `thinking`, `tool_use`, `tool_result`, `error`
    #[serde(rename = "type", default)]
    pub kind: String,
    #[serde(default)]
    pub tool: String,
    #[serde(default)]
    pub content: String,
    #[serde(default)]
    pub input: Option<serde_json::Map<String, Value>>,
    #[serde(default)]
    pub output: String,
    #[serde(default)]
    pub created_at: String,
}

/// `POST /api/agents` (subset of `CreateAgentRequest`).
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct NewAgent {
    pub name: String,
    pub runtime_id: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub description: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub instructions: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub model: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub thinking_level: String,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub custom_env: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub visibility: String,
    /// Multica "Concurrency" of the agent (server default when `None`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_concurrent_tasks: Option<i32>,
}

/// Max value Multica accepts for an agent's concurrency.
pub const MAX_AGENT_CONCURRENCY: i32 = 50;

/// Per-model reasoning/effort catalog (`ModelThinking`, MUL-2339).
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct ModelThinking {
    #[serde(default)]
    pub supported_levels: Vec<ThinkingLevel>,
    #[serde(default)]
    pub default_level: String,
}

/// One reasoning/effort level of a model: the CLI's literal value + display label.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct ThinkingLevel {
    #[serde(default)]
    pub value: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub description: String,
}

/// One entry of a runtime's model list (`GET /api/runtimes/{id}/models`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct ModelEntry {
    pub id: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub provider: String,
    /// The runtime's preferred pick.
    #[serde(default)]
    pub default: bool,
    /// `None`: this model has no thinking/effort picker.
    #[serde(default)]
    pub thinking: Option<ModelThinking>,
}

impl ModelEntry {
    /// Supported thinking/effort levels as a JSON array for the browser (empty: no picker).
    pub fn thinking_json(&self) -> String {
        self.thinking
            .as_ref()
            .map(|t| serde_json::to_string(&t.supported_levels).unwrap_or_else(|_| "[]".into()))
            .unwrap_or_else(|| "[]".into())
    }
    pub fn thinking_default(&self) -> &str {
        self.thinking
            .as_ref()
            .map(|t| t.default_level.as_str())
            .unwrap_or_default()
    }
    pub fn has_thinking(&self) -> bool {
        self.thinking
            .as_ref()
            .is_some_and(|t| !t.supported_levels.is_empty())
    }
}

/// A model-list request of a runtime. The daemon runs the CLI's own model discovery when it sees
/// the request on its heartbeat, so a fresh request starts as `pending` and is polled until
/// `completed` (or `failed`/`timeout`). A cached catalog answer is `completed` right away.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct ModelListRequest {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub runtime_id: String,
    /// `pending` / `running` / `completed` / `failed` / `timeout`
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub models: Vec<ModelEntry>,
    /// `false`: the provider has no per-agent model selection.
    #[serde(default)]
    pub supported: bool,
    #[serde(default)]
    pub error: String,
    #[serde(default)]
    pub cached: bool,
}

#[derive(Deserialize)]
struct ApiError {
    error: String,
}

/// Client for one Multica server and one personal access key.
#[derive(Clone)]
pub struct Client {
    http: reqwest::Client,
    base: String,
    key: String,
}

impl fmt::Debug for Client {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Client")
            .field("base", &self.base)
            .finish_non_exhaustive()
    }
}

impl Client {
    pub fn new(base_url: &str, key: impl Into<String>) -> Self {
        Self::with_http(http_client(CONNECT_TIMEOUT, REQUEST_TIMEOUT), base_url, key)
    }

    /// Shares one `reqwest::Client` (connection pool) across users.
    pub fn with_http(http: reqwest::Client, base_url: &str, key: impl Into<String>) -> Self {
        Self {
            http,
            base: base_url.trim_end_matches('/').to_string(),
            key: key.into(),
        }
    }

    fn req(&self, method: Method, path: &str, workspace: Option<&str>) -> RequestBuilder {
        let r = self
            .http
            .request(method, format!("{}{path}", self.base))
            .bearer_auth(&self.key);
        match workspace {
            Some(ws) => r.header("X-Workspace-ID", ws),
            None => r,
        }
    }

    async fn send(rb: RequestBuilder) -> Result<reqwest::Response> {
        let (http, req) = rb.build_split();
        let req = req?;
        let (method, route) = (req.method().clone(), route_of(req.url().path()));
        let started = Instant::now();
        let resp = match http.execute(req).await {
            Ok(r) => {
                observe(&method, &route, r.status().as_str(), started.elapsed());
                r
            }
            Err(e) => {
                let code = if e.is_timeout() {
                    "timeout"
                } else {
                    "unreachable"
                };
                observe(&method, &route, code, started.elapsed());
                return Err(e.into());
            }
        };
        let status = resp.status();
        if status.is_success() {
            return Ok(resp);
        }
        let body = resp.text().await.unwrap_or_default();
        let message = serde_json::from_str::<ApiError>(&body)
            .map(|e| e.error)
            .unwrap_or(body);
        Err(Error::Api { status, message })
    }

    async fn json<T: DeserializeOwned>(rb: RequestBuilder) -> Result<T> {
        Ok(Self::send(rb).await?.json().await?)
    }

    pub async fn me(&self) -> Result<Me> {
        Self::json(self.req(Method::GET, "/api/me", None)).await
    }

    /// `POST /api/tokens`: a new personal access key of the caller without expiry and with
    /// full scope (what a pasted key usually is). Needs a human credential (session JWT or PAT).
    pub async fn create_token(&self, name: &str) -> Result<NewToken> {
        Self::json(
            self.req(Method::POST, "/api/tokens", None)
                .json(&CreateToken { name }),
        )
        .await
    }

    /// `DELETE /api/tokens/{id}`: revokes one of the caller's personal access keys.
    pub async fn revoke_token(&self, id: &str) -> Result<()> {
        Self::send(self.req(Method::DELETE, &format!("/api/tokens/{id}"), None)).await?;
        Ok(())
    }

    pub async fn workspaces(&self) -> Result<Vec<Workspace>> {
        Self::json(self.req(Method::GET, "/api/workspaces", None)).await
    }

    /// Runtimes the key's user owns in a workspace (`?owner=me`).
    pub async fn my_runtimes(&self, workspace: &str) -> Result<Vec<Runtime>> {
        Self::json(self.req(Method::GET, "/api/runtimes?owner=me", Some(workspace))).await
    }

    pub async fn update_runtime(
        &self,
        workspace: &str,
        id: &str,
        update: &RuntimeUpdate,
    ) -> Result<Runtime> {
        Self::json(
            self.req(
                Method::PATCH,
                &format!("/api/runtimes/{id}"),
                Some(workspace),
            )
            .json(update),
        )
        .await
    }

    pub async fn delete_runtime(&self, workspace: &str, id: &str) -> Result<()> {
        Self::send(self.req(
            Method::DELETE,
            &format!("/api/runtimes/{id}"),
            Some(workspace),
        ))
        .await?;
        Ok(())
    }

    /// Members of a workspace with their name and email.
    pub async fn workspace_members(&self, workspace: &str) -> Result<Vec<WorkspaceMember>> {
        Self::json(self.req(
            Method::GET,
            &format!("/api/workspaces/{workspace}/members"),
            Some(workspace),
        ))
        .await
    }

    pub async fn agents(&self, workspace: &str) -> Result<Vec<Agent>> {
        Self::json(self.req(Method::GET, "/api/agents", Some(workspace))).await
    }

    /// Latest runs of an agent, newest first (`GET /api/agents/{id}/tasks?limit=`).
    pub async fn agent_tasks(
        &self,
        workspace: &str,
        agent_id: &str,
        limit: u32,
    ) -> Result<Vec<AgentTask>> {
        Self::json(self.req(
            Method::GET,
            &format!("/api/agents/{agent_id}/tasks?limit={limit}"),
            Some(workspace),
        ))
        .await
    }

    /// Transcript of a run (`GET /api/tasks/{id}/messages`), oldest first.
    pub async fn task_messages(&self, workspace: &str, task_id: &str) -> Result<Vec<TaskMessage>> {
        Self::json(self.req(
            Method::GET,
            &format!("/api/tasks/{task_id}/messages"),
            Some(workspace),
        ))
        .await
    }

    pub async fn create_agent(&self, workspace: &str, agent: &NewAgent) -> Result<Agent> {
        Self::json(
            self.req(Method::POST, "/api/agents", Some(workspace))
                .json(agent),
        )
        .await
    }

    /// `PUT /api/agents/{id}` with a partial JSON object (e.g. `{"runtime_id": "..."}`).
    pub async fn update_agent(&self, workspace: &str, id: &str, patch: &Value) -> Result<Agent> {
        Self::json(
            self.req(Method::PUT, &format!("/api/agents/{id}"), Some(workspace))
                .json(patch),
        )
        .await
    }

    /// Removes an agent: Multica "archives" agents (`POST /api/agents/{id}/archive`), which is
    /// what its own delete button does; the agent's history stays, it can no longer be assigned.
    pub async fn archive_agent(&self, workspace: &str, id: &str) -> Result<()> {
        Self::send(
            self.req(
                Method::POST,
                &format!("/api/agents/{id}/archive"),
                Some(workspace),
            )
            .header("content-type", "application/json")
            .body("{}"),
        )
        .await?;
        Ok(())
    }

    /// Asks the daemon to list the models of a runtime's CLI (`POST /api/runtimes/{id}/models`).
    /// `force` bypasses the server's catalog cache. The answer may still be pending: poll it with
    /// [`Client::model_list_request`].
    pub async fn list_runtime_models(
        &self,
        workspace: &str,
        runtime_id: &str,
        force: bool,
    ) -> Result<ModelListRequest> {
        let path = if force {
            format!("/api/runtimes/{runtime_id}/models?force=true")
        } else {
            format!("/api/runtimes/{runtime_id}/models")
        };
        Self::json(
            self.req(Method::POST, &path, Some(workspace))
                .header("content-type", "application/json")
                .body("{}"),
        )
        .await
    }

    /// Polls a pending model-list request (`GET /api/runtimes/{id}/models/{request_id}`).
    pub async fn model_list_request(
        &self,
        workspace: &str,
        runtime_id: &str,
        request_id: &str,
    ) -> Result<ModelListRequest> {
        Self::json(self.req(
            Method::GET,
            &format!("/api/runtimes/{runtime_id}/models/{request_id}"),
            Some(workspace),
        ))
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use wiremock::matchers::{body_json, header, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[test]
    fn route_of_hides_ids() {
        assert_eq!(route_of("/api/me"), "/api/me");
        assert_eq!(
            route_of("/api/agents/0b1c-2d/tasks"),
            "/api/agents/{id}/tasks"
        );
        assert_eq!(
            route_of("/api/runtimes/r1/models/req-1"),
            "/api/runtimes/{id}/models/{id}"
        );
        assert_eq!(route_of("/multica/api/config"), "/{id}/api/config");
        assert_eq!(route_of("/"), "/");
    }

    async fn setup() -> (MockServer, Client) {
        let server = MockServer::start().await;
        let client = Client::new(&format!("{}/", server.uri()), "mul_key");
        (server, client)
    }

    #[tokio::test]
    async fn me_sends_bearer_key() {
        let (server, client) = setup().await;
        Mock::given(method("GET"))
            .and(path("/api/me"))
            .and(header("authorization", "Bearer mul_key"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                json!({"id": "u1", "name": "Alice", "email": "a@example", "avatar_url": null}),
            ))
            .mount(&server)
            .await;
        let me = client.me().await.unwrap();
        assert_eq!(me.id, "u1");
        assert_eq!(me.email, "a@example");
    }

    #[tokio::test]
    async fn oauth_login_and_tokens() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/config"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(
                    json!({"server_version": "v0.17.0", "google_client_id": "multica"}),
                ),
            )
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/auth/google"))
            .and(body_json(
                json!({"code": "c0de", "redirect_uri": "https://fleet/cb"}),
            ))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"token": "jwt-1", "user": {"id": "u1"}})),
            )
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/auth/google"))
            .respond_with(
                ResponseTemplate::new(429).set_body_json(json!({"error": "too many requests"})),
            )
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/tokens"))
            .and(header("authorization", "Bearer jwt-1"))
            .and(body_json(json!({"name": "fleet"})))
            .respond_with(ResponseTemplate::new(201).set_body_json(
                json!({"id": "t1", "name": "fleet", "token": "mul_new", "expires_at": null}),
            ))
            .mount(&server)
            .await;
        Mock::given(method("DELETE"))
            .and(path("/api/tokens/t0"))
            .and(header("authorization", "Bearer mul_new"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;
        let http = http_client(CONNECT_TIMEOUT, REQUEST_TIMEOUT);
        assert_eq!(
            login_client_id(&http, &server.uri()).await.unwrap(),
            Some("multica".into())
        );
        let jwt = oauth_login(&http, &server.uri(), "c0de", "https://fleet/cb")
            .await
            .unwrap();
        assert_eq!(jwt, "jwt-1");
        let e = oauth_login(&http, &server.uri(), "other", "https://fleet/cb")
            .await
            .unwrap_err();
        assert_eq!(e.status(), Some(StatusCode::TOO_MANY_REQUESTS));
        let t = Client::with_http(http.clone(), &server.uri(), jwt)
            .create_token("fleet")
            .await
            .unwrap();
        assert_eq!((t.id.as_str(), t.token.as_str()), ("t1", "mul_new"));
        assert!(!format!("{t:?}").contains("mul_new"));
        Client::with_http(http, &server.uri(), t.token)
            .revoke_token("t0")
            .await
            .unwrap();
    }

    #[test]
    fn versions() {
        assert!(version_older("v0.14.3", "0.15.0"));
        assert!(!version_older("v0.15.0", "0.15.0"));
        assert!(!version_older("0.15.1-rc1", "0.15.0"));
        assert!(!version_older("1.0.0", "0.15.0"));
        assert!(!version_older("0.15", "0.15.0"));
        assert!(version_older("0.14", "0.14.1"));
    }

    #[tokio::test]
    async fn server_version_check() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/config"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"server_version": "v0.14.3"})),
            )
            .mount(&server)
            .await;
        let http = http_client(CONNECT_TIMEOUT, REQUEST_TIMEOUT);
        let msg = check_server_version(&http, &server.uri()).await.unwrap();
        assert!(msg.contains("v0.14.3, older than 0.15.0"), "{msg}");
        let down = check_server_version(&http, "http://127.0.0.1:9")
            .await
            .unwrap();
        assert!(down.contains("version check failed"), "{down}");
    }

    #[tokio::test]
    async fn slow_server_times_out() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/me"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"id": "u1"}))
                    .set_delay(Duration::from_secs(5)),
            )
            .mount(&server)
            .await;
        let http = http_client(Duration::from_millis(200), Duration::from_millis(200));
        let client = Client::with_http(http, &server.uri(), "mul_key");
        let start = std::time::Instant::now();
        let e = client.me().await.unwrap_err();
        assert!(start.elapsed() < Duration::from_secs(2));
        assert!(e.is_unreachable());
        assert!(e.reason().contains("timed out"), "{}", e.reason());
    }

    #[tokio::test]
    async fn refused_connection_is_unreachable_with_a_reason() {
        let client = Client::new("http://127.0.0.1:9", "mul_key");
        let e = client.me().await.unwrap_err();
        assert!(e.is_unreachable());
        assert!(
            e.reason().starts_with("could not connect"),
            "{}",
            e.reason()
        );
    }

    #[tokio::test]
    async fn unauthorized_carries_server_message() {
        let (server, client) = setup().await;
        Mock::given(path("/api/me"))
            .respond_with(
                ResponseTemplate::new(401).set_body_json(json!({"error": "user not found"})),
            )
            .mount(&server)
            .await;
        let e = client.me().await.unwrap_err();
        assert!(e.is_unauthorized());
        assert!(e.to_string().contains("user not found"), "{e}");
    }

    #[tokio::test]
    async fn runtimes_are_workspace_scoped() {
        let (server, client) = setup().await;
        Mock::given(method("GET"))
            .and(path("/api/runtimes"))
            .and(query_param("owner", "me"))
            .and(header("x-workspace-id", "ws1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
                "id": "r1", "workspace_id": "ws1", "daemon_id": "d1", "name": "alice · web",
                "custom_name": null, "runtime_mode": "local", "provider": "claude", "status": "online",
                "owner_id": "u1", "visibility": "private", "shared_with": [], "max_concurrent_tasks": 4,
                "created_at": "x", "updated_at": "x"
            }])))
            .mount(&server)
            .await;
        let rts = client.my_runtimes("ws1").await.unwrap();
        assert_eq!(rts[0].provider, "claude");
        assert_eq!(rts[0].daemon_id.as_deref(), Some("d1"));
    }

    #[tokio::test]
    async fn lists_members_and_reads_agent_permission() {
        let (server, client) = setup().await;
        Mock::given(method("GET"))
            .and(path("/api/workspaces/ws1/members"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
                "id": "m1", "workspace_id": "ws1", "user_id": "u2", "role": "member",
                "created_at": "x", "name": "Bob", "email": "bob@x.io", "avatar_url": null
            }])))
            .mount(&server)
            .await;
        let m = client.workspace_members("ws1").await.unwrap();
        assert_eq!(
            (m[0].user_id.as_str(), m[0].email.as_str()),
            ("u2", "bob@x.io")
        );
        let a: Agent = serde_json::from_value(json!({
            "id": "a1", "workspace_id": "ws1", "name": "n", "owner_id": "u1",
            "permission_mode": "public_to",
            "invocation_targets": [
                {"target_type": "member", "target_id": "u3"},
                {"target_type": "member", "target_id": "u2"}
            ]
        }))
        .unwrap();
        assert_eq!((a.owner_id(), a.permission_mode()), ("u1", "public_to"));
        assert_eq!(a.member_targets(), ["u2", "u3"]);
        assert!(!a.has_other_targets());
        assert_eq!(
            member_permission(&[]),
            json!({"permission_mode": "private"})
        );
        assert_eq!(
            member_permission(&["u2".into()])["invocation_targets"][0]["target_id"],
            "u2"
        );
    }

    #[tokio::test]
    async fn update_runtime_sends_only_set_fields() {
        let (server, client) = setup().await;
        Mock::given(method("PATCH"))
            .and(path("/api/runtimes/r1"))
            .and(body_json(json!({"visibility": "private", "shared_with": ["u2"]})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "r1", "workspace_id": "ws1", "name": "n", "visibility": "private", "shared_with": ["u2"]
            })))
            .mount(&server)
            .await;
        let upd = RuntimeUpdate {
            visibility: Some("private".into()),
            shared_with: Some(vec!["u2".into()]),
            ..Default::default()
        };
        let rt = client.update_runtime("ws1", "r1", &upd).await.unwrap();
        assert_eq!(rt.shared_with, ["u2"]);
    }

    #[tokio::test]
    async fn archive_agent_posts_to_archive() {
        let (server, client) = setup().await;
        Mock::given(method("POST"))
            .and(path("/api/agents/a1/archive"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(&server)
            .await;
        client.archive_agent("ws1", "a1").await.unwrap();
    }

    #[tokio::test]
    async fn delete_runtime_conflict_is_an_error() {
        let (server, client) = setup().await;
        Mock::given(method("DELETE"))
            .and(path("/api/runtimes/r1"))
            .respond_with(
                ResponseTemplate::new(409).set_body_json(json!({"error": "agents bound"})),
            )
            .mount(&server)
            .await;
        let e = client.delete_runtime("ws1", "r1").await.unwrap_err();
        assert_eq!(e.status(), Some(StatusCode::CONFLICT));
    }

    #[tokio::test]
    async fn tasks_and_messages() {
        let (server, client) = setup().await;
        Mock::given(method("GET"))
            .and(path("/api/agents/a1/tasks"))
            .and(wiremock::matchers::query_param("limit", "5"))
            .and(header("X-Workspace-ID", "ws1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([
                {"id": "t2", "agent_id": "a1", "status": "running", "issue_identifier": "HOME-22",
                 "issue_title": "Features", "started_at": "2026-12-14T18:00:00Z", "result": null,
                 "error": null, "created_at": "2026-12-14T17:59:00Z"},
                {"id": "t1", "status": "completed", "created_at": "2026-12-14T10:00:00Z"}
            ])))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/tasks/t2/messages"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([
                {"task_id": "t2", "seq": 1, "type": "text", "content": "Reading the issue"},
                {"task_id": "t2", "seq": 2, "type": "tool_use", "tool": "Bash",
                 "input": {"command": "cargo test"}}
            ])))
            .mount(&server)
            .await;
        let tasks = client.agent_tasks("ws1", "a1", 5).await.unwrap();
        assert!(tasks[0].is_active() && !tasks[1].is_active());
        assert_eq!(tasks[0].issue_identifier, "HOME-22");
        let msgs = client.task_messages("ws1", "t2").await.unwrap();
        assert_eq!(msgs[1].kind, "tool_use");
        assert_eq!(
            msgs[1].input.as_ref().unwrap()["command"],
            json!("cargo test")
        );
    }

    #[tokio::test]
    async fn agents() {
        let (server, client) = setup().await;
        Mock::given(method("GET"))
            .and(path("/api/agents"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
                "id": "a1", "workspace_id": "ws1", "name": "coder", "runtime_id": "r1",
                "model": "opus", "runtime_bound": true
            }])))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/agents"))
            .and(body_json(json!({"name": "new", "runtime_id": "r1"})))
            .respond_with(ResponseTemplate::new(201).set_body_json(
                json!({"id": "a2", "workspace_id": "ws1", "name": "new", "runtime_id": "r1"}),
            ))
            .mount(&server)
            .await;
        let agents = client.agents("ws1").await.unwrap();
        assert_eq!(agents[0].runtime_id, "r1");
        assert_eq!(agents[0].extra["runtime_bound"], json!(true));
        let new = NewAgent {
            name: "new".into(),
            runtime_id: "r1".into(),
            ..Default::default()
        };
        assert_eq!(client.create_agent("ws1", &new).await.unwrap().id, "a2");
    }

    #[tokio::test]
    async fn runtime_model_discovery() {
        let (server, client) = setup().await;
        // first answer: pending (the daemon has not run the CLI yet)
        Mock::given(method("POST"))
            .and(path("/api/runtimes/r1/models"))
            .and(header("x-workspace-id", "ws1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "req-1", "runtime_id": "r1", "status": "pending",
                "models": [], "supported": true
            })))
            .mount(&server)
            .await;
        // the poll answers with the discovered catalog
        Mock::given(method("GET"))
            .and(path("/api/runtimes/r1/models/req-1"))
            .and(header("x-workspace-id", "ws1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "req-1", "runtime_id": "r1", "status": "completed",
                "supported": true,
                "models": [
                    {"id": "claude-opus-5-5", "label": "Claude Opus 5.5", "default": true},
                    {"id": "claude-sonnet-5-5", "label": "Claude Sonnet 5.5"}
                ]
            })))
            .mount(&server)
            .await;
        let req = client
            .list_runtime_models("ws1", "r1", false)
            .await
            .unwrap();
        assert_eq!(req.status, "pending");
        assert!(req.supported);
        let done = client
            .model_list_request("ws1", "r1", &req.id)
            .await
            .unwrap();
        assert_eq!(done.status, "completed");
        assert_eq!(done.models.len(), 2);
        assert_eq!(done.models[0].id, "claude-opus-5-5");
        assert!(done.models[0].default);
        // force=true uses the forced path and surfaces API errors
        Mock::given(method("POST"))
            .and(path("/api/runtimes/r9/models"))
            .and(query_param("force", "true"))
            .respond_with(
                ResponseTemplate::new(503).set_body_json(json!({"error": "runtime is offline"})),
            )
            .mount(&server)
            .await;
        let e = client
            .list_runtime_models("ws1", "r9", true)
            .await
            .unwrap_err();
        assert_eq!(e.status(), Some(StatusCode::SERVICE_UNAVAILABLE));
        assert!(e.reason().contains("runtime is offline"));
    }
}
