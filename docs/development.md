# Development

## Toolchain

The flake dev shell provides Rust (`cargo`, `rustc`, `rustfmt`, `clippy`, `rust-analyzer`), build
tools (`gcc`, `pkg-config`), `kubectl`, `helm`, `kind`, `shellcheck`, `nodejs`, `esbuild`, `python3`,
`jq` and `sccache`.

```sh
nix develop                 # enter the dev shell
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
```

Always pass `--workspace` (not `-p <crate>`) for clippy/tests: a single-crate selection can resolve
different dependency features and recompile dozens of crates. Never run a separate `cargo build`
just to check a change; clippy and tests compile what they need.

`dev/check.sh [fmt|clippy|test|all] [test-filter]` runs the same checks with minimal output (`OK <step>`
or the first error lines; full logs in `$TMPDIR/fleet-check/`). Agents should use it to save tokens.

## Build setup

- `[profile.dev]` uses `debug = "line-tables-only"` for this workspace and no debug info for
  dependencies; test binaries stay smaller and link faster.
- Portal integration tests are one test binary in `crates/portal/tests/it/` (`main.rs` + one module
  per area). `tests/app_name.rs` stays separate because it sets a process-wide app name.
- The flake shell hook sets, unless already set:
  - `RUSTC_WRAPPER=sccache` with `SCCACHE_DIR` (shared `/data/cache/sccache` on fleet machines,
    otherwise `~/.cache/sccache`); `RUSTC_WRAPPER=` turns sccache off.
  - `CARGO_HOME=/data/cache/cargo` on fleet machines so crate source paths match and sccache can
    reuse Rust compilation objects across checkouts/agents.
  - `SCCACHE_SERVER_UDS` in the task's temp directory: task sandboxes share the network, so a
    server on the default TCP port could compile for another task's files.
  - `CARGO_BUILD_JOBS` from `dev/build-jobs.sh`: the container's CPU quota minus currently busy
    CPUs (at least 1), recomputed on every `nix develop`.

## CI

GitHub Actions runs on pushes to `main` and pull requests:

| Job | What it does |
|---|---|
| `rust` | `cargo fmt --all --check`, `clippy --workspace --all-targets --locked -- -D warnings`, `cargo test --workspace --locked` |
| `deny` | `cargo deny check` (`deny.toml`): licenses, sources and bans block; RustSec advisories warn |
| `chart-and-scripts` | `helm lint`/`helm template` with the CI values and shellcheck on all machine scripts |
| `images` (PRs only) | Matrix build of controller, portal and machine images; no login/push/packages permission |
| `images-push` (main pushes) | Matrix build and push of the three images (`sha-<short>`); `tag-main` moves `:main` after checks pass |

The machine and control-plane Rust images build dependencies in a separate cargo-chef layer
(`cargo chef cook`) cached by the GHA layer cache, so code-only changes rebuild only local crates.

## Screenshots

The README screenshots (`docs/screenshots/*.png`) come from a demo portal: the real router against
mocked Kubernetes, Multica and fleet-agent APIs with sample data (`crates/portal/tests/it/screenshots.rs`,
an ignored test that serves until stopped):

```sh
FLEET_DEMO_PORT=8099 cargo test --workspace -- --ignored --nocapture screenshots::demo_portal
```

It prints `COOKIE fleet-session=…`; set that cookie for `http://127.0.0.1:8099` in a browser (or a
Playwright context), open the pages and capture them at 1440 px width. Change the sample data in that
file when a page gains something worth showing.
