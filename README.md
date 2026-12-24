# multica-fleet

**Per-user [Multica](https://github.com/multica-ai/multica) machines on Kubernetes.**

Every user gets their own always-on agent machines: the stock `multica daemon` with Claude Code,
Codex, Pi and Oh My Pi, a Docker engine and Nix, each in its own Kata VM. Users run them from a web
portal with OIDC login; admins describe what a machine may be (image, CLIs, resources, network) as
Kubernetes resources and keep them in Git.

![Machines page of the portal: three machines with live phase, node, running tasks and profile](docs/screenshots/machines.png)

[Features](#features) · [Screenshots](#screenshots) · [Why](#why-this-repo-exists) ·
[How it works](#how-it-works) · [Requirements](#requirements) · [Install](#install) ·
[Troubleshooting](#troubleshooting) · [Documentation](#documentation)

## Features

**For users** (portal, see [docs/portal.md](docs/portal.md))

- **Machines** — create, edit, pause/resume, restart and delete; live phase, CPU/memory/process/network
  charts, the agent CLIs running right now with their context-window usage, pod log, workspace and disk
  cleanup, file upload and a browser terminal.
- **Agents** — create Multica agents on your machines: CLI, model picker, subscription, agent profiles,
  handoff and auto-compact thresholds, sharing with a user group; follow a run live.
- **Agent profiles** — named sets of variables (tokens, API keys), MCP servers and skill sets, merged
  per task; collisions between profiles are refused before saving.
- **Subscriptions and usage** — CLI logins (Claude Code token, API keys, login files, or a login terminal)
  and the plan-limit windows of each subscription.
- **Session handoff** — an agent CLI session can continue on another CLI or another machine of the same
  account through a shared per-account volume.

**For admins** (see [docs/operations.md](docs/operations.md))

- **Declarative** — `MachineProfile`, `McpServer`, `PiSharedProvider`, `SharedSkillset` (inline or
  synced from Git), `SharedAgentProfile` and `SharedUserGroup` are CRDs; apply them with kubectl, Flux or
  Argo CD.
- **Isolation** — one namespace per account with quota and default-deny NetworkPolicies, per-profile
  egress presets, every machine in a Kata VM.
- **Safe updates** — profile or image changes drain the daemon and restart a machine only when no task
  runs; parallel restarts are limited.
- **Operations** — admin page (accounts, machines, images, capacity), audit log, Prometheus metrics,
  optional volume backups and restore, kept volumes that expire.

## Screenshots

| Machine detail | Agents |
|---|---|
| [![Machine detail: CPU, memory, process and network charts, machine facts and two agent CLIs running with their context-window usage](docs/screenshots/machine.png)](docs/screenshots/machine.png) | [![Agents: two agents working on an issue, with CLI, model, machine, subscription and agent profiles](docs/screenshots/agents.png)](docs/screenshots/agents.png) |
| **Agent profiles** | **New machine** |
| [![Agent profiles: own profiles with variables and MCP servers, and a read-only shared profile from the admins](docs/screenshots/agent-profiles.png)](docs/screenshots/agent-profiles.png) | [![New machine: a name and one of the admin-defined machine profiles](docs/screenshots/new-machine.png)](docs/screenshots/new-machine.png) |
| **Machine profiles** | |
| [![Machine profiles: read-only list of the admin-managed profiles with image, runtime class, Docker, egress, CLIs and resources](docs/screenshots/machine-profiles.png)](docs/screenshots/machine-profiles.png) | |

The screenshots show the real portal against mocked Kubernetes, Multica and machine APIs with sample
data; [docs/development.md](docs/development.md#screenshots) explains how to regenerate them.

## Why this repo exists

Multica has no native Kubernetes story today. Its execution model is a **daemon on a machine** that claims
tasks and spawns the agent CLIs locally. There is no first-party way to run agents as pods, give each
user their own runtime, or scale and manage runtimes on a cluster. This is what people running Multica
on Kubernetes (including [kagent](https://kagent.dev) users) keep asking for upstream:

- [multica-ai/multica#711](https://github.com/multica-ai/multica/issues/711) — Kubernetes-hosted
  workspace runtime (agents as pods instead of local subprocesses), plus OIDC/Keycloak SSO and MCP
  server management.
- [multica-ai/multica#12133](https://github.com/multica-ai/multica/issues/12133) — deploy the Multica
  daemon into a K8s cluster as containers, created by the Multica server.
- [multica-ai/multica#11672](https://github.com/multica-ai/multica/issues/11672) — Agent Substrate
  (kagent) as a cloud runtime provider; shows that the current limitation is that agent execution is tied
  to a long-lived daemon machine.
- [multica-ai/multica#1981](https://github.com/multica-ai/multica/issues/1981) and
  [#10583](https://github.com/multica-ai/multica/issues/10583) — an agent is bound to a single runtime;
  scaling out or failing over needs runtime pools or several runtimes per agent.

Until upstream offers this, **this repository is a temporary workaround**: it runs the stock Multica
daemon unchanged inside one permanent pod per user machine, and adds the missing management layer
around it (controller, portal with OIDC login, declarative machine profiles, MCP servers, subscriptions).
It never speaks the daemon protocol and does not patch Multica — it manages pods, volumes, logins and
settings. If upstream gains native Kubernetes runtimes, this project is expected to shrink or be retired
in favour of it.

## How it works

| Component | Runs as | Role |
|---|---|---|
| **portal** (`crates/portal`) | Deployment in the system namespace (Helm release namespace; example `fleet-system`) | OIDC login, links a user to their Multica key, all UI (machines + kept volumes, machine profiles read-only, agent profiles, subscriptions, agents with model picker, activity, direct-handoff threshold, usage, audit log, admin, terminal). Writes `Account`/`Machine` CRs and Secrets, never pods or profiles. |
| **controller** (`crates/controller`) | Deployment in the system namespace (Helm release namespace; example `fleet-system`) | Reconciles `Account` (namespace, ServiceAccount, NetworkPolicies, quota, key Secret copy, shared RWX handoff PVC, kept-volume expiry), `Machine` (PVCs with optional backup labels/objects, Service, egress policy, StatefulSet, token Secret, status, drain/update, deletion) and Git-backed `SharedSkillset` sources (periodic fetch, cache ConfigMap, sync status). Validates `MachineProfile`. Serves `/healthz`, `/readyz` and Prometheus `/metrics` on `:8081`. |
| **machine** (`images/machine`) | StatefulSet, 1 replica | Multica daemon with a user key in a Kata VM: CLIs, OmniSession, rootful or rootless Docker, Nix, Chrome/Playwright, Azure CLI (Azure DevOps PAT via `AZURE_DEVOPS_EXT_PAT`), `fleet-agent`. |
| **fleet-agent** (`crates/fleet-agent`) | process inside the machine pod | Bearer-token HTTP on `:8443`: `GET /healthz`, `/v1/status` (daemon `/health`), `/v1/disk`, `/v1/stats` (CPU/memory/processes/network history), `/v1/usage` (machine CLI plan limits), `/v1/tasks` (running CLIs, context window usage), `POST /v1/drain`, `GET /v1/terminal` (WebSocket PTY), `PUT /v1/files`, `GET /v1/login-file`, `GET /v1/login-files`, `/v1/workspaces`, `/v1/workspaces/delete`, `POST /v1/maintenance`; task-start subcommands (`env-profile`, `cold-resume`, `handoff`, `history`, `cli-proxy`, `profiles-summary`, `sync-profiles`). |

API group `fleet.multica-community.github.io/v1alpha1`:

| Kind | Scope | What it is |
|---|---|---|
| `Account` (`fa`) | cluster | one per login identity (`issuer`+`subject`) and Multica user; owns the namespace `fleet-<account>`, quota, NetworkPolicies and the copy of the key Secret |
| `Machine` (`fm`) | namespaced (`fleet-<account>`) | one machine: display name, machine profile, paused |
| `MachineProfile` (`fmp`) | namespaced, **system namespace only** | what a machine runs: image, runtime class, Docker, CLIs, parallel tasks, resources, storage sizes, env, files, node selector, tolerations, egress presets, description. Declarative: admins apply them with kubectl / GitOps; every account may use every profile; profiles elsewhere are ignored |
| `McpServer` | namespaced, **system namespace only** | an MCP server (stdio command or http/sse url, env/headers with `${VAR}` placeholders) visible to the listed OIDC `groups` (empty = everyone). Declarative only; users add visible servers to their agent profiles |
| `PiSharedProvider` | namespaced, **system namespace only** | a Pi/Oh My Pi model provider (`baseUrl`, `api`, `apiKey` or `apiKeySecretRef`, `compat`, `models`) visible to the listed OIDC `groups` (empty = everyone); matching providers are merged into the generated Pi/OMP catalogs and can be picked (with a model) on the Agents page without a personal subscription |
| `SharedSkillset` (`fss`) | namespaced, **system namespace only** | an admin-defined skill set (`description`, `groups`) whose skills are either inline (`skills: {name: markdown}`) or fetched from a Git repository (`source.git`: HTTPS URL, optional ref/path, optional auth Secret, sync interval default `1h`), visible read-only to the listed OIDC `groups` (empty = everyone); the controller resolves allowed sets into the account profiles Secret and users can pick them in agent profiles next to their own sets |
| `SharedAgentProfile` (`fap`) | namespaced, **system namespace only** | an admin-defined agent profile (`vars`, `secretVars` read from Secrets, `mcpServers`, `skillsets`) visible read-only to the listed OIDC `groups` (empty = everyone); agents pick it like an own profile |
| `SharedUserGroup` (`fug`) | namespaced, **system namespace only** | a named list of Multica users (emails) that users whose OIDC `groups` match may share agents with |

Naming: a **machine profile** (`MachineProfile`) describes the machine (VM, image, Docker, CLIs,
resources). An **agent profile** (portal page "Agent profiles"; "env profile" inside the image) is a user's named set of variables — tokens and API keys included — plus MCP servers
picked from the `McpServer`s they may see, and skill sets from their own Skills page (offered as
`user-<name>`) and the `SharedSkillset`s their groups may use. An agent uses none, one or several agent profiles; their
variables and MCP servers are merged per task, and two profiles setting one variable to different
values are refused (the portal shows the collision and does not save). A **subscription** (page "Subscriptions") is the login of one agent CLI —
e.g. a Claude Code token (`CLAUDE_CODE_OAUTH_TOKEN`); an agent uses at most one, of its own CLI.

Machine phases: `Pending`, `Starting`, `Online`, `UpdatePending`, `Draining`, `Restarting`, `Paused`,
`Failed` — see `kubectl get machines -A` and `status.conditions`.

Isolation and storage:

- Namespace per account `fleet-<account>`; default-deny ingress+egress, ingress only from the
  system namespace (Helm release namespace / `FLEET_SYSTEM_NAMESPACE`), DNS allowed. Each machine gets a `<machine>-egress` NetworkPolicy generated from its profile's
  `spec.egress` presets: empty keeps allow-all egress; non-empty restricts it to the presets'
  destinations (CIDR blocks or namespace/pod selectors) and ports. Preset rules are unioned and the
  namespace's DNS rule stays active.
- Kept volumes of deleted machines expire automatically (`retention.volumes`, default `14d`, `0` = keep
  forever), never count against the account quota, and can be deleted from the portal's machines page.
- Volumes per machine, owned by the controller (not by the StatefulSet, so they can grow):
  `<machine>-home` → `/home/agent`, `<machine>-data` → `/data`, `<machine>-docker` (block mode) →
  `/dev/docker-disk`, formatted ext4 and mounted at `/data/docker` by the entrypoint when
  `FLEET_DOCKER_DEVICE` is set. Opt-in `storage.dataVolumeMode: Block` does the same for the data
  volume (`/dev/data-disk`, ext4 mounted at `/data` inside the Kata VM): a filesystem PVC reaches a
  Kata guest through virtio-fs, which makes file operations of builds and tests ~70–100× slower
  (see docs/operations.md, "Data volume in block mode"). Opt-in `storage.layout: single` puts
  everything on one `<machine>-data` PVC whose size is the sum of the configured home, data and
  docker sizes (Docker share only while Docker is enabled): `/data` and `/home/agent` (subPath
  `home`) in Filesystem mode, or one block device formatted at `/data` with `/data/home`
  bind-mounted at `/home/agent` in Block mode; Docker data lives in `/data/docker` on that disk.
  Opt-in `storage.layout: home-data` keeps `<machine>-home` and `<machine>-data` but drops the
  Docker PVC: Docker data lives in `/data/docker` and the data PVC is sized data + docker, so
  Docker has no storage limit of its own and shares the space with the workspaces.
  The default layout `split` keeps the three separate PVCs. Layout is installation-wide; changing it
  does not migrate existing PVCs. Per account, a shared ReadWriteMany `handoff` PVC is mounted at
  `/mnt/fleet-handoff` in all machines of `fleet-<account>` for session handoff bundles,
  transcripts, repo snapshots and the run ledger (invisible inside the task sandbox).
- Updates drain through fleet-agent (`POST /shutdown` on the daemon) and are applied only when no task
  runs on the machine (or `FLEET_MACHINE_UPDATE_WAIT` has passed); there is no other update policy.
  `FLEET_MACHINE_MAX_PARALLEL_UPDATES` limits concurrent restarts. Deletion drains, stops the pod,
  then deletes the machine's runtimes through the Multica API
  (agents still bound → condition `Deleting/AgentsBound`, retried).

## Requirements

### Cluster

- Kubernetes with CRDs, server-side apply and a CNI that enforces NetworkPolicy (e.g. Cilium). The
  crate types are built against 1.33 (`k8s-openapi` feature `v1_33`).
- **Kata Containers** as runtime class `kata-qemu` on the worker nodes (`privileged_without_host_devices
  = true`, e.g. kata-deploy). Machines are privileged containers and are only safe inside that VM.
  Different class names are possible per profile; `FLEET_MACHINE_KATA_RUNTIME_CLASSES` lists the ones
  treated as Kata.
- A storage class for `home`/`data` (`ReadWriteOnce`, supports volume expansion), a **block-mode**
  class for `docker` (`volumeMode: Block`), and an RWX (`ReadWriteMany`) storage class for the
  shared per-account session-handoff volume (`storage.handoffStorageClassName`; empty = cluster
  default). Defaults: cluster default / none — set `storage.storageClassName`,
  `storage.dockerStorageClassName` and `storage.handoffStorageClassName`. With
  `storage.dataVolumeMode: Block` the data volume needs a block-mode class too
  (`storage.dataStorageClassName`). With `storage.layout: home-data` or `single` the machine disks need only
  that RWO class (and the block-mode class when `dataVolumeMode: Block`); no separate Docker block
  class is used.
- ~1 CPU / 4 GiB per idle machine (requests) plus up to 8 CPU / 16 GiB (limits) by default; 155 GiB of
  volumes per machine (5 + 100 + 50 GiB, configurable).
- An ingress controller only if you enable `portal.ingress`.

### Multica

- A reachable Multica installation (server `http://…:8080`, the app URL) and one **personal access key**
  per user, which the user pastes into the portal (or the portal creates through Multica's SSO login,
  `multicaLogin`). The portal checks with `GET /api/me` that the key
  belongs to the same email as the login (`portal.requireEmailMatch`).
- The machine image pins the Multica backend version it ships (`v0.15.0`) and `multica-client` follows
  its handlers: the server must be **`v0.15.0` or newer**. Controller and portal read the server version
  from `GET /api/config` at startup and log a warning when it is older (or unreachable).
- **Network:** not only the machines but also the **portal and controller** (pods
  `app.kubernetes.io/name: multica-fleet` in the system namespace) must reach
  `multica.serverUrl`. The controller also needs HTTPS egress to the Git hosts of Git-backed
  `SharedSkillset`s (the chart's `caBundle`/`SSL_CERT_FILE` is honored by git). A NetworkPolicy in front of the Multica backend must admit the system
  namespace (Helm release namespace / `FLEET_SYSTEM_NAMESPACE`), otherwise the key paste fails with
  "Multica is not reachable … (timed out)" after the 10 s client timeout.

### OIDC

At least one provider (Kanidm, Entra ID, Keycloak, …) with groups for access/admin. Redirect URI per
provider: `<portal.url>/auth/<provider-id>/callback`. The client secret lives in a Secret in
`fleet-system` and is read at portal startup (`portal.providers[].clientSecretRef`).

Optional, when Multica logs in through the same provider (e.g. multica-selfhosted with Kanidm):
`portal.providers[].multicaLogin` lets the portal create the user's Multica key through Multica's own
login ("Connect with SSO", optional `autoStart`) instead of a pasted key. Register
`<portal.url>/account/sso/callback` as an extra redirect URL of **Multica's** OAuth client. Multica rate
limits these logins per client IP (`RATE_LIMIT_AUTH`, default 5/min, shared by all portal users). See
[portal: Connect with SSO](docs/portal.md#connect-with-sso-optional).

Issuer behind a **private CA**: set `caBundle.configMap` (e.g. a trust-manager Bundle synced into
`fleet-system`, with `useDefaultCAs: true`); it is mounted into portal and controller and used as
`SSL_CERT_FILE`. `portal.extraEnv` / `extraVolumes` / `extraVolumeMounts` (same for `controller`) cover
anything else.

### Images

CI (`.github/workflows/ci.yml`) builds and pushes three public images to GHCR on every push to `main`,
tagged `main` and `sha-<short>`:

| Image | Contents |
|---|---|
| `ghcr.io/lgtm-collective/multica-fleet-controller:main` | distroless controller |
| `ghcr.io/lgtm-collective/multica-fleet-portal:main` | distroless portal (templates/static compiled in) |
| `ghcr.io/lgtm-collective/multica-fleet-machine:main` | Ubuntu 26.04 machine: Multica `v0.15.0`, CLIs, OmniSession, Docker, Nix, Chrome/Playwright, Azure CLI, `fleet-agent` |

The machine image (`images/machine`) is built here from public base images (Ubuntu, Nix, Node, the
Multica backend's static CLI/daemon) and the local `rootfs/`; nothing pulls, extends or runs a prebuilt
`multica-agent-runtime` image.

Pin `sha-<short>` instead of `main` for a reproducible install (`controller.image.tag`,
`portal.image.tag`, `machine.image`).

## Install

The chart can be installed in **any namespace**. Its release namespace becomes the system namespace
(passed to the controller and portal as `FLEET_SYSTEM_NAMESPACE`): it holds the `Account` key
Secrets, OIDC client secrets and shared profiles/MCP servers/skill sets. Account machine namespaces
stay `fleet-<account>`. The examples below use `fleet-system`; substitute your namespace. The chart
ships the CRDs (`charts/multica-fleet/crds/`), the controller, the portal and generated-once Secrets
(agent key, session key — kept across upgrades).

```sh
kubectl create namespace <namespace>   # e.g. fleet-system
```

1. OIDC client secret (name/key as referenced from `portal.providers`):

   ```sh
   kubectl -n <namespace> create secret generic portal-oidc-kanidm \
     --from-literal=client-secret='<oidc client secret>'
   ```

2. Values. Minimum for a working install:

   ```yaml
   # my-values.yaml
   multica:
     serverUrl: http://multica-backend.multica.svc:8080   # required
     appUrl: https://multica.example.com                  # shown to users, optional
   portal:
     url: https://fleet.example                           # required, public base URL
     providers:
       - id: kanidm
         displayName: Kanidm
         issuer: https://id.example/oauth2/openid/multica-fleet
         clientID: multica-fleet
         clientSecretRef: {name: portal-oidc-kanidm, key: client-secret}
         scopes: [openid, profile, email, groups]
         claims: {subject: sub, email: email, name: preferred_username, groups: groups}
         access: {anyGroup: ["apps@id.example"]}         # who may log in (empty = everyone)
         admins: {anyGroup: ["admins@id.example"]}       # who is an admin
     ingress: {enabled: true, tlsSecretName: fleet-tls}   # or expose the Service yourself
   machine:
     maximums: {cpuLimit: "16", memoryLimit: 64Gi, dataSize: 1Ti}  # caps users may pick
   storage:
     # layout: home-data                    # optional: home + data, Docker inside data (default split)
     # layout: single                       # optional: one disk for home+data+docker
     storageClassName: <rwo class>
     dockerStorageClassName: <block-mode class>
     # dataVolumeMode: Block                 # optional: /data as a block device (fast under Kata)
     # dataStorageClassName: <block-mode class>
     handoffStorageClassName: <rwx class>   # shared per-account handoff volume (ReadWriteMany)
   shell:
     users: true            # allow users their own terminal (admins always may)
   ```

   Every value maps to a `FLEET_*` variable of the ConfigMap `<release>-config`; `extraConfig` adds or
   overrides any `FLEET_*` variable. Full list, defaults and comments: `charts/multica-fleet/values.yaml`
   and `crates/api/src/config.rs`. `charts/multica-fleet/ci-values.yaml` is the minimal set CI lints.

3. Install and watch:

   ```sh
   helm install fleet charts/multica-fleet -n <namespace> -f my-values.yaml
   kubectl -n <namespace> rollout status deploy/fleet-controller deploy/fleet-portal
   kubectl get crd | grep fleet.multica-community
   ```

4. Machine profiles (admins, declarative — keep them in Git next to the HelmRelease):

   ```yaml
   apiVersion: fleet.multica-community.github.io/v1alpha1
   kind: MachineProfile
   metadata: {name: default, namespace: fleet-system}
   spec:
     description: Standard machine with Docker
     image: ghcr.io/lgtm-collective/multica-fleet-machine:sha-<short>
     docker: {enabled: true}      # needs a Kata runtime class
     # runtimeClassName: kata-qemu, nodeSelector, tolerations, env, files, egress: optional
   ```

   `kubectl apply -f` it (or let Flux/Argo CD do it). The portal lists profiles read-only on
   "Machine profiles" with their validation result; it has no RBAC to change them.

5. First use: open `portal.url`, log in, paste your Multica key on `/account`, then create a machine (`/`)
   and pick a profile.

6. Check a machine:

   ```sh
   kubectl get machines -A                     # phase Online, node, tasks
   kubectl -n fleet-<account> get sts,pod,pvc,netpol
   kubectl -n fleet-<account> describe machine <name>
   ```

## Cluster test

The first real cluster run is a human step (no cluster access from agent runtimes). Product-install
checklist (after this chart): portal reachable and login works; key paste creates the
`Account` and namespace `fleet-<account>` with quota/NetworkPolicy; profile + machine creation gives a
pod in `Running` with phase `Online`; runtimes appear in Multica and an agent on them runs a task;
terminal (`/machines/<name>/terminal`) and file upload work; restart of the pod keeps the runtime ids
(daemon id in `/home/agent`); pause → 0 replicas, resume → back online; update (profile change)
drains and restarts once idle; `kubectl delete machine` drains, removes the runtimes and
keeps the volumes (`storage.reclaimPolicy=Retain`). Record findings in the issue that tracks the run.

## Local development

Details, build setup and token-sparing checks: [docs/development.md](docs/development.md).

```sh
nix develop                 # cargo, rustc, rustfmt, clippy, kubectl, helm, kind, shellcheck, node, esbuild, python3, jq
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked          # unit + wiremock tests: no cluster needed
```

- CRDs are generated: `cargo run -p api --bin crdgen > charts/multica-fleet/crds/crds.yaml`
  (a test fails when the file is stale).
- Chart: `helm lint charts/multica-fleet -n fleet-system -f charts/multica-fleet/ci-values.yaml`.
- Shell scripts: `shellcheck -x -P images/machine/rootfs/usr/local/lib/multica-agent-runtime` over
  `images/machine/rootfs/usr/local/bin/{entrypoint.sh,agent-sandbox,fleet-history,agent-env-profile,multica-cold-resume,runtime-doctor}`,
  the runtime `*.sh` files, shim directories and `dev/build-jobs.sh`.
- Images, built from the repository root:

  ```sh
  docker build -f images/controller/Dockerfile -t multica-fleet-controller .
  docker build -f images/portal/Dockerfile -t multica-fleet-portal .
  docker build --build-context fleet=. -f images/machine/Dockerfile -t multica-fleet-machine images/machine
  ```
  The machine image is several GB to pull and slow to build locally — prefer letting CI build it.

## CI

`.github/workflows/ci.yml` runs on pushes to `main` and on pull requests: `rust` (fmt, clippy, tests),
`deny` (`cargo deny`), `chart-and-scripts` (`helm lint`/`helm template`, shellcheck), image builds on
pull requests (never pushed) and image builds + pushes on `main` (`sha-<short>`, then `:main` after all
checks pass). Job details: [docs/development.md](docs/development.md#ci).

Dependency updates: `renovate.json` (needs the Renovate GitHub app on the repository) groups Rust
crates, GitHub Actions, Dockerfile base images and the machine image's `# renovate:` tool versions
into weekly PRs. Renovate PRs auto-merge (`automerge` + `platformAutomerge` using GitHub's native
auto-merge); `main` branch protection requires the `rust`, `deny`, `chart-and-scripts` and all three
`images` checks before merging, without requiring branches to be up to date first (parallel
Renovate PRs do not invalidate each other's passing checks). `.github/workflows/renovate-automerge.yml`
enables GitHub auto-merge (squash) on every non-draft Renovate PR in this repository, including
config-migration PRs, so it merges as soon as its required checks are green. `# renovate-digest:` versions (gh, Oh My Pi: version + SHA256) stay
manual.

## Troubleshooting

| Symptom | Cause / fix |
|---|---|
| `Machine` condition `WrongNamespace` | `Machine`s belong in `fleet-<account>`, never elsewhere. |
| `ProfileNotFound` / `ProfileInvalid` | Apply the `MachineProfile` in the system namespace (`FLEET_SYSTEM_NAMESPACE`, the Helm release namespace; example `fleet-system`); profiles in other namespaces are ignored. Docker needs a Kata runtime class (`FLEET_MACHINE_KATA_RUNTIME_CLASSES`). The portal's "Machine profiles" page shows why a profile is invalid. |
| Machine has no egress (daemon offline, registries/LLM unreachable) | `MachineProfile.spec.egress` presets replaced the allow-all rule: check `kubectl -n fleet-<account> get netpol <machine>-egress -o yaml` and include the Multica server, registries, git hosts and LLM gateway as CIDRs/selectors and ports (`docs/operations.md` → "Egress presets") |
| Pod `Pending` | No node with the runtime class (`kubectl get runtimeclass`), block-mode class missing (`docker` PVC stays `Pending`) or not enough CPU/memory for the requests. |
| `ImagePullBackOff` | The `main` tag moved or the image was never built: use an existing `sha-<short>`/tag and check `kubectl -n fleet-<account> describe pod <machine>-0`. |
| `Account` not `Ready` | Controller logs (`kubectl -n <namespace> logs deploy/fleet-controller`); the key Secret must be in the system namespace (`FLEET_SYSTEM_NAMESPACE`, the Helm release namespace). |
| Portal login redirects back / `500` after OIDC | Client secret missing in the system namespace, wrong redirect URI (`<portal.url>/auth/<id>/callback`), or `portal.url` not the public URL (cookie is `__Host-` when `https`). |
| Terminal opens but stays blank | `shell` disabled for the account (`Account.spec.shell.enabled`, `shell.users`/`shell.admins`) or the browser origin ≠ `portal.url`. |
| Key paste / agents page: "Multica is not reachable at … (timed out)" | Portal → Multica blocked, usually a NetworkPolicy in front of the Multica backend that does not admit the system namespace (see Requirements → Multica). |
| Controller/portal log "Multica server … is vX, older than 0.15.0" | Upgrade the Multica server (back up its database first). |
| Machines unreachable from portal/controller | `fleet-<account>` NetworkPolicy ingress is only from the system namespace; install the portal there. |
| `helm upgrade` loses sessions | It does not: the session key Secret is kept (`helm.sh/resource-policy: keep`). Rotating it logs everyone out. |
| Controller pod restarts (liveness) | A reconcile loop stopped or went silent; see its log and `docs/operations.md` → Metrics and health. |
| Machines keep an old image after a CI push | A moved tag is not re-pulled (`main` with `IfNotPresent`). Pin `sha-<short>` in the profile and edit the profile: the machine updates once no task runs. Same for the controller/portal `image.tag` per upgrade. |

## Repository layout

```
crates/api            CRDs (Account, Machine, MachineProfile, McpServer, PiSharedProvider,
                      SharedSkillset, SharedAgentProfile, SharedUserGroup), FLEET_* config, backup hooks, token/URL helpers, crdgen
crates/multica-client Multica API client (me, workspaces, runtimes, agents, tasks)
crates/plan-limits    plan-limit windows of Claude and OpenCode Go (portal + fleet-agent)
crates/controller     Account + Machine reconcilers and Git-backed SharedSkillset sync (pure desired-object builders + kube-runtime loops)
crates/portal         axum + askama + htmx portal (OIDC, machines, profiles read-only, agent profiles,
                      subscriptions, MCP/shared skillsets, agents, usage, audit, admin, terminal)
crates/fleet-agent    in-pod server (status, drain, disk, stats, usage, tasks, terminal, files,
                      workspaces, maintenance) + Rust task-start shims (env-profile, cold-resume,
                      handoff, history, cli-proxy, profiles-summary, sync-profiles)
charts/multica-fleet  Helm chart: CRDs, controller, portal, values
images/machine        machine image (Dockerfile, rootfs, licenses) — built here
images/controller     controller image
images/portal         portal image
docs                  living documentation: architecture, portal, operations, status/open points
```

## Documentation

`docs/` is the source of truth for what is implemented and why ([index](docs/README.md)):

| Document | Contents |
|---|---|
| [architecture.md](docs/architecture.md) | components, CRDs, the life of a machine, storage and retention, handoff, security |
| [portal.md](docs/portal.md) | the web UI page by page: login, machines, agents, agent profiles, subscriptions, usage, audit |
| [operations.md](docs/operations.md) | install, upgrade, configuration, backups, troubleshooting, cluster tests |
| [development.md](docs/development.md) | local build setup, test commands, CI jobs, screenshots |
| [status.md](docs/status.md) | what is implemented and the current open points |

Rules for agents working in this repository: [AGENTS.md](AGENTS.md).

## License

Repository code is MIT (`LICENSE`). The machine image redistributes the Multica CLI/daemon binary; its
license (Apache-2.0 with additional conditions) is shipped in the image at
`/usr/share/doc/multica/LICENSE` and in `images/machine/licenses/MULTICA-LICENSE`. Vendored browser
assets (htmx, xterm.js) keep their licenses (`crates/portal/static/xterm.LICENSE`);
everything else in the image is built from public base images.
