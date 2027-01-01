# Architecture

One multica-fleet *machine* is one permanently running pod: a StatefulSet with one replica in its
owner's namespace, running the Multica daemon with the owner's personal access key inside a Kata VM
(the machine image built here from `images/machine`, with `fleet-agent`). The
portal is the only UI; it writes Kubernetes objects, the controller reconciles them, and the
in-pod agent answers the portal for the things only the machine itself knows.

## Why one pod per machine, not one pod per task

Multica binds every task to an agent runtime, and a runtime belongs to exactly one daemon
(`multica daemon`). Multica has no notion of short-lived worker pods per task: the daemon claims a
task, runs the CLI locally and reports back. So the durable unit is the daemon pod. Everything else
in multica-fleet (volumes, drain, restart, deletion) follows from that. The alternatives that were
rejected (per-task pods, a daemon "worker mode") are listed in the open points in `status.md`.

## Components

| Component | Where | Role |
|---|---|---|
| **portal** (`crates/portal`) | Deployment in the system namespace (`FLEET_SYSTEM_NAMESPACE`, default/example `fleet-system`) | OIDC login, links a user to their Multica key, all UI (machines, profiles read-only, agent profiles, agents with activity, usage, audit, admin, terminal). Writes `Account`/`Machine` CRs and Secrets; never pods or profiles. |
| **controller** (`crates/controller`) | Deployment in the system namespace (`FLEET_SYSTEM_NAMESPACE`, default/example `fleet-system`) | Reconciles `Account` (namespace, ServiceAccount, NetworkPolicies, quota, key Secret copy, kept-volume expiry) and `Machine` (PVCs, Service, egress policy, StatefulSet, token Secret, status, drain/update, deletion). Validates `MachineProfile`. |
| **fleet-agent** (`crates/fleet-agent`) | inside every machine pod | Token-authenticated HTTP server: `/healthz`, daemon `/health` proxy (`/v1/status`), drain, disk usage, CPU/memory/process/network history (`/v1/stats`), plan limits of the machine's CLI logins (`/v1/usage`), running agent CLIs with their context window usage and history (`/v1/tasks`, `context.rs`), workspace data scan/delete (`/v1/workspaces`), maintenance actions (`/v1/maintenance`), subscription login files (`/v1/login-file(s)`), PTY terminal over WebSocket, file upload; syncs the mounted profiles into the runner home; subcommands for the task-start shims (`env-profile`, `cold-resume`, `handoff`, `history`, `cli-proxy`, `profiles-summary`, `sync-profiles`). |
| **api** (`crates/api`) | library | CRD types, shared config (`FLEET_*`), pure helpers (agent tokens, URLs, quantities), CRD generation (`crdgen`). |
| **multica-client** (`crates/multica-client`) | library | The handful of Multica REST calls the controller and portal make with a user's key. |
| **plan-limits** (`crates/plan-limits`) | library | Claude, OpenCode Go and GitHub Copilot plan-limit windows (usage endpoints, Messages API fallback, per-credential cache), shared by the portal and fleet-agent. |

Everything is Rust. The portal is server-rendered (askama + htmx), no SPA and no inline
JavaScript — the CSP is `default-src 'self'`.

## Objects

| Object | Scope | Meaning |
|---|---|---|
| `Account` (`fa`) | cluster | One per login identity `(issuer, subject)` and per Multica user. Owns the namespace `fleet-<account>`, its quota, NetworkPolicies, ServiceAccount and the copy of the Multica key Secret. |
| `Machine` (`fm`) | `fleet-<account>` | One machine: display name, machine profile, paused. Status: phase, node, image, active tasks, pending changes, runtimes, conditions. |
| `MachineProfile` (`fmp`) | `fleet-system` only | What a machine runs: image, runtime class, Docker, CLIs, parallel tasks, resources, storage sizes, env, files, node selector, tolerations, egress presets, description. Declarative: admins apply them with kubectl/GitOps; profiles in other namespaces are ignored. The portal shows them read-only. |
| `McpServer` | `fleet-system` only | An MCP server and the OIDC groups that may use it (empty = everyone). Declarative only; resolved into the agent profiles by the account controller. |
| `PiSharedProvider` | `fleet-system` only | A Pi/Oh My Pi model provider (`baseUrl`, `api`, `apiKey` or `apiKeySecretRef`, `compat`, `models`) with the OIDC groups that may use it (empty = everyone). Declarative only; the account controller merges matching providers into the generated Pi `models.json` and OMP `models.yml` and generates a `shared_<name>` env profile carrying a Secret-referenced key; the portal lists them (without keys) so users can pick a provider and model on the Agents page. |
| `SharedSkillset` (`fss`) | `fleet-system` only | A named set of markdown skills (`skills: {name: content}`) or a Git-backed source (`source.git`: HTTPS URL, ref, path, optional auth Secret, sync interval default `1h`), plus the OIDC groups that may use it (empty = everyone). Declarative only; the skillset controller fetches Git sources and caches the resolved skills in a `shared-skillset-<name>` ConfigMap, the account controller copies allowed sets to the profiles Secret key `shared-skillsets`, and the portal shows them read-only on the Skills page and lets agent profiles pick them. |
| `SharedAgentProfile` (`fap`) | `fleet-system` only | An agent profile (`envSets` — `SharedEnvSet` names, highest priority first; admin `mcpServers`, `skillsets`) and the OIDC groups that may use it (empty = everyone). It has no variables of its own (HOME-128). Declarative only; the account controller writes the allowed profiles into the account's `env-profiles` as `<name>.json` with the env sets expanded into `vars` (users' own profiles go there as `user-<name>.json`); the portal lists them read-only and agents pick them like own profiles. Names cannot start with `user-`. |
| `SharedEnvSet` (`fes`) | `fleet-system` only | A named set of environment variables (`vars`, `secretVars` read from Secrets in `fleet-system`) and the OIDC groups that may use it (empty = everyone). Declarative only; names cannot start with `user-` (users' own env sets go by `user-<name>`). Agent profiles (users' own and shared) pick env sets in `envSets`, highest priority first: when two set the same variable, the earlier one wins (`api::shared_env_set::expand`), nothing is refused; a set that is gone or not allowed is skipped. Agent profiles have no variables of their own any more (HOME-128); users' own env sets are the `user-envsets.map` key of the profiles Secret (plain values only), not copied to machines. |
| `SharedUserGroup` (`fug`) | `fleet-system` only | A named list of Multica users (`members`, emails) and the OIDC groups that may share agents with it (empty = everyone). Declarative only; next to them users keep their own groups (`user-<name>`, key `user-groups.map` of the profiles Secret). An agent is private or assigned to one group (`group` in its agents map entry); the account controller turns that into the agent's Multica invocation allow-list (`permission_mode: public_to`, `member` targets). |

