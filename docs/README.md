# multica-fleet documentation

This directory is the living documentation of multica-fleet: what is implemented, how it works and
why it works that way. `../README.md` is the short project README and install guide.

| Document | Contents |
|---|---|
| [architecture.md](architecture.md) | components, CRDs, the life of a machine, storage and retention, handoff, security |
| [portal.md](portal.md) | the web UI: login, machines, agents, agent profiles, subscriptions, usage, audit |
| [operations.md](operations.md) | install, upgrade, configuration, backups, troubleshooting, cluster tests |
| [development.md](development.md) | local build setup, test commands, CI job overview, README screenshots |
| [status.md](status.md) | what is implemented and the current open points |
| [../README.md](../README.md) | short project README, requirements, quick install |

## Reading order

1. `README.md` — what the project is and what a machine looks like.
2. `architecture.md` — how the pieces fit.
3. `operations.md` — how to run it.
4. `status.md` — what is implemented and what is still open.

## Conventions

- API group `fleet.multica-community.github.io`, version `v1alpha1`, kinds `Account` (cluster-scoped),
  `Machine`, `MachineProfile`, `McpServer`, `PiSharedProvider`, `SharedSkillset`,
  `SharedAgentProfile`, `SharedUserGroup`.
- The installation lives in its system namespace (the Helm release namespace, exposed as
  `FLEET_SYSTEM_NAMESPACE`; default `fleet-system` in the examples); each account gets
  `fleet-<account>`.
- Installation settings are environment variables with the `FLEET_` prefix
  (`crates/api/src/config.rs`, chart `charts/multica-fleet/values.yaml`).
- Every controller/portal decision that a human may need to understand is written to the object's
  `status.conditions`, not only to the log.
