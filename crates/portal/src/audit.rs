//! Audit log: portal and terminal events.
//!
//! Every event is logged (target `audit`) and, when `FLEET_PORTAL_AUDIT_DIR` is set, appended to a
//! daily JSONL file `audit-YYYY-MM-DD.jsonl` there. A day is split into `audit-YYYY-MM-DD.N.jsonl`
//! segments when it exceeds `FLEET_PORTAL_AUDIT_MAX_FILE_SIZE`; files older than
//! `FLEET_RETENTION_AUDIT_LOG` are removed on day change or rotation, and the oldest files are
//! removed when the whole directory exceeds `FLEET_PORTAL_AUDIT_MAX_TOTAL_SIZE` (`0` = no cap).

use std::path::PathBuf;
use std::time::Duration;

use askama::Template;
use axum::Router;
use axum::extract::{Query, State};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt;
use tokio::sync::Mutex;

use crate::session::{Session, User};
use crate::{AppError, AppState, page};

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Event {
    /// RFC 3339, UTC.
    pub time: String,
    /// `<provider>/<subject>`
    pub actor: String,
    pub email: String,
    /// e.g. `terminal.open`, `machine.create`
    pub action: String,
    /// e.g. `fleet-alice-1a2b3c/web`
    pub target: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub detail: String,
}

/// Default size of one JSONL segment before rotating within a day.
pub const DEFAULT_MAX_FILE_SIZE: u64 = 64 * 1024 * 1024;
/// Default cap for all JSONL files in the audit directory.
pub const DEFAULT_MAX_TOTAL_SIZE: u64 = 512 * 1024 * 1024;

#[derive(Default)]
struct ActiveFile {
    /// Day currently being written.
    day: String,
    /// Segment within the day: 0 = `audit-DAY.jsonl`, n = `audit-DAY.n.jsonl`.
    part: u32,
    /// Size of the active segment.
    size: u64,
}

pub struct Audit {
    dir: Option<PathBuf>,
    retention: Duration,
    max_file_size: u64,
    /// `0` disables the total-size cap.
    max_total_size: u64,
    state: Mutex<ActiveFile>,
}

/// `audit-YYYY-MM-DD.jsonl` (part 0) or `audit-YYYY-MM-DD.N.jsonl` (N > 0).
fn segment_name(day: &str, part: u32) -> String {
    if part == 0 {
        format!("audit-{day}.jsonl")
    } else {
        format!("audit-{day}.{part}.jsonl")
    }
}

fn parse_segment(name: &str) -> Option<(String, u32)> {
    let rest = name.strip_prefix("audit-")?.strip_suffix(".jsonl")?;
    let (date, part) = match rest.split_once('.') {
        Some((date, part)) => (date, part.parse().ok()?),
        None => (rest, 0),
    };
    let bytes = date.as_bytes();
    let valid = bytes.len() == 10
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && bytes
            .iter()
            .enumerate()
            .all(|(i, b)| i == 4 || i == 7 || b.is_ascii_digit());
    valid.then(|| (date.to_string(), part))
}

fn now() -> time::OffsetDateTime {
    time::OffsetDateTime::now_utc()
}

fn day_of(t: time::OffsetDateTime) -> String {
    format!("{:04}-{:02}-{:02}", t.year(), t.month() as u8, t.day())
}

fn rfc3339(t: time::OffsetDateTime) -> String {
    format!(
        "{}T{:02}:{:02}:{:02}Z",
        day_of(t),
        t.hour(),
        t.minute(),
        t.second()
    )
}

impl Audit {
    pub fn new(dir: Option<PathBuf>, retention: Duration) -> Self {
        Self::with_limits(
            dir,
            retention,
            DEFAULT_MAX_FILE_SIZE,
            DEFAULT_MAX_TOTAL_SIZE,
        )
    }

    pub fn with_limits(
        dir: Option<PathBuf>,
        retention: Duration,
        max_file_size: u64,
        max_total_size: u64,
    ) -> Self {
        Self {
            dir,
            retention,
            max_file_size: max_file_size.max(1),
            max_total_size,
            state: Mutex::new(ActiveFile::default()),
        }
    }