The controller adds the derived objects: `<machine>-home/-data/-docker` PVCs, a headless Service,
a `<machine>-egress` NetworkPolicy (one egress rule per `MachineProfile.spec.egress` preset),
a `<machine>-fleet-agent` token Secret and the StatefulSet `<machine>`.

## The life of a machine

1. **Create** (portal → `Machine` CR). The controller loads the `Account` and the profile, validates
   the profile (Docker requires a Kata runtime class), creates the fleet-agent token Secret once
   (derived from the installation key, so the portal needs no per-machine Secret access), applies
   the PVCs, Service, egress NetworkPolicy and finally the StatefulSet.
2. **Start.** The pod reports to Multica, the daemon registers its runtime, `fleet-agent` proxies
   `GET /health`. The controller copies the runtimes plus workspace ids into `status.runtimes` and
   moves the phase to `Online`.
3. **Update.** A change to the pod template (image, profile env, CLIs, resources …)
   changes the `applied-hash` annotation. The controller only replaces the pod when no task runs (or
   the wait timed out) and when the parallel update limit leaves a slot; there is no other update
   policy. It drains the daemon first (`POST /v1/drain` → daemon
   `/shutdown`) and never restarts a pod whose drain was refused.
   **Restart** (Restart button): a new `spec.restartRequest` value goes into the pod template as the
   `restart-request` annotation, which changes the hash; unlike other changes it does not wait for
   the machine to become idle — the daemon is drained and the pod replaced in the same round
   (`pendingChanges` shows `restart` until then; the parallel update limit still applies).
   **Pod overhead** (HOME-124): Kubernetes fixes `pod.spec.overhead` from the RuntimeClass at pod
   creation, and the template does not change with the RuntimeClass. When a pod's overhead differs
   from its RuntimeClass's `overhead.podFixed`, the machine is `UpdatePending`
   (`pendingChanges: [podOverhead]`, condition `PodOverhead`); once no task runs (never interrupted,
   no update timeout) and the account quota reserves the new value, the controller deletes the pod
   (by UID, once per pod and value; `status.overheadRecreate`) and the StatefulSet recreates it.
4. **Pause.** `spec.paused` sets the StatefulSet replicas to 0. Volumes stay. A blocked account
   (`Account.spec.blocked`) forces every machine to be treated as paused regardless of its own
   flag; `Account.spec.forceStop` skips drain and force-deletes the pod with grace period 0.
5. **Delete.** The finalizer runs three steps: drain and delete the StatefulSet, wait until the pod
   is gone (a still running daemon would register its runtimes again), then delete the machine's
   runtimes in Multica with the account's key (the recorded `status.runtimes` *plus* every runtime
   Multica lists with the machine's `device_info` = `<account>-<machine>`).

### Why the deletion steps return errors

kube-runtime's finalizer removes the finalizer as soon as the cleanup closure returns `Ok`,
*whatever* `Action` it returns. An early version returned `Ok(Action::requeue(..))` after step 1,
so the finalizer vanished and the runtimes stayed in Multica (cluster test R3). The steps that are
not done yet now return `Error::CleanupPending`, which `error_policy` maps to a short requeue
without a warning. The finalizer is removed only after the runtimes are gone (or when there is
nothing to delete). The `Account` cleanup uses the same pending-error rule while its machines are
still being deleted, then removes the namespace and the account-owned Secrets in the system namespace.

## Storage and retention

