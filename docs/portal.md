# Portal

OIDC login, then everything a user needs for their machines. Server-rendered with askama + htmx;
the browser never talks to Kubernetes, and no page needs inline JavaScript or styles (CSP
`default-src 'self'`).

## Pages

| Page | Path | Who | What |
|---|---|---|---|
| Machines | `/` | user | list with live phase (SSE), create/edit (one name field — also the runtime name in Multica — + machine profile; with restore on create also "Restore home from": `self`, `none` or another machine, see `operations.md` → Restore), pause/resume, restart (running machines only: writes a new `Machine.spec.restartRequest`; the controller drains the daemon and replaces the pod right away, without waiting for idle), delete, kept volumes; the header and the sidebar Machines menu show used vs. allowed machines (`used / max`) |
| Machine detail | `/machines/{name}` | user | header with actions, then tabs: Overview (usage charts — CPU, memory, processes, network in — polled every 5 s, key-value summary + "Running now" with each task's context window), Workspaces (workspace/task data on the machine with sizes and deletion; scanned when the tab is first opened), Storage & files (disk meters, Docker prune / Nix GC, file upload), Logs (tail of the machine pod's container log — entrypoint, fleet-agent and the Multica daemon — with Refresh, Copy log (copies the shown tail to the clipboard) and Download log; loaded when the tab is first opened; the tail shows the last `FLEET_PORTAL_MACHINE_LOG_LINES` lines, default 500 / chart `portal.machineLogLines`, while Download log returns the full current pod log); forms return to the tab they were sent from; "Open shell" is a button in the header next to Edit/Pause/Restart/Delete (only if shells are enabled for the user; CLI logins are on Subscriptions) |
| Terminal | `/machines/{name}/terminal` | user (shell: per account/admin setting; login: allow-list, opened from Subscriptions) | xterm.js over a WebSocket proxied to `fleet-agent`; a machine whose pod is not running (not `Online`, `UpdatePending` or `Draining`) gets a large error with its state and a link back instead of the terminal (HTTP 409, the WebSocket is refused with 409 too) |
| Agents | `/agents` | user | list of agents with what each is doing right now; clicking an agent name opens its detail page; changing the workspace dropdown reloads the page for that workspace immediately (no separate switch button); create/edit in a dialog (new agents in two steps: machine, CLI and subscription of that CLI or a shared Pi/Oh My Pi provider first, then name, model, thresholds, instructions and profiles; in edit, CLI, machine and subscription are fixed and shown read-only; switching the CLI clears the previous CLI's model options before the new list loads; agent profiles with a live notice of overridden variables (subscription, then shared provider, then the profiles in their order; the first one wins, nothing is refused), a dedicated "Direct handoff threshold" numeric input in tokens — empty = installation default; stored as `handoffDirectMaxTokens` in the agents map and passed per task as `HANDOFF_DIRECT_MAX_TOKENS`, not as a generic env-profile variable —, a dedicated "Auto-compact threshold" input — `80%` of the context window or a token count, empty = the CLI's default; auto compact itself is always on (no switch to turn it off); stored as `autoCompactThreshold` and translated per CLI at task start, see `architecture.md`); a "Shared with" select: private (default) or one user group — own `user-<name>` groups and the `SharedUserGroup`s the user's OIDC groups allow, stored as `group` in the agents map and applied in Multica by the account controller (members may invoke the agent; switching back to private resets the agent's Multica permission at once; a group that is no longer available is kept until changed and shown as 👥 …?, the agent is private meanwhile); the list shows 👥 <group>; the agent's Multica description is generated and points back to its page here |
| Agent detail | `/agents/{id}` | user | header with what the agent is doing, then tabs: Overview (CLI, machine, model, thinking/effort, subscription, shared provider, agent profiles, thresholds, shared with), Activity (live read-only stream of the current run with its context window meter), Environment variables (all effective variables from the shared provider, subscription and profiles in application order — subscription values, secret-profile values and the shared-provider key (`FLEET_PI_<NAME>_KEY`, listed when the provider has an `apiKeySecretRef`) are masked, each with a Reveal button — `POST /agents/{id}/env-reveal`, audited as `agent.env.reveal`; secret-profile variables and the shared-provider key are read from their Secrets in the system namespace, so Reveal shows the value the task gets), MCP servers (effective servers with their source profile and unresolved placeholders) and Skills (effective skill sets with their skills). No edits; settings live on the Agents page |
| Usage | `/usage` | user | used percent and reset of the 5-hour / week (OpenCode Go also month) windows: each subscription once (asked by the portal itself, no machine needed), then the machines' own CLI logins (see below); loaded with a spinner |
| Machine profiles | `/profiles` | user | read-only list of the admin-managed `MachineProfile`s, including egress preset names (or "allow all"), validity, "your machines" on each profile with their Multica runtimes (provider + online/offline) |
| Env sets | `/env-sets` | user | own named sets of environment variables (name, description, variables with values shown and editable: "List" tab with key/value rows or "Text" tab with one `KEY=value` box; stored as `user-envsets.map` in the profiles Secret, picked in agent profiles as `user-<name>`, with the profiles using each) and a read-only table of the admins' `SharedEnvSet`s (plain values on hover, `secretVars` by name with 🔒; users see those available to them, admins all with their status); deleting a set removes it from the profiles that pick it; audit `env-set.save` / `env-set.delete` (variable names only) |
| MCP servers | `/mcp` | user | own streamable-HTTP MCP servers (URL, headers) and a read-only table of the admin-configured ones (users see those available to them, admins all) |
| User groups | `/groups` | user | own groups of Multica users by email (name, description, members; stored as `user-groups.map` in the profiles Secret, offered to agents as `user-<name>`, only visible to the owner; audit `user-group.save` / `user-group.delete`) and a read-only table of the admins' `SharedUserGroup`s (users see those their OIDC groups allow, admins all with invalid ones marked); deleting a group makes its agents private |
| Agent profiles | `/agent-profiles` | user | named picks of env sets, MCP servers visible to the user's groups and skill sets (own and allowed shared ones, picked in the profile dialog). A profile has no variables of its own (HOME-128): the dialog lists the env sets (own `user-<name>` from `/env-sets`, then the allowed `SharedEnvSet`s) as checkboxes with a priority number each (1 = highest; works without JavaScript; stored as the ordered `envSets`, a variable set by two of them takes the higher one's value). The list shows a profile's env sets in order, the number of variables they give it, MCP servers, skill sets, ones no longer available (env sets "gone?", skipped) and the `${VAR}`s its MCP servers need that its env sets do not set; agents pick own profiles as `user-<name>`. A second card lists the admins' `SharedAgentProfile`s for the user's groups read-only (the env sets they pick; admins see all, with groups and invalid/unavailable ones marked) |
| Skills | `/skills` | user | two tabs: "Your skill sets" (folders) with skills (markdown files) in a tree next to the navigation; split-pane editor (CodeMirror 6 source, rendered preview, Ctrl/Cmd+S saves); upload a markdown file, a folder (a folder of `.md` files, or `<name>/SKILL.md`) or a skill set ZIP (stored or deflated; "New set from ZIP" creates the set from its top-level folder or file name); download a skill set as a ZIP file (button in the set row); "Shared skill sets" is the read-only view of the `SharedSkillset`s visible to the user's groups (download ZIP too; Git-backed sets show a git badge, source/commit and sync status); agent profiles pick both kinds of sets |
| Subscriptions | `/subscriptions` | user | CLI logins: one subscription = one CLI (harness) + one credential (a token, an API key or the CLI's login file, see below); the same name can be used once per CLI (`claude-code/max`, `codex/max`), only a duplicate of the same CLI is refused; "Open login terminal" runs a CLI's login command on a running machine |
| Account | `/account` | user | without a linked Multica user: only the onboarding dialog (no navigation; says where in Multica to create a key; "Connect with SSO" when the provider has `multicaLogin`, see below); linked: account facts and "Replace Multica key" (and "Renew key via SSO"); **Task data cleanup** card: how long machines keep completed task directories, build artifacts and idle chat checkouts (`Account.spec.retention.taskDirs`, merge patch, `POST /account/retention`, audit `account.retention`) — empty = installation value, only shorter values than the installation's `FLEET_RETENTION_TASK_DIRS_*` are accepted, the effective (lower) value is shown |
| Audit log | `/audit` | admin | the whole audit log with filters (action, who) |
| Admin | `/admin` | admin | all accounts (limits, shell, block/unblock; Block always force-stops), all machines (pause/delete; resume refused while the account is blocked; with `backup.restore.inPlaceObjects` also *Restore home…* (opens a dialog for the restore settings: as-of time and source) / *Cancel restore*, see `operations.md` → Restore in place), machine profiles, machine images with per-image and all-image prefetch (see `operations.md`); each table is a tab (Accounts, Machines, Machine profiles, Machine images, MCP servers, Capacity), MCP servers (read-only, with an example), capacity per node |

Cards with a table or list show only their title; the description sits behind a small ⓘ next to
the title (`<details class="info">`, opens a popover, works without JavaScript; `portal.js` closes it
on a click outside or Escape). The Skills page fills exactly the viewport height on wide screens
(the explorer and editor scroll inside).

## Identity and permissions

Login is OIDC (discovery, authorization code + PKCE S256 + nonce, RS256/ES256, claims from the
verified ID token only). The provider configuration (`portal.providers` in the chart →
`FLEET_PORTAL_OIDC_PROVIDERS_FILE`) maps claims and decides who may log in (`access`) and who is an
admin (`admins`). An empty `access` means everyone the provider authenticates.

The first step after login is linking a Multica key (`GET /api/me`). Until then every page leads to
`/account`, which shows only the key dialog — no navigation — and says where in Multica to create a
personal access key. The `Account` is keyed by
`(issuer, subject)`; the key Secret lives in the system namespace (`FLEET_SYSTEM_NAMESPACE`, the chart release
namespace; default `fleet-system`) and the controller copies it into the account namespace. If `FLEET_PORTAL_REQUIRE_EMAIL_MATCH` is on, the Multica email must match the
OIDC email.

### Connect with SSO (optional)

When Multica logs in through the same OIDC/OAuth2 provider as the portal (e.g. self-hosted
Multica images with Kanidm), a
provider can set `multicaLogin` and the portal creates the user's key itself instead of the user
pasting one. Without `multicaLogin` (or with `enabled: false`) nothing changes.

1. "Connect with SSO" (`GET /account/sso`, a link like the login buttons: the CSP's
   `form-action 'self'` would block a form's redirect to the provider) sends the browser to the provider's authorization
   endpoint with **Multica's** OAuth client (`response_type=code`, `state` in a private cookie
   bound to the login). The user is already signed in there, so this is normally only a redirect.
2. The provider returns to `<portal.url>/account/sso/callback`. The portal hands the code to
   Multica's own OAuth login (`POST /auth/google {code, redirect_uri}`); Multica exchanges it with
   its client secret (the portal never sees it) and answers with a session token of the Multica
   user (creating the user if needed — Multica's signup rules apply).
3. With that token: `GET /api/me` and the same checks as a pasted key, plus the email match
   **always** (regardless of `FLEET_PORTAL_REQUIRE_EMAIL_MATCH`); then `POST /api/tokens` creates a
   full-scope personal access key **without expiry**, named `<app name> (<portal host>)`. The
   session token is used only for these calls and never stored.
4. The key is stored like a pasted one; its Multica id goes into the key Secret's annotation
   `fleet.multica-community.github.io/multica-token-id`. That key is never shown to anyone, so
   when the key is replaced later (SSO renewal or a pasted key) the portal revokes it
   (`DELETE /api/tokens/<id>` with the new key; a failure is only logged). Audit: `account.create` /
   `account.key.replace` with detail `sso`.

The onboarding dialog shows the button above the paste form; the account page offers
"Renew key via SSO" next to "Replace Multica key". With `autoStart: true` the onboarding page
starts the flow by itself, once per browser session (cookie `fleet-sso-auto`), so a failing login
falls back to the page with the error, the button and the paste form.

```yaml
portal:
  providers:
    - id: kanidm
      # … issuer, clientID, … of the portal's own client
      multicaLogin:
        enabled: true          # default when the block is present
        authorizeUrl: ""       # empty = this provider's discovery authorization_endpoint
        clientID: ""           # Multica's OAuth client; empty = google_client_id of GET /api/config
        scopes: [openid, email, profile]
        autoStart: false
```

Provider setup: add `<portal.url>/account/sso/callback` as a second redirect URL to **Multica's**
OAuth client (Kanidm: `kanidm system oauth2 add-redirect-url <multica client>
https://fleet.example/account/sso/callback`); PKCE stays off for that client, as Multica's own
login needs. Only one provider is supported per Multica: with multica-selfhosted's second provider
(`OAUTH_ALT_HOST`), the portal's callback host is not the ALT host, so Multica uses its primary
provider — `multicaLogin` belongs on the portal provider that is the same IdP.

Rate limit: Multica allows `RATE_LIMIT_AUTH` (default 5) logins per minute **per client IP** on
`/auth/google`. All SSO links come from the portal pod, so they share that budget across users;
the portal reports a 429 as "too many logins, try again in a minute". Raise `RATE_LIMIT_AUTH` on
the Multica backend for larger rollouts (without `RATE_LIMIT_TRUSTED_PROXIES` covering the portal,
it cannot be keyed per user).

The portal acts with the user's own key against Multica, and only touches runtimes that appear in
`Machine.status.runtimes` of that account's machines — checked server-side before every write.

### Blocking an account (incident)

Admins can block an account from **Admin → Accounts** by pressing **Block**; there is no reason
field and no force-stop checkbox. Blocking sets `Account.spec.blocked` and
`Account.spec.forceStop: true` (leaving `blockedReason` unset, or preserving an existing one set
through the CRD/API), and marks every non-paused `Machine` of the account `spec.paused: true` so
they stay stopped after unblock. The controller treats a blocked account as paused for all its
machines: `forceStop` skips the graceful drain, scales to 0 (volumes stay) and deletes the pod with
grace period 0. New machines do not start. While blocked, the portal refuses every authenticated route
(including the terminal and form posts) and clears the session cookie, and new logins are denied
with `login.blocked`. Admin actions stay available to other admins: **Unblock** clears the block
and reason, and machines remain paused for an explicit resume (resume is refused while blocked).
An admin cannot block their own account; another admin must do it. Blocking fleet access does not
disable the user in the Multica server or revoke their Multica key — do that upstream in Multica if
the incident requires it. See `operations.md` for the runbook.

## Agent profiles and MCP servers

An agent profile is one entry `<name>.json` = `{description, vars, mcpServers, skillsets}` in the
account's Secret `envp-<account>` (system namespace, `FLEET_SYSTEM_NAMESPACE`); the controller copies it to `env-profiles` in
`fleet-<account>` as `user-<name>.json`, where every machine mounts it. Agents (the agents map) name
own profiles `user-<name>`, like own MCP servers and skill sets.

**Shared agent profiles.** The admins' `SharedAgentProfile` resources in `fleet-system`
(`kubectl -n fleet-system get sharedagentprofiles`) are offered to the OIDC groups they list (empty =
everyone) under their plain name (they cannot start with `user-`). The controller writes each allowed,
valid one into `env-profiles` as `<name>.json`, with its `envSets` expanded into variables (the
`SharedEnvSet`s' `secretVars` read from Secrets in `fleet-system`; a missing Secret/key leaves the
variable unset) and its `mcpServers`/`skillsets` resolved with the same groups. The Agent profiles
page lists them with the env sets they pick. The Agents dialog lists them next to the own profiles
(marked "shared", only value fingerprints for the collision check); the agent detail page shows
their plain variables and hides the `secretVars` values. Users' own profiles get their variables
the same way, from the env sets they pick (HOME-128): the variables a profile stores itself are
ignored. A profile the user's groups no longer allow is quietly skipped: it is no
longer written for the machine and is marked missing ("gone?") on the agent. `mcpServers` only holds *names*: the controller
resolves them against the `McpServer` resources in `fleet-system` and the account owner's OIDC groups
(`Account.spec.owner.groups`, refreshed at every login) and writes the full MCP configuration into
the copy. A server the user may not see, or an invalid one, is dropped there. Users cannot write MCP
configuration for the admin servers — the profile dialog lists the servers they may use, with the `${VAR}`
placeholders a profile has to provide. `skillsets` also holds *names* of the account's skill sets
(named `user-<name>`) and of the `SharedSkillset`s allowed to the user's OIDC groups (plain names;
admin names cannot start with `user-`); the profile dialog lists both with
checkboxes and refuses sets outside the groups (a saved set that is no longer allowed is skipped).

Users can add their own streamable-HTTP servers (URL + optional headers, no stdio) on the **MCP servers**
page (`/mcp`, which also lists the admin `McpServer`s read-only). They live in key `user-mcp.map` of the
same Secret (`{"<name>": {"url", "headers"}}`) and are picked in profiles as `user-<name>`; names starting
with `user-` are only ever resolved from that map, so they cannot collide with admin servers. The
controller resolves them like the others and does not hand the map to the machine.

Which agent uses which subscription, shared provider and profiles is stored by the portal in the
**agents map**: key `agents.map` of the same Secret, `{"<Multica agent id>": {"subscription": "claude_max",
"shared": "gateway", "profiles": ["a", "b"]}}` (subscription is the subscription id `<cli>_<name>`;
subscription and shared are mutually exclusive and `shared` is omitted when unused; an agent with
no settings keeps an explicit `{"subscription": "", "profiles": []}` entry, deleting it removes the entry), copied
unchanged by the controller and mounted next to the
profiles. Nothing is written into the agent's custom env. Per task, the machine-side shim looks up the
task's `MULTICA_AGENT_ID` (set by the Multica daemon for every task) in the map and applies
`shared_<provider>`, then `sub_<cli>_<name>`, then the profiles, in order. The machine reads
the mounted Secret, so a change reaches running machines within about a minute without a restart. A task
of a newly created agent whose entry has not reached the machine yet waits for it (at most 90 s,
see `architecture.md` → Agent profiles and the sandbox), so a new agent can be used right away. When the subscription, shared provider or profiles of an agent set one variable to different values,
the first of them wins (HOME-128); nothing is refused. The dialog shows such overrides live in the browser from per-variable fingerprints (HMAC of name+value with a per-session key — values never
reach the browser), and the agent detail page's Environment tab lists every source of a variable,
the profile's as `profile <name> › <env set>`, the losing ones marked `(overridden)`.

Variables are ordinary environment variables: the edit dialog shows their values. The editor has two
tabs, only one is shown: "List" (one row per variable: name, value, remove) and "Text" (a single box
with one `KEY=value` per line, `#` comments allowed there); without JavaScript only the text box is
shown. The web UI shows
no example credentials or example manifests (those are in `operations.md`).

## Skills

The **Shared skill sets** tab of `/skills` lists the admins' `SharedSkillset` resources in
`fleet-system` (`kubectl -n fleet-system get sharedskillsets`): name, description, groups and skills
are read-only (admins also see invalid/unavailable ones); users only see valid sets their OIDC groups
allow. A Git-backed set also shows where it comes from (`spec.source.git.url`), its resolved
commit/sync status and, for admins, sync errors; a set is available only after its first successful
sync (transient sync failures keep serving the last good content). The controller copies the allowed sets into the account `env-profiles` key `shared-skillsets`;
`agent-env-profile` installs a picked shared set under its plain name exactly like
`$AGENT_SKILLS_DIR/<set>/<skill>.md`. Personal sets are picked as `user-<name>` and installed from
`$AGENT_SKILLS_DIR/<name>/<skill>.md` as `user-<name>-<skill>/SKILL.md`; plain names are always
shared sets and `user-<name>` is always the account's own set.

Per account, skills live in a directory: `<FLEET_PORTAL_SKILLS_DIR>/<account>/<set>/<skill>.md` (chart: a
PVC at `/var/lib/multica-fleet/skills`, `portal.skills`). Names: letters, digits, `_ - .`, 64 characters
for skills and shared sets; personal set names are at most 59 characters so their `user-<name>` form
fits in 64 (`SharedSkillset` names cannot start with `user-`). Limits: 256 KiB per skill, 100 sets,
200 skills per set; `SharedSkillset` uses the same name and size limits. The editor is a vendored CodeMirror 6 +
`marked` + DOMPurify bundle (`static/skills-editor.js`, built from `static/skills-editor.src.js` with
esbuild); the Skills page alone allows inline styles in its CSP because CodeMirror injects them.
Skills can also be uploaded from the Skills page: a markdown file becomes a skill named after its file (or front matter `name:`), a folder becomes all its `.md` files (`<dir>/SKILL.md` becomes `<dir>`). A ZIP file is unpacked the same way (its `.md` entries; STORED or DEFLATE, 256 KiB per skill, 8 MiB unpacked per upload) and can be uploaded into an existing set or, with "New set from ZIP", creates a set named after the ZIP's single top-level folder (or the file name). Limits are the same as in the editor (256 KiB per skill, 200 skills per set, 8 MiB per upload). Each skill set can be downloaded as a ZIP file (`/skills/sets/{set}/download`, button in the set row): stored uncompressed, entries `<set>/<skill>.md`.

Skill sets (personal or shared) are picked on **agent profiles** (`skillsets` in the profile entry,
edited in the profile dialog), not on the agent itself. An agent gets the union of the sets of its
profiles, deduplicated so two profiles naming the same set install its skills only once. On the machine, `agent-env-profile` (`fleet-agent env-profile`) copies them at task start
from `$AGENT_SKILLS_DIR` (default `/etc/multica-agent-runtime/skills`, same layout without the
account level; mount the account's directory there) into the CLI's project skills directory in the
task's workdir as `<set>-<skill>/SKILL.md` (a personal `user-<name>` set installs as
`user-<name>-<skill>/SKILL.md`): claude `.claude/skills`, codex `.agents/skills`,
pi `.pi/skills`, omp `.omp/skills`.

## Subscriptions

A subscription is the login of one agent CLI: a name, a type (the harness: Claude Code, Codex,
Pi, Oh My Pi — the Multica runtime `provider`; fixed once created) and **one credential**.
Its id is `<cli>_<name>`, so the same name can be created once for each CLI; creating the same name
again for the same CLI is refused.
The form shows one credential block for the picked CLI, no variable editor. Each CLI offers its
non-rotating credential first and its OAuth login file second:

| CLI | Preferred credential | Alternative |
|---|---|---|
| Claude Code | token from `claude setup-token` (whitespace from line wraps removed, `sk-ant-` checked), stored as `CLAUDE_CODE_OAUTH_TOKEN` | — |
| Codex | `OPENAI_API_KEY` (billed per API use, not the ChatGPT plan) | login file `~/.codex/auth.json` |
| Pi | login file `~/.pi/agent/auth.json` | `OPENCODE_API_KEY` |
| Oh My Pi | login file `~/.omp/agent/auth.json` | `OPENCODE_API_KEY` |

A login file can be pasted, or taken from a running machine. A login-file option has one **Machine**
dropdown (defaults to the first machine; the subscription is tied to it and the login terminal runs
there), an **Open login terminal** button (the CLI's login command, e.g. `pi` → `/login`,
`codex login --device-auth`) and a checkbox "Take `~/<file>` from that machine", which
makes the portal read the current login file from that machine (`fleet-agent`
`GET /v1/login-file?cli=&sub=`, only these three paths; when the subscription already has a shared
file on the machine that file wins, otherwise the CLI's home file is used). It must be a non-empty
JSON object and is stored compact. Editing keeps the stored credential when the field is left
empty; values are never shown again.

The Claude Code token option has the same **Machine** dropdown and **Open login terminal** button
(no "take from machine" checkbox): it runs `claude setup-token` in the terminal and the token is
pasted into the token field (see the login-terminal flow below).

**One shared login file per subscription on its machine.** A login-file subscription is
tied to one machine (`machine` in its stored entry; filled from the machine it was taken from or
picked when pasted). The machine creates
`/data/fleet-subscriptions/<cli>_<name>/auth.json` from the portal's copy only if it is missing; after
that the machine's file is the current one and is never overwritten by the portal copy. At every
task start `agent-env-profile` (`fleet-agent env-profile`) links the agent's home (`~/.pi/agent/auth.json`,
`~/.omp/agent/auth.json`, or the task's `$CODEX_HOME/auth.json`) to that shared file, repointing it
when the agent's subscription changes, and the sandbox mounts only that subscription's directory
read-write. All agents of the subscription therefore read and refresh the same file: when one
refreshes its OAuth token, the others see the new token. Separate subscriptions stay completely
separate and an agent never sees another subscription's login. Without a shared ReadWriteMany
volume (the default storage is per-machine `ReadWriteOnce`), an OAuth login belongs to one machine:
the Agents page offers that subscription only to agents on that machine and the server refuses it
elsewhere. API keys and `claude setup-token` tokens do not rotate and can be shared across machines.

**Login expiry status.** `fleet-agent` scans the shared login files (`GET /v1/login-files`) and
reports when each was last modified (the CLI rewrites it on refresh) and whether its OAuth access
token has expired (`expires`/`expiresAt` fields, or the `exp` claim of a JWT access token such as
Codex's). The Subscriptions page and the Agents dialog show "login expired – log in again on
<machine>" instead of letting tasks fail silently. The portal's own stored copy only seeds a new
machine and becomes outdated after the first refresh; "take from machine" refreshes it, which
matters when a machine is recreated.

**GitHub Copilot (github.com and GHE.com enterprises).** Pi and Oh My Pi log in to GitHub Copilot
themselves; it is a Pi/Oh My Pi login-file subscription, no separate CLI. In the login terminal run
`/login` → GitHub Copilot; it asks for the GitHub Enterprise domain: blank for github.com (also
organisations of a GitHub Enterprise Cloud enterprise on github.com), the enterprise's domain for
GHE.com data residency (e.g. `acme.ghe.com`). It then runs GitHub's device flow (open the shown
URL, enter the code, authorise SSO for the organisation if it asks) and stores
`github-copilot: {type: oauth, refresh: <GitHub OAuth token>, access: <Copilot token>, expires,
enterpriseUrl, availableModelIds}`. GitHub Enterprise Server (self-hosted) has no Copilot login of
its own and is not supported. Token refresh is automatic: the Copilot token lives ~30 minutes and
the CLI exchanges the GitHub token (`https://api.<domain>/copilot_internal/v2/token`) for a new one
whenever it has run out; the GitHub token does not rotate, so copies on several machines do not log
each other out. The login only ends when the GitHub token is revoked or the Copilot seat is
removed. The login expiry status therefore ignores the Copilot token's `expires` when a GitHub
token is present (an idle Copilot login is not "expired"). With such a subscription picked, the
Agents dialog lists only the models the Copilot plan or enterprise policy enables
(`availableModelIds`, as `github-copilot/<model>`), read from the machine's shared login file (Pi
updates the list on every token refresh), else from the portal's stored copy, plus the models of
other logins in the same file. A login file without `availableModelIds` keeps what the CLI
reported. The Usage page shows the seat's monthly quota (see below). A machine whose profile restricts egress must allow `github.com`/`api.github.com` (or `<domain>`/`api.<domain>`) and the
Copilot API hosts (`*.githubcopilot.com`, `copilot-api.<domain>`).

On the machine, `agent-env-profile` (`fleet-agent env-profile`) removes the login-file variable from the CLI's environment.
When a task has a `CLAUDE_CODE_OAUTH_TOKEN` from its subscription or profiles, `agent-sandbox`
also hides any saved `.credentials.json` (runner or per-agent) inside the sandbox, so a stale or
expired `/login` file cannot shadow the valid token.
`fleet-agent` (`fleet-agent sync-profiles` at start, then every 5 s) seeds missing shared files from the mounted profiles Secret and also writes
the generated Pi/OMP model catalog (see below). A login-file subscription with a machine that is
different from the agent's is refused when saving an agent.

An agent uses at most one subscription, and only one of its own CLI: the Agents dialog lists only
those, and the server refuses another. Because the credential is an environment variable applied per
task (or a shared file linked per task), several subscriptions of one CLI run side by side on one
machine, each isolated to its agents. An agent without a subscription uses the CLI's own login on
the machine (e.g. `codex login` done in a login terminal, stored in that machine's home).

Storage: entries `sub_<cli>_<name>.json` = `{description, harness, vars, machine?}` in the same Secret as
the agent profiles (`envp-<account>`; profile names cannot contain `_`). Machines read them like
profiles, as the first entry of the agent's chain from the agents map (`sub_<cli>_<name>`, then its
profiles), and a subscription and a profile setting one variable differently are refused like two
profiles.

**Shared providers (no subscription).** The admins' `PiSharedProvider` resources in `fleet-system`
are listed read-only on the Subscriptions page (name, description, models, never keys). For a Pi or
Oh My Pi agent the Agents dialog's Subscription dropdown also offers the providers allowed to the
user's OIDC groups as `⚡ <displayName>`; picking one clears the personal subscription, requires a
model of that provider (the model dropdown lists the CRD's `models`, not the machine's discovered
list, which the daemon caches for 15 minutes; discovery only adds the thinking levels of models it
already knows) and stores `"shared": "<provider>"` in the agents map. The controller
generates a `shared_<provider>.json` profile in the account's profiles Secret (an
`apiKeySecretRef` key arrives as `FLEET_PI_<NAME>_KEY`), and the machine applies it to tasks of
agents that picked the provider; Pi/OMP model discovery probes get all allowed shared-provider keys
so the models can be offered, but they are filtered out of the dropdown unless that shared provider is picked. Likewise every CLI's model discovery probe goes through the env-profile shim and gets the credentials of the user's subscriptions of that CLI (by name; a later one that sets an already set variable is skipped; login files are not used, they are linked only into task homes; the controller keeps the subscription entry's `harness` and `machine`), so e.g. the OpenCode Go models (`opencode-go/…`) are offered and not only Zen's free ones; a Go subscription needs an `opencode-go/…` model — a free `opencode/…` model sends the Go key to Zen and fails with "provider authentication required". The server refuses shared providers for
other CLIs, providers outside the user's groups, missing models and mismatched model ids.

Login terminals are opened from the machine dropdown in the subscription credential block. The route
`/subscriptions/login?machine=&login=` opens the CLI's login command on a running machine
(`claude` runs `claude setup-token`). Clicking the link saves the dialog's draft (name, CLI,
credential option; never a secret) in the browser. When the token appears, the terminal page offers
**Copy token & go back** (copies it, hands it to the dialog through this browser's `localStorage` —
read once, ignored after 10 minutes, never sent to the portal — and opens
`/subscriptions?resume=1&login=<cli>`, which reopens the dialog with the token filled in) and **Copy
token**. **Back to the subscription** is always shown; without a saved draft the dialog reopens with
the CLI and credential option of that login.