    pub fn event(user: &Session, action: &str, target: &str, detail: impl Into<String>) -> Event {
        Event {
            time: rfc3339(now()),
            actor: format!("{}/{}", user.provider, user.subject),
            email: user.email.clone(),
            action: action.into(),
            target: target.into(),
            detail: detail.into(),
        }
    }

    pub async fn record(&self, ev: Event) {
        tracing::info!(
            target: "audit",
            actor = %ev.actor, email = %ev.email, action = %ev.action, target = %ev.target,
            detail = %ev.detail, "audit"
        );
        let Some(dir) = &self.dir else { return };
        let today = day_of(now());
        let line = serde_json::to_string(&ev).expect("event serializes") + "\n";
        let mut st = self.state.lock().await;
        if st.day != today {
            let (part, size) = self.latest_segment(&today).await;
            st.day = today.clone();
            st.part = part;
            st.size = size;
            self.prune(&today, st.part).await;
        }
        if st.size > 0 && st.size + line.len() as u64 > self.max_file_size {
            st.part += 1;
            st.size = 0;
            self.prune(&today, st.part).await;
        }
        let path = dir.join(segment_name(&today, st.part));
        let res = async {
            let mut f = tokio::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
                .await?;
            f.write_all(line.as_bytes()).await
        }
        .await;
        if let Err(e) = res {
            tracing::warn!(path = %path.display(), error = %e, "audit log not written");
        } else {
            st.size += line.len() as u64;
        }
    }

    /// The newest segment of `day` and its size (after a portal restart).
    async fn latest_segment(&self, day: &str) -> (u32, u64) {
        let Some(dir) = &self.dir else { return (0, 0) };
        let mut rd = match tokio::fs::read_dir(dir).await {
            Ok(rd) => rd,
            Err(e) => {
                tracing::warn!(path = %dir.display(), error = %e, "audit log: reading directory failed");
                return (0, 0);
            }
        };
        let mut latest: Option<(u32, u64)> = None;
        while let Ok(Some(e)) = rd.next_entry().await {
            let name = e.file_name().to_string_lossy().into_owned();
            if let Some((d, part)) = parse_segment(&name)
                && d == day
                && latest.is_none_or(|(p, _)| part > p)
            {
                let size = e.metadata().await.map(|m| m.len()).unwrap_or(0);
                latest = Some((part, size));
            }
        }
        latest.unwrap_or((0, 0))
    }

    /// Removes files older than the retention, then the oldest files above the total-size cap.
    /// The active segment (`current_day`, `current_part`) is never removed.
    async fn prune(&self, current_day: &str, current_part: u32) {
        let Some(dir) = &self.dir else { return };
        let cutoff = day_of(now() - self.retention);
        let mut rd = match tokio::fs::read_dir(dir).await {
            Ok(rd) => rd,
            Err(e) => {
                tracing::warn!(path = %dir.display(), error = %e, "audit log: reading directory for prune failed");
                return;
            }
        };
        let mut files: Vec<(String, u32, PathBuf, u64)> = vec![];
        while let Ok(Some(e)) = rd.next_entry().await {
            let name = e.file_name().to_string_lossy().into_owned();
            if let Some((date, part)) = parse_segment(&name) {
                let size = e.metadata().await.map(|m| m.len()).unwrap_or(0);
                files.push((date, part, e.path(), size));
            }
        }
        files.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
        let active = |date: &str, part: u32| date == current_day && part == current_part;
        let mut remaining = Vec::with_capacity(files.len());
        for (date, part, path, size) in files {
            if date < cutoff && !active(&date, part) {
                if let Err(e) = tokio::fs::remove_file(&path).await {
                    tracing::warn!(path = %path.display(), error = %e, "audit log: pruning old file failed");
                }
            } else {
                remaining.push((date, part, path, size));
            }
        }
        if self.max_total_size == 0 {
            return;
        }
        let mut total: u64 = remaining.iter().map(|f| f.3).sum();
        for (date, part, path, size) in remaining {
            if total <= self.max_total_size {
                break;
            }
            if active(&date, part) {
                continue;
            }
            match tokio::fs::remove_file(&path).await {
                Ok(()) => total = total.saturating_sub(size),
                Err(e) => {
                    tracing::warn!(path = %path.display(), error = %e, "audit log: pruning file above size cap failed")
                }
            }
        }
    }