Per machine: `home` → `/home/agent`, `data` → `/data`, and a block device `docker` for rootful
Docker. With `FLEET_DATA_VOLUME_MODE=Block` (or a profile's `storage.dataVolumeMode`) `data` is a
block device `/dev/data-disk` too, formatted and mounted at `/data` inside the Kata VM instead of
going through virtio-fs (operations.md, "Data volume in block mode"); an existing data PVC keeps its
immutable mode. With `FLEET_STORAGE_LAYOUT=single` there is one `<machine>-data` PVC holding home,
data and Docker data (size = home + data + docker, the Docker share only while Docker is enabled):
Filesystem mode mounts it at `/data` and `home` at `/home/agent` (subPath), Block mode passes the
same device as `/dev/data-disk` and the image bind-mounts its `home` directory at `/home/agent`
(`FLEET_HOME_ON_DATA`, preserving Kubernetes-mounted files under `/home/agent`); Docker data is
`/data/docker` on that disk and no `<machine>-docker` PVC or
`FLEET_DOCKER_DEVICE` is used. `FLEET_STORAGE_LAYOUT=home-data` keeps `home` and `data` but no
`docker` PVC: Docker data is `/data/docker` on the data volume, sized data + docker. The default
`split` layout keeps the three PVCs. Layout is
installation-wide and changing it does not migrate existing PVCs. The PVCs are controller-owned (not `volumeClaimTemplates`) so their size can grow later;
the pod references them by name. Per account, the controller also creates the shared `handoff`
PVC (ReadWriteMany `handoff`, or ReadWriteOnce `handoff-rwo` with all machines on one node, or none
— see the handoff modes below; mounted at `/mnt/fleet-handoff` in all machines of `fleet-<account>`) for session
handoff bundles, transcripts, repo snapshots and the run ledger; it is created only by the account
reconcile and removed with the namespace.

- `FLEET_STORAGE_RECLAIM_POLICY=Delete` → the PVCs have an ownerReference to the `Machine` and are
  garbage-collected after the finalizer.
- `FLEET_STORAGE_RECLAIM_POLICY=Retain` (default) → the PVCs survive the machine. On deletion the
  controller labels and annotates them (`…/released=true`, `…/released-at=<time>`); the account
  reconcile (at least every 10 minutes) deletes released PVCs older than the retention
  (`Account.spec.retention.volumes`, else `FLEET_RETENTION_VOLUMES`, default `14d`, `0` = forever).
  Recreating a machine under the same name reuses its PVCs and clears the release marker; the
  portal lists only claims of deleted machines and refuses "delete now" while the machine exists.

The account `ResourceQuota` caps `count/statefulsets.apps` (= machines, since a machine is exactly one
StatefulSet; optional, see below), `limits.cpu` and `limits.memory`: max machines × (per-machine maximum + pod overhead
headroom + `backup.quotaHeadroom`, default 2 CPU / 2 GiB, while backups are on). The pod overhead
headroom is the largest `overhead.podFixed` among the RuntimeClasses machines can use (the
installation default, `FLEET_MACHINE_KATA_RUNTIME_CLASSES` and every class a `MachineProfile` names),
never less than 1 CPU / 2 GiB, so no quota shrinks; an unreadable RuntimeClass counts as that minimum.
A RuntimeClass change reconciles every account.
`machine.quotaMachineCount: false` (`FLEET_QUOTA_MACHINE_COUNT`) leaves `count/statefulsets.apps`
out of the quota: an account at its limit otherwise keeps it at 100 % and kube-prometheus-stack's
`KubeQuotaFullyUsed` fires permanently (e.g. with `maxMachinesPerUser: 1`). The machine count is then
enforced only by the portal (`maxMachines`); `limits.cpu`/`limits.memory` still scale with max
machines. The controller server-side applies the quota and owns its `hard` entries, so switching it
off removes the count from existing quotas on the next reconcile. It
deliberately does not cap `pods`: backup, restore and forget pods run next to the machines and must
neither count as machines nor be refused once the account runs its maximum. The memory headroom
covers what a Kata VM really accounts above its memory limit (a 14 GiB machine with overhead 1280Mi
counts 15.25 GiB), so with a limit of 1 the machine can still restart while a backup runs. Example:
one 12 GiB machine, overhead 2560Mi, backup headroom 2 GiB → 12 + 2.5 + 2 = 16.5 GiB (with 1280Mi:
the 2 GiB minimum, 16 GiB). The machine controller recreates a pod for a changed overhead only once
the quota holds the new value (see `docs/operations.md`, "Memory and OOM"). The quota deliberately does
**not** cap `persistentvolumeclaims`, so kept volumes of deleted machines never block creating a new
machine; the machine limit is enforced by the quota's StatefulSet count and by the portal.

## Secrets

The portal writes Secrets only in the system namespace (its only Secret namespace): the Multica key
(`key-<account>`) and the single agent profiles Secret (`envp-<account>`). The account controller
copies it into `fleet-<account>` as `env-profiles`, expanding each profile's `envSets` into its
`vars` (own sets from `user-envsets.map`, allowed `SharedEnvSet`s with their `secretVars` read from
Secrets in the system namespace; a variable stored in the profile itself is ignored), resolving its
`mcpServers` names into MCP configuration from the `McpServer`s the owner's groups may use,
renaming the own profiles to `user-<name>.json`, adding the allowed `SharedAgentProfile`s as
`<name>.json` (resolved the same way) and the allowed `SharedSkillset`s under
`shared-skillsets` (inline sets from the resource; Git-backed sets from their validated cache
ConfigMap). Machines mount `env-profiles`.

Agent sharing: after the copies, the account controller reads the agents map and the personal groups
(`user-groups.map`) from the portal's profiles Secret. For every agent with a `group` it resolves the
group (a personal `user-<name>` group, or a `SharedUserGroup` the owner's OIDC groups allow) and
matches its member emails against `GET /api/workspaces/{id}/members` of the agent's workspace, using
the account's Multica key. When the agent's invocation permission differs, it sends `PUT
/api/agents/{id}` with `permission_mode: public_to` and one `member` target per member found (the
owner left out), or `permission_mode: private` when the group is gone, not allowed or nobody was
found. Agents without a group are not touched. The result is the Account's `AgentSharing` condition
(`Applied`; `MembersMissing` with the emails not in the workspace — workspace guests are not
listed to API clients and count as missing; `NobodyToShareWith` naming the agents that stay private
because their group is gone, not allowed or has nobody but the owner in the workspace; or
`MulticaError`; False only for errors). The Agents page shows the message as a warning unless it is
`Applied`. A change to a `SharedUserGroup` reconciles every account.
Deleting an account also removes its `key-<account>` and `envp-<account>` Secrets from
`fleet-system`. The per-machine fleet-agent token Secret is kept in sync when the installation key
rotates, and `fleet-agent` reads its mounted token file on every request instead of only at start.

Values are plain environment variables: the UI shows and edits them.

The machine image includes the Azure CLI with the `azure-devops` extension for Azure DevOps. It needs
no `az login`: `az devops` and the other `az` Azure DevOps commands authenticate only with the
`AZURE_DEVOPS_EXT_PAT` environment variable, which can be provided in an agent profile like any other
token (the per-task profile shim adds it to `AGENT_SANDBOX_PASS_ENV`, so it reaches sandboxed tasks).

### Agent profiles and the sandbox

Every task runs in the `agent-sandbox` (bubblewrap): the controller always sets
`AGENT_SANDBOX=required` on machines. There is no profile field for it, and a profile's `env` cannot
override it.

The machine image's `agent-sandbox` drops every variable whose name looks secret (`*TOKEN*`,
`*SECRET*`, `*_KEY`, …) unless the variable is listed in `AGENT_SANDBOX_PASS_ENV`. The per-task
shim `agent-env-profile` (a wrapper around `fleet-agent env-profile`) applies the agent's
subscription, shared provider and profiles, highest priority first (looked up by the task's
`MULTICA_AGENT_ID` in the agents map `agents.map`; HOME-128): for a variable or MCP server set by
several of them the first one wins and the task log says which value was not applied. It adds their variable names to `AGENT_SANDBOX_PASS_ENV` for that task only, so
tokens reach the CLI without a machine restart (cluster test R2 was the token-set variant of this). A selected shared
provider contributes its generated `shared_<name>` profile (its Secret-referenced key as
`FLEET_PI_<NAME>_KEY`); for model discovery probes (no task, no agent) every CLI's shim still runs
`agent-env-profile`, which applies its subscriptions' credentials (so OpenCode Go models are listed,
not only free ones) and, for Pi/OMP, all allowed `shared_*` profiles and any `$VAR` key placeholders
present in the pod env (the portal hides those shared-provider models unless that provider is picked).

