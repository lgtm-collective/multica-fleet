# Operations

## Requirements

- Kubernetes with the [Kata Containers](https://katacontainers.io) runtime class the machines use
  (default `kata-qemu`), a storage class for `home`/`data`, one that supports `volumeMode: Block`
  for the Docker volume, an RWX (`ReadWriteMany`) storage class for the shared per-account
  `handoff` volume (`storage.handoffStorageClassName`, e.g. CephFS/NFS; falls back to the cluster
  default when empty) — or, without RWX storage, `handoff.mode: rwo` (all machines of an account on
  one node), `local` or `off` —, and a CNI that enforces NetworkPolicy (e.g. Cilium).
- A Multica server ≥ v0.15.0 reachable from the portal and the controller.
- An OIDC provider (Kanidm, Entra ID, …) for the portal.
- The chart can be installed into any namespace; its Helm release namespace becomes the system
  namespace (`FLEET_SYSTEM_NAMESPACE`, examples use `fleet-system`) for key Secrets, OIDC secrets
  and shared profiles/MCP servers/skill sets. Account namespaces remain `fleet-<account>`.

Quick install: see `../README.md` → "Install". The rest of this page is about running it.

## Configuration

Everything is an environment variable (chart values → ConfigMap → env). The full list with defaults
is `crates/api/src/config.rs` and `charts/multica-fleet/values.yaml`; the ones that matter in
operation:

| Value | Meaning |
|---|---|
| `multica.appUrl` | Multica web app URL, passed to machines as `MULTICA_APP_URL` |
| `portal.appName` | `FLEET_APP_NAME`: the name users see in the portal (page titles, brand and its initials mark, login-denied message, the "do not edit" note in Multica agent descriptions); unset = `multica-fleet`. Display only: chart, labels, images, CRD group, field managers and paths keep `multica-fleet` |
| `portal.machineLogLines` | `FLEET_PORTAL_MACHINE_LOG_LINES`: number of container log lines shown in a machine's Logs tab (default `500`, positive integer); "Download log" still returns the full current pod log |
| release namespace | `FLEET_SYSTEM_NAMESPACE` (chart: always `.Release.Namespace`; install with `helm -n <namespace>`): namespace of the portal/controller, Account key Secrets, OIDC client secrets and declarative profiles/MCP servers/shared providers/skill sets; unset defaults to `fleet-system`. Account namespaces stay `fleet-<account>` |
| `portal.claudeLimitsUrl`, `portal.opencodeGoUrl`, `portal.copilotUsageUrl` | endpoints the portal asks for subscription plan limits (defaults: Anthropic's OAuth usage, OpenCode Go usage, GitHub's `https://api.{domain}/copilot_internal/user` with `{domain}` = `github.com` or the login's GHE.com enterprise); the portal needs HTTPS egress to them; `off` disables one |
| `portal.claudeProbeUrl`, `portal.claudeProbeModel` | Claude plan-limit fallback when the OAuth usage endpoint refuses (429, or 403 for `claude setup-token` tokens): a 1-token Messages API request whose `anthropic-ratelimit-unified-*` headers carry the 5-hour and weekly windows (defaults: `https://api.anthropic.com/v1/messages`, `claude-haiku-5-5`); at most one request per subscription per 5 minutes while the Usage page is open; `off` disables it |
| `machine.maxMachinesPerUser` | machine (`count/statefulsets.apps`) quota per account (unless `machine.quotaMachineCount: false`) and the portal's machine limit; `limits.cpu`/`limits.memory` are this × (`machine.maximums` + pod overhead + `backup.quotaHeadroom` while backups are on); the pod overhead is the largest `overhead.podFixed` of the machines' RuntimeClasses, at least 1 CPU / 2 GiB |
| `machine.quotaMachineCount` | `FLEET_QUOTA_MACHINE_COUNT` (true): put `count/statefulsets.apps` = `maxMachinesPerUser` (or the account's `maxMachines`) into the account quota. An account at its limit keeps that quota at 100 %, so kube-prometheus-stack's default `KubeQuotaFullyUsed` alert fires permanently (e.g. with `maxMachinesPerUser: 1`); `false` leaves the count out, keeps `limits.cpu`/`limits.memory` unchanged and removes the count from existing quotas at the next account reconcile. With `false` the machine count is enforced **only by the portal**: someone creating `Machine` objects directly (kubectl, GitOps) is not stopped by the quota |
| `machine.minFreeDiskPercent` | `FLEET_DEFAULT_MIN_FREE_DISK_PERCENT` (33, 1–90): automatic workspace cleanup, always on. When a task starts and less than this share of the machine's workspaces disk is free, `fleet-agent` deletes idle workspaces until it is free again. A profile's `minFreeDiskPercent` overrides it; the controller passes the value to the machine as `FLEET_AGENT_MIN_FREE_PERCENT` |
| `machine.dockerPruneUnusedDays` | `FLEET_DEFAULT_DOCKER_PRUNE_UNUSED_DAYS` (5, 0–365, 0 = off): automatic Docker prune. At the cleanup above (and also when Docker's data disk is below the threshold), `fleet-agent` first removes Docker containers, images, build cache and networks not used for this many days, never volumes, and does not stop early ([portal.md](portal.md), automatic Docker prune). A profile's `dockerPruneUnusedDays` overrides it; the controller passes the value as `FLEET_AGENT_DOCKER_UNUSED_DAYS` |
| `machine.maximums.*` | per-machine CPU/memory/data maximum a user may pick |
| `storage.reclaimPolicy` | `Retain` (default) keeps volumes of deleted machines, `Delete` removes them with the machine |
| `storage.layout` | `FLEET_STORAGE_LAYOUT` (`split` default, `home-data`, `single`): `split` gives each machine separate `home`, `data` and `docker` PVCs; `home-data` gives it `home` and `data` PVCs with Docker data in `/data/docker` (data PVC sized `data` + `docker` while Docker is enabled, no `docker` PVC); `single` gives one `<machine>-data` PVC holding all three, sized as the sum of `storage.sizes.home` + `data` + `docker` (docker only while Docker is enabled). In Block data mode the single disk is `/dev/data-disk` formatted at `/data` with `/data/home` bind-mounted at `/home/agent`; Docker data is `/data/docker` on it. Installation-wide and fixed for new PVCs: changing it later does not migrate existing volumes (backup/restore or recreate machines). In `single` layout use `data` in `backup.volumes` to back up the whole machine disk |
| `handoff.mode` | `FLEET_HANDOFF_MODE` (`rwx` default, `rwo`, `local`, `off`), installation-wide and fixed for the deployment — no per-account override in the admin UI and no mode switching; changing it later needs a fresh deployment and restore from backup. `rwx` = ReadWriteMany PVC `handoff`; `rwo` = ReadWriteOnce PVC `handoff-rwo` (`storage.handoffRwoStorageClassName` / `FLEET_HANDOFF_RWO_STORAGE_CLASS`, empty = `storage.storageClassName`), all machines of the account on one node — that node must fit them all (`maxMachines` × machine size); `local` = per-machine ledger in `/data/handoff`, handoff only within one machine; `off` = no handoff |
| `storage.handoffStorageClassName`, `storage.sizes.handoff`, `handoff.retention`, `handoff.maxRuns`, `handoff.directMaxTokens`, `handoff.pvcLabels`, `handoff.pvcAnnotations` | per-account ReadWriteMany `handoff` PVC (mounted at `/mnt/fleet-handoff` in every machine), retention/pruning of handoff records and bundles, installation default for the Agents page direct-handoff threshold (`FLEET_HANDOFF_DIRECT_MAX_TOKENS`), optional PVC labels/annotations for backups; the storage class must support `ReadWriteMany` |
| `retention.volumes` | how long kept volumes survive a deleted machine (`0` = forever); overwritable per account (`Account.spec.retention.volumes`) |
| `retention.taskDirs*` | daemon GC of task directories (`MULTICA_GC_*`): each value is the default **and the maximum**. Users may set shorter values on the Account page (`Account.spec.retention.taskDirs`); the controller always uses the lower of the user's and the installation's value, so lowering an installation value later also shortens longer user values |
| `retention.auditLog` | audit JSONL retention |
| machine profile env | `fleet-agent`: `FLEET_AGENT_USAGE_CACHE_SECONDS` (plan limits per credential, 300), `FLEET_AGENT_CLAUDE_LIMITS_URL` / `FLEET_AGENT_OPENCODE_GO_URL` / `FLEET_AGENT_COPILOT_USAGE_URL` (`off` disables), `FLEET_AGENT_CLAUDE_PROBE_URL` (Messages API fallback, `off` by default), `FLEET_AGENT_PROFILE_SYNC_SECONDS` (5); workspace scan: `WEBUI_PROTECT_WORKSPACES`, `WEBUI_ACTIVITY_GRACE`, `WEBUI_BLIND_GRACE`, `WEBUI_TRASH`, … |
| machine handoff env | `AGENT_SANDBOX_HANDOFF=auto\|indirect\|off`; `AGENT_SANDBOX_HANDOFF_TIMEOUT` (60 s, task start), `AGENT_SANDBOX_HANDOFF_PUSH_TIMEOUT` (300 s, task end), `AGENT_SANDBOX_HANDOFF_DIR` (`/mnt/fleet-handoff`), `HANDOFF_DIRECT_MAX_TOKENS` (per-agent field), `FLEET_HANDOFF_DIRECT_MAX_TOKENS` (installation default 150000). `REOPEN_ON_COMMENT=off` (agent profile or machine env) turns off reopening a `done` issue for the run (on by default, HOME-131). Handoff and reopen errors go to `<handoff>/errors.jsonl`. |
| `portal.auditLog.enabled` | audit log on a PVC; off = log output only |
| `portal.auditLog.maxFileSize`, `portal.auditLog.maxTotalSize` | audit JSONL segment rotation size (`64Mi`) and directory cap (`512Mi`, `0` = no cap); keep the cap below the PVC size |
| `machineProfiles` (`kubectl apply`) | what machines run; the portal never writes them |

Agent profiles are per account and are managed in the UI; they end up in a Secret in `fleet-system`
and are copied into `fleet-<account>` by the controller. MCP servers are `McpServer` resources in
`fleet-system` (`kubectl -n fleet-system get mcpservers`); `spec.groups`
lists the OIDC groups that may use one (the provider's `groups` claim, refreshed at login).

Shared skill sets are `SharedSkillset` resources in `fleet-system` (`kubectl -n fleet-system get
sharedskillsets`, short `fss`): `spec.description`, `spec.groups` (empty = everyone) and either
`spec.skills`, a map of skill name to markdown content, or `spec.source.git` (mutually exclusive).
Shared set names cannot start with `user-` (reserved for users' own sets, which agent profiles pick
as `user-<name>`). The controller resolves the allowed sets into each account's `env-profiles`
Secret (`shared-skillsets`); the portal shows them read-only on the Skills page's "Shared skill
sets" tab and lists them for selection in agent profiles only for users in one of the groups.
Changing an inline `SharedSkillset` reconciles every account and reaches running machines within
seconds.

Inline skills use letters, digits, `_ - .`, at most 64 characters; limits are 256 KiB per skill and
200 skills per set. A Git-backed set is synced by the controller:

- `spec.source.git.url`: HTTPS Git URL (no credentials in the URL); `ref` (branch, tag or commit;
  empty = the remote default branch), `path` (subdirectory; empty = repository root), `interval`
  (duration like `30m`/`1h`; default `1h`, minimum `1m`).
- Optional login for private repositories: `spec.source.git.auth.secretRef.name` points to a Secret
  in `fleet-system` with either `username` + `password` (HTTP Basic; the password is the personal
  access token) or `bearer`. Omit `auth` for a public repository.
- Layout: markdown files under `path` follow the same naming rules as uploads (`<skill>.md` ->
  `<skill>`, `<dir>/SKILL.md` -> `<dir>`, otherwise the front matter `name:`). Non-markdown files
  and symlinks are ignored; invalid or duplicate skill names fail the sync. Limits as above plus a
  ~900 KiB limit for the whole resolved set.
- The controller image ships `git`; fetches are non-interactive HTTPS, with credentials passed via
  a host-scoped Git header (never logged or stored in the CR). The controller needs egress to the
  Git host; the chart's `caBundle` (`SSL_CERT_FILE`) is honored.
- Resolved content is cached in the `shared-skillset-<name>` ConfigMap in `fleet-system` (owned by
  the `SharedSkillset`). Status shows `resolvedRef`, `resolvedCommit`, `lastCheckedAt`,
  `lastSyncedAt`, `skillCount` and a `Synced` condition; a failed sync keeps the last good content
  and retries within 5 minutes. Deleting a Git-backed set or switching it back to inline removes
  the cache.

Example Git-backed set and auth Secret:

```bash
kubectl -n fleet-system create secret generic skills-git-auth \
  --from-literal=username=x-access-token \
  --from-literal=password="$GITEA_TOKEN"
```

```yaml
apiVersion: fleet.multica-community.github.io/v1alpha1
kind: SharedSkillset
metadata: {name: gitdocs, namespace: fleet-system}
spec:
  description: Team skills from Git
  groups: [developers]               # empty: every user
  source:
    git:
      url: https://gitea.example/org/skills.git
      ref: main                      # optional; empty = remote default branch
      path: skills                   # optional; empty = repository root
      interval: 1h                   # optional; default 1h, minimum 1m
      auth:
        secretRef: {name: skills-git-auth}   # omit for a public repository
```

`kubectl -n fleet-system get fss` shows the description, groups and source; `kubectl -n
fleet-system describe fss gitdocs` shows the sync conditions and commit.

Shared agent profiles are `SharedAgentProfile` resources in `fleet-system` (`kubectl -n fleet-system
get sharedagentprofiles`, short `fap`): `spec.description`, `spec.groups` (empty = everyone),
`spec.envSets` (`SharedEnvSet` names, highest priority first), `spec.mcpServers` (admin `McpServer`
names) and `spec.skillsets` (`SharedSkillset` names). Names are lowercase DNS labels of at most 30
characters and cannot start with `user-` (users' own profiles go by `user-<name>`). Profiles hold
no variables themselves (HOME-128, no migration: `spec.vars`/`spec.secretVars` of older resources are
dropped by the API server; move them into a `SharedEnvSet`).

Shared env sets are `SharedEnvSet` resources in `fleet-system` (`kubectl -n fleet-system get
sharedenvsets`, short `fes`): `spec.description`, `spec.groups` (empty = everyone), `spec.vars` (shown
to users) and `spec.secretVars` (`VAR: {name, key}` of a Secret in `fleet-system`; users only see the
name). Names follow the profile rules; variables cannot be ones the machine sets itself (`FLEET_*`,
`MULTICA_*`, …). The controller expands the env sets a profile picks into the profile's variables in
the account's `env-profiles` with the Secret values filled in (a missing Secret/key leaves the
variable unset and logs a warning); when two sets give a variable different values, the one listed
first wins. Agents pick the profiles on the Agents page. Changing a profile, an env set or one of
their Secrets reconciles every account.

Shared user groups are `SharedUserGroup` resources in `fleet-system` (`kubectl -n fleet-system get
sharedusergroups`, short `fug`): `spec.description`, `spec.groups` (OIDC groups whose users may share
agents with it; empty = everyone) and `spec.members` (Multica users by email, at most 200). Names
cannot start with `user-` (users' own groups go by `user-<name>`). A user shares an agent with one
group (or keeps it private) on the Agents page; the account controller then sets the agent's Multica
invocation permission to `public_to` with one `member` target per member found in the agent's
workspace (members not in the workspace, including workspace guests, are skipped and named in the
Account's `AgentSharing` condition; the owner is always left out, so a group with nobody else keeps
the agent private — reason `NobodyToShareWith`, also shown on the Agents page). Changing the resource reconciles every account.

Pi and Oh My Pi model providers are `PiSharedProvider` resources in `fleet-system`
(`kubectl -n fleet-system get pisharedproviders`). Each provider has `spec.groups` (empty = everyone),
`displayName`, `description`, `baseUrl`, `api`, `compat`, a hand-maintained `models` list (`id`,
`name`, `reasoning`, `input`, `cost`, `contextWindow`, `maxTokens`), and one of:
- `apiKeySecretRef: {name, key}` pointing at a Secret in `fleet-system` (recommended): the controller
  resolves the key into the account's generated `shared_<name>` env profile as
  `FLEET_PI_<NAME>_KEY`; the key is never written into `models.json` or shown in the web UI. Rotating
  the Secret is watched and reaches running machines within a few seconds.
- `apiKey`: a literal key, or an environment placeholder `$LLM_API_KEY` / `${LLM_API_KEY}`. Pi expands
  `$VAR`/`${VAR}` from its environment while OMP expects the bare variable name; the controller
  writes the right syntax to each CLI's catalog. For a placeholder, put the variable in the machine's
  `MachineProfile` env or an agent profile (or use `apiKeySecretRef`); `agent-env-profile`
  (`fleet-agent env-profile`) adds the
  selected provider's placeholder variable to `AGENT_SANDBOX_PASS_ENV` when it is present in the pod
  env, and discovery probes get all allowed providers' placeholder variables.

The controller merges all providers matching an account's groups into two entries of the profiles
Secret: `pi-providers` and `omp-providers`. `fleet-agent` (its profile sync) writes them to `~/.pi/agent/models.json` and `~/.omp/agent/models.yml` (OMP reads
only `models.yml` after its first run; JSON is valid YAML), so the provider and its models appear in
model discovery and tasks. `cost`, when given, is written with all four fields (`input`, `output`,
`cacheRead`, `cacheWrite`, missing ones as `0`) because Pi 1.10 rejects the whole file otherwise.
Changing a `PiSharedProvider` reconciles every account and reaches running machines within a few
seconds. On the Agents page users can pick an allowed shared provider in the Subscription dropdown (required on new agents; the group is hidden when the CLI has none)
(only for Pi/Oh My Pi) and then one of its models (always the CRD catalog, so a newly added model is offered right away)
without a personal subscription. A `MachineProfile.spec.files` mount at the same path still shadows
the generated catalog.

The web UI shows no example manifests (no credentials or placeholders in the UI). Examples:

```yaml
apiVersion: fleet.multica-community.github.io/v1alpha1
kind: MachineProfile
metadata: {name: default, namespace: fleet-system}
spec:
  description: Standard machine with Docker
  image: ghcr.io/lgtm-collective/multica-fleet-machine:main
  docker: {enabled: true}
  maxConcurrentTasks: 4
  minFreeDiskPercent: 33               # empty: machine.minFreeDiskPercent
  dockerPruneUnusedDays: 5             # empty: machine.dockerPruneUnusedDays; 0 = off
  resources: {cpuLimit: "8", memoryLimit: 16Gi}
  storage: {data: 100Gi}
---
apiVersion: fleet.multica-community.github.io/v1alpha1
kind: McpServer
metadata: {name: gitea, namespace: fleet-system}
spec:
  description: Gitea issues and pull requests
  groups: [developers]                 # empty: every user
  command: gitea-mcp                   # stdio; or url: https://... (http/sse)
  args: [-t, stdio]
  env:
    GITEA_HOST: https://git.internal
    GITEA_ACCESS_TOKEN: "${GITEA_TOKEN}"  # from the agent's profiles, per task
---
apiVersion: fleet.multica-community.github.io/v1alpha1
kind: PiSharedProvider
metadata: {name: gateway, namespace: fleet-system}
spec:
  displayName: Internal gateway
  description: Internal LLM gateway
  groups: [developers]                 # empty: every user; matching providers are merged
  baseUrl: https://llm.${SECRET_DOMAIN}/v1
  api: openai-completions              # Pi talks to the gateway as OpenAI-compatible
  apiKeySecretRef: {name: gateway-key, key: token}  # Secret in the system namespace; or apiKey: $LLM_API_KEY
  compat: {supportsDeveloperRole: false}
  models:
    - id: qwen3-coder
      name: Qwen3 Coder
      reasoning: false
      input: [text]
      cost: {input: 0, output: 0, cacheRead: 0, cacheWrite: 0}
      contextWindow: 128000
      maxTokens: 16384
---
apiVersion: fleet.multica-community.github.io/v1alpha1
kind: SharedSkillset
metadata: {name: devops, namespace: fleet-system}
spec:
  description: Shared DevOps skills   # inline; see above for a Git-backed set
  groups: [developers]                 # empty: every user
  skills:
    terraform-review: |
      ---
      name: terraform-review
      description: Review Terraform plan changes
      ---
      # Terraform review
      Check plan output, state drift and destructive changes.
---
apiVersion: fleet.multica-community.github.io/v1alpha1
kind: SharedEnvSet
metadata: {name: gitea, namespace: fleet-system}
spec:
  description: Gitea access
  groups: [developers]                 # empty: every user
  vars: {GITEA_URL: https://gitea.example}
  secretVars:
    GITEA_TOKEN: {name: team-gitea, key: token}   # Secret in fleet-system
---
apiVersion: fleet.multica-community.github.io/v1alpha1
kind: SharedAgentProfile
metadata: {name: team-gitea, namespace: fleet-system}
spec:
  description: Gitea access for developers
  groups: [developers]                 # empty: every user
  envSets: [gitea]                     # highest priority first
  mcpServers: [gitea]
  skillsets: [devops]
---
apiVersion: fleet.multica-community.github.io/v1alpha1
kind: SharedUserGroup
metadata: {name: reviewers, namespace: fleet-system}
spec:
  description: Code reviewers
  groups: [developers]                 # who may share agents with it; empty: every user
  members: [alice@example.com, bob@example.com]   # Multica users by email
```

### Egress presets

`MachineProfile.spec.egress` controls the machine's `<machine>-egress` NetworkPolicy. It is empty
by default, which keeps the previous allow-all egress behavior. Each preset becomes one
NetworkPolicy egress rule; rules are unioned, and the account namespace's `allow-dns` policy
remains active. This is L3/L4 policy, so destinations are CIDR blocks or label selectors, not
hostnames.

```yaml
apiVersion: fleet.multica-community.github.io/v1alpha1
kind: MachineProfile
metadata: {name: restricted, namespace: fleet-system}
spec:
  image: ghcr.io/lgtm-collective/multica-fleet-machine:main
  docker: {enabled: true}
  egress:
    - name: multica-and-gateway
      to:
        - ipBlock: {cidr: 10.20.0.0/16}
      ports:
        - {protocol: TCP, port: 8080}
        - {protocol: TCP, port: 4000}
    - name: github
      to:
        - ipBlock: {cidr: 140.82.112.0/20}
        - ipBlock: {cidr: 143.55.64.0/20}
      ports:
        - {protocol: TCP, port: 443}
    - name: internet-https
      to:
        - ipBlock: {cidr: 0.0.0.0/0, except: [10.0.0.0/8, 192.168.0.0/16]}
      ports:
        - {protocol: TCP, port: 443}
    - name: in-cluster-cache
      to:
        - namespaceSelector: {kubernetes.io/metadata.name: fleet-system}
          podSelector: {app: cache}
      ports:
        - {protocol: TCP, port: 6379}
    - name: same-namespace-redis
      to:
        - podSelector: {app: redis}
```

- `to` is a list of peers; each peer is either `ipBlock` (`cidr`, optional `except` CIDRs that
  must be inside it) or `namespaceSelector`/`podSelector` label maps (`podSelector` alone selects
  pods in the machine's own namespace; an empty `{}` selector matches all). A peer cannot mix
  `ipBlock` with selectors.
- `ports` is a list of `{protocol, port}`: protocol defaults to `TCP` (`TCP`, `UDP`, `SCTP`);
  omit `port` to allow all ports of that protocol. An empty `to` allows every destination and an
  empty `ports` allows every port, so `- name: all` is an explicit allow-all preset.
- Preset names must be non-empty and unique in the profile. Invalid profiles are rejected with
  `ProfileInvalid` and shown with the reason on the portal's profiles page.
- Changes are applied by the controller every reconcile (no machine restart needed). When
  restricting egress, include the Multica server, container registries, git hosts, LLM gateways
  and any other service your agents use; otherwise the daemon or tasks lose connectivity. Verify
  with `kubectl -n fleet-<account> get netpol <machine>-egress -o yaml`.

Subscription OAuth login files are shared per subscription on one machine
(`/data/fleet-subscriptions/<cli>_<name>/auth.json`, tied to the machine they were taken from); the
portal shows "login expired – log in again on <machine>" when the token expired. Machines use
per-machine `ReadWriteOnce` volumes by default, so sharing one OAuth login across several machines
needs a shared `ReadWriteMany` volume (not wired in); API keys and `claude setup-token` tokens avoid
that limitation.

## Upgrade

1. Bump `controller.image.tag` / `portal.image.tag` (CI publishes `main` and `sha-<short>`; pin the
   `sha-` tag in production) and `helm upgrade`.
2. The machine image is only pulled when a machine restarts: bump `MachineProfile.spec.image` (or
   the default `FLEET_MACHINE_IMAGE`) and the change becomes a pending update, applied as soon as no task
   runs on the machine.
3. CRDs: `helm upgrade` does **not** update CRDs. After a version with changed CRDs, apply
   `charts/multica-fleet/crds/crds.yaml`
   (`kubectl apply -f charts/multica-fleet/crds/crds.yaml`). The Rust test
   `chart_crds_up_to_date` keeps that file generated from the types.

4. Controller Secret access (namespaced since HOME-101): the chart no longer grants the controller
   Secrets cluster-wide. After the upgrade the controller binds itself in each `fleet-<account>`
   namespace on that account's next reconcile (right after start); until then a Machine reconcile of
   that account may log a `forbidden` Secret error and retries. Check with
   `kubectl auth can-i get secrets -n kube-system --as system:serviceaccount:<ns>:<release>-controller`
   (`no`) and `kubectl get rolebinding -A -l app.kubernetes.io/managed-by=multica-fleet-controller`.
   The admission policies `<release>-controller-rolebindings` and
   `<release>-controller-statefulsets` need Kubernetes ≥ 1.30; without them the chart still works,
   only those guards are missing. The StatefulSet policy limits the controller to creating, updating
   and deleting StatefulSets only in `fleet-*` account namespaces (not the system namespace).

Machines keep running through portal/controller upgrades; only the machine image change restarts
them.

## Machine image prefetch

Machine images are large; the first start of a machine (or an update to a new image) on a node waits
for the pull. Admin → tab "Machine images" lists every image in use (all `MachineProfile` images and
`FLEET_MACHINE_IMAGE`) with a **Prefetch** button each and **Prefetch all** on top. Prefetching an image
applies one DaemonSet `machine-image-prefetch-<hash>` in `fleet-system`: a single `sleep infinity`
container of 1m CPU / 8Mi with `imagePullPolicy: Always`, which pulls the image onto every Linux node
and keeps the pod — and so the image — there, protected from the kubelet's image GC. It tolerates all
taints. Click again after a new image was published (moving tags like `:main` are pulled again);
**Remove** (per image, or **Remove all**) deletes the DaemonSet(s). The page shows how many nodes are
done per image. The portal's Role allows `get/list/patch/delete` on DaemonSets in `fleet-system` (the
names depend on the image, so no `resourceNames`). Kata runtime classes use the images the node's
containerd pulled; with a confidential guest-pull setup nothing can be prefetched on the host.

## Data volume in block mode

Under Kata (QEMU) every filesystem PVC reaches the guest through virtio-fs, and every file operation
crosses the VM boundary. `/data` holds the task workspaces (`MULTICA_WORKSPACES_ROOT=/data/workspaces`),
temp directories (`MULTICA_AGENT_TEMP_BASE=/data/tmp`) and the repo cache, so builds and tests pay for
it: creating 20,000 files took 22 s on a virtio-fs `/data` against 0.2 s on `/dev/shm`. With
`storage.dataVolumeMode: Block` (`FLEET_DATA_VOLUME_MODE`) the controller creates `<machine>-data`
with `volumeMode: Block` in `storage.dataStorageClassName` (`FLEET_DATA_STORAGE_CLASS`; empty =
`storage.storageClassName`), passes it as `/dev/data-disk` (`FLEET_DATA_DEVICE`) instead of mounting
it, and the image formats it ext4 on first use and mounts it at `/data` inside the VM — the same way
as the Docker disk. Only a provably blank device is formatted (`fleet_disk_probe` in `fleet.sh`): no
signature found by `blkid -p`, the first 4 KiB read back as zeros and no ext4 backup superblock at
block 32768. A device that cannot be read, holds an unknown signature or leftover data, or whose
primary superblock is damaged is left untouched: the entrypoint logs `WARN: ... not formatting it`
and the machine starts with `/data` on the image (not persistent) or Docker data on `/data`. Repair
or clear such a device by hand (`e2fsck -b 32768`; a new volume with leftovers:
`dd if=/dev/zero of=<dev> bs=4096 count=1`) and restart the machine. Check on a machine: `findmnt /data` shows ext4 on `/dev/data-disk`, and with
Docker `findmnt /data/docker` the Docker disk on top of it;
`cd /data && time sh -c 'mkdir -p b && for i in $(seq 20000); do : > b/$i; done; rm -rf b'` drops
from ~22 s to under a second.

- **Requirements**: a storage class that supports `volumeMode: Block` (e.g. a ZFS zvol class) and a
  Kata runtime class. The installation default applies to profiles on a Kata runtime class only
  (others keep `Filesystem`); a profile can set `spec.storage.dataVolumeMode` (`Filesystem` |
  `Block`), and `Block` on a non-Kata runtime class makes the profile invalid. Mounting the device
  needs a privileged container, which is privileged inside the VM only.
- **Existing machines** keep their data volume: `volumeMode` is immutable, so the controller keeps
  building the pod for the existing volume's mode and reports the difference as condition
  `DataVolumeMode=False` (`ModeMismatch`); nothing fails. To switch, recreate the data volume —
  its contents are lost (checkouts, temp files and the repo cache are rebuilt; `/home/agent` is not
  touched): pause the machine, `kubectl -n fleet-<acc> delete pvc <machine>-data`, resume it. The
  controller creates the new volume in the wanted mode.
- **Resize**: growing `storage.data` expands the PVC as before (the class must allow expansion); the
  image runs `e2fsck -p` and `resize2fs` on every start, so the filesystem grows at the next restart.
- **Backup**: `data` is not in `backup.volumes` by default; file-level movers (restic) cannot read a
  block volume, so keep it out with `Block`.
- **ZFS zvols**: set `primarycache=metadata` on the zvols (class parameter or parent dataset), so the
  same data is not cached twice, in the guest's page cache and in the host's ARC.

## Single-disk and two-volume layouts

`storage.layout: split` (default, `FLEET_STORAGE_LAYOUT`) keeps the historical per-machine PVCs:
`<machine>-home`, `<machine>-data` and (with Docker) `<machine>-docker`. With
`storage.layout: single` the controller creates one `<machine>-data` PVC instead, sized as
`storage.sizes.home` + `storage.sizes.data` + `storage.sizes.docker` (the Docker share only while
Docker is enabled; profile overrides of those sizes are summed the same way).

- **Filesystem data mode**: the PVC is mounted at `/data`, and the same volume with `subPath: home`
  at `/home/agent`. Docker data stays at `/data/docker` inside it; no Docker block device is
  created.
- **Block data mode**: the one PVC has `volumeMode: Block` (class `storage.dataStorageClassName`,
  else `storage.storageClassName`) and is passed as `/dev/data-disk`; the image formats ext4 and
  mounts it at `/data`, then bind-mounts `/data/home` at `/home/agent` (`FLEET_HOME_ON_DATA`).
  Any Kubernetes file mounts already under `/home/agent` (profile files) are cloned into
  `/data/home` first and attached with the recursive bind, so they are not hidden. Docker data is
  `/data/docker` on the same ext4; the Docker disk below is not used.
- **Requirements**: the usual RWO storage class (supports expansion); no separate block-mode class
  for Docker is needed. Block data mode still needs a block-capable class and a Kata runtime class.
- **Backups/retention**: the single PVC is the machine's `data` volume (`<machine>-data`), so select
  `data` in `backup.volumes` to back it up and kept-volume expiry works as usual. `home` and
  `docker` volumes do not exist in this layout.
- **Two volumes (`home-data`)**: `storage.layout: home-data` keeps `<machine>-home` at
  `/home/agent` and `<machine>-data` at `/data` (Filesystem, or `/dev/data-disk` in Block data
  mode) but creates no `<machine>-docker` PVC and sets no `FLEET_DOCKER_DEVICE`: Docker data is
  `/data/docker` on the data volume, so Docker has no limit of its own and shares the space (and
  fleet-agent's free-disk cleanup) with task workspaces. The data PVC is sized
  `storage.sizes.data` + `storage.sizes.docker` (Docker share only while Docker is enabled; profile
  overrides summed the same way). No block-mode class for Docker is needed. On Kata, prefer Block
  data mode: in Filesystem mode Docker's data root goes through virtio-fs like the rest of `/data`.
  Back up `home` and `data`; `docker` does not exist in this layout.
- **Changing layout**: layout is installation-wide and applies to the PVCs the controller manages.
  Switching an existing installation does not migrate or remove old `home`/`docker` PVCs (and with
  `Retain` they stay as unreferenced volumes until deleted manually or by the retention sweep after
  a machine deletion). For existing machines, back up/restore or recreate the machine under the new
  layout instead of expecting a migration.

## Memory and OOM

A Kata machine's pod cgroup on the node holds the whole VM: memory limit + the RuntimeClass
`overhead.podFixed.memory`. The VM has Kata's `default_memory` (2 GiB by default) + the limit as RAM,
and every page the guest touched once stays allocated on the node (QEMU shmem; Kata does not hand
it back unless free page reporting is on). Without a fix the guest outgrows the pod cgroup and the
node's OOM killer kills QEMU, which ends the machine and every task on it. Example (14 GiB machine,
overhead 1280Mi): the pod cgroup allows 15.25 GiB while the guest has 16 GiB of RAM; `dmesg` on the
node shows `oom_memcg=/kubepods.slice/…pod<uid>.slice … Killed process … (.qemu-system-x8) …
shmem-rss:15064484kB`.

The machine image therefore (`images/machine/rootfs/usr/local/lib/multica-agent-runtime/memory.sh`,
root phase of the entrypoint, privileged machines):

- **Guest RAM fit** (only with `FLEET_KATA_VM=1`, which the controller sets for runtime classes in
  `FLEET_MACHINE_KATA_RUNTIME_CLASSES`): RAM blocks above the limit + `AGENT_GUEST_MEMORY_HEADROOM`
  (default `768Mi`, `off` keeps all) are taken offline, so the guest runs out of memory before the
  pod cgroup does and the guest's own OOM killer chooses. Keep the headroom at least 1 GiB below
  the overhead: `overhead.podFixed.memory >= AGENT_GUEST_MEMORY_HEADROOM + 1Gi` (room for QEMU,
  virtiofsd, the shim and the kernel memory charged to the pod; 512 MiB was too little in practice,
  see below). With the default headroom of 768Mi the overhead must be at least 1792Mi. Raise the
  headroom per profile only together with the overhead and only while the 1 GiB gap remains:
  `env: {AGENT_GUEST_MEMORY_HEADROOM: 1536Mi}` needs an overhead of at least 2560Mi.
- **Task cgroups:** tini, the daemon, fleet-agent and rootful dockerd run in `system/`; agent CLIs
  (one cgroup each, `memory.oom.group=1`, made by the `agent-env-profile` shim), web terminal shells
  and Docker containers (rootful: `cgroup-parent /tasks/docker`; rootless: the whole dockerd) run below
  `tasks/`, whose `memory.max` is the limit − `AGENT_SYSTEM_MEMORY_RESERVE` (default `512Mi`). There is
  no budget per task: tasks share `tasks/`, and when it is full the kernel kills its largest process
  together with the rest of that task; the daemon, fleet-agent and the other tasks keep running.
- **oom_score_adj** −900 for everything the entrypoint starts; task shims and terminal shells reset
  theirs to 0.

`AGENT_MEMORY_CONTAINMENT=off` (profile env) turns all three off. Unprivileged machines (no Docker,
no block data volume) cannot write cgroupfs or sysfs: only the oom_score_adj part applies, and only
when the container has `CAP_SYS_RESOURCE`. Each step is logged at start (`memory: …` in
`kubectl logs`). Node side, also worth setting: kubelet `systemReserved`/`kubeReserved` and
`evictionHard: memory.available`, or Kata free page reporting (`reclaim_guest_freed_memory` in
`configuration-qemu.toml`, Kata ≥ 3.x), which returns freed guest memory to the node.

**Why 1 GiB between headroom and overhead.** A 12 GiB machine with overhead 1280Mi had a pod limit
of 12288 + 1280 = 13568 MiB on the node and 12288 + 768 = 13056 MiB guest RAM: 512 MiB for
everything outside guest RAM, but about 700 MiB was in use there (≈136 MiB process RSS, ≈560 MiB
kernel memory). Guest page cache fills guest RAM too, and touched pages stay charged to the pod, so
the pod reached its limit without the guest ever running out of memory: the guest's OOM killer never
acted and the node killed the whole VM.

**The overhead is fixed at pod creation.** Kubernetes copies `overhead.podFixed` from the
RuntimeClass into `pod.spec.overhead` once, when the pod is created. Container restarts, VM restarts
and node reboots reuse the pod, and the StatefulSet's pod template does not change with the
RuntimeClass, so a raised overhead never reaches a running machine by itself. The controller
compares each machine pod's `spec.overhead` with `overhead.podFixed` of its RuntimeClass (as
quantities: `2560Mi` equals `2.5Gi`; it watches RuntimeClasses and checks every round). When they
differ, the machine has a pending update (`phase: UpdatePending`, `pendingChanges: [podOverhead]`,
condition `PodOverhead` with the old and the new value):

- it waits until no task runs — never interrupted for this, no drain, no update timeout — and for a
  free update slot (`machine.maxParallelUpdates`);
- it waits until the account quota already reserves the new overhead (reason `WaitingForQuota`; the
  account reconcile raises it, see "Kept volumes and quota"), so the new pod is not refused;
- then it deletes the pod (reason `Recreating`); the StatefulSet creates it again with the new
  overhead, the PVCs stay. One deletion per pod and value: if the new pod still differs, the
  condition says `NotApplied` and nothing is deleted again (check the RuntimeClass and admission
  webhooks). A missing or unreadable RuntimeClass changes nothing.

Check a pod: `kubectl get pod <pod> -n <namespace> -o jsonpath='{.spec.overhead}'` against
`kubectl get runtimeclass <class> -o jsonpath='{.overhead.podFixed}'`; the machine shows the state in
`kubectl get machine <name> -n <namespace> -o jsonpath='{.status.conditions[?(@.type=="PodOverhead")]}'`.

## Kept volumes and quota

With `Retain`, a deleted machine's PVCs (`home`/`data`/`docker`, or just `data` in the single-disk
layout) stay in its namespace and are deleted
automatically once `retention.volumes` has passed since the deletion (the account reconcile sweeps
them at least every 10 minutes). The portal's machines page lists kept volumes with their expiry and
a "delete now" button. Kept volumes do **not** count against the account quota.

To keep the data of a specific machine forever, set `Account.spec.retention.volumes: "0"` for that
account before deleting it (or restore from a backup).

## Metrics and health

The controller serves on `controller.metricsPort` (`FLEET_CONTROLLER_LISTEN`, default `:8081`):

- `/healthz` — liveness: all reconcile loops run, and a loop that has objects reconciled within the
  last 5 minutes (machines, which requeue every minute at most) or 30 minutes (accounts, every 10
  minutes at most). A hung watch therefore restarts the pod instead of silently stopping updates.
- `/readyz` — readiness: all loops started (machine, account, skillset).
- `/metrics` — Prometheus text format, via the Service `<release>-controller-metrics`
  (`controller.metrics.service`), optionally scraped by a `ServiceMonitor`
  (`controller.metrics.serviceMonitor.enabled`) and alerted by a `PrometheusRule`
  (`controller.metrics.prometheusRule.enabled`); both need the Prometheus Operator CRDs.

| Metric | Type | Meaning |
|---|---|---|
| `fleet_accounts` | gauge | accounts the controller knows |
| `fleet_machines{phase}` | gauge | machines per phase (every phase, 0 included) |
| `fleet_machine_phase{namespace,machine,phase}` | gauge | 1 for the machine's current phase |
| `fleet_machine_active_tasks{namespace,machine}` | gauge | running tasks as the daemon reports them |
| `fleet_machine_update_waiting_seconds{namespace,machine}` | gauge | how long a pending update has waited for an idle machine |
| `fleet_machine_deleting_seconds{namespace,machine}` | gauge | how long a deletion runs (drain, pod stop, runtimes) |
| `fleet_reconciles_total{controller}`, `fleet_reconcile_errors_total{controller}` | counter | reconciles and failed reconciles per loop (`machine`, `account`, `skillset`); pending deletion steps are no errors |
| `fleet_last_reconcile_timestamp_seconds{controller}` | gauge | Unix time of the last reconcile per loop |
| `fleet_backup_objects_applied_total`, `fleet_backup_objects_failed_total` | counter | backup objects (`backup.objects`) applied / refused |
| `fleet_backup_last_success_timestamp{namespace,account,machine,volume}` | gauge | Unix time of the last successful backup of a volume (`lastSyncTime` of its backup object) |

The `PrometheusRule` alerts on: a machine `Failed` for 15 minutes, a deletion running for over 30
minutes (usually `AgentsBound`), an update waiting for over 12 hours, repeated reconcile errors, and
backup objects that cannot be applied, and a volume whose last successful backup is older than
`controller.metrics.prometheusRule.backupStaleSeconds` (default 12 h = 2 × a 6-hourly schedule). Values are per controller process: counters start at 0 after a
restart, and machine series appear after the first reconcile (within a minute).

### Portal metrics

The portal serves `/metrics` (and `/healthz`) on `portal.metricsPort` (`FLEET_PORTAL_METRICS_LISTEN`,
default `:8082`; empty turns it off) — a port of its own, so the public Service and Ingress never
expose it. The Service `<release>-portal-metrics` (`portal.metrics.service`) is scraped by an optional
`ServiceMonitor` (`portal.metrics.serviceMonitor.enabled`, Prometheus Operator CRDs). Labels are
bounded: route templates, provider ids and fixed words, never user names, machine names or IDs.

| Metric | Type | Meaning |
|---|---|---|
| `fleet_portal_build_info{version}`, `fleet_portal_start_time_seconds` | gauge | version (always 1) and Unix start time |
| `fleet_portal_http_request_duration_seconds{method,route,code}` | histogram | portal requests by route template (`/machines/{name}`; `unmatched` for unknown paths), time until the response headers |
| `fleet_portal_logins_total{provider,result}` | counter | finished OIDC callbacks: `success`, `denied` (access rules), `blocked` (account), `provider_error`, `expired` (login state), `failed` (token exchange/validation) |
| `fleet_portal_active_users` | gauge | users with a request in the last 15 minutes |
| `fleet_portal_multica_request_duration_seconds{method,route,code}` | histogram | Multica API calls (IDs in the route replaced by `{id}`); `code` is the HTTP status, `timeout` or `unreachable` |
| `fleet_portal_agent_request_duration_seconds{method,endpoint,code}` | histogram | calls to machine fleet-agents (`/v1/usage`, `/v1/terminal`, …) with the same `code` values |
| `fleet_portal_kube_errors_total{reason}` | counter | cluster API errors shown to users: `quota` (account limit) or `unavailable` |
| `fleet_portal_terminal_sessions`, `fleet_portal_terminal_sessions_total` | gauge, counter | open / opened browser terminals |

**Grafana:** `portal.metrics.grafanaDashboard.enabled: true` renders the ConfigMap
`<release>-portal-dashboard` with the dashboard *multica-fleet portal* (uid `multica-fleet-portal`;
overview, HTTP routes, logins, Multica API, fleet-agents, Kubernetes errors). Its labels
(`portal.metrics.grafanaDashboard.labels`, default `grafana_dashboard: "1"`) are what the Grafana
dashboard sidecar of kube-prometheus-stack selects; `annotations` can set a folder. Without the
sidecar, import `charts/multica-fleet/dashboards/portal.json` by hand (data source variable
`datasource`, job variable `job`). The JSON is generated by `dev/portal-dashboard.py`; edit the script,
not the JSON. Like the controller's, the values are per process and start at 0 after a restart.

## Backup

multica-fleet backs nothing up itself, but it prepares the machine volumes for **any** backup
controller (`backup.*` values, `FLEET_BACKUP_*`; off by default). Pick the volumes with
`backup.volumes` (`home`, `data`, `docker`) and then either or both of:

- **PVC labels / annotations** (`backup.pvcLabels`, `backup.pvcAnnotations`) on the selected
  volumes, and `backup.excludeLabels` / `backup.excludeAnnotations` on the other machine volumes.
  For tools that select claims themselves:

  | Tool | Values |
  |---|---|
  | K8up | `pvcAnnotations: {k8up.io/backup: "true"}`, `excludeAnnotations: {k8up.io/backup: "false"}` (K8up backs up every RWO claim unless told otherwise) |
  | Velero (CSI snapshots / data mover) | `pvcLabels: {backup: machine-home}` and a `Schedule` with `labelSelector: {matchLabels: {backup: machine-home}}` over `fleet-*` namespaces |
  | Longhorn recurring jobs | `pvcLabels: {recurring-job.longhorn.io/source: enabled, recurring-job-group.longhorn.io/backup: enabled}` |
  | snapscheduler, Kasten, Stash, … | a label their policy selects |

- **Objects per volume** (`backup.objects`): a YAML template (one or more documents) the controller
  applies for every selected PVC in the PVC's namespace, with the PVC as owner reference — they are
  deleted together with the volume (machine deleted under `Delete`, or a kept volume expired).
  Every object gets the label `fleet.multica-community.github.io/backup-of=<pvc>`. The controller
  needs RBAC for the kinds: add them to `backup.rbacRules`.

  Placeholders, written `{NAME}` or `${NAME}`:

  | Placeholder | Value |
  |---|---|
  | `NAMESPACE`, `ACCOUNT`, `MACHINE`, `VOLUME`, `PVC` | `fleet-alice`, `alice`, `web`, `home`, `web-home` |
  | `SIZE`, `STORAGE_CLASS` | the volume's effective size and storage class |
  | `SOURCE_MACHINE` | machine whose repository is meant: the machine itself here, the restore source in `backup.restore` |
  | `RESTIC_SECRET` | the restic Secret for this object: `<pvc>-restic` here |

  Prefer `{NAME}` in GitOps repositories: Flux post-build substitution rewrites `${NAME}` before
  Helm sees the values (to an empty string when the variable is unknown), so `${…}` would have to
  be escaped as `$${…}`.

  The template is checked at controller start (a broken one stops the controller with the reason).
  Objects are applied every machine round with server-side apply; failures show in the machine's
  `StorageApplied` condition and in `fleet_backup_objects_failed_total`. Objects no longer rendered
  by a changed template are not deleted: remove them with
  `kubectl delete <kind> -A -l fleet.multica-community.github.io/backup-of`.

- **restic credentials** (`backup.secretRef` + `backup.repository`): a Secret in the release
  namespace with the restic keys (`AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, `RESTIC_PASSWORD`,
  optional `AWS_DEFAULT_REGION`, …; e.g. SOPS-encrypted in git). For every selected PVC the
  controller writes Secret `<pvc>-restic` into the account namespace: those keys plus
  `RESTIC_REPOSITORY` rendered from `backup.repository` (placeholders as above). Owned by the PVC,
  labelled `backup-of`; no credentials go into the Helm values. A missing source Secret shows in
  `StorageApplied`.

- **Mover egress** (`backup.egress`): account namespaces deny all egress but DNS. With
  `backup.egress` set (same format as `MachineProfile` egress presets) the controller adds the
  NetworkPolicy `allow-backup-egress` to every account namespace, for the pods selected by
  `backup.moverPodLabels` (default `app.kubernetes.io/created-by: volsync`, VolSync's mover pods).
  Removing the value removes the policy.

- **Account namespace metadata** (`accountNamespace.labels` / `.annotations`,
  `FLEET_ACCOUNT_NAMESPACE_*`): extra metadata on every `fleet-<account>`, e.g.
  `volsync.backube/privileged-movers: "true"` so VolSync movers may run as root and keep file
  owners on restore. The controller's own labels win.

### VolSync with restic

```yaml
backup:
  volumes: [home]
  secretRef: volsync-restic
  repository: "s3:http://garage.storage.svc.cluster.local:3900/volsync/fleet/{ACCOUNT}/{SOURCE_MACHINE}-{VOLUME}"
  egress:
    - {name: s3, to: [{namespaceSelector: {kubernetes.io/metadata.name: storage}}], ports: [{port: 3900, protocol: TCP}]}
  objects: |
    apiVersion: volsync.backube/v1alpha1
    kind: ReplicationSource
    metadata: {name: "{PVC}"}
    spec:
      sourcePVC: "{PVC}"
      trigger: {schedule: "0 */6 * * *"}
      restic:
        repository: "{RESTIC_SECRET}"
        copyMethod: Clone            # or Snapshot (+ volumeSnapshotClassName)
        cacheCapacity: 1Gi
        pruneIntervalDays: 7
        retain: {daily: 7, weekly: 2, monthly: 2}
  rbacRules:
    - {apiGroups: [volsync.backube], resources: [replicationsources, replicationdestinations], verbs: [get, list, watch, create, patch, update, delete]}
accountNamespace:
  annotations: {volsync.backube/privileged-movers: "true"}
```

Without privileged movers, set `moverSecurityContext` in the template to the UID/GID of the machine
user of the image instead; otherwise the mover cannot read every file or restore the owners.

Mover pods run in the account namespace and count against its quota (`limits.cpu`/`limits.memory`, so
they need limits, e.g. VolSync `moverResources`), but not as machines: the quota counts machines as
StatefulSets, not pods. While backups are on, the controller adds `backup.quotaHeadroom` (default
2 CPU / 2 GiB, `FLEET_BACKUP_QUOTA_HEADROOM_CPU`/`_MEMORY`, `"0"` = none) per machine to the
account quota; set it to at least the mover pods' limits, so a backup of every machine fits next
to the machines even at `maxMachinesPerUser: 1`.

### Backup status

Every machine round the controller reads the status the API server returns for the applied
backup objects and writes it to `Machine.status.backups[]` per volume: `kind`/`name` of the object,
`lastSyncTime` (last successful backup), `lastSyncDuration`, `nextSyncTime`, `result` (VolSync
`latestMoverStatus.result`) and `restoredFrom` (source of a restore on create). The portal shows it on
the machine page (tab *Storage*, card *Backups*), and `fleet_backup_last_success_timestamp` exports it.
Objects without such status fields (other tools) leave the list empty.

### Restore

Restore on create (`backup.restore`, `FLEET_BACKUP_RESTORE_*`): when a selected volume's PVC does
not exist yet — a new machine, a machine recreated after its volumes were deleted, a kept volume
that expired — the controller

1. resolves the source from `Machine.spec.restoreFrom`: absent or `self` = the machine's own
   backup, `none` (or empty) = start empty, another name = that machine of the same account, alive
   or deleted (its repository stays in the bucket);
2. with `secretRef`/`repository`: writes Secret `<pvc>-restic-restore` with the *source's*
   repository;
3. applies `backup.restore.objects` (placeholders as above, `SOURCE_MACHINE` = the source,
   `RESTIC_SECRET` = `<pvc>-restic-restore`) with the **Machine** as owner;
4. creates the PVC with `dataSourceRef` = `backup.restore.dataSourceRef` (default: the first
   restore object), so a volume populator fills it before the pod can start.

If a step fails the PVC is **not** created (reason in `StorageApplied`), the next round retries: an
empty volume created by mistake would never be restored afterwards. An existing PVC is never
changed (`dataSourceRef` is immutable), so turning restore on does nothing to running machines.
After the restore the machine backs up into its **own** repository (`<pvc>-restic`), also when it
restored from another machine — two machines never write the same repository. With VolSync an empty
or missing repository gives an empty volume, so `self` is safe for brand-new machines.

The portal's *New machine* form asks for the source (`self`, `none`, or a machine name, with the
account's machines and kept volumes offered). A large restore keeps the machine starting until the
volume is populated.

```yaml
backup:
  # … as above
  restore:
    objects: |
      apiVersion: volsync.backube/v1alpha1
      kind: ReplicationDestination
      metadata: {name: "{PVC}-restore"}
      spec:
        trigger: {manual: restore-once}
        restic:
          repository: "{RESTIC_SECRET}"
          copyMethod: Snapshot
          volumeSnapshotClassName: zfspv-snapclass
          storageClassName: "{STORAGE_CLASS}"
          cacheStorageClassName: "{STORAGE_CLASS}"
          accessModes: [ReadWriteOnce]
          capacity: "{SIZE}"
          enableFileDeletion: true
          cleanupTempPVC: true
          cleanupCachePVC: true
```

Needs the `AnyVolumeDataSource` feature (GA since Kubernetes 1.33) and, for `copyMethod: Snapshot`,
a CSI driver with snapshots. The restore objects stay after the population and are deleted with the
Machine; the restic repository is never deleted by multica-fleet.

### Restore in place

`backup.restore.inPlaceObjects` (`FLEET_BACKUP_RESTORE_IN_PLACE_OBJECTS`) overwrites the existing
volumes of a machine with a backup. Admins start it on the *Admin → Machines* tab (*Restore home…* opens a dialog for the
restore settings: optional *as of* time in UTC, optional source machine); it sets `Machine.spec.restoreRequest`
(`{id, asOf, from}`), which can also be written with kubectl/GitOps. The controller then

1. stops the machine like a pause (drain, scale to 0; `status.restore.phase: Stopping`);
2. once the pod is gone, applies the template per selected volume with the Machine as owner
   (`Restoring`); extra placeholders `{REQUEST}` (the request id, used as manual trigger) and
   `{RESTORE_AS_OF}`; fields that render to `""` are dropped, so an empty *as of* means the latest
   backup. With `from` = another machine and `secretRef`/`repository`, `{RESTIC_SECRET}` is
   `<pvc>-restic-restore` with that machine's repository, otherwise `<pvc>-restic`;
3. waits until every object reports `status.lastManualSync` = the request id (VolSync's
   convention), deletes the objects (`Completed`, `status.restore.finishedAt`) and starts the
   machine again (unless it was paused before).

Progress shows in `status.restore`, the `Restore` condition and on the admin page. Removing
`spec.restoreRequest` while it runs cancels it (*Cancel restore*): the objects are deleted and the
machine starts again (`Cancelled`) — the volume may be half restored then. A failing mover keeps the
restore in `Restoring` with VolSync's last result in the message; fix the cause or cancel.

```yaml
backup:
  restore:
    inPlaceObjects: |
      apiVersion: volsync.backube/v1alpha1
      kind: ReplicationDestination
      metadata: {name: "{PVC}-restore-now"}
      spec:
        trigger: {manual: "{REQUEST}"}
        restic:
          repository: "{RESTIC_SECRET}"
          copyMethod: Direct
          destinationPVC: "{PVC}"
          restoreAsOf: "{RESTORE_AS_OF}"
          enableFileDeletion: true
          cacheCapacity: 1Gi
          cleanupCachePVC: true
```

### Forget on delete

The restic repositories stay in the bucket after their volumes are gone — that is what a new
machine restores from (`restoreFrom: <old machine>`). With `backup.forgetOnDelete: true`
(`FLEET_BACKUP_FORGET_ON_DELETE`, needs `secretRef`/`repository`) the controller instead starts Job
`<pvc>-forget` in the account namespace once a backed-up volume is deleted — with the Machine under
`storage.reclaimPolicy: Delete`, when a kept volume expires under `Retain`. It runs
`restic forget --prune` over every snapshot of the volume's repository (image `backup.forgetImage`,
default `docker.io/restic/restic:0.18.0`; credentials in Secret `<pvc>-restic-forget`, owned by the
Job; pod labels `backup.moverPodLabels`, so `allow-backup-egress` applies; requests 100m CPU / 256Mi,
limits 1 CPU / 1Gi, as the account quota refuses pods without limits) and is removed a week
after it finished. Deleting a whole account deletes its namespace and starts no Jobs.

Labels, annotations and objects never restart a machine (they are not part of the pod template).
What lives where:

- Machine `home` volume: the daemon's identity and logins, agent homes and the repo cache.
  Losing it means new runtimes and fresh logins for the CLIs.
- Machine `data` volume: task workspaces and agent data, the build cache `/data/cache` (sccache,
  shared cargo home; safe to delete).
- Multica keeps tasks, agents and conversations itself; the runtimes are re-registered by the
  daemon on start.
- Audit log PVC (`portal.auditLog`): the audit trail; snapshot it with whatever the cluster uses.

## Troubleshooting

| Symptom | Where to look |
|---|---|
| `Machine` stuck in `Pending` | `kubectl -n fleet-<acc> describe machine <name>`, conditions `Ready`, `StorageApplied`; controller log; machine detail → **Logs** tab (or its **Download log** button) for the pod's entrypoint/fleet-agent/daemon log |
| `ProfileNotFound` / `ProfileInvalid` | the `MachineProfile` must be in the system namespace (`FLEET_SYSTEM_NAMESPACE`, the Helm release namespace); Docker needs a Kata runtime class (`machine.kataRuntimeClasses`) |
| `DataVolumeMode` false (`ModeMismatch`) | the data volume's `volumeMode` differs from `storage.dataVolumeMode` / the profile; the machine keeps the old mode until the data volume is recreated (see "Data volume in block mode") |
| Update never applied | `status.pendingChanges` + `status.updateWaitingSince`; updates wait for active tasks, and `machine.maxParallelUpdates` limits parallel restarts |
| Runtime stays online after machine deletion | finalizer conditions `Deleting` — `AgentsBound` means an agent is still bound to the runtime; finish or move it, then the controller deletes it and removes the finalizer |
| Machine cannot be created | the create page maps quota refusals to a readable message; check `kubectl -n fleet-<acc> get resourcequota fleet -o yaml` |
| Claude tasks say "Not logged in" | open the agent's detail page → Environment variables and check `CLAUDE_CODE_OAUTH_TOKEN` is set: pick a Claude subscription on the agent (or an agent profile with the token). A stale saved login cannot shadow the token (the sandbox hides `.credentials.json` while a token is set) |
| Portal login redirects or 500s | client secret in the system namespace, redirect URI `<portal.url>/auth/<id>/callback`, `portal.url` must be the public URL (cookies are `__Host-` over https) |
| Portal cannot reach Multica / OIDC | NetworkPolicy, `SSL_CERT_FILE`/`caBundle` with a private CA |
| Controller restarts with a failed liveness probe | its log names the loop (`machine loop has not reconciled for …`); usually a lost watch or an API server problem |
| `repo cache: clone failed ... could not read Username` (daemon log) | expected at daemon start for private repos; for a task's `multica repo checkout` the agent needs a git credential for that host in its own environment (e.g. `GITEA_URL`/`GITEA_TOKEN` from a profile), see architecture.md "Repo cache credentials". `another checkout of <url> is running`: a second checkout of the same repo waited longer than `FLEET_GIT_GRANT_LOCK_TIMEOUT`; `ambiguous grant` should not happen (two live grants for one URL) |
| `git checkout blocked: ... not triggered by the local runtime owner` | a member other than the machine owner triggered a shared agent and the repo is not connected to the workspace GitHub App. Connect it (Workspace Settings → Code), or give the agent's profile a git token for the repo (scoped to it): the clone fallback (on by default, `AGENT_GIT_CLONE_FALLBACK=off` disables it) then clones with that token. If this error still shows, the fallback is off or the token is missing, see architecture.md "Clone fallback for shared agents" |
| `StorageApplied` false with `backup <Kind> …` | the backup kind is not installed or `backup.rbacRules` misses it |

## Cluster tests

There is no automated e2e test: the controller and portal are tested against mock Kubernetes and
Multica APIs (wiremock), and cluster behaviour is verified by hand; the fixed findings are listed in
`status.md`. `README.md` has the "Cluster test" checklist.

When running a round: bump the GitRepository/image tags, apply the current `MachineProfile`s, then
walk the checklist and write findings (severity, cause, workaround) into the issue.


## Incident: block an account

1. **Admin → Accounts** on the target account and press **Block**. Blocking always force-stops
   (skips the graceful drain and deletes the pod with grace period 0); there is no reason field or
   force-stop checkbox. The controller stops all machines of the account (volumes stay) and the
   portal denies the account's existing sessions and future logins. This blocks the fleet account
   and its machines only; disable the user or revoke their key in Multica separately if needed.
2. Confirm the account shows `blocked` on the admin page and its machines stop. If a machine
   remains after a block applied outside this form (without `forceStop`), use **Force stop now** (or
   the machine's **Delete** action as the hard fallback).
3. When safe, **Unblock** (from another admin account; an admin cannot block/unblock their own
   account). Unblocking restores portal access and leaves the machines paused; resume them from the
   Machines page (or the admin Machines tab) when appropriate.