    /// Newest events first, at most `limit`, optionally filtered (audit page).
    pub async fn recent_where(&self, limit: usize, keep: impl Fn(&Event) -> bool) -> Vec<Event> {
        if limit == 0 {
            return vec![];
        }
        let Some(dir) = &self.dir else { return vec![] };
        let mut rd = match tokio::fs::read_dir(dir).await {
            Ok(rd) => rd,
            Err(e) => {
                tracing::warn!(path = %dir.display(), error = %e, "audit log: reading directory failed");
                return vec![];
            }
        };
        let mut files: Vec<(String, u32, PathBuf)> = vec![];
        while let Ok(Some(e)) = rd.next_entry().await {
            let n = e.file_name().to_string_lossy().into_owned();
            if let Some((date, part)) = parse_segment(&n) {
                files.push((date, part, e.path()));
            }
        }
        files.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
        let mut out = vec![];
        for (_, _, f) in files.iter().rev() {
            let text = match tokio::fs::read_to_string(f).await {
                Ok(text) => text,
                Err(e) => {
                    tracing::warn!(path = %f.display(), error = %e, "audit log: reading segment failed");
                    continue;
                }
            };
            for line in text.lines().rev() {
                if let Ok(ev) = serde_json::from_str::<Event>(line)
                    && keep(&ev)
                {
                    out.push(ev);
                    if out.len() >= limit {
                        return out;
                    }
                }
            }
        }
        out
    }

    /// Newest events first, at most `limit`.
    pub async fn recent(&self, limit: usize) -> Vec<Event> {
        self.recent_where(limit, |_| true).await
    }
}

/// Case-insensitive `contains`, empty pattern matches everything.
pub fn matches(value: &str, pattern: &str) -> bool {
    pattern.is_empty() || value.to_lowercase().contains(&pattern.to_lowercase())
}

#[derive(Deserialize, Default)]
pub struct Filter {
    #[serde(default)]
    pub action: String,
    #[serde(default)]
    pub who: String,
}

impl Filter {
    pub fn keep(&self, e: &Event) -> bool {
        matches(&e.action, &self.action)
            && (matches(&e.email, &self.who) || matches(&e.actor, &self.who))
    }
}

pub fn routes() -> Router<AppState> {
    Router::new().route("/audit", get(page_handler))
}

#[derive(Template)]
#[template(path = "audit.html")]
struct AuditPage {
    csrf: Option<String>,
    user: Session,
    machine_usage: Option<crate::machines::NavUsage>,
    events: Vec<Event>,
    action: String,
    who: String,
    limit: usize,
    dir: bool,
}