A task whose agent has no entry in the agents map yet waits for it before anything is applied
(HOME-122): the portal creates the agent in Multica first and the machine only sees its entry when the
kubelet refreshes the mounted Secret (up to about a minute), so without the wait the first tasks of a
new agent started silently without their settings (Pi with a shared provider: `No API key found`).
The wait applies only to tasks (`MULTICA_TASK_ID` set, not to version/model probes) when the profiles
directory exists; it re-reads `agents.map` every 250 ms for at most `AGENT_PROFILES_WAIT_SECONDS`
(default 90) and logs `agent-env-profile: agent <id> is not in …/agents.map yet`. The portal stores an
entry for every agent it saves, an explicit empty one (`{"subscription": "", "profiles": []}`) when it
uses nothing, so those never wait. For agents without an entry (created outside the portal, or saved
before HOME-122) the timeout logs a warning and leaves a marker
`/data/.fleet-agent/agents-without-entry/<agent id>` (`AGENT_PROFILES_WAIT_STATE`), so their later
tasks on that machine start at once. Edits of an existing agent still reach the machine with the
kubelet's delay (its old entry exists, so nothing waits).

### Project repositories before a task

Before the task CLI starts, `fleet-agent env-profile` (`crates/fleet-agent/src/project_repos.rs`)
reads `.multica/project/resources.json` and, for every git repository resource (Multica's
`github_repo` type covers GitHub, GitLab, Gitea, Forgejo and other hosts, over `http(s)` or `ssh`),
registers its URL in the workspace repository registry with `multica repo add` when missing and
checks it out into the task workdir with `multica repo checkout` unless a checkout of that remote is already there
(the workdir itself or a direct child, matched by `remote.origin.url`). Checkouts only run in
daemon-managed workdirs under `MULTICA_TASK_WORKSPACES_ROOT` (never in a `local_directory`
project's folder). Everything is best effort (warnings only) and uses the task token and the
task's git credential grant below.

### Repo cache credentials (`multica repo checkout`)

`multica repo checkout` does not clone inside the task: it asks the daemon, which clones/fetches
into its bare repo cache (`/data/workspaces/.repos/<workspace>`) with the runner's environment and
git config, and then makes the task's worktree from it. Profile tokens such as `GITEA_TOKEN` exist
only in the task's environment, so on its own the daemon has no credential for a private Gitea repo
(`could not read Username ... terminal prompts disabled`). Upstream Multica forwards a token only for
GitHub in Managed Bot mode, and multica-fleet does not patch Multica.

Instead of a machine-wide token, the task lends **its own** credential, for **that one repository**,
for **as long as that one checkout runs** (`crates/fleet-agent/src/git_grant.rs`):

```mermaid
sequenceDiagram
  participant T as Task (sandbox)
  participant W as fleet-agent multica-cli (in task)
  participant D as Multica daemon
  participant H as fleet-agent git-credential (runner git helper)
  T->>W: "$MULTICA_CLI_PATH" repo checkout https://git.example/r/repo
  W->>W: flock git-grant-locks/sha256(url).lock, open git-grants/<task>/<pid>.sock
  W->>D: real multica repo checkout (unchanged)
  D->>H: git clone --bare / fetch → credential get (protocol, host, path)
  H->>W: ask every live grant socket
  W->>W: git credential fill in the task env (only for the exact URL)
  W-->>H: username/password
  H-->>D: credential → clone/fetch succeeds
  W->>W: CLI exits → remove socket, release lock
```

- **Task side.** `fleet-agent env-profile` points the task's `MULTICA_CLI_PATH` at the shim
  `multica-bin/multica` (real CLI in `FLEET_MULTICA_CLI_REAL`) and puts that directory first on
  `PATH`. Every command except `repo checkout <http(s) url>` is a plain exec. A checkout takes the
  per-URL lock, opens a unix socket in the task's own grant directory, runs the real CLI and removes
  the socket when it exits. The socket answers only for the exact URL (scheme, host[:port], path
  without `.git`), with what `git credential fill` returns in the task's environment (helpers only:
  `GIT_TERMINAL_PROMPT=0`, no askpass, `credential.interactive=false`). The answer is kept in memory
  for this checkout only.
