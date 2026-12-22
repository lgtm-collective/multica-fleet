//! Syncs the mounted account profiles into the runner home (HOME-51; was the Python
//! `fleet-sync-profiles`, started by `fleet.sh` every 5 s).
//!
//! `fleet-agent sync-profiles` runs it once (at machine start, before the daemon); the server then
//! repeats it every `FLEET_AGENT_PROFILE_SYNC_SECONDS` (default 5, 0 = off) because the profiles
//! Secret can change while the machine runs:
//!
//! - subscriptions (`sub_<id>.json`, id `{cli}_{name}`): create `<subscriptions>/<id>/auth.json` from the
//!   portal's copy only if it is missing. After that the machine's file is the current one and is
//!   never overwritten (CLIs refresh their own token there; all agents of the subscription share
//!   the link).
//! - `pi-providers` / `omp-providers`: write `~/.pi/agent/models.json` and
//!   `~/.omp/agent/models.yml` from the admins' PiSharedProvider resources so model discovery and
//!   tasks see the configured providers and models. Without an `omp-providers` entry OMP gets the
//!   Pi catalog. A generated file is tracked by the hash of its content in `.fleet-models` next
//!   to it and removed (only while unchanged) when the catalog goes away.

use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use serde_json::Value;

pub const DEFAULT_PROFILES_DIR: &str = "/etc/multica-agent-runtime/profiles";
const LOGIN_VARS: &[&str] = &["PI_AUTH_JSON", "OMP_AUTH_JSON", "CODEX_AUTH_JSON"];

#[derive(Clone, Debug)]
pub struct Paths {
    /// Mounted profiles Secret (`$AGENT_PROFILES_DIR`).
    pub profiles: PathBuf,
    /// Shared subscription login files (`$AGENT_SUBSCRIPTIONS_DIR`).
    pub subscriptions: PathBuf,
    pub home: PathBuf,
}

impl Default for Paths {
    fn default() -> Self {
        Paths {
            profiles: DEFAULT_PROFILES_DIR.into(),
            subscriptions: "/data/fleet-subscriptions".into(),
            home: "/home/agent".into(),
        }
    }
}

fn warn(msg: String) {
    tracing::warn!("profile sync: {msg}");
}

/// SHA-256 hex (the marker format of the Python script, so existing markers keep working).
fn sha256(text: &str) -> String {
    sha256_hex(text.as_bytes())
}

/// Creates missing directories with mode 0700 (existing ones keep theirs).
fn make_dirs(dir: &Path) -> std::io::Result<()> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
}

