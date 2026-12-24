use std::sync::Arc;
use std::time::Duration;

use fleet_agent::{AgentState, docker_gc, router, stats, sync, tasks, terminal, usage, workspaces};
use tracing_subscriber::EnvFilter;

/// Environment: `FLEET_AGENT_TOKEN` or `FLEET_AGENT_TOKEN_FILE` (required),
/// `FLEET_AGENT_LISTEN` (default `0.0.0.0:8443`), `MULTICA_DAEMON_PORT` (default 19514),
/// `FLEET_AGENT_DISK_PATHS` (default `/home/agent,/data,/data/docker`), `FLEET_AGENT_HOME`
/// (default `$HOME`, else `/home/agent`), `FLEET_AGENT_SHELL` (default `/bin/bash -l`),
/// `FLEET_LOGIN_COMMANDS` (login allow-list, default none), `FLEET_SHELL_IDLE_TIMEOUT_SECONDS`
/// (default 1800), `FLEET_AGENT_USAGE_CACHE_SECONDS` (plan limits per credential, default 300),
/// `FLEET_AGENT_CLAUDE_LIMITS_URL` / `FLEET_AGENT_CLAUDE_PROBE_URL` (default `off`) /
/// `FLEET_AGENT_CLAUDE_PROBE_MODEL` / `FLEET_AGENT_OPENCODE_GO_URL` (`off` disables one),
/// `FLEET_AGENT_MIN_FREE_PERCENT` (automatic workspace cleanup at task start below this share of
/// free space on the workspaces disk or Docker's data disk, default 25, always on: 1–90),
/// `FLEET_AGENT_DOCKER_UNUSED_DAYS` (at that cleanup, first remove Docker containers / images /
/// build cache / networks unused for this many days, default 5, 0 = off; also off with
/// `DIND_MODE=off|external`), `DIND_DATA_ROOT` (Docker's data root, default `/data/docker`),
/// `FLEET_AGENT_DOCKER_LEDGER` (image last-use file, default `/data/.fleet-agent/docker-images.json`), `FLEET_AGENT_STATS_SECONDS` (sample interval, default 5), `FLEET_AGENT_STATS_HISTORY` (kept
/// samples, default 180; 0 = no sampling), `FLEET_AGENT_CONTEXT_SECONDS` (context window history
/// interval of running tasks, default 10; 0 = only on request), `FLEET_AGENT_PROFILE_SYNC_SECONDS` (default 5; 0 =
/// off), `AGENT_PROFILES_DIR`, `AGENT_SUBSCRIPTIONS_DIR`, and the web UI's `WEBUI_*` workspace
/// settings ([`workspaces::Config::from_env`]).
///
/// Subcommands run by the machine image's shims: `env-profile <cli> [args...]`,
/// `cold-resume [claude args...]`, `handoff --mode=... ...`, `profiles-summary <dir>`,
/// `sync-profiles`, `multica-cli [args...]` (the task's `MULTICA_CLI_PATH`) and
/// `git-credential <op>` (the daemon's git credential helper), see [`fleet_agent::git_grant`].
#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let first = std::env::args().nth(1);
    match first.as_deref() {
        Some("env-profile") => {
            let mut args = std::env::args().skip(2);
            let Some(cli) = args.next() else {
                eprintln!("usage: agent-env-profile <cli> [args...]");
                std::process::exit(2);
            };
            fleet_agent::env_profile::main_env_profile(cli, args.collect());
        }
        Some("cold-resume") => {
            fleet_agent::cold_resume::main_cold_resume(std::env::args().skip(2).collect());
        }
        Some("handoff") => {
            fleet_agent::handoff::main_handoff(std::env::args().skip(2).collect());
            return Ok(());
        }
        Some("history") => {
            fleet_agent::handoff::main_history(std::env::args().skip(2).collect());
        }
        Some("multica-cli") => {
            fleet_agent::git_grant::main_multica_cli(std::env::args().skip(2).collect());
        }
        Some("git-credential") => {
            fleet_agent::git_grant::main_git_credential(std::env::args().skip(2).collect());
            return Ok(());
        }
        Some("cli-proxy") => {
            fleet_agent::handoff::main_proxy(std::env::args().skip(2).collect());
        }
        Some("profiles-summary") => {
            let dir = std::env::args()
                .nth(2)
                .unwrap_or_else(|| fleet_agent::profiles::DEFAULT_DIR.into());
            fleet_agent::profiles::profiles_summary(&dir);
            return Ok(());
        }
        _ => {}
    }
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();
    let env = |k: &str| std::env::var(k).ok().filter(|v| !v.trim().is_empty());
    let home = env("FLEET_AGENT_HOME").or_else(|| env("HOME"));
    let sync_paths = sync::Paths {
        profiles: env("AGENT_PROFILES_DIR")
            .unwrap_or_else(|| sync::DEFAULT_PROFILES_DIR.into())
            .into(),
        subscriptions: env("AGENT_SUBSCRIPTIONS_DIR")
            .or_else(|| env("FLEET_AGENT_SUBSCRIPTIONS_DIR"))
            .unwrap_or_else(|| "/data/fleet-subscriptions".into())
            .into(),
        home: home.clone().unwrap_or_else(|| "/home/agent".into()).into(),
    };
    if first.as_deref() == Some("sync-profiles") {
        sync::sync_once(&sync_paths);
        return Ok(());
    }
    let token_env = env("FLEET_AGENT_TOKEN");
    let token_file = if token_env.is_none() {
        env("FLEET_AGENT_TOKEN_FILE")
    } else {
        None
    };
    let token = match (token_env, token_file.clone()) {
        (Some(t), _) => t,
        (None, Some(f)) => std::fs::read_to_string(&f)
            .map_err(|e| format!("reading FLEET_AGENT_TOKEN_FILE {f}: {e}"))?
            .trim()
            .to_string(),
        (None, None) => {
            return Err("FLEET_AGENT_TOKEN or FLEET_AGENT_TOKEN_FILE is required".into());
        }
    };
    let listen = env("FLEET_AGENT_LISTEN").unwrap_or_else(|| "0.0.0.0:8443".into());
    let port = env("MULTICA_DAEMON_PORT").unwrap_or_else(|| "19514".into());
    let disks =
        env("FLEET_AGENT_DISK_PATHS").unwrap_or_else(|| "/home/agent,/data,/data/docker".into());
    let mut state = AgentState::new(
        token,
        format!("http://127.0.0.1:{port}"),
        disks
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect(),
    );
    if let Some(file) = token_file {
        state.token_file = Some(file.into());
    }
    if let Some(home) = home {
        state.home = home.into();
    }
    if let Some(dir) = env("FLEET_AGENT_SUBSCRIPTIONS_DIR") {
        state.subscriptions_dir = dir.into();
    }
    if let Some(shell) = env("FLEET_AGENT_SHELL") {
        state.shell = shell.split_whitespace().map(String::from).collect();
    }
    state.login_commands =
        terminal::parse_login_commands(&env("FLEET_LOGIN_COMMANDS").unwrap_or_default());
    if let Some(secs) = env("FLEET_SHELL_IDLE_TIMEOUT_SECONDS") {
        state.idle_timeout = Duration::from_secs(
            secs.parse()
                .map_err(|e| format!("FLEET_SHELL_IDLE_TIMEOUT_SECONDS={secs:?}: {e}"))?,
        );
    }
    if let Some(secs) = env("FLEET_AGENT_USAGE_CACHE_SECONDS") {
        state.usage_cache_ttl = Duration::from_secs(
            secs.parse()
                .map_err(|e| format!("FLEET_AGENT_USAGE_CACHE_SECONDS={secs:?}: {e}"))?,
        );
    }
    let set = |v: &mut String, k: &str| {
        if let Some(x) = env(k) {
            *v = x;
        }
    };
    let ep = &mut state.limit_endpoints;
    set(&mut ep.claude_usage_url, "FLEET_AGENT_CLAUDE_LIMITS_URL");
    set(&mut ep.claude_probe_url, "FLEET_AGENT_CLAUDE_PROBE_URL");
    set(&mut ep.claude_probe_model, "FLEET_AGENT_CLAUDE_PROBE_MODEL");
    set(&mut ep.go_url, "FLEET_AGENT_OPENCODE_GO_URL");
    state.usage_sources = usage::Sources {
        home: state.home.clone(),
        claude_config_dir: env("CLAUDE_CONFIG_DIR").map(Into::into),
        profiles_dir: sync_paths.profiles.clone(),
        env_claude_token: env(usage::CLAUDE_TOKEN_VAR),
        env_go_key: env(usage::GO_KEY_VAR),
        ..Default::default()
    };
    state.workspaces = workspaces::Config::from_env(|k| std::env::var(k).ok());
    let stats_secs: f64 = match env("FLEET_AGENT_STATS_SECONDS") {
        Some(v) => v
            .parse()
            .map_err(|e| format!("FLEET_AGENT_STATS_SECONDS={v:?}: {e}"))?,
        None => 5.0,
    };
    let stats_history: usize = match env("FLEET_AGENT_STATS_HISTORY") {
        Some(v) => v
            .parse()
            .map_err(|e| format!("FLEET_AGENT_STATS_HISTORY={v:?}: {e}"))?,
        None => 180,
    };
    if stats_history > 0 {
        let sampler = Arc::new(stats::Sampler::new(
            Duration::from_secs_f64(stats_secs.max(0.5)),
            stats_history,
        ));
        sampler.clone().spawn();
        state.stats = Some(sampler);
    }
    let sync_secs: u64 = match env("FLEET_AGENT_PROFILE_SYNC_SECONDS") {
        Some(v) => v
            .parse()
            .map_err(|e| format!("FLEET_AGENT_PROFILE_SYNC_SECONDS={v:?}: {e}"))?,
        None => 5,
    };
    if sync_secs > 0 {
        sync::spawn(sync_paths, Duration::from_secs(sync_secs));
    }
    let context_secs: f64 = match env("FLEET_AGENT_CONTEXT_SECONDS") {
        Some(v) => v
            .parse()
            .map_err(|e| format!("FLEET_AGENT_CONTEXT_SECONDS={v:?}: {e}"))?,
        None => 10.0,
    };
    state.context.every = context_secs.max(1.0);
    let min_free: f64 = match env("FLEET_AGENT_MIN_FREE_PERCENT") {
        Some(v) => v
            .trim()
            .trim_end_matches('%')
            .parse()
            .map_err(|e| format!("FLEET_AGENT_MIN_FREE_PERCENT={v:?}: {e}"))?,
        None => 25.0,
    };
    let unused_days: u32 = match env("FLEET_AGENT_DOCKER_UNUSED_DAYS") {
        Some(v) => v
            .trim()
            .parse()
            .map_err(|e| format!("FLEET_AGENT_DOCKER_UNUSED_DAYS={v:?}: {e}"))?,
        None => 5,
    };
    // `external`: a sidecar daemon whose data is not on this machine's disks
    let docker_here = !matches!(env("DIND_MODE").as_deref(), Some("off" | "external"));
    let gc = (unused_days > 0 && docker_here).then(|| {
        let gc = Arc::new(docker_gc::Gc::new(
            "docker".into(),
            unused_days.min(365),
            env("DIND_DATA_ROOT")
                .unwrap_or_else(|| docker_gc::DEFAULT_DATA_ROOT.into())
                .into(),
            env("FLEET_AGENT_DOCKER_LEDGER")
                .unwrap_or_else(|| docker_gc::DEFAULT_LEDGER.into())
                .into(),
        ));
        docker_gc::spawn_observer(gc.clone());
        gc
    });
    let state = Arc::new(state);
    fleet_agent::maintenance::spawn_auto_clean(
        state.clone(),
        Duration::from_secs(10),
        min_free.clamp(1.0, 90.0) / 100.0,
        gc,
    );
    if state.stats.is_some() && context_secs > 0.0 {
        tasks::spawn_context_loop(
            state.clone(),
            Duration::from_secs_f64(context_secs.max(1.0)),
        );
    }
    let listener = tokio::net::TcpListener::bind(&listen)
        .await
        .map_err(|e| format!("binding {listen}: {e}"))?;
    tracing::info!(%listen, "fleet-agent listening");
    axum::serve(listener, router(state))
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await
        .map_err(|e| format!("fleet-agent server: {e}"))?;
    Ok(())
}