- **Daemon side.** `setup_git` adds `!/usr/local/bin/fleet-agent git-credential` as a
  `credential.helper` to the runner's global git config, with `credential.useHttpPath=true` so the
  repo path is part of the request. On `get` it asks every live socket below
  `/run/agent/git-grants/*/`: exactly one match → its answer; none → nothing (git behaves as
  before); more than one → nothing and `ambiguous grant for <url>` (never guess between tasks).
  `store`/`erase` are ignored, nothing is written.
- **Sandbox.** `agent-sandbox` binds only `/run/agent/git-grants/<MULTICA_TASK_ID>` (rw) and the
  lock directory `/run/agent/git-grant-locks` (empty lock files) into the task; it removes the grant
  directory when the task ends. Tasks cannot see each other's sockets; the daemon sees all.
  `/run/agent` is an emptyDir, so nothing reaches the backed-up volumes.
- **Several tokens for one host.** Different agents with different tokens for the same Gitea never
  mix: each checkout uses the token of the agent that asked. The per-URL lock keeps at most one grant
  per URL live, so two concurrent checkouts of the same repo run one after the other (each with its
  own token); a wait longer than `FLEET_GIT_GRANT_LOCK_TIMEOUT` (default 120 s) fails with "another
  checkout of <url> is running". Different repos run in parallel. One agent with two profiles that
  both set `GITEA_TOKEN` already gets one value today (the earlier profile wins, `env-profile` warns).

Limits, accepted:

- The cache is shared per workspace (`.repos/<workspace>` is bound into every task of it): once a
  repo is cached, a later checkout without a token is served the cached copy (the refresh fetch
  fails non-fatally upstream). The grant gates network access and keeps tokens apart; it does not
  make cached content private per agent.
- If a wrapper is killed while the daemon still fetches for it, its lock is released; the leftover
  fetch may be answered by the next checkout of the same repo (same repo, only fills the cache).
- The daemon's startup re-sync runs without a task and keeps logging `clone failed`/`fetch failed`
  for private Gitea repos until the first checkout; harmless.
- A run that calls the Multica binary by its absolute path skips the wrapper; its checkout fails as
  before. With the sandbox off (never on fleet machines) tasks share the runner's git config and
  `/run/agent`, so there is no isolation between tasks to begin with.