## Agent activity

The agents list shows per agent whether it works, what issue it works on and its latest step.
The agent detail page's **Activity tab** (read-only) shows a console-style stream of the current
run — text, thinking, tool calls, tool results (up to a few thousand characters each), errors —
plus a header with state, task and status. It is a Server-Sent Events stream, `GET /agents/{id}/stream?ws=`
(only for agents on the user's own machines, same check as before): the portal polls Multica's
`GET /api/agents/{id}/tasks` and `GET /api/tasks/{id}/messages` every second and sends only messages
newer than the last `seq`. An agent can work on several tasks at once: the Activity tab has one
sub-tab per active or queued run (plus the newest finished one), each with its own header, context
meter and console. `runs` lists the runs shown; `step`, `head` (on state change) and `context`
carry the `task` they belong to; `problem` is for errors. The browser inserts everything with `textContent`, keeps the last 1000 lines
and has a "Follow" toggle; the console has a fixed maximum height (65 % of the window) and scrolls
inside its box, so long output never runs past the card; the stream opens while the Activity tab is visible and closes when you
leave it. Nothing can be written through it.

It shows what the daemon reports to Multica (structured messages), not the CLI's raw stdout; latency
is 1–2 s and a long tool call shows up when it finishes. `GET /agents/{id}/activity` remains the
non-streaming snapshot for API use. The machine page shows active tasks from `fleet-agent`'s
`GET /v1/tasks` (`crates/fleet-agent/src/tasks.rs`, from the newest sample of the stats sampler
below: no extra `/proc` pass per request).

### Context window usage

Every running task shows how full its CLI's context window is (HOME-56): `fleet-agent` reads the
newest model call's token usage from the CLI's own session store (Claude Code transcript, Codex
rollout, Pi / Oh My Pi session) and reports it in `GET /v1/tasks` as
`context` (`used`, `window`, `model`, `compactions`, `history`), see `crates/fleet-agent/src/context.rs`.
The window comes from the session (Codex), the CLI's model catalog (Pi
`models.json`, OMP `models.yml`) or a small table by model name. Claude Code tasks follow Claude
Code's own rules: 1M for models with a native 1M window (Fable, Mythos, Opus 4.7 and later, Sonnet 5
and later, Haiku 5.5 and later, and the `opus` / `sonnet` / `haiku` aliases), for `[1m]` models (from
`--model`, `ANTHROPIC_MODEL` or the transcript) and once more is used; 200k for older models
(Opus / Sonnet 4.6 without `[1m]`, Haiku 4.5, …) and for every model with
`CLAUDE_CODE_DISABLE_1M_CONTEXT`; `CLAUDE_CODE_MAX_CONTEXT_TOKENS` for model IDs Claude Code does
not recognize. Without a known window only the absolute value is shown. A
background loop records a point every `FLEET_AGENT_CONTEXT_SECONDS` (10 s) per task; the history
ends with the task and is lost on a fleet-agent restart.

