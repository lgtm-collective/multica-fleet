# Rules for agents working in this repository

Budget is small (one $20 subscription, 5 h windows). Work so that a run can stop at any moment and the
next run resumes cheaply.

## Start of every run

1. The task comes from the issue; `docs/` (start with `docs/README.md`) describes what exists and why.
2. Read only the code files the step touches.

## Work

- **No subagents.** One step at a time, in the foreground.
- **Never `sleep` to wait** (no `sleep 540` or any fixed sleep, no sleep/retry polling loops). A fixed delay is
  a guess: it wastes time when the thing is ready and is still wrong when it is not. Check the state once, or
  use one blocking command that exits on the condition (`kubectl rollout status`, `kubectl wait`,
  `gh pr checks --watch` only when the task asks for CI). Otherwise report the current state and hand off.
- **One step = one commit**, pushed to `main` right away. The same commit updates `docs/` when behaviour
  changes. An unfinished step is simply redone; never leave half a step committed.
- Steps are small (≈20–30 min); keep a multi-step plan in the issue, not in the repository.
- Keep tool output short: `cargo ... 2>&1 | tail -30`, `grep -n`, line ranges.
- **Save tokens** (every output line costs budget):
  - Prefer `nix develop -c dev/check.sh [fmt|clippy|test|all] [test-filter]`: prints `OK <step>` on
    success, only the error lines (max 40) on failure; full logs go to `$TMPDIR/fleet-check/<step>.log`
    for a targeted `grep -n`/`sed -n` — never `cat` a whole log.
  - Raw cargo: always `--quiet` and filter progress, e.g. `cargo test --workspace --quiet 2>&1 | grep -E 'FAILED|panicked|error|test result: F' -A5 | head -40`.
    Successful tests, `Compiling`/`Downloaded` lines and warnings you did not touch are noise.
  - Use `git diff --stat`, `git status -s`, `git log --oneline -n 5`; `grep -n`/`rg -n` with `| head`; read files by
    line range, not whole. Do not re-read a file you just edited.
  - Quiet flags for other tools: `curl -sS`, `git push -q`, `helm lint --quiet`, `npm --silent`; send
    stdout to a file and show only `tail`/`grep` of stderr when only failures matter.
  - Run the cheapest check that proves the step (test filter by name) while iterating; the full set once before the commit.
- Before committing: `cargo fmt --all`, `cargo clippy --workspace --all-targets -- -D warnings`,
  `cargo test --workspace` (output tailed).
- Builds are slow, see `docs/development.md`. Never run a separate `cargo build`: clippy and test
  compile what they need. Always `--workspace`, never `-p <crate>` — `-p` resolves other dependency
  features and recompiles dozens of crates (215 s instead of 20 s). To run some tests only, filter
  by name: `cargo test --workspace -- machines`. Portal integration tests are modules of
  `crates/portal/tests/it/` (one test binary); add new ones there, not as new files in `tests/`.

## Toolchain

Everything for development is in the flake dev shell: `nix develop -c cargo ...`, `nix develop -c helm ...`,
`nix develop -c shellcheck ...`, `nix develop -c node ...`, `nix develop -c esbuild ...`,
`nix develop -c python3 ...`, `nix develop -c jq ...`. It provides cargo, rustc, rustfmt, clippy,
rust-analyzer, gcc, pkg-config, kubectl, kubernetes-helm (helm), kind, shellcheck, nodejs,
esbuild, python3, jq and sccache. Without flakes, install the same set:
`nix shell nixpkgs#cargo nixpkgs#rustc nixpkgs#gcc nixpkgs#pkg-config nixpkgs#rustfmt nixpkgs#clippy nixpkgs#shellcheck nixpkgs#nodejs nixpkgs#esbuild nixpkgs#python3 nixpkgs#jq nixpkgs#sccache -c cargo ...` (without its environment variables).
The dev shell sets up sccache (one compile cache for all checkouts and agents of a machine) and
`CARGO_BUILD_JOBS` from the CPUs nobody else is using right now (`dev/build-jobs.sh`); an already
set variable wins, `RUSTC_WRAPPER=` turns sccache off.
No cluster access from agent runtimes: Kubernetes manifests are checked with unit tests / snapshots;
cluster runs (e2e, product-install checks) are done by a human and recorded in the issue.

## Conventions

- Names: API group `fleet.multica-community.github.io`, version `v1alpha1`, kinds `Account`,
  `Machine`, `MachineProfile`; the system namespace (default `fleet-system`, configurable through
  the Helm release namespace / `FLEET_SYSTEM_NAMESPACE`), and account namespaces `fleet-<user>`.
- Installation config only through `FLEET_*` environment variables (defaults in `crates/api/src/config.rs`).
