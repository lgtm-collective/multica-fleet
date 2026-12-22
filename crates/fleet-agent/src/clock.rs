//! UTC time helpers shared by the task-start shims (cold-resume guard, handoff).

use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

/// Seconds since the Unix epoch, with fraction.
pub fn now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// An RFC 3339 timestamp (`2026-01-01T00:00:00Z` / offset) → Unix seconds.
pub fn parse_rfc3339(text: &str) -> Option<f64> {
    OffsetDateTime::parse(text, &Rfc3339)
        .ok()
        .map(|dt| dt.unix_timestamp_nanos() as f64 / 1_000_000_000.0)
}

fn utc(ts: f64) -> OffsetDateTime {
    OffsetDateTime::from_unix_timestamp(ts as i64).unwrap_or(OffsetDateTime::UNIX_EPOCH)
}

fn parts(ts: f64) -> (i32, u8, u8, u8, u8, u8) {
    let dt = utc(ts);
    (
        dt.year(),
        dt.month() as u8,
        dt.day(),
        dt.hour(),
        dt.minute(),
        dt.second(),
    )
}

/// `2026-12-18T17:32:41+00:00` (Python `isoformat(timespec="seconds")`).
pub fn iso_utc(ts: f64) -> String {
    let (y, mo, d, h, mi, s) = parts(ts);
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}+00:00")
}

/// `2026-12-18T17:32:41Z`.
pub fn utc_z(ts: f64) -> String {
    let (y, mo, d, h, mi, s) = parts(ts);
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}Z")
}

/// `2026-12-18 17:32` (UTC).
pub fn utc_minute(ts: f64) -> String {
    let (y, mo, d, h, mi, _) = parts(ts);
    format!("{y:04}-{mo:02}-{d:02} {h:02}:{mi:02}")
}