The portal (`crates/portal/src/context.rs`, `_context.html`) shows it in three places:

- machine Overview, "Running now": `84k / 200k · 42 %`, a meter (warning from 70 %, critical from
  90 %), a sparkline of the run with the agent's direct-handoff threshold as a dashed line (its own
  `handoffDirectMaxTokens`, else `FLEET_HANDOFF_DIRECT_MAX_TOKENS`) and a note (threshold,
  compactions — drops by more than a third);
- Agents list: an inline meter for working agents (their machines' `/v1/tasks`, 3 s timeout, in
  parallel; an unreachable machine just shows no meter);
- Activity tab: the full meter above the stream, sent as a `context` SSE event every 5 s when
  it changed (`null` hides it); `portal.js` builds the markup from the JSON.

Session formats change with CLI updates; the parsers return nothing instead of failing, so a
changed format shows no meter rather than an error.

### Machine usage charts

The Overview tab starts with four tiles — CPU (busy %, CPUs, load), memory (used of total),
processes (cores and RSS of every process in the pod) and network in (rate, outgoing rate, total
received) — each with a sparkline of the recent history. `GET /machines/{name}/stats` renders them
(`machine_stats.rs`, inline SVG, no chart library) and the page polls it every 5 s.

The numbers come from `fleet-agent`'s `GET /v1/stats` (`crates/fleet-agent/src/stats.rs`): a
background task reads `/proc` every `FLEET_AGENT_STATS_SECONDS` (5) and keeps
`FLEET_AGENT_STATS_HISTORY` points (180 = 15 min; 0 disables sampling) in memory — the same
counters collected by `fleet-agent` in Rust so nothing extra runs on the machine. Inside a Kata VM, `/proc/stat` and `/proc/meminfo` describe the
machine's VM. The history is not persisted: after a pod restart the charts start empty and fill
up.