/// The audit log on its own page (admins only: it covers every account).
async fn page_handler(
    State(st): State<AppState>,
    User(user): User,
    Query(q): Query<Filter>,
) -> Result<Response, AppError> {
    if !user.admin {
        return Err(AppError(
            axum::http::StatusCode::FORBIDDEN,
            "The audit log is for admins.".into(),
        ));
    }
    const LIMIT: usize = 500;
    let events = st.0.audit.recent_where(LIMIT, |e| q.keep(e)).await;
    let machine_usage = crate::machines::nav_usage(&st, &user).await?;
    Ok(page(AuditPage {
        csrf: Some(user.csrf.clone()),
        user,
        machine_usage,
        events,
        action: q.action,
        who: q.who,
        limit: LIMIT,
        dir: st.0.config.portal_audit_dir.is_some(),
    })?
    .into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn writes_reads_and_prunes() {
        let dir =
            std::env::temp_dir().join(format!("audit-test-{}", crate::session::random_token()));
        tokio::fs::create_dir_all(&dir).await.unwrap();
        tokio::fs::write(dir.join("audit-2000-01-01.jsonl"), "{}\n")
            .await
            .unwrap();
        let a = Audit::new(Some(dir.clone()), Duration::from_secs(90 * 86400));
        let u = Session::new("kanidm", "s1", "a@x", "A", false, Duration::from_secs(60));
        a.record(Audit::event(&u, "terminal.open", "fleet-a/web", "shell"))
            .await;
        a.record(Audit::event(&u, "terminal.close", "fleet-a/web", ""))
            .await;
        assert!(!dir.join("audit-2000-01-01.jsonl").exists());
        let r = a.recent(10).await;
        assert_eq!(r.len(), 2);
        assert_eq!(r[0].action, "terminal.close");
        assert_eq!(r[1].actor, "kanidm/s1");
        assert_eq!(r[1].time.len(), 20);
        assert_eq!(a.recent(1).await.len(), 1);
        let f = Filter {
            action: "TERMINAL".into(),
            who: "a@x".into(),
        };
        let r = a.recent_where(10, |e| f.keep(e)).await;
        assert_eq!(r.len(), 2);
        let f = Filter {
            action: "open".into(),
            who: String::new(),
        };
        assert_eq!(a.recent_where(10, |e| f.keep(e)).await.len(), 1);
        assert!(matches("Machine.Create", ""));
        let _ = tokio::fs::remove_dir_all(&dir).await;
        assert!(Audit::new(None, Duration::ZERO).recent(5).await.is_empty());
    }

    #[tokio::test]
    async fn rotates_by_size_and_reads_newest_first() {
        let dir =
            std::env::temp_dir().join(format!("audit-rot-{}", crate::session::random_token()));
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let a = Audit::with_limits(Some(dir.clone()), Duration::from_secs(90 * 86400), 260, 0);
        let u = Session::new("kanidm", "s1", "a@x", "A", false, Duration::from_secs(60));
        for i in 0..6 {
            a.record(Audit::event(
                &u,
                &format!("test.{i}"),
                "fleet-a/web",
                "x".repeat(80),
            ))
            .await;
        }
        let today = day_of(now());
        assert!(dir.join(format!("audit-{today}.jsonl")).exists());
        assert!(dir.join(format!("audit-{today}.1.jsonl")).exists());
        let r = a.recent(100).await;
        assert_eq!(r.len(), 6);
        for (i, ev) in r.iter().enumerate() {
            assert_eq!(ev.action, format!("test.{}", 5 - i));
        }
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn prunes_oldest_files_above_total_size() {
        let dir =
            std::env::temp_dir().join(format!("audit-total-{}", crate::session::random_token()));
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let old = day_of(now() - time::Duration::days(2));
        let mid = day_of(now() - time::Duration::days(1));
        tokio::fs::write(dir.join(format!("audit-{old}.jsonl")), vec![b'x'; 400])
            .await
            .unwrap();
        tokio::fs::write(dir.join(format!("audit-{mid}.jsonl")), vec![b'x'; 400])
            .await
            .unwrap();
        let a = Audit::with_limits(
            Some(dir.clone()),
            Duration::from_secs(90 * 86400),
            1024,
            500,
        );
        let u = Session::new("kanidm", "s1", "a@x", "A", false, Duration::from_secs(60));
        a.record(Audit::event(&u, "terminal.open", "fleet-a/web", "shell"))
            .await;
        assert!(!dir.join(format!("audit-{old}.jsonl")).exists());
        assert!(dir.join(format!("audit-{mid}.jsonl")).exists());
        assert!(dir.join(format!("audit-{}.jsonl", day_of(now()))).exists());
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[test]
    fn parses_segments() {
        assert_eq!(
            parse_segment("audit-2026-12-17.jsonl"),
            Some(("2026-12-17".into(), 0))
        );
        assert_eq!(
            parse_segment("audit-2026-12-17.12.jsonl"),
            Some(("2026-12-17".into(), 12))
        );
        assert_eq!(parse_segment("audit-not-a-day.jsonl"), None);
        assert_eq!(parse_segment("other.jsonl"), None);
    }
}
