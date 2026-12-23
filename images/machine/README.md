# multica-fleet-machine image

One Multica machine: stock `multica daemon` with Claude Code, Codex, Pi and Oh My Pi,
OmniSession, rootful Docker (inside the Kata VM), Nix, Chrome/Playwright, gh, tea, the Azure CLI with
the Azure DevOps extension, the bubblewrap task sandbox, env profiles, the cold-resume guard wrappers
and session handoff.

Azure CLI is installed for Azure DevOps with no login requirement: `az devops` (and the other
`azure-devops` extension commands) authenticate only through the `AZURE_DEVOPS_EXT_PAT` environment
variable. Set it as an agent-profile variable (secret-looking variables from profiles are passed into
the task sandbox) or in the machine environment; `az login` is not needed.

The image is built here from public base images and `rootfs/`. `fleet-agent` provides the web UI
collectors and task-start shims (usage, tasks, workspaces, profiles, cold-resume, handoff, doctor
summary). multica-fleet additions live in
`rootfs/usr/local/lib/multica-agent-runtime/fleet.sh`:

| Variable | Effect |
|---|---|
| `FLEET_DATA_DEVICE` | block device for `/data` (data volume in Block mode); formatted (ext4, label `data`) on first use, checked and grown on every start, mounted at `/data` with `noatime` before the chown of `/data` and before the Docker disk; missing or not a block device: warning, `/data` stays the image directory (not persistent) |
| `FLEET_DOCKER_DEVICE` | block device for Docker data; formatted (ext4) on first use, grown, mounted at `/data/docker` |
| `FLEET_HOME_ON_DATA` | directory on the mounted data disk to mount at `/home/agent` (single-disk layout in Block mode: `/data/home`); Kubernetes-mounted files under `/home/agent` are preserved by cloning their mounts before the recursive bind |
| `FLEET_GIT_GRANT` | `off`: `multica repo checkout` does not lend the task's git credential to the daemon's repo cache (default on; see `docs/architecture.md`, "Repo cache credentials") |
| `FLEET_GIT_GRANT_LOCK_TIMEOUT` | seconds a checkout waits for another checkout of the same repo (default 120) |
| `FLEET_MACHINE_CLIS` | comma list; other CLIs get `MULTICA_<CLI>_PATH=/nonexistent/...`, which the daemon skips |

Build from the repository root (the `fleet` build context provides the Rust workspace):

```sh
docker build --build-context fleet=. -f images/machine/Dockerfile -t multica-fleet-machine images/machine
```

Smoke tests live in `tests/` (`smoke.sh`, `sandbox.sh`, `cold-resume.sh`, `data-disk.sh`).

Built on [Multica](https://github.com/multica-ai/multica); the `multica` binary comes from
`ghcr.io/multica-ai/multica-backend` of the pinned version.