## Model picker for agents

`GET /api/agents` returns a free-text `model` field per agent, and the model ids differ per CLI
and per login. The agents page therefore asks the **CLI itself** which models it offers: it calls
Multica's model-discovery API (`POST /api/runtimes/{id}/models`, polling `GET …/models/{request}`
while the request is pending). Multica forwards the request to the machine's daemon on its next
heartbeat; the daemon runs the CLI's own discovery (Claude Code's `list_models`,
`pi --list-models`, Codex, …) and reports the catalog back. Nothing is hardcoded and no
configuration is needed; the server caches the catalog per runtime.

The model field is a dropdown that depends on the chosen CLI: the form's first field picks the
runtime (shown as `<cli> — <runtime> · <machine>`), and the dropdown lists exactly the models that
runtime's CLI reported, with "Default of the CLI" (empty model) first. Multica's model catalog carries
a per-model `thinking` catalog (`supported_levels` + `default_level`, `MUL-2339`); when the picked
model has one, the form shows an additional **Thinking / effort** dropdown with the CLI's own literal
levels (empty = follow the CLI default), persisted as the agent's `thinking_level` on create/update.
Models without a catalog hide that dropdown. When a shared provider is picked, only its models
(matching `provider` or `provider/id`; bare ids are prefixed) are listed, "Default of the CLI" is
omitted and a model is required; if discovery has none (or fails) the CRD's model catalog is used.
The discovery is a round trip
through the machine's daemon (up to a few seconds), so the agents page never waits for it: the
dropdown is fetched from `GET /agents/models?ws=…&runtime=…&current=…&thinking=…&shared=…&subscription=…`
when the dialog opens and again whenever the CLI or subscription is changed. An agent's current model stays selected while its own CLI is
picked, also when the CLI does not list it ("not offered by this CLI"), so saving never drops it
silently. A runtime that is offline, has no model selection (`supported: false`) or whose
discovery failed shows the reason under the dropdown (only "Default of the CLI" is offered).