fn write_atomic(path: &Path, text: &str) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        make_dirs(dir)?;
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(format!(".{}.tmp", std::process::id()));
    let tmp = PathBuf::from(tmp);
    let result = (|| {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(text.as_bytes())?;
        std::fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

fn read_doc(path: &Path) -> Result<Option<Value>, String> {
    match std::fs::read_to_string(path) {
        Ok(t) => serde_json::from_str::<Value>(&t)
            .map(Some)
            .map_err(|e| e.to_string()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}

/// Creates missing shared login files of subscriptions; never overwrites one.
pub fn seed_login_files(p: &Paths) {
    let dir = match std::fs::read_dir(&p.profiles) {
        Ok(dir) => dir,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
        Err(e) => {
            warn(format!(
                "cannot read profiles directory {}: {e}",
                p.profiles.display()
            ));
            return;
        }
    };
    let mut names: Vec<String> = dir
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("sub_") && n.ends_with(".json"))
        .collect();
    names.sort();
    for name in names {
        let sub = &name[4..name.len() - 5];
        if !crate::login_files::valid_subscription(sub) {
            continue;
        }
        let doc = match read_doc(&p.profiles.join(&name)) {
            Ok(Some(doc)) => doc,
            Ok(None) => continue,
            Err(e) => {
                warn(format!(
                    "cannot read {}: {e}",
                    p.profiles.join(&name).display()
                ));
                continue;
            }
        };
        let Some(value) = LOGIN_VARS
            .iter()
            .filter_map(|v| doc["vars"][*v].as_str())
            .find(|v| !v.trim().is_empty())
        else {
            continue;
        };
        let directory = p.subscriptions.join(sub);
        let path = directory.join("auth.json");
        if path.exists() {
            continue;
        }
        let created = make_dirs(&directory).and_then(|_| {
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)?;
            f.write_all(value.as_bytes())?;
            if !value.ends_with('\n') {
                f.write_all(b"\n")?;
            }
            Ok(())
        });
        match created {
            Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => {
                warn(format!("cannot seed {}: {e}", path.display()))
            }
            _ => {}
        }
    }
}

enum Catalog {
    Ok(String),
    Missing,
    Error,
}

/// A catalog entry of the profiles Secret as compact JSON.
fn load_catalog(p: &Paths, name: &str) -> Catalog {
    let src = p.profiles.join(name);
    match read_doc(&src) {
        Ok(None) => Catalog::Missing,
        Ok(Some(doc)) if doc.is_object() => match std::fs::read_to_string(&src) {
            Ok(text) => Catalog::Ok(minify(&text)),
            Err(_) => Catalog::Error,
        },
        Ok(Some(_)) => {
            warn(format!("cannot read {}: not a JSON object", src.display()));
            Catalog::Error
        }
        Err(e) => {
            warn(format!("cannot read {}: {e}", src.display()));
            Catalog::Error
        }
    }
}

/// Valid JSON without the whitespace between tokens; keys keep their order (re-serialising
/// with serde_json would sort them).
fn minify(json: &str) -> String {
    let mut out = String::with_capacity(json.len());
    let (mut in_string, mut escaped) = (false, false);
    for c in json.chars() {
        if in_string {
            out.push(c);
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_string = false;
            }
        } else if c == '"' {
            in_string = true;
            out.push(c);
        } else if !c.is_whitespace() {
            out.push(c);
        }
    }
    out
}

/// Removes a generated file only while its content still matches what was written.
fn remove_generated(path: &Path, marker: &Path) {
    let expected = std::fs::read_to_string(marker).unwrap_or_default();
    let expected = expected.trim();
    if expected.is_empty() {
        return;
    }
    if let Ok(current) = std::fs::read_to_string(path)
        && sha256(&current) == expected
    {
        let _ = std::fs::remove_file(path);
    }
    let _ = std::fs::remove_file(marker);
}

/// Writes the generated catalog and its marker, or cleans it up when `None`.
fn sync_target(path: &Path, marker: &Path, text: Option<&str>) {
    let Some(text) = text else {
        remove_generated(path, marker);
        return;
    };
    if std::fs::read_to_string(path).ok().as_deref() != Some(text)
        && let Err(e) = write_atomic(path, text)
    {
        warn(format!("cannot write {}: {e}", path.display()));
        return;
    }
    let digest = sha256(text);
    if std::fs::read_to_string(marker).unwrap_or_default().trim() != digest
        && let Err(e) = write_atomic(marker, &format!("{digest}\n"))
    {
        warn(format!("cannot write {}: {e}", marker.display()));
    }
}

pub fn sync_pi_providers(p: &Paths) {
    let pi_path = p.home.join(".pi/agent/models.json");
    let pi_marker = p.home.join(".pi/agent/.fleet-models");
    let omp_path = p.home.join(".omp/agent/models.yml");
    let omp_marker = p.home.join(".omp/agent/.fleet-models");
    let pi = load_catalog(p, "pi-providers");
    let omp = load_catalog(p, "omp-providers");
    let pi_text = match &pi {
        Catalog::Ok(t) => Some(t.clone()),
        _ => None,
    };
    let omp_text = match omp {
        Catalog::Ok(t) => Some(t),
        Catalog::Missing => pi_text.clone(),
        Catalog::Error => None,
    };
    sync_target(&pi_path, &pi_marker, pi_text.as_deref());
    sync_target(&omp_path, &omp_marker, omp_text.as_deref());
}

/// One full sync.
pub fn sync_once(p: &Paths) {
    seed_login_files(p);
    sync_pi_providers(p);
}

/// Repeats [`sync_once`] in the background.
pub fn spawn(p: Paths, every: std::time::Duration) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(every);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            let p = p.clone();
            if let Err(e) = tokio::task::spawn_blocking(move || sync_once(&p)).await {
                warn(format!("profile sync worker failed: {e}"));
            }
        }
    });
}

