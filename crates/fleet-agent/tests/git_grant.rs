//! End to end: `fleet-agent multica-cli repo checkout <url>` lends the task's git credential to a
//! fake daemon whose git uses `fleet-agent git-credential` as its only helper (HOME-78).

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Child, Command};
use std::time::Duration;

const BIN: &str = env!("CARGO_BIN_EXE_fleet-agent");

/// The "real multica CLI": acts like the daemon's repo cache, i.e. asks git for a credential of
/// each URL in a clean environment (own HOME, only our helper), then holds for $HOLD seconds.
const FAKE_DAEMON: &str = r#"#!/bin/sh
for u in "$3" $EXTRA_URL; do
  proto=${u%%://*}; rest=${u#*://}; host=${rest%%/*}; path=${rest#*/}
  got=$(printf 'protocol=%s\nhost=%s\npath=%s\n\n' "$proto" "$host" "$path" |
    env -i PATH="$PATH" HOME="$DAEMON_HOME" GIT_CONFIG_NOSYSTEM=1 GIT_TERMINAL_PROMPT=0 \
      FLEET_GIT_GRANT_DIR="$FLEET_GIT_GRANT_DIR" \
      git -c credential.helper="!$FLEET_BIN git-credential" -c credential.useHttpPath=true \
      credential fill 2>/dev/null | sed -n 's/^password=//p')
  echo "$u ${got:-none}" >> "$OUT_FILE"
done
sleep "${HOLD:-0}"
"#;

struct Env {
    dir: tempfile::TempDir,
}

impl Env {
    fn new() -> Env {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("multica");
        std::fs::write(&script, FAKE_DAEMON).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        for d in ["daemon-home", "task-home", "grants", "locks"] {
            std::fs::create_dir_all(dir.path().join(d)).unwrap();
        }
        Env { dir }
    }

    fn p(&self, name: &str) -> String {
        self.dir.path().join(name).to_string_lossy().into_owned()
    }

    /// A task with `token` in its environment (Gitea-style helper reading TASK_TOKEN).
    fn checkout(
        &self,
        task: &str,
        token: Option<&str>,
        url: &str,
        extra: &str,
        hold: u32,
    ) -> Child {
        let mut cmd = Command::new(BIN);
        cmd.args(["multica-cli", "repo", "checkout", url])
            .env_clear()
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .env("HOME", self.p("task-home"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("MULTICA_TASK_ID", task)
            .env("FLEET_MULTICA_CLI_REAL", self.p("multica"))
            .env("FLEET_GIT_GRANT_DIR", self.p("grants"))
            .env("FLEET_GIT_GRANT_LOCK_DIR", self.p("locks"))
            .env("FLEET_GIT_GRANT_LOCK_TIMEOUT", "20")
            .env("FLEET_BIN", BIN)
            .env("DAEMON_HOME", self.p("daemon-home"))
            .env("OUT_FILE", self.p(&format!("{task}.out")))
            .env("EXTRA_URL", extra)
            .env("HOLD", hold.to_string());
        if let Some(token) = token {
            cmd.env("TASK_TOKEN", token)
                .env("GIT_CONFIG_COUNT", "1")
                .env("GIT_CONFIG_KEY_0", "credential.https://git.example.test.helper")
                .env(
                    "GIT_CONFIG_VALUE_0",
                    "!f() { test \"$1\" = get && printf 'username=git\\npassword=%s\\n' \"$TASK_TOKEN\"; }; f",
                );
        }
        cmd.spawn().unwrap()
    }

    fn out(&self, task: &str) -> String {
        std::fs::read_to_string(self.dir.path().join(format!("{task}.out"))).unwrap_or_default()
    }
}

fn wait_ok(mut child: Child) {
    assert!(child.wait().unwrap().success());
}

fn sockets(dir: &Path) -> usize {
    walk(dir)
}

fn walk(dir: &Path) -> usize {
    let mut n = 0;
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let p = e.path();
        if p.is_dir() {
            n += walk(&p);
        } else if p.extension().is_some_and(|x| x == "sock") {
            n += 1;
        }
    }
    n
}

#[test]
fn checkout_lends_only_this_repo_and_only_while_it_runs() {
    let env = Env::new();
    wait_ok(env.checkout(
        "task-a",
        Some("token-a"),
        "https://git.example.test/r/nixos-k3s.git",
        "https://git.example.test/r/nixos-k3s https://git.example.test/r/other",
        0,
    ));
    assert_eq!(
        env.out("task-a"),
        "https://git.example.test/r/nixos-k3s.git token-a\n\
         https://git.example.test/r/nixos-k3s token-a\n\
         https://git.example.test/r/other none\n"
    );
    assert_eq!(
        sockets(Path::new(&env.p("grants"))),
        0,
        "socket left behind"
    );
    // a task without credential lends nothing
    wait_ok(env.checkout(
        "task-b",
        None,
        "https://git.example.test/r/nixos-k3s",
        "",
        0,
    ));
    assert_eq!(
        env.out("task-b"),
        "https://git.example.test/r/nixos-k3s none\n"
    );
}

#[test]
fn two_tokens_for_one_repo_never_mix() {
    let env = Env::new();
    let url = "https://git.example.test/r/nixos-k3s";
    let a = env.checkout("task-a", Some("token-a"), url, "", 2);
    std::thread::sleep(Duration::from_millis(500));
    // B starts while A's checkout (and A's grant) is live: B waits for the URL lock
    let b = env.checkout("task-b", Some("token-b"), url, url, 0);
    wait_ok(a);
    wait_ok(b);
    assert_eq!(env.out("task-a"), format!("{url} token-a\n"));
    assert_eq!(env.out("task-b"), format!("{url} token-b\n{url} token-b\n"));
}

#[test]
fn other_commands_are_a_plain_exec() {
    let env = Env::new();
    let out = Command::new(BIN)
        .args(["multica-cli", "issue", "get", "x"])
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("MULTICA_TASK_ID", "task-a")
        .env("FLEET_MULTICA_CLI_REAL", "/bin/echo")
        .env("FLEET_GIT_GRANT_DIR", env.p("grants"))
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout), "issue get x\n");
    assert_eq!(sockets(Path::new(&env.p("grants"))), 0);
}