The page itself only runs the cheap lookups, in parallel: key + workspaces, machines and profiles,
then runtimes and agents, then each agent's env and latest task.

## Usage page

The Usage page shows how much of each plan's limit windows is used and when it resets: Claude
**5 hours** and **week**, OpenCode Go **5 hours**, **week** and **month**, GitHub Copilot's monthly
quota (premium requests, or AI credits on token-billed plans), each as a meter with the
used percent and "resets in … (time)". Per-model weekly windows and token statistics are not
collected or shown.

- **Subscriptions first, independent of machines**: a subscription's plan limits depend
  only on its credential, so the portal asks the providers itself with the stored credential
  (`crates/portal/src/limits.rs`, cached 5 min per credential, last good answer kept when a request
  fails): Claude's OAuth usage endpoint for `CLAUDE_CODE_OAUTH_TOKEN` (and a Pi/Oh My Pi login
  file's valid `anthropic` OAuth access token — never refreshed), OpenCode Go's usage endpoint for
  `OPENCODE_API_KEY` and the `opencode-go` key of a login file, GitHub's
  `https://api.<domain>/copilot_internal/user` for the `github-copilot` login of a login file
  (`<domain>` = `github.com` or the login's enterprise; only `*.ghe.com` hosts are asked). Each credential key is shown once,
  also when no machine runs; subscriptions using the same key are bundled in one entry with their
  names listed (e.g. `pi-opencode-go`, `pi-go`). Only when the portal has no answer, a
  machine's report of the same subscription is used (`fleet-agent` labels profile tokens
  `agent profile sub_<cli>_<name>`).
  Endpoints: `FLEET_PORTAL_CLAUDE_LIMITS_URL`, `FLEET_PORTAL_OPENCODE_GO_URL`,
  `FLEET_PORTAL_COPILOT_USAGE_URL` (with `{domain}`; `off` disables).