// ------------------------------------------------------------------ SHA-256

/// SHA-256 (FIPS 180-4) of a few KB of catalog text; small enough not to need a crate.
pub fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let mut msg = data.to_vec();
    let bits = (data.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bits.to_be_bytes());
    for chunk in msg.chunks(64) {
        let mut w = [0u32; 64];
        for (i, word) in chunk.chunks(4).enumerate() {
            w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ (!e & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (x, y) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *x = x.wrapping_add(y);
        }
    }
    h.iter().map(|x| format!("{x:08x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn minify_keeps_strings_and_key_order() {
        assert_eq!(
            minify("{ \"z\" : [1, 2],\n \"a\": \"x y \\\" }\" }"),
            r#"{"z":[1,2],"a":"x y \" }"}"#
        );
    }

    #[test]
    fn sha256_matches_known_digests() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(&[b'a'; 1000]),
            "41edece42d63e8d9bf515a9ba6932e1c20cbc9f5a5d134645adb5db1b9737ea3"
        );
    }

    fn paths(root: &Path) -> Paths {
        Paths {
            profiles: root.join("profiles"),
            subscriptions: root.join("subs"),
            home: root.join("home"),
        }
    }

    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn seeds_login_files_once() {
        let dir = tempfile::tempdir().unwrap();
        let p = paths(dir.path());
        std::fs::create_dir_all(&p.profiles).unwrap();
        std::fs::write(
            p.profiles.join("sub_claude_team.json"),
            r#"{"vars": {"PI_AUTH_JSON": "{\"a\":1}"}}"#,
        )
        .unwrap();
        std::fs::write(
            p.profiles.join("sub_codex_none.json"),
            r#"{"vars": {"X": "1"}}"#,
        )
        .unwrap();
        std::fs::write(
            p.profiles.join("sub_...json"),
            r#"{"vars": {"PI_AUTH_JSON": "{\"evil\":1}"}}"#,
        )
        .unwrap();
        sync_once(&p);
        let file = p.subscriptions.join("claude_team/auth.json");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "{\"a\":1}\n");
        assert!(!p.subscriptions.parent().unwrap().join("auth.json").exists());
        let mode = std::fs::metadata(&file).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert!(!p.subscriptions.join("codex_none").exists());
        // the CLI refreshed its token: never overwritten
        std::fs::write(&file, "refreshed").unwrap();
        sync_once(&p);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "refreshed");
    }

    #[test]
    fn writes_and_removes_generated_catalogs() {
        let dir = tempfile::tempdir().unwrap();
        let p = paths(dir.path());
        std::fs::create_dir_all(&p.profiles).unwrap();
        std::fs::write(
            p.profiles.join("pi-providers"),
            r#"{"providers": {"lab": {"baseUrl": "http://x"}}}"#,
        )
        .unwrap();
        sync_once(&p);
        let pi = p.home.join(".pi/agent/models.json");
        let omp = p.home.join(".omp/agent/models.yml");
        let text = std::fs::read_to_string(&pi).unwrap();
        assert_eq!(text, r#"{"providers":{"lab":{"baseUrl":"http://x"}}}"#);
        assert_eq!(
            std::fs::read_to_string(&omp).unwrap(),
            text,
            "OMP gets the Pi catalog"
        );
        assert_eq!(
            std::fs::read_to_string(p.home.join(".pi/agent/.fleet-models"))
                .unwrap()
                .trim(),
            sha256(&text)
        );
        // an own OMP catalog wins
        std::fs::write(p.profiles.join("omp-providers"), r#"{"providers": {}}"#).unwrap();
        sync_once(&p);
        assert_eq!(
            std::fs::read_to_string(&omp).unwrap(),
            r#"{"providers":{}}"#
        );
        // edited by the user: kept when the catalog goes away; unchanged: removed
        std::fs::write(&pi, "mine").unwrap();
        std::fs::remove_file(p.profiles.join("pi-providers")).unwrap();
        std::fs::remove_file(p.profiles.join("omp-providers")).unwrap();
        sync_once(&p);
        assert_eq!(std::fs::read_to_string(&pi).unwrap(), "mine");
        assert!(!omp.exists());
        assert!(!p.home.join(".omp/agent/.fleet-models").exists());
    }
}