- Unix socket paths are limited to 107 bytes; a long `FLEET_GIT_GRANT_DIR` turns the grant off
  with a warning.

`FLEET_GIT_GRANT=off` (pod env) turns all of it off: no wrapper, no helper, no binds.

### Clone fallback for shared agents (`AGENT_GIT_CLONE_FALLBACK`)

The stock daemon lends the machine's own git credentials only to runs the **runtime owner**
triggered. For a repository that is not connected to the workspace GitHub App, a run of a shared
agent started by another member fails with `git checkout blocked: ... not triggered by the local
runtime owner`. On a fleet machine every run of an agent uses its **owner's** agent profiles,
whoever triggers it (`env-profile` picks them by `MULTICA_AGENT_ID`), so the credential in the task
environment is already the owner's choice for that agent.

The clone fallback is **on by default**; the agent profile variable `AGENT_GIT_CLONE_FALLBACK=off`
(also `0`/`false`/`no`) turns it off for that agent (`crates/fleet-agent/src/checkout_fallback.rs`).
While it is on, the `fleet-agent multica-cli` wrapper answers
exactly that refusal by cloning the repository itself, in the task environment, with what the
task's git credential helpers return (e.g. `GH_TOKEN`/`GITEA_TOKEN` from a profile):

- Target like the daemon's: the enclosing checkout of the same remote, else `<cwd>/<repo name>`;
  branch `agent/<agent name>/<last 12 hex digits of the task id>` from the remote default branch or
  `--ref` (remote branch, tag, commit). The path goes to stdout, as with the real CLI, so the
  project repositories step before a task uses the fallback too.
- An existing checkout of the same remote is only fetched, never reset (`--fresh` is ignored with a
  warning); a directory of that name that is not such a checkout is an error. A failed clone leaves
  nothing behind.
- Not covered: no shared bare cache (a plain clone per workdir), no sparse checkout, http(s) URLs
  only. Any other daemon error is passed through unchanged.

The daemon's check is not touched; the fallback only uses the agent's own credential. Everyone the
agent is shared with can make it clone and push with that credential (as with any credential in an
agent profile), so give such an agent a token limited to the repositories it should reach, not a
personal token.

### Session handoff between agents and machines

Multica resumes a session (and reuses the workdir) only for the same agent on the same issue and
machine. When the user continues an issue from another agent or CLI harness in Multica, or the same
agent continues on another machine, the new run would start cold: other workdir, own per-agent home.
`agent-sandbox` therefore runs `fleet-agent handoff` as the runner before bubblewrap and once more
after the CLI exits (`--mode=push`) for every task with an issue
(`workdir/.multica/daemon_task_context.json`). There is no automatic fallback/reassignment when an
agent reaches its plan limit: it reports the limit normally and the user selects another agent in
Multica; the handoff below detects the predecessor run in the workspace and continues from it.

- **Shared store**: every account gets one controller-created PVC in `fleet-<account>` (chart:
  `storage.handoffStorageClassName`, `storage.sizes.handoff`, `handoff.*`; config
  `FLEET_HANDOFF_*`), mounted at `/mnt/fleet-handoff` in all its machines. It is not under `/data`
  and is not bind-mounted into the bubblewrap sandbox. Its shape follows the **handoff mode**
  (`handoff.mode` / `FLEET_HANDOFF_MODE`), which is installation-wide and fixed for the
  deployment — there is no per-account override, admin-UI setting or mode switching:
  - `rwx` (default): `ReadWriteMany` PVC `handoff`; machines run on any node.
  - `rwo`: `ReadWriteOnce` PVC `handoff-rwo` (`storage.handoffRwoStorageClassName`, empty =
    `storage.storageClassName`) for clusters without RWX storage. All machines of the account
    must share one node: their pods get a required pod affinity to the account's machines
    (`kubernetes.io/hostname`). The scheduler places pods one at a time, so the first machine may
    land on any node and every later one follows it; a node-local volume (local-path, TopoLVM)
    pins them to its node by itself. No node name goes into the pod template, so a move never
    restarts running machines. A machine that cannot join the others (node full, profile
    `nodeSelector`/taints excluding that node, or its own node-local `home`/`data` volume on another
    node) stays Pending with `Ready=False`, reason `HandoffPlacement`, naming the node and the
    scheduler message.
  - `local`: no shared PVC; each machine keeps its ledger in `/data/handoff`
    (`AGENT_SANDBOX_HANDOFF_DIR`), so handoff works only between agents of the same machine.
  - `off`: no shared PVC and `AGENT_SANDBOX_HANDOFF=off` on the machines.
  Machines see the mode as `FLEET_HANDOFF_MODE`. The mode is set once at installation: there is
  no switching or migration support between modes, and handoff records are not copied. To change
  it later, redeploy and restore from backup. Deleting the account deletes its namespace and PVC.
  No encryption layer is applied; the namespace boundary and OmniSession's redacted bundles are
  the isolation.