- **Machines: only their own CLI logins.** `fleet-agent`'s `GET /v1/usage`
  (`crates/fleet-agent/src/usage.rs`) finds the logins on the machine — Claude's `.credentials.json`
  in `~/.claude` and the per-agent homes, the `opencode-go` key of Pi's / Oh My Pi's
  `auth.json` (and Oh My Pi's `agent.db`, read with `sqlite3`), the `github-copilot` login of the
  same `auth.json` files (not of `agent.db`), `CLAUDE_CODE_OAUTH_TOKEN` /
  `OPENCODE_API_KEY` in its environment and the agent profiles — and asks the providers with the
  same `plan-limits` crate as the portal (cached per credential for
  `FLEET_AGENT_USAGE_CACHE_SECONDS`, 300). Subscriptions are left out of the machine sections; a
  machine without own logins is not listed at all. A machine that does not answer shows "Machine not
  available."; a paused one says so. Credentials never leave the machine (only a hash id and a Go
  key's last four characters).
- **Claude fallback: rate-limit headers**: Anthropic's OAuth usage endpoint answers 429
  for long stretches and 403 for `claude setup-token` tokens, which left "Plan limits" empty. Then
  the portal sends one 1-token Messages API request (`FLEET_PORTAL_CLAUDE_PROBE_MODEL`, Haiku by
  default, with Claude Code's identity line, which subscription tokens need) and reads the
  `anthropic-ratelimit-unified-{5h,7d}-{utilization,reset,status}` response headers — the source
  Claude Code itself shows its limits from; they are present on a 429 as well. The usage endpoint
  is then skipped for its `Retry-After` (429, default 15 min) or 6 h (403). Cost: a few tokens per
  subscription per 5 minutes while someone looks at the Usage page. `FLEET_PORTAL_CLAUDE_PROBE_URL`
  (`off` disables). On machines the fallback is off by default (`FLEET_AGENT_CLAUDE_PROBE_URL`).
- The page renders at once; its content comes from `GET /usage/data`, loaded with a spinner (asking
  every machine can take seconds). Stale answers (provider unreachable) keep the last good numbers
  and say so.

Adding another provider = a collector in `crates/plan-limits` (returning the same `{id, label,
percent, status, resets_at}` windows), its credential lookup in `fleet-agent`'s `usage.rs` /
the portal's `limits.rs`, and a section in `usage.rs` / `_usage.html`. Codex is the next one (see
`status.md`, open points).

## Loading and timeouts

Everything that waits for the server shows a spinner and ends in a visible error instead of
hanging:

| What | Timeout | On timeout / error |
|---|---|---|
| page loads after a click or form submit | — (server-side limits below) | progress bar at the top, the submit button spins and a second submit is ignored; after 20 s a note says the server may be timing out |
| htmx loads (`htmx-config` `timeout`) | 20 s; usage data 60 s | one-shot loads (usage) are replaced by the error with **Retry**; polls (machine "Running now") keep their content, show the error and retry |
| model dropdown (`/agents/models`) | 25 s | "Model list unavailable: timed out …" with **Retry** |
| activity stream | EventSource reconnect | status shows "Reconnecting…"; `problem` events are shown in the footer |
| server side | Multica client 10 s, Kubernetes API 10 s connect / 20 s read, fleet-agent 5–30 s | error page / message naming the unreachable service |



Every security-relevant action is an `audit::Event` (time, actor identity, email, action, target,
detail). Events go to the log (target `audit`) and, if `FLEET_PORTAL_AUDIT_DIR` is set (chart
`portal.auditLog`), to JSONL files on a PVC. A day starts in `audit-YYYY-MM-DD.jsonl` and rotates
to `audit-YYYY-MM-DD.1.jsonl`, `.2`, … when the active segment would exceed
`FLEET_PORTAL_AUDIT_MAX_FILE_SIZE` (default `64Mi`, chart `portal.auditLog.maxFileSize`). The
`/audit` page reads all segments newest first. Files older than `FLEET_RETENTION_AUDIT_LOG`
(default `90d`) are pruned when the day changes or a segment rotates; if the directory exceeds
`FLEET_PORTAL_AUDIT_MAX_TOTAL_SIZE` (default `512Mi`, chart `portal.auditLog.maxTotalSize`, `0` =
no cap) the oldest files are deleted first, never the active segment.

Actions: `login`, `login.blocked`, `account.create`, `account.key.replace`, `machine.create/update/pause/resume/restart/delete/upload/logs.download`,
`volume.delete`, `account.retention`, `terminal.open/close`, `agent-profile.save/delete`, `subscription.save/delete`, `agent.create/update`, `admin.account`, `admin.account.block/unblock`, `admin.machine.pause/resume/delete`, `admin.prefetch.start/stop` (detail = the image, empty = all).

The audit log has its own page (`/audit`, admins) with filters for action and actor and the newest
500 events; the Admin page links to it instead of duplicating the table.

## Workspaces and free space (machine page, tabs "Workspaces" and "Storage & files")

- **Disk meters** (Storage & files): one meter per volume from `GET /v1/disk` (`df` of
  `FLEET_AGENT_DISK_PATHS`, default `/home/agent,/data,/data/docker`). A mount point is shown once,
  so the `split` layout has three meters (home, data, Docker), `home-data` and `single` two
  (`/home/agent`, `/data`; Docker data is on `/data`). `fleet-agent` and the portal both drop
  repeated mount points, so older agents are covered too.
- **Workspaces**: `fleet-agent` lists the Multica workspace data on the machine (`GET /v1/workspaces`,
  `crates/fleet-agent/src/workspaces.rs`: size, last activity, in-use detection by processes,
  `/proc/locks` and recent changes)
  and the portal shows every workspace with its task directories. Idle directories can be deleted
  one by one (task or whole workspace) or in bulk ("unused for N days"); in-use and protected
  ones (`WEBUI_PROTECT_WORKSPACES`) are refused by `fleet-agent` itself, after a fresh scan of the
  one directory right before deleting. `POST /v1/workspaces/delete`.
- **Automatic cleanup (always on)**: `fleet-agent` checks the workspaces root every 10 s for new
  task directories. When a task starts and less than the threshold of that disk is free (33 % by
  default; profile field `minFreeDiskPercent`, else the Helm value `machine.minFreeDiskPercent` /
  `FLEET_DEFAULT_MIN_FREE_DISK_PERCENT`, 1–90, passed to the machine as
  `FLEET_AGENT_MIN_FREE_PERCENT`; there is no off switch), it empties `.webui-trash` and then
  deletes the least recently used idle data one at a time, re-checking the free space after each,
  until the threshold is free again: whole idle workspaces and, inside workspaces in use, their idle task
  directories (`workspaces::free_up`). The same rules as a manual deletion apply (in use, grace
  period, blind mode, `WEBUI_PROTECT_WORKSPACES`, fresh scan right before each deletion);
  `.repos` is never touched. The machine log shows what was deleted, or a warning when nothing
  deletable was left.
- **Automatic Docker prune**: on the same trigger, and also when Docker's data disk
  (`/data/docker`, its own disk in the `split` layout) is below the threshold, `fleet-agent` first
  removes everything in Docker that was not used for 5 days (profile field `dockerPruneUnusedDays`,
  else the Helm value `machine.dockerPruneUnusedDays` / `FLEET_DEFAULT_DOCKER_PRUNE_UNUSED_DAYS`,
  0–365, 0 = off, passed to the machine as `FLEET_AGENT_DOCKER_UNUSED_DAYS`;
  `crates/fleet-agent/src/docker_gc.rs`),
  then the workspace cleanup above re-checks the free space (images can be pulled again, workspace
  data cannot). It does not stop when enough is free. Stopped containers whose last start / finish
  is older than that (`docker rm`, their volumes are kept); images no remaining container uses and
  whose last use is older (`docker rmi` per tag, never `-f`); build cache
  (`docker builder prune --filter until=<days×24>h`, BuildKit's last use); unused networks
  (`docker network prune --filter until=<days×24>h`). Volumes are never removed automatically. Docker's
  `until` filter for images would compare the creation time, so `fleet-agent` keeps the last use
  itself: every 5 minutes it records the images of running containers, and images it has not seen
  before as first seen now, in `/data/.fleet-agent/docker-images.json` (`FLEET_AGENT_DOCKER_LEDGER`).
  A fresh pull, and right after the rollout every existing image, is therefore kept for the full 5
  days. At most one automatic Docker prune per hour; skipped when the daemon is not reachable or
  `DIND_MODE` is `off` / `external`. The machine log lists what was removed and the free share of
  the Docker disk afterwards.
- **Free space**: "Docker prune" (`docker system prune -f [-a] [--volumes] --filter until=<h>h`) and
  "Nix garbage collection" (`nix-collect-garbage --delete-older-than <d>d`) via `POST /v1/maintenance`
  (closed set of actions, numeric parameters only). Both write audit events
  (`machine.workspace_delete`, `machine.maintenance`).

Subscriptions are shown everywhere as `{cli}/{name}` (`claude-code/work`, `codex/x`, `pi/home`,
`omp/lab`); the stored name is only `{name}`.