- **Per-run ledger**: `<handoff>/ledger/<workspace>/<issue>/<task>.json`, one immutable record per
  task (machine, agent, CLI, workdir, task root, session hints/homes, start/end timestamps, exit
  code, repo snapshots, bundle/transcript references). No cross-machine `flock`; writes are
  temp+rename in the same directory. Records older than `FLEET_RETENTION_HANDOFF` or beyond
  `FLEET_HANDOFF_MAX_RUNS` per issue are pruned, together with their artifacts.
- **Task end** (`--mode=push`): `agent-sandbox` runs bwrap as a child, forwards signals and then
  calls `fleet-agent handoff --mode=push` best-effort (with `AGENT_SANDBOX_HANDOFF_TIMEOUT` /
  `AGENT_SANDBOX_HANDOFF_PUSH_TIMEOUT`, defaults 60 s / 300 s). It exports the current task's
  session (started after the recorded `started_epoch`) through the pinned `omni` binary to a
  redacted `.omnisession` bundle and `transcript.md`, records the exact `session_path`/`session_ref`,
  estimates tokens conservatively from the transcript (3 chars/token, identical for Omni and local
  fallback), and snapshots each repository under `repos/...` (branch/head/remote/dirty, a binary
  patch including untracked files for changes, and a git bundle only for commits not on a remote).
  Stale temp files (including OmniSession's `.tmp*` files) are cleaned on later runs and swallowed
  errors go to `<handoff>/errors.jsonl`. Errors never fail the task. A session is only ever taken
  from this task's own project (its workdir); when the start record is missing, the start time is
  unknown, so only the daemon's own `--session`/`--session-dir` arguments name the session in the
  local fallback — another task's session of the same agent is never exported into this issue.
- **Task start**: same machine + same agent + same CLI keeps native resume (the cold-resume guard
  handles it: for Claude Code and Pi, `fleet-agent cold-resume` declines a resume of ≥
  `COLD_RESUME_MIN_TOKENS` (150000) whose prompt cache expired — Claude 1 h or 5 min, Pi 5 min or
  1 h with `PI_CACHE_RETENTION=long`, `COLD_RESUME_IDLE_MINUTES` overrides — or whose `--model`
  differs, with the CLI's own refusal (`No conversation found …` / `Stored session working
  directory does not exist …`) so the daemon retries fresh, and passes that fresh run the stored
  hand-off as `--append-system-prompt-file` / `--append-system-prompt`). Otherwise:
  - **Direct** (`AGENT_SANDBOX_HANDOFF=auto` default, estimated context ≤
    `HANDOFF_DIRECT_MAX_TOKENS` — agent field, then `FLEET_HANDOFF_DIRECT_MAX_TOKENS`, else
    150000 — bundle present): `omni import` + `omni resume <imported> --in <cli>
    --materialize-only --allow-workspace-mismatch` writes and verifies a native target session
    in the target agent's home; `agent-sandbox` replaces `--resume` (Claude) or `--session`
    (Pi/OMP) or wraps Codex in `fleet-agent cli-proxy` (stdio JSON-RPC rewrite
    `thread/start`→`thread/resume`). It also materialises the
    predecessor repo snapshot and writes a direct note when the old workdir is not available, so
    old→new path mappings are visible. Any failure falls back.
  - **Indirect** (or `AGENT_SANDBOX_HANDOFF=indirect`): writes
    `<task root>/handoff/HANDOFF.md` (digest ≤ ~80k chars, no historical tool activity, secrets
    redacted), `<task root>/handoff/transcript.md` (full redacted OmniSession Markdown), copies
    materialised predecessor repos to `handoff/predecessor/` when the old workdir is on another
    machine or gone, appends the pointer to the per-task `CLAUDE.md` / `AGENTS.md`, and prints
    `fresh`/`old-session`/`old-session-dir` hints so stale resume/session arguments are dropped
    (directory hints are never emitted as session files). Same-agent Codex
    runs use `reject-resume` through `cli-proxy` so a stale thread is rejected and the
    daemon starts fresh. `fleet-agent history search|show` (rootfs wrapper `fleet-history`) gives
    any CLI bounded lookups into the transcript.
- **Threshold**: the dedicated per-agent field on the Agents page (`handoffDirectMaxTokens` in the
  agent's `agents.map` entry, rendered as its own numeric input) is exported by
  `fleet-agent env-profile` as `HANDOFF_DIRECT_MAX_TOKENS`; the installation default is
  `FLEET_HANDOFF_DIRECT_MAX_TOKENS`. It is not a generic env-profile variable.
- **Auto-compact threshold**: a second dedicated Agents-page field (`autoCompactThreshold` in the
  `agents.map` entry: `"80%"` of the context window, 1–99 %, or a token count, 1,000–10,000,000;
  empty = the CLI's default, no installation default). Auto compact is always on: there is no
  field to turn it off, and where fleet writes the threshold it also enables compaction.
  `fleet-agent env-profile` (`crates/fleet-agent/src/compact.rs`) translates it per task:
  Claude Code `CLAUDE_AUTOCOMPACT_PCT_OVERRIDE` (percent) / `CLAUDE_CODE_AUTO_COMPACT_WINDOW`
  (tokens, clamped to 100k–1M) and drops `DISABLE_AUTO_COMPACT`; Codex
  `-c model_auto_compact_token_limit=N`; Pi `compaction.enabled`/`reserveTokens` merged into the task
  workdir's `.pi/settings.json` (previous values kept in `.agent-env-profile/pi-auto-compact.json`
  and restored when the field is cleared); Oh My Pi a `--config=` overlay with
  `compaction.thresholdPercent`/`thresholdTokens`. A percentage for Codex and any value for Pi
  need the model's window (`--model` argument, Codex `config.toml`,
  the CLI's model catalog, else the `window_of_model` table); when it is unknown the task keeps
  the CLI's default and the env-profile log says so.
- **Reopen on comment** (HOME-131, `crates/fleet-agent/src/reopen.rs`, on by default,
  `REOPEN_ON_COMMENT=off`/`0`/`false`/`no` in the agent profile or `MachineProfile` env turns it
  off): the same start/exit hooks keep the board true when a comment starts a run on a finished
  issue. At start, if the issue is in the `done` category and the task's agent is its assignee,
  `multica issue status <id> in_progress --no-start` (real CLI, task environment); the previous
  status goes to the run record (`reopen`). At exit, if the issue is still `in_progress` and the
  run created no sub-issues (the agent only answered), the previous status is put back — a
  sub-issue goes to `in_review` instead, because `done` would wake its parent again. Any other
  status the agent (or a person) set is kept; the outcome is recorded as `reopen.outcome`. Not
  touched: chat runs, issues assigned to someone else (mentions), every status outside `done`
  (`cancelled` included). A second run on the same issue sees `in_progress` and leaves it; a run
  that dies before its exit hook leaves `in_progress`. Needs the handoff hooks
  (`AGENT_SANDBOX_HANDOFF` not `off`); agents on other runtimes keep Multica's default.
- `AGENT_SANDBOX_HANDOFF=off` disables records/handoff (and reopen on comment). Task results never fail on handoff errors;
  issue comments remain the authoritative history. Tool results, approvals, reasoning and MCP
  runtime state are not carried by OmniSession.

## Network

`fleet-<account>` is default-deny for ingress *and* egress (plus DNS). Each machine gets
`<machine>-egress`, generated from its `MachineProfile.spec.egress` presets: empty keeps an
allow-all rule, non-empty replaces it with one egress rule per preset (union of all rules).
A preset matches destinations by `ipBlock` (CIDR, optional `except`) or
`namespaceSelector`/`podSelector` labels, and ports by protocol (`TCP`/`UDP`/`SCTP`, default TCP)
and optional number. The account namespace's `allow-dns` policy remains additive, so DNS is always
allowed. The NetworkPolicy is applied every reconcile without restarting the machine, so edits to
a profile's egress reach running machines. It still needs destination addresses: the Multica
server, registries, git hosts and LLM gateway must be included when restricting egress (hostnames
are not matched by NetworkPolicy). The portal and controller must reach the Multica server, the
OIDC issuer and the machines' `fleet-agent` port; the cluster's NetworkPolicy in front of Multica
must admit the system namespace.

## Security model

- Portal: OIDC (PKCE, nonce, verified ID token only), private encrypted session cookie, CSRF token
  on every write, `session.admin` checked on every admin route, CSP `default-src 'self'`, terminal
  WebSocket requires the configured `Origin`.
- Portal permissions: it may write `Account`/`Machine` cluster-wide (the CRD API), Secrets only in
  `fleet-system`, PVCs only to delete kept volumes, and read `MachineProfile`/`Node`s. It never
  execs into pods: the terminal goes through `fleet-agent` with a per-machine derived token.
- Controller permissions: no Secret access cluster-wide. Secrets only in the system namespace
  (`Role` `<release>-controller`) and in the account namespaces it provisions: the account reconcile
  first applies the RoleBinding `multica-fleet-controller-secrets` in `fleet-<account>`, binding its
  own ServiceAccount to the ClusterRole `<release>-controller-secrets`
  (`FLEET_CONTROLLER_SECRETS_CLUSTERROLE`, `FLEET_CONTROLLER_SERVICE_ACCOUNT`). It may `bind` only
  that ClusterRole; the `ValidatingAdmissionPolicy` `<release>-controller-rolebindings` (rendered
  when the cluster serves `admissionregistration.k8s.io/v1`, Kubernetes ≥ 1.30) rejects any other
  RoleBinding from the controller (namespace not `fleet-*`, other role, other subject), so a
  compromised controller cannot grant itself Secrets in `kube-system` or other namespaces. The
  `ValidatingAdmissionPolicy` `<release>-controller-statefulsets` (same Kubernetes requirement)
  rejects any StatefulSet create/update/delete from the controller outside `fleet-*` account
  namespaces (the system namespace is excluded too), so it cannot schedule pods elsewhere. Account
  namespace Secrets are not watched (that needs cluster-wide list/watch); their drift is corrected
  by the account's periodic requeue (10 min).
- Machines: privileged only inside the Kata VM (`privileged_without_host_devices`), non-root agent
  user, no service-account token mounted, one token Secret per machine.
- `fleet-agent` routes require the machine token (constant-time comparison) and are reachable only
  from the portal/controller per NetworkPolicy.
