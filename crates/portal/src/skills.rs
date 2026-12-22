//! Skills page (`/skills`): every user keeps skill sets (folders) of skills (markdown files) in a
//! local directory, `<FLEET_PORTAL_SKILLS_DIR>/<account>/<set>/<skill>.md` (a mounted volume), and
//! sees the admins' `SharedSkillset` resources read-only on a second tab. The page has a tree of
//! sets and skills next to the navigation and a split-pane markdown editor (CodeMirror 6 source,
//! rendered preview). Agent profiles pick sets (personal and shared); the machine installs the
//! picked sets into the CLI's skills directory per task.

use std::path::{Path as FsPath, PathBuf};

use askama::Template;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Multipart, Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Form, Router};
use kube::ResourceExt;
use serde::Deserialize;

use crate::session::{Session, User};
use crate::{AppError, AppState};

/// Largest skill file the editor saves.
pub const MAX_SKILL_BYTES: usize = 256 * 1024;
/// Limits per account, so a volume cannot be filled through the portal.
pub const MAX_SETS: usize = 100;
pub const MAX_SKILLS_PER_SET: usize = 200;
/// Largest multipart upload (a folder of skills) accepted at once.
pub const MAX_UPLOAD_BYTES: usize = 8 * 1024 * 1024;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/skills", get(page_handler))
        .route("/skills/sets", post(create_set))
        .route("/skills/sets/{set}/rename", post(rename_set))
        .route("/skills/sets/{set}/delete", post(delete_set))
        .route("/skills/sets/{set}/skills", post(create_skill))
        .route(
            "/skills/upload",
            post(upload_skills).layer(DefaultBodyLimit::max(MAX_UPLOAD_BYTES)),
        )
        .route("/skills/sets/{set}/download", get(download_set))
        .route(
            "/skills/sets/{set}/skills/{skill}",
            get(read_skill).put(write_skill),
        )
        .route(
            "/skills/shared/sets/{set}/download",
            get(download_shared_set),
        )
        .route(
            "/skills/shared/sets/{set}/skills/{skill}",
            get(read_shared_skill),
        )
        .route(
            "/skills/sets/{set}/skills/{skill}/delete",
            post(delete_skill),
        )
}

// ------------------------------------------------------------------ store (pure file handling)

/// A set and its skills (names without `.md`), sorted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkillSet {
    pub name: String,
    pub skills: Vec<String>,
}

/// Set and skill names: a letter or digit first, then letters, digits, `_`, `-`, `.`.
pub fn valid_name(n: &str) -> bool {
    let mut c = n.chars();
    n.len() <= 64
        && c.next().is_some_and(|f| f.is_ascii_alphanumeric())
        && c.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.'))
        && !n.contains("..")
        && !n.ends_with('.')
}

/// Set names: a personal set is offered in agent profiles as `user-<name>`, so its short name
/// must leave room for that prefix.
pub fn valid_set_name(n: &str) -> bool {
    api::shared_skillset::valid_user_name(n)
}

fn check(n: &str, what: &str) -> Result<(), String> {
    if valid_name(n) {
        Ok(())
    } else {
        Err(format!(
            "{what} names use letters, digits, `_`, `-` and `.` (at most 64 characters)."
        ))
    }
}

fn check_set(n: &str) -> Result<(), String> {
    if valid_set_name(n) {
        Ok(())
    } else {
        Err("Skill set names use letters, digits, `_`, `-` and `.` (at most 59 characters).".into())
    }
}

/// The skills of one account on disk.
#[derive(Clone, Debug)]
pub struct Store {
    dir: PathBuf,
}

impl Store {
    /// `root` is the skills directory; `account` the account's name (already a safe k8s name).
    pub fn new(root: &str, account: &str) -> Result<Store, String> {
        if !valid_name(account) {
            return Err("invalid account name".into());
        }
        Ok(Store {
            dir: FsPath::new(root).join(account),
        })
    }

    fn set_dir(&self, set: &str) -> Result<PathBuf, String> {
        check(set, "Skill set")?;
        Ok(self.dir.join(set))
    }

    fn skill_file(&self, set: &str, skill: &str) -> Result<PathBuf, String> {
        check(skill, "Skill")?;
        Ok(self.set_dir(set)?.join(format!("{skill}.md")))
    }

    pub fn list(&self) -> Vec<SkillSet> {
        let mut sets: Vec<SkillSet> = read_names(&self.dir, None)
            .into_iter()
            .filter(|n| valid_set_name(n) && self.dir.join(n).is_dir())
            .map(|name| SkillSet {
                skills: read_names(&self.dir.join(&name), Some("md")),
                name,
            })
            .collect();
        sets.sort_by(|a, b| a.name.cmp(&b.name));
        sets
    }

    pub fn create_set(&self, set: &str) -> Result<(), String> {
        check_set(set)?;
        let d = self.set_dir(set)?;
        if d.exists() {
            return Err(format!("The skill set {set} exists already."));
        }
        if self.list().len() >= MAX_SETS {
            return Err(format!("At most {MAX_SETS} skill sets."));
        }
        std::fs::create_dir_all(&d).map_err(|e| io_at(&d, e))
    }

    pub fn rename_set(&self, from: &str, to: &str) -> Result<(), String> {
        check_set(to)?;
        let (a, b) = (self.set_dir(from)?, self.set_dir(to)?);
        if !a.is_dir() {
            return Err("No such skill set.".into());
        }
        if b.exists() {
            return Err(format!("The skill set {to} exists already."));
        }
        std::fs::rename(&a, &b).map_err(|e| io_at(&a, e))
    }

    pub fn delete_set(&self, set: &str) -> Result<(), String> {
        let d = self.set_dir(set)?;
        std::fs::remove_dir_all(&d).map_err(|e| io_at(&d, e))
    }

    pub fn read(&self, set: &str, skill: &str) -> Result<String, String> {
        let f = self.skill_file(set, skill)?;
        std::fs::read_to_string(&f).map_err(|e| io_at(&f, e))
    }

    /// Creates or replaces a skill; the write is atomic.
    pub fn write(&self, set: &str, skill: &str, text: &str) -> Result<(), String> {
        if text.len() > MAX_SKILL_BYTES {
            return Err(format!(
                "A skill may be {} KiB at most.",
                MAX_SKILL_BYTES / 1024
            ));
        }
        let f = self.skill_file(set, skill)?;
        let d = self.set_dir(set)?;
        if !d.is_dir() {
            return Err("No such skill set.".into());
        }
        if !f.exists() && read_names(&d, Some("md")).len() >= MAX_SKILLS_PER_SET {
            return Err(format!("At most {MAX_SKILLS_PER_SET} skills per set."));
        }
        let tmp = d.join(format!(".{skill}.tmp"));
        std::fs::write(&tmp, text).map_err(|e| io_at(&tmp, e))?;
        std::fs::rename(&tmp, &f).map_err(|e| io_at(&tmp, e))
    }

    pub fn delete(&self, set: &str, skill: &str) -> Result<(), String> {
        let f = self.skill_file(set, skill)?;
        std::fs::remove_file(&f).map_err(|e| io_at(&f, e))
    }

    /// The set as a ZIP file (`<set>/<skill>.md`, stored uncompressed).
    pub fn zip(&self, set: &str) -> Result<Vec<u8>, String> {
        let d = self.set_dir(set)?;
        if !d.is_dir() {
            return Err("Not found.".into());
        }
        let mut entries = vec![];
        for skill in read_names(&d, Some("md")) {
            let path = d.join(format!("{skill}.md"));
            let data = std::fs::read(&path).map_err(|e| io_at(&path, e))?;
            entries.push(ZipEntry {
                name: format!("{set}/{skill}.md"),
                data,
            });
        }
        zip_stored(&entries).map_err(|e| {
            tracing::error!(error = %e, "skills zip");
            "The skill set could not be packed.".into()
        })
    }
}

struct ZipEntry {
    name: String,
    data: Vec<u8>,
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

/// Minimal ZIP writer with STORED (uncompressed) entries; enough for a handful of markdown files
/// and keeps the portal free of a compression dependency.
fn zip_stored(entries: &[ZipEntry]) -> Result<Vec<u8>, String> {
    const DOS_DATE: u16 = 0x0021; // 1980-01-01
    const FLAGS: u16 = 0x0800; // UTF-8 names
    let mut out = Vec::new();
    let mut central = Vec::new();
    for e in entries {
        let name = e.name.as_bytes();
        let size = u32::try_from(e.data.len()).map_err(|_| "entry too large")?;
        let name_len = u16::try_from(name.len()).map_err(|_| "name too long")?;
        let offset = u32::try_from(out.len()).map_err(|_| "archive too large")?;
        let crc = crc32(&e.data);
        out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes()); // version needed
        out.extend_from_slice(&FLAGS.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // STORED
        out.extend_from_slice(&0u16.to_le_bytes()); // time
        out.extend_from_slice(&DOS_DATE.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&name_len.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // extra
        out.extend_from_slice(name);
        out.extend_from_slice(&e.data);

        central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes()); // version made by
        central.extend_from_slice(&20u16.to_le_bytes()); // version needed
        central.extend_from_slice(&FLAGS.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes()); // STORED
        central.extend_from_slice(&0u16.to_le_bytes()); // time
        central.extend_from_slice(&DOS_DATE.to_le_bytes());
        central.extend_from_slice(&crc.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&name_len.to_le_bytes());
        for _ in 0..4 {
            central.extend_from_slice(&0u16.to_le_bytes()); // extra, comment, disk, internal attrs
        }
        central.extend_from_slice(&0u32.to_le_bytes()); // external attrs
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(name);
    }
    let central_offset = u32::try_from(out.len()).map_err(|_| "archive too large")?;
    let central_size = u32::try_from(central.len()).map_err(|_| "archive too large")?;
    let count = u16::try_from(entries.len()).map_err(|_| "too many entries")?;
    out.extend_from_slice(&central);
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // disk
    out.extend_from_slice(&0u16.to_le_bytes()); // central dir disk
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&central_size.to_le_bytes());
    out.extend_from_slice(&central_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // comment
    Ok(out)
}

fn le16(d: &[u8], o: usize) -> Option<u16> {
    Some(u16::from_le_bytes(d.get(o..o + 2)?.try_into().ok()?))
}

fn le32(d: &[u8], o: usize) -> Option<u32> {
    Some(u32::from_le_bytes(d.get(o..o + 4)?.try_into().ok()?))
}

fn find_eocd(data: &[u8]) -> Option<usize> {
    if data.len() < 22 {
        return None;
    }
    let start = data.len().saturating_sub(22 + u16::MAX as usize);
    for i in (start..=data.len() - 22).rev() {
        if data[i..i + 4] == [0x50, 0x4b, 0x05, 0x06]
            && le16(data, i + 20)? as usize == data.len() - i - 22
        {
            return Some(i);
        }
    }
    None
}

/// Markdown entries of an uploaded ZIP, extracted into memory. Supports STORED and DEFLATE;
/// non-markdown files are ignored, as in folder uploads.
fn zip_markdown_entries(data: &[u8]) -> Result<Vec<(String, Vec<u8>)>, String> {
    let eocd = find_eocd(data).ok_or("not a ZIP file.")?;
    if le16(data, eocd + 4) != Some(0)
        || le16(data, eocd + 6) != Some(0)
        || le16(data, eocd + 8) != le16(data, eocd + 10)
    {
        return Err("multi-volume ZIP files are not supported.".into());
    }
    let count = le16(data, eocd + 10).ok_or("invalid ZIP file.")?;
    let cd_size = le32(data, eocd + 12).ok_or("invalid ZIP file.")? as usize;
    let cd_offset = le32(data, eocd + 16).ok_or("invalid ZIP file.")? as usize;
    if count == u16::MAX || cd_size == u32::MAX as usize || cd_offset == u32::MAX as usize {
        return Err("ZIP64 archives are not supported.".into());
    }
    if cd_offset
        .checked_add(cd_size)
        .is_none_or(|end| end > data.len())
    {
        return Err("invalid ZIP file.".into());
    }
    let mut pos = cd_offset;
    let mut out = vec![];
    let mut unpacked = 0usize;
    for _ in 0..count {
        if le32(data, pos) != Some(0x0201_4b50) {
            return Err("invalid ZIP directory.".into());
        }
        let flags = le16(data, pos + 8).ok_or("invalid ZIP file.")?;
        let method = le16(data, pos + 10).ok_or("invalid ZIP file.")?;
        let crc = le32(data, pos + 16).ok_or("invalid ZIP file.")?;
        let comp_size = le32(data, pos + 20).ok_or("invalid ZIP file.")? as usize;
        let uncomp_size = le32(data, pos + 24).ok_or("invalid ZIP file.")? as usize;
        let name_len = le16(data, pos + 28).ok_or("invalid ZIP file.")? as usize;
        let extra_len = le16(data, pos + 30).ok_or("invalid ZIP file.")? as usize;
        let comment_len = le16(data, pos + 32).ok_or("invalid ZIP file.")? as usize;
        let local_off = le32(data, pos + 42).ok_or("invalid ZIP file.")? as usize;
        let name_bytes = data
            .get(pos + 46..pos + 46 + name_len)
            .ok_or("invalid ZIP directory.")?;
        let name = std::str::from_utf8(name_bytes).map_err(|_| "ZIP names must be UTF-8.")?;
        pos = pos
            .checked_add(46 + name_len + extra_len + comment_len)
            .filter(|&end| end <= data.len())
            .ok_or("invalid ZIP directory.")?;
        if name.ends_with('/') {
            continue;
        }
        let lower = name.to_ascii_lowercase();
        if !lower.ends_with(".md") && !lower.ends_with(".markdown") {
            continue;
        }
        if flags & 1 != 0 {
            return Err(format!("{name}: encrypted ZIP entries are not supported."));
        }
        if uncomp_size > MAX_SKILL_BYTES {
            return Err(format!(
                "{name}: a skill may be {} KiB at most.",
                MAX_SKILL_BYTES / 1024
            ));
        }
        if le32(data, local_off) != Some(0x0403_4b50) {
            return Err(format!("{name}: invalid ZIP entry."));
        }
        let local_name_len = le16(data, local_off + 26).ok_or("invalid ZIP file.")? as usize;
        let local_extra_len = le16(data, local_off + 28).ok_or("invalid ZIP file.")? as usize;
        let data_start = local_off
            .checked_add(30 + local_name_len + local_extra_len)
            .ok_or("invalid ZIP file.")?;
        let raw = data
            .get(
                data_start
                    ..data_start
                        .checked_add(comp_size)
                        .ok_or("invalid ZIP file.")?,
            )
            .ok_or(format!("{name}: truncated ZIP entry."))?;
        let bytes = match method {
            0 => raw.to_vec(),
            8 => inflate(raw, MAX_SKILL_BYTES)
                .map_err(|_| format!("{name}: invalid compressed data."))?,
            _ => {
                return Err(format!(
                    "{name}: unsupported ZIP compression method {method}."
                ));
            }
        };
        if bytes.len() > MAX_SKILL_BYTES {
            return Err(format!(
                "{name}: a skill may be {} KiB at most.",
                MAX_SKILL_BYTES / 1024
            ));
        }
        if crc32(&bytes) != crc {
            return Err(format!("{name}: checksum mismatch in ZIP file."));
        }
        unpacked = unpacked
            .checked_add(bytes.len())
            .ok_or("invalid ZIP file.")?;
        if unpacked > MAX_UPLOAD_BYTES {
            return Err(format!(
                "The unpacked upload is larger than {} MiB.",
                MAX_UPLOAD_BYTES / (1024 * 1024)
            ));
        }
        out.push((name.to_string(), bytes));
    }
    Ok(out)
}

struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
    bit: u8,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            pos: 0,
            bit: 0,
        }
    }

    fn read_bits(&mut self, n: u8) -> Result<u32, String> {
        let mut v = 0u32;
        for i in 0..n {
            let byte = *self
                .data
                .get(self.pos)
                .ok_or("unexpected end of compressed data.")?;
            v |= (((byte >> self.bit) & 1) as u32) << i;
            self.bit += 1;
            if self.bit == 8 {
                self.bit = 0;
                self.pos += 1;
            }
        }
        Ok(v)
    }

    fn align(&mut self) {
        if self.bit != 0 {
            self.bit = 0;
            self.pos += 1;
        }
    }

    fn read_bytes(&mut self, n: usize) -> Result<&'a [u8], String> {
        self.align();
        let end = self
            .pos
            .checked_add(n)
            .filter(|&end| end <= self.data.len())
            .ok_or("unexpected end of compressed data.")?;
        let start = self.pos;
        self.pos = end;
        Ok(&self.data[start..end])
    }
}

struct Huffman {
    count: [u16; 16],
    symbol: Vec<u16>,
}

impl Huffman {
    fn new(lengths: &[u8]) -> Result<Self, String> {
        let mut count = [0u16; 16];
        for &l in lengths {
            if l > 15 {
                return Err("invalid Huffman table.".into());
            }
            if l > 0 {
                count[l as usize] += 1;
            }
        }
        let mut left = 1i32;
        for &c in &count[1..] {
            left = (left << 1) - c as i32;
            if left < 0 {
                return Err("invalid Huffman table.".into());
            }
        }
        let mut offs = [0u16; 16];
        let mut acc = 0u16;
        for (bits, &c) in count.iter().enumerate().skip(1) {
            offs[bits] = acc;
            acc += c;
        }
        let mut symbol = vec![0u16; lengths.len()];
        for (sym, &l) in lengths.iter().enumerate() {
            if l > 0 {
                symbol[offs[l as usize] as usize] = sym as u16;
                offs[l as usize] += 1;
            }
        }
        Ok(Self { count, symbol })
    }

    fn decode(&self, r: &mut BitReader) -> Result<u16, String> {
        let mut code = 0u32;
        let mut first = 0u32;
        let mut index = 0u32;
        for len in 1..=15 {
            code = (code << 1) | r.read_bits(1)?;
            let count = self.count[len] as u32;
            if code >= first && code - first < count {
                return Ok(self.symbol[(index + code - first) as usize]);
            }
            index += count;
            first = (first + count) << 1;
        }
        Err("invalid Huffman code.".into())
    }
}

const LEN_BASE: [u16; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258,
];
const LEN_EXTRA: [u8; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];
const DIST_BASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];
const DIST_EXTRA: [u8; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13,
];

fn inflate_codes(
    r: &mut BitReader,
    lit: &Huffman,
    dist: &Huffman,
    out: &mut Vec<u8>,
    max: usize,
) -> Result<(), String> {
    loop {
        let sym = lit.decode(r)?;
        match sym {
            0..=255 => {
                if out.len() >= max {
                    return Err("decompressed data too large.".into());
                }
                out.push(sym as u8);
            }
            256 => return Ok(()),
            257..=285 => {
                let i = (sym - 257) as usize;
                let len = LEN_BASE[i] as usize + r.read_bits(LEN_EXTRA[i])? as usize;
                let dsym = dist.decode(r)?;
                if dsym > 29 {
                    return Err("invalid distance code.".into());
                }
                let j = dsym as usize;
                let back = DIST_BASE[j] as usize + r.read_bits(DIST_EXTRA[j])? as usize;
                if back == 0 || back > out.len() {
                    return Err("invalid distance.".into());
                }
                if out.len().checked_add(len).is_none_or(|end| end > max) {
                    return Err("decompressed data too large.".into());
                }
                for _ in 0..len {
                    let b = out[out.len() - back];
                    out.push(b);
                }
            }
            _ => return Err("invalid length code.".into()),
        }
    }
}

/// Raw DEFLATE decompression (RFC 1951), enough for ZIP uploads without a new dependency.
fn inflate(data: &[u8], max: usize) -> Result<Vec<u8>, String> {
    let mut r = BitReader::new(data);
    let mut out = Vec::new();
    loop {
        let final_block = r.read_bits(1)? == 1;
        match r.read_bits(2)? {
            0 => {
                r.align();
                let len = r.read_bits(16)? as usize;
                let nlen = r.read_bits(16)? as u16;
                if len as u16 != !nlen {
                    return Err("invalid stored block.".into());
                }
                if out.len().checked_add(len).is_none_or(|end| end > max) {
                    return Err("decompressed data too large.".into());
                }
                out.extend_from_slice(r.read_bytes(len)?);
            }
            1 => {
                let lit_lengths: Vec<u8> = (0..288)
                    .map(|s| match s {
                        0..=143 => 8,
                        144..=255 => 9,
                        256..=279 => 7,
                        _ => 8,
                    })
                    .collect();
                let lit = Huffman::new(&lit_lengths)?;
                let dist = Huffman::new(&[5u8; 32])?;
                inflate_codes(&mut r, &lit, &dist, &mut out, max)?;
            }
            2 => {
                let hlit = r.read_bits(5)? as usize + 257;
                let hdist = r.read_bits(5)? as usize + 1;
                let hclen = r.read_bits(4)? as usize + 4;
                if hlit > 286 || hdist > 32 {
                    return Err("invalid dynamic block.".into());
                }
                const ORDER: [usize; 19] = [
                    16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
                ];
                let mut cl_lengths = [0u8; 19];
                for &idx in ORDER.iter().take(hclen) {
                    cl_lengths[idx] = r.read_bits(3)? as u8;
                }
                let cl = Huffman::new(&cl_lengths)?;
                let total = hlit + hdist;
                let mut lengths: Vec<u8> = Vec::with_capacity(total);
                while lengths.len() < total {
                    let sym = cl.decode(&mut r)?;
                    let n = match sym {
                        0..=15 => {
                            lengths.push(sym as u8);
                            continue;
                        }
                        16 => {
                            let prev = *lengths.last().ok_or("invalid dynamic block.")?;
                            let n = r.read_bits(2)? as usize + 3;
                            (prev, n)
                        }
                        17 => (0, r.read_bits(3)? as usize + 3),
                        18 => (0, r.read_bits(7)? as usize + 11),
                        _ => return Err("invalid code length.".into()),
                    };
                    if lengths.len() + n.1 > total {
                        return Err("invalid dynamic block.".into());
                    }
                    let old = lengths.len();
                    lengths.resize(old + n.1, n.0);
                }
                let lit = Huffman::new(&lengths[..hlit])?;
                let dist = Huffman::new(&lengths[hlit..])?;
                inflate_codes(&mut r, &lit, &dist, &mut out, max)?;
            }
            _ => return Err("invalid block type.".into()),
        }
        if final_block {
            return Ok(out);
        }
    }
}

fn io_at(path: &FsPath, e: std::io::Error) -> String {
    if e.kind() == std::io::ErrorKind::NotFound {
        "Not found.".into()
    } else {
        tracing::error!(path = %path.display(), error = %e, "skills storage");
        "The skills storage is not available right now.".into()
    }
}

/// File or directory names in `dir`; with `ext` only `<name>.<ext>` files (name returned).
fn read_names(dir: &FsPath, ext: Option<&str>) -> Vec<String> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return vec![],
        Err(e) => {
            tracing::warn!(path = %dir.display(), error = %e, "reading skills directory failed");
            return vec![];
        }
    };
    let mut out: Vec<String> = entries
        .flatten()
        .filter_map(|e| {
            let n = e.file_name().into_string().ok()?;
            match ext {
                Some(x) => {
                    let stem = n.strip_suffix(&format!(".{x}"))?;
                    (e.path().is_file() && valid_name(stem)).then(|| stem.to_string())
                }
                None => Some(n),
            }
        })
        .collect();
    out.sort();
    out
}

// ------------------------------------------------------------------ pages and handlers

#[derive(Template)]
#[template(path = "skills.html")]
struct SkillsPage {
    csrf: Option<String>,
    user: Session,
    machine_usage: Option<crate::machines::NavUsage>,
    sets: Vec<SkillSet>,
    /// Shared sets visible to the viewer (read-only tab).
    shared: Vec<crate::shared_skillsets::SharedSkillsetView>,
    /// `mine` or `shared`.
    tab: String,
    /// The set and skill open in the editor (empty: none).
    open_set: String,
    open_skill: String,
    /// Markdown of the open shared skill (read-only).
    open_content: String,
    /// Description of the open shared set.
    open_description: String,
    /// Git source/status of the open shared set.
    open_source: Option<crate::shared_skillsets::SharedSkillsetSourceView>,
    error: Option<String>,
    notice: Option<String>,
}

#[derive(Deserialize)]
struct PageQuery {
    #[serde(default)]
    tab: String,
    #[serde(default)]
    set: String,
    #[serde(default)]
    skill: String,
    error: Option<String>,
    notice: Option<String>,
}

async fn store_of(st: &AppState, user: &Session) -> Result<Result<Store, Response>, AppError> {
    let Some(a) = st.0.account_of(user).await? else {
        return Ok(Err(Redirect::to("/account").into_response()));
    };
    Store::new(&st.0.config.portal_skills_dir, &a.name_any())
        .map(Ok)
        .map_err(|e| {
            tracing::error!(account = %a.name_any(), error = %e, "opening skills storage failed");
            AppError(StatusCode::INTERNAL_SERVER_ERROR, e)
        })
}

fn csrf_check(user: &Session, token: &str) -> Result<(), AppError> {
    if user.csrf_ok(token) {
        Ok(())
    } else {
        Err(AppError(StatusCode::FORBIDDEN, "invalid CSRF token".into()))
    }
}

fn csrf_header(user: &Session, h: &HeaderMap) -> Result<(), AppError> {
    csrf_check(
        user,
        h.get("x-csrf-token")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default(),
    )
}

fn enc(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

fn back(set: &str, skill: &str, error: Option<&str>) -> Response {
    let mut url = format!("/skills?set={}&skill={}", enc(set), enc(skill));
    if let Some(e) = error {
        url.push_str(&format!("&error={}", enc(e)));
    }
    Redirect::to(&url).into_response()
}

fn text_err(e: String) -> Response {
    let code = if e == "Not found." {
        StatusCode::NOT_FOUND
    } else {
        StatusCode::BAD_REQUEST
    };
    (code, e).into_response()
}

async fn page_handler(
    State(st): State<AppState>,
    User(user): User,
    Query(q): Query<PageQuery>,
) -> Result<Response, AppError> {
    let store = match store_of(&st, &user).await? {
        Ok(s) => s,
        Err(r) => return Ok(r),
    };
    let shared_all = crate::shared_skillsets::all(&st).await?;
    let shared = crate::shared_skillsets::system_views(&shared_all, &user.groups, user.admin);
    let tab = if q.tab == "shared" { "shared" } else { "mine" };
    let mut open_set = q.set;
    let mut open_skill = q.skill;
    let mut open_content = String::new();
    let mut open_description = String::new();
    let mut open_source = None;
    if tab == "shared" {
        let found = shared.iter().find(|s| s.name == open_set).and_then(|s| {
            s.skills
                .iter()
                .find(|k| k.name == open_skill)
                .map(|k| (k, s.description.clone(), s.source.clone()))
        });
        if let Some((k, description, source)) = found {
            open_content = k.content.clone();
            open_description = description;
            open_source = source;
        } else {
            open_set.clear();
            open_skill.clear();
        }
    }
    let machine_usage = crate::machines::nav_usage(&st, &user).await?;
    let body = SkillsPage {
        csrf: Some(user.csrf.clone()),
        user,
        machine_usage,
        sets: store.list(),
        shared,
        tab: tab.to_string(),
        open_set,
        open_skill,
        open_content,
        open_description,
        open_source,
        error: q.error,
        notice: q.notice,
    }
    .render()?;
    // CodeMirror injects its own <style> elements: this page (only) allows inline styles.
    let mut r = axum::response::Html(body).into_response();
    r.headers_mut().insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(
            "default-src 'self'; style-src 'self' 'unsafe-inline'; connect-src 'self'; \
             img-src 'self' data:; object-src 'none'; base-uri 'none'; form-action 'self'; \
             frame-ancestors 'none'",
        ),
    );
    Ok(r)
}

#[derive(Deserialize)]
struct NameForm {
    csrf: String,
    name: String,
}

#[derive(Deserialize)]
struct CsrfForm {
    csrf: String,
}

async fn create_set(
    State(st): State<AppState>,
    User(user): User,
    Form(f): Form<NameForm>,
) -> Result<Response, AppError> {
    csrf_check(&user, &f.csrf)?;
    let store = match store_of(&st, &user).await? {
        Ok(s) => s,
        Err(r) => return Ok(r),
    };
    let name = f.name.trim();
    Ok(match store.create_set(name) {
        Ok(()) => back(name, "", None),
        Err(e) => back("", "", Some(&e)),
    })
}

async fn rename_set(
    State(st): State<AppState>,
    User(user): User,
    Path(set): Path<String>,
    Form(f): Form<NameForm>,
) -> Result<Response, AppError> {
    csrf_check(&user, &f.csrf)?;
    let store = match store_of(&st, &user).await? {
        Ok(s) => s,
        Err(r) => return Ok(r),
    };
    let name = f.name.trim();
    Ok(match store.rename_set(&set, name) {
        Ok(()) => back(name, "", None),
        Err(e) => back(&set, "", Some(&e)),
    })
}

async fn delete_set(
    State(st): State<AppState>,
    User(user): User,
    Path(set): Path<String>,
    Form(f): Form<CsrfForm>,
) -> Result<Response, AppError> {
    csrf_check(&user, &f.csrf)?;
    let store = match store_of(&st, &user).await? {
        Ok(s) => s,
        Err(r) => return Ok(r),
    };
    Ok(match store.delete_set(&set) {
        Ok(()) => back("", "", None),
        Err(e) => back(&set, "", Some(&e)),
    })
}

async fn create_skill(
    State(st): State<AppState>,
    User(user): User,
    Path(set): Path<String>,
    Form(f): Form<NameForm>,
) -> Result<Response, AppError> {
    csrf_check(&user, &f.csrf)?;
    let store = match store_of(&st, &user).await? {
        Ok(s) => s,
        Err(r) => return Ok(r),
    };
    let name = f.name.trim().trim_end_matches(".md");
    if store.read(&set, name).is_ok() {
        return Ok(back(&set, name, None));
    }
    let template =
        format!("---\nname: {name}\ndescription: When to use this skill\n---\n\n# {name}\n\n");
    Ok(match store.write(&set, name, &template) {
        Ok(()) => back(&set, name, None),
        Err(e) => back(&set, "", Some(&e)),
    })
}

/// A skill name from an uploaded path: `foo.md` -> `foo`; a Claude-style `<dir>/SKILL.md` ->
/// `<dir>`. Otherwise fall back to the front matter `name:`.
fn uploaded_name(path: &str, text: &str) -> Option<String> {
    api::shared_skillset::skill_name_from_path(path, text)
}

fn add_skill_file(
    filename: &str,
    data: &[u8],
    files: &mut Vec<(String, String)>,
    error: &mut Option<String>,
) {
    let path = filename.replace('\\', "/");
    let lower = path.to_ascii_lowercase();
    let is_md = lower.ends_with(".md") || lower.ends_with(".markdown");
    if !is_md {
        // Folder uploads often contain images and other supporting files: skip those.
        if !path.contains('/') {
            *error = Some(format!(
                "{filename}: only markdown (.md) files can be uploaded as skills."
            ));
        }
        return;
    }
    if data.len() > MAX_SKILL_BYTES {
        *error = Some(format!(
            "{filename}: a skill may be {} KiB at most.",
            MAX_SKILL_BYTES / 1024
        ));
        return;
    }
    let Ok(text) = std::str::from_utf8(data) else {
        *error = Some(format!("{filename}: the skill must be UTF-8 text."));
        return;
    };
    let Some(name) = uploaded_name(filename, text) else {
        *error = Some(format!(
            "{filename}: cannot use this as a skill name (letters, digits, `_`, `-`, `.`; at most 64 characters)."
        ));
        return;
    };
    files.push((name, text.to_string()));
}

fn zip_name_hint(filename: &str) -> Option<String> {
    let path = filename.replace('\\', "/");
    let base = path.rsplit('/').next()?;
    if !base.to_ascii_lowercase().ends_with(".zip") || base.len() <= 4 {
        return None;
    }
    let stem = &base[..base.len() - 4];
    valid_set_name(stem).then(|| stem.to_string())
}

/// Set name for a ZIP used to create a new set: its single top-level folder (`<set>/<skill>.md`),
/// otherwise the ZIP file's own name.
fn zip_set_hint(filename: &str, entries: &[(String, Vec<u8>)]) -> Option<String> {
    let mut root: Option<String> = None;
    for (path, _) in entries {
        let path = path.replace('\\', "/");
        let mut parts = path.split('/').filter(|p| !p.is_empty());
        let first = parts.next()?;
        if parts.next().is_none() || !valid_set_name(first) {
            return zip_name_hint(filename);
        }
        match &root {
            None => root = Some(first.to_string()),
            Some(r) if r == first => {}
            Some(_) => return zip_name_hint(filename),
        }
    }
    root.or_else(|| zip_name_hint(filename))
}

async fn upload_skills(
    State(st): State<AppState>,
    User(user): User,
    mut multipart: Multipart,
) -> Result<Response, AppError> {
    let store = match store_of(&st, &user).await? {
        Ok(s) => s,
        Err(r) => return Ok(r),
    };
    let mut csrf = String::new();
    let mut set = String::new();
    let mut files: Vec<(String, String)> = vec![];
    let mut error: Option<String> = None;
    let mut total = 0usize;
    let mut unpacked_total = 0usize;
    let mut zip_hints: Vec<String> = vec![];
    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(|e| AppError(StatusCode::BAD_REQUEST, format!("Upload failed: {e}")))?
    {
        let field_name = field.name().unwrap_or_default().to_string();
        if field_name == "csrf" {
            csrf = field
                .text()
                .await
                .map_err(|e| AppError(StatusCode::BAD_REQUEST, format!("Upload failed: {e}")))?;
            continue;
        }
        if field_name == "set" {
            set = field
                .text()
                .await
                .map_err(|e| AppError(StatusCode::BAD_REQUEST, format!("Upload failed: {e}")))?;
            continue;
        }
        if field_name != "files" {
            continue;
        }
        let filename = field.file_name().unwrap_or_default().to_string();
        let data = field
            .bytes()
            .await
            .map_err(|e| AppError(StatusCode::BAD_REQUEST, format!("Upload failed: {e}")))?;
        total += data.len();
        if total > MAX_UPLOAD_BYTES {
            error = Some(format!(
                "The upload is larger than {} MiB.",
                MAX_UPLOAD_BYTES / (1024 * 1024)
            ));
            break;
        }
        if filename.is_empty() {
            continue;
        }
        if filename.to_ascii_lowercase().ends_with(".zip") {
            match zip_markdown_entries(&data) {
                Ok(entries) => {
                    if let Some(hint) = zip_set_hint(&filename, &entries) {
                        zip_hints.push(hint);
                    }
                    for (path, bytes) in entries {
                        unpacked_total += bytes.len();
                        if unpacked_total > MAX_UPLOAD_BYTES {
                            error = Some(format!(
                                "The unpacked upload is larger than {} MiB.",
                                MAX_UPLOAD_BYTES / (1024 * 1024)
                            ));
                            break;
                        }
                        add_skill_file(&path, &bytes, &mut files, &mut error);
                    }
                }
                Err(e) => error = Some(format!("{filename}: {e}")),
            }
            continue;
        }
        add_skill_file(&filename, &data, &mut files, &mut error);
    }
    csrf_check(&user, &csrf)?;
    let mut set = set.trim().to_string();
    if error.is_none() {
        if files.is_empty() {
            error = Some("No markdown skill files found in the upload.".into());
        } else if set.is_empty() {
            zip_hints.sort();
            zip_hints.dedup();
            match zip_hints.as_slice() {
                [name] => {
                    set = name.clone();
                    if store.list().iter().all(|s| s.name != set)
                        && let Err(e) = store.create_set(&set)
                    {
                        error = Some(e);
                    }
                }
                [] => {
                    error = Some(
                        "Choose a skill set, or upload a ZIP file to create a new one.".into(),
                    );
                }
                _ => {
                    error = Some("Choose a skill set: the ZIP files name different sets.".into());
                }
            }
        } else if store.list().iter().all(|s| s.name != set) {
            error = Some("No such skill set.".into());
        }
    }
    if error.is_none() {
        let existing: std::collections::BTreeSet<String> = store
            .list()
            .into_iter()
            .find(|s| s.name == set)
            .map(|s| s.skills.into_iter().collect())
            .unwrap_or_default();
        let additions: std::collections::BTreeSet<&str> = files
            .iter()
            .map(|(n, _)| n.as_str())
            .filter(|n| !existing.contains(*n))
            .collect();
        if existing.len() + additions.len() > MAX_SKILLS_PER_SET {
            error = Some(format!("At most {MAX_SKILLS_PER_SET} skills per set."));
        }
    }
    if let Some(e) = error {
        return Ok(back(&set, "", Some(&e)));
    }
    let mut names = vec![];
    for (name, text) in &files {
        if let Err(e) = store.write(&set, name, text) {
            return Ok(back(&set, "", Some(&e)));
        }
        names.push(name.as_str());
    }
    let first = names.first().copied().unwrap_or_default();
    let notice = if names.len() == 1 {
        format!("Uploaded {}.", names[0])
    } else {
        format!("Uploaded {} skills.", names.len())
    };
    let url = format!(
        "/skills?set={}&skill={}&notice={}",
        enc(&set),
        enc(first),
        enc(&notice)
    );
    Ok(Redirect::to(&url).into_response())
}

async fn delete_skill(
    State(st): State<AppState>,
    User(user): User,
    Path((set, skill)): Path<(String, String)>,
    Form(f): Form<CsrfForm>,
) -> Result<Response, AppError> {
    csrf_check(&user, &f.csrf)?;
    let store = match store_of(&st, &user).await? {
        Ok(s) => s,
        Err(r) => return Ok(r),
    };
    Ok(match store.delete(&set, &skill) {
        Ok(()) => back(&set, "", None),
        Err(e) => back(&set, &skill, Some(&e)),
    })
}

async fn read_skill(
    State(st): State<AppState>,
    User(user): User,
    Path((set, skill)): Path<(String, String)>,
) -> Result<Response, AppError> {
    let store = match store_of(&st, &user).await? {
        Ok(s) => s,
        Err(r) => return Ok(r),
    };
    Ok(match store.read(&set, &skill) {
        Ok(t) => ([(header::CONTENT_TYPE, "text/plain; charset=utf-8")], t).into_response(),
        Err(e) => text_err(e),
    })
}

async fn download_set(
    State(st): State<AppState>,
    User(user): User,
    Path(set): Path<String>,
) -> Result<Response, AppError> {
    let store = match store_of(&st, &user).await? {
        Ok(s) => s,
        Err(r) => return Ok(r),
    };
    match store.zip(&set) {
        Ok(bytes) => {
            let disposition = HeaderValue::from_str(&format!("attachment; filename=\"{set}.zip\""))
                .map_err(|_| AppError(StatusCode::BAD_REQUEST, "invalid skill set name".into()))?;
            let mut r = bytes.into_response();
            r.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/zip"),
            );
            r.headers_mut()
                .insert(header::CONTENT_DISPOSITION, disposition);
            Ok(r)
        }
        Err(e) => Ok(text_err(e)),
    }
}

async fn download_shared_set(
    State(st): State<AppState>,
    User(user): User,
    Path(set): Path<String>,
) -> Result<Response, AppError> {
    let all = crate::shared_skillsets::all(&st).await?;
    let view = crate::shared_skillsets::system_views(&all, &user.groups, user.admin)
        .into_iter()
        .find(|v| v.name == set && (v.available || user.admin));
    let Some(v) = view else {
        return Ok(text_err("Not found.".into()));
    };
    if let Err(e) = v.valid {
        return Ok(text_err(e));
    }
    let entries: Vec<ZipEntry> = v
        .skills
        .into_iter()
        .map(|k| ZipEntry {
            name: format!("{}/{}.md", v.name, k.name),
            data: k.content.into_bytes(),
        })
        .collect();
    match zip_stored(&entries) {
        Ok(bytes) => {
            let disposition =
                HeaderValue::from_str(&format!("attachment; filename=\"{}.zip\"", v.name))
                    .map_err(|_| {
                        AppError(StatusCode::BAD_REQUEST, "invalid skill set name".into())
                    })?;
            let mut r = bytes.into_response();
            r.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/zip"),
            );
            r.headers_mut()
                .insert(header::CONTENT_DISPOSITION, disposition);
            Ok(r)
        }
        Err(e) => {
            tracing::error!(error = %e, "shared skillsets zip");
            Ok(text_err("The skill set could not be packed.".into()))
        }
    }
}

async fn read_shared_skill(
    State(st): State<AppState>,
    User(user): User,
    Path((set, skill)): Path<(String, String)>,
) -> Result<Response, AppError> {
    let all = crate::shared_skillsets::all(&st).await?;
    let content = crate::shared_skillsets::system_views(&all, &user.groups, user.admin)
        .into_iter()
        .find(|v| v.name == set && (v.available || user.admin))
        .and_then(|v| {
            v.valid.ok()?;
            v.skills.into_iter().find(|k| k.name == skill)
        })
        .map(|k| k.content);
    Ok(match content {
        Some(t) => ([(header::CONTENT_TYPE, "text/plain; charset=utf-8")], t).into_response(),
        None => text_err("Not found.".into()),
    })
}

async fn write_skill(
    State(st): State<AppState>,
    User(user): User,
    Path((set, skill)): Path<(String, String)>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, AppError> {
    csrf_header(&user, &headers)?;
    let store = match store_of(&st, &user).await? {
        Ok(s) => s,
        Err(r) => return Ok(r),
    };
    let Ok(text) = std::str::from_utf8(&body) else {
        return Ok(text_err("The skill must be UTF-8 text.".into()));
    };
    Ok(match store.write(&set, &skill, text) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => text_err(e),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> Store {
        let d = std::env::temp_dir().join(format!(
            "skills-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        Store::new(d.to_str().unwrap(), "alice").unwrap()
    }

    #[test]
    fn names_are_validated() {
        for ok in ["a", "devops", "x_1-2.v3"] {
            assert!(valid_name(ok), "{ok}");
            assert!(valid_set_name(ok), "{ok}");
        }
        assert!(!valid_set_name(&"x".repeat(60)));
        for bad in [
            "",
            ".hidden",
            "a/b",
            "..",
            "a..b",
            "-x",
            "a b",
            "a.",
            &"x".repeat(65),
        ] {
            assert!(!valid_name(bad), "{bad:?}");
        }
        assert!(Store::new("/tmp", "../x").is_err());
    }

    #[test]
    fn sets_and_skills_round_trip() {
        let s = store();
        assert!(s.list().is_empty());
        s.create_set("devops").unwrap();
        assert!(s.create_set("devops").unwrap_err().contains("exists"));
        s.write("devops", "terraform", "# tf\n").unwrap();
        s.write("devops", "ansible", "# an\n").unwrap();
        assert_eq!(s.read("devops", "terraform").unwrap(), "# tf\n");
        assert_eq!(
            s.list(),
            [SkillSet {
                name: "devops".into(),
                skills: vec!["ansible".into(), "terraform".into()]
            }]
        );
        s.rename_set("devops", "ops").unwrap();
        assert_eq!(s.list()[0].name, "ops");
        s.delete("ops", "ansible").unwrap();
        assert_eq!(s.list()[0].skills, ["terraform"]);
        s.delete_set("ops").unwrap();
        assert!(s.list().is_empty());
    }

    #[test]
    fn refuses_traversal_missing_sets_and_large_files() {
        let s = store();
        s.create_set("a").unwrap();
        assert!(s.read("a", "../../etc/passwd").is_err());
        assert!(s.write("nope", "x", "").unwrap_err().contains("No such"));
        assert!(
            s.write("a", "big", &"x".repeat(MAX_SKILL_BYTES + 1))
                .is_err()
        );
        assert_eq!(s.read("a", "missing").unwrap_err(), "Not found.");
    }

    #[test]
    fn zip_contains_the_sets_markdown_files() {
        let s = store();
        s.create_set("devops").unwrap();
        s.write("devops", "terraform", "# tf\n").unwrap();
        s.write("devops", "ansible", "---\nname: ansible\n---\n")
            .unwrap();
        let z = s.zip("devops").unwrap();
        // local file header, central directory and end record
        assert_eq!(&z[0..4], b"PK\x03\x04");
        let names: Vec<&str> = ["devops/ansible.md", "devops/terraform.md"]
            .into_iter()
            .filter(|n| z.windows(n.len()).any(|w| w == n.as_bytes()))
            .collect();
        assert_eq!(names, ["devops/ansible.md", "devops/terraform.md"]);
        assert!(z.windows(4).any(|w| w == b"PK\x01\x02"));
        assert!(z.ends_with(&[0, 0]));
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert!(s.zip("missing").unwrap_err().contains("Not found"));
        assert!(s.zip("../x").is_err());
    }

    #[test]
    fn zip_uploads_round_trip_and_read_deflated_archives() {
        let s = store();
        s.create_set("devops").unwrap();
        s.write("devops", "terraform", "# tf\n").unwrap();
        let z = s.zip("devops").unwrap();
        let entries = zip_markdown_entries(&z).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].0, "devops/terraform.md");
        assert_eq!(entries[0].1, b"# tf\n");
        assert_eq!(
            zip_set_hint("devops.zip", &entries).as_deref(),
            Some("devops")
        );

        // Deflate: fixed Huffman block (Python zipfile, contains a non-markdown file too).
        let entries = zip_markdown_entries(FIXED_ZIP).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].0, "devops/terraform.md");
        assert!(
            std::str::from_utf8(&entries[0].1)
                .unwrap()
                .starts_with("# Terraform")
        );
        assert_eq!(entries[1].0, "devops/ansible.md");
        assert_eq!(entries[1].1, b"---\nname: ansible\n---\n\n# Ansible\n");
        assert_eq!(
            zip_set_hint("renamed.zip", &entries).as_deref(),
            Some("devops")
        );

        // Deflate: dynamic Huffman block.
        let entries = zip_markdown_entries(DYNAMIC_ZIP).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].0, "big/notes.md");
        assert_eq!(
            std::str::from_utf8(&entries[0].1).unwrap(),
            "line 0: skill 0 Aa\nline 1: skill 7919 Bd\nline 2: skill 5865 Cg\n\
             line 3: skill 3811 Dj\nline 4: skill 1757 Em\nline 5: skill 9676 Fp\n"
        );
        assert_eq!(zip_set_hint("my-set.zip", &[]).as_deref(), Some("my-set"));
        assert!(
            zip_markdown_entries(b"not a zip")
                .unwrap_err()
                .contains("not a ZIP")
        );
    }

    const FIXED_ZIP: &[u8] = &[
        0x50, 0x4b, 0x03, 0x04, 0x14, 0x00, 0x00, 0x00, 0x08, 0x00, 0x83, 0x2e, 0x92, 0x5d, 0xd3,
        0xc1, 0xb4, 0x91, 0x3a, 0x00, 0x00, 0x00, 0xf5, 0x03, 0x00, 0x00, 0x13, 0x00, 0x00, 0x00,
        0x64, 0x65, 0x76, 0x6f, 0x70, 0x73, 0x2f, 0x74, 0x65, 0x72, 0x72, 0x61, 0x66, 0x6f, 0x72,
        0x6d, 0x2e, 0x6d, 0x64, 0x53, 0x56, 0x08, 0x49, 0x2d, 0x2a, 0x4a, 0x4c, 0xcb, 0x2f, 0xca,
        0xe5, 0xe2, 0x0a, 0x2d, 0x4e, 0x55, 0x28, 0x81, 0x71, 0x15, 0x0a, 0x72, 0x12, 0xf3, 0x14,
        0x12, 0xf3, 0x52, 0x90, 0x84, 0x12, 0x0b, 0x0a, 0x72, 0x2a, 0x15, 0x92, 0x13, 0x8b, 0x52,
        0xd3, 0x4a, 0x73, 0x72, 0x2a, 0xf5, 0x46, 0x75, 0x8c, 0xea, 0x18, 0xd5, 0x31, 0xe4, 0x74,
        0x00, 0x00, 0x50, 0x4b, 0x03, 0x04, 0x14, 0x00, 0x00, 0x00, 0x08, 0x00, 0x83, 0x2e, 0x92,
        0x5d, 0x1e, 0x1c, 0x61, 0x28, 0x1c, 0x00, 0x00, 0x00, 0x21, 0x00, 0x00, 0x00, 0x11, 0x00,
        0x00, 0x00, 0x64, 0x65, 0x76, 0x6f, 0x70, 0x73, 0x2f, 0x61, 0x6e, 0x73, 0x69, 0x62, 0x6c,
        0x65, 0x2e, 0x6d, 0x64, 0xd3, 0xd5, 0xd5, 0xe5, 0xca, 0x4b, 0xcc, 0x4d, 0xb5, 0x52, 0x48,
        0xcc, 0x2b, 0xce, 0x4c, 0xca, 0x49, 0xe5, 0xd2, 0x05, 0x8a, 0x70, 0x29, 0x2b, 0x38, 0x42,
        0xb9, 0x00, 0x50, 0x4b, 0x03, 0x04, 0x14, 0x00, 0x00, 0x00, 0x08, 0x00, 0x83, 0x2e, 0x92,
        0x5d, 0xcb, 0xef, 0xf6, 0x81, 0x16, 0x00, 0x00, 0x00, 0x14, 0x00, 0x00, 0x00, 0x0f, 0x00,
        0x00, 0x00, 0x64, 0x65, 0x76, 0x6f, 0x70, 0x73, 0x2f, 0x6c, 0x6f, 0x67, 0x6f, 0x2e, 0x70,
        0x6e, 0x67, 0xeb, 0x0c, 0xf0, 0x73, 0xe7, 0xe5, 0x92, 0xe2, 0xca, 0xcb, 0x2f, 0xd1, 0xcd,
        0x4d, 0x2c, 0xca, 0x4e, 0xc9, 0x2f, 0xcf, 0x03, 0x00, 0x50, 0x4b, 0x01, 0x02, 0x14, 0x03,
        0x14, 0x00, 0x00, 0x00, 0x08, 0x00, 0x83, 0x2e, 0x92, 0x5d, 0xd3, 0xc1, 0xb4, 0x91, 0x3a,
        0x00, 0x00, 0x00, 0xf5, 0x03, 0x00, 0x00, 0x13, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x80, 0x01, 0x00, 0x00, 0x00, 0x00, 0x64, 0x65, 0x76, 0x6f, 0x70,
        0x73, 0x2f, 0x74, 0x65, 0x72, 0x72, 0x61, 0x66, 0x6f, 0x72, 0x6d, 0x2e, 0x6d, 0x64, 0x50,
        0x4b, 0x01, 0x02, 0x14, 0x03, 0x14, 0x00, 0x00, 0x00, 0x08, 0x00, 0x83, 0x2e, 0x92, 0x5d,
        0x1e, 0x1c, 0x61, 0x28, 0x1c, 0x00, 0x00, 0x00, 0x21, 0x00, 0x00, 0x00, 0x11, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x80, 0x01, 0x6b, 0x00, 0x00, 0x00,
        0x64, 0x65, 0x76, 0x6f, 0x70, 0x73, 0x2f, 0x61, 0x6e, 0x73, 0x69, 0x62, 0x6c, 0x65, 0x2e,
        0x6d, 0x64, 0x50, 0x4b, 0x01, 0x02, 0x14, 0x03, 0x14, 0x00, 0x00, 0x00, 0x08, 0x00, 0x83,
        0x2e, 0x92, 0x5d, 0xcb, 0xef, 0xf6, 0x81, 0x16, 0x00, 0x00, 0x00, 0x14, 0x00, 0x00, 0x00,
        0x0f, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x80, 0x01, 0xb6,
        0x00, 0x00, 0x00, 0x64, 0x65, 0x76, 0x6f, 0x70, 0x73, 0x2f, 0x6c, 0x6f, 0x67, 0x6f, 0x2e,
        0x70, 0x6e, 0x67, 0x50, 0x4b, 0x05, 0x06, 0x00, 0x00, 0x00, 0x00, 0x03, 0x00, 0x03, 0x00,
        0xbd, 0x00, 0x00, 0x00, 0xf9, 0x00, 0x00, 0x00, 0x00, 0x00,
    ];

    const DYNAMIC_ZIP: &[u8] = &[
        0x50, 0x4b, 0x03, 0x04, 0x14, 0x00, 0x00, 0x00, 0x08, 0x00, 0x8e, 0x2e, 0x92, 0x5d, 0xe5,
        0x5f, 0xb0, 0x9f, 0x50, 0x00, 0x00, 0x00, 0x81, 0x00, 0x00, 0x00, 0x0c, 0x00, 0x00, 0x00,
        0x62, 0x69, 0x67, 0x2f, 0x6e, 0x6f, 0x74, 0x65, 0x73, 0x2e, 0x6d, 0x64, 0x35, 0xc8, 0x4b,
        0x0a, 0x80, 0x30, 0x0c, 0x05, 0xc0, 0x7d, 0x4f, 0xf1, 0x8e, 0x60, 0xac, 0x69, 0x5a, 0x77,
        0x7e, 0xef, 0x21, 0x28, 0x52, 0x8d, 0x22, 0x78, 0x7f, 0x10, 0x29, 0x99, 0xe5, 0x68, 0xbe,
        0x37, 0x54, 0x2d, 0xde, 0x33, 0xab, 0xa2, 0x42, 0xb7, 0x38, 0xfd, 0x8b, 0xac, 0x24, 0x51,
        0x42, 0xbf, 0x96, 0xad, 0x6d, 0x39, 0x06, 0xc6, 0xb0, 0x97, 0xf5, 0xb6, 0x3e, 0x12, 0x61,
        0x3c, 0xca, 0x36, 0xb6, 0x24, 0x2c, 0x98, 0xae, 0xb2, 0x6c, 0x9b, 0x82, 0x04, 0xcc, 0x8f,
        0xfb, 0x00, 0x50, 0x4b, 0x01, 0x02, 0x14, 0x03, 0x14, 0x00, 0x00, 0x00, 0x08, 0x00, 0x8e,
        0x2e, 0x92, 0x5d, 0xe5, 0x5f, 0xb0, 0x9f, 0x50, 0x00, 0x00, 0x00, 0x81, 0x00, 0x00, 0x00,
        0x0c, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x80, 0x01, 0x00,
        0x00, 0x00, 0x00, 0x62, 0x69, 0x67, 0x2f, 0x6e, 0x6f, 0x74, 0x65, 0x73, 0x2e, 0x6d, 0x64,
        0x50, 0x4b, 0x05, 0x06, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x01, 0x00, 0x3a, 0x00, 0x00,
        0x00, 0x7a, 0x00, 0x00, 0x00, 0x00, 0x00,
    ];

    #[test]
    fn uploads_take_names_from_paths_and_front_matter() {
        assert_eq!(
            uploaded_name("wasser.md", "---\nname: other\n---\n"),
            Some("wasser".into())
        );
        assert_eq!(
            uploaded_name("my-skill/SKILL.md", "---\nname: nope\n---\n"),
            Some("my-skill".into())
        );
        assert_eq!(
            uploaded_name("SKILL.md", "---\nname: from-matter\n---\n"),
            Some("from-matter".into())
        );
        assert_eq!(
            uploaded_name("folder/sub/thing.markdown", "x"),
            Some("thing".into())
        );
        assert_eq!(uploaded_name("MySkill.MD", "x"), Some("MySkill".into()));
        assert_eq!(uploaded_name("bad name.md", "x"), None);
        assert_eq!(uploaded_name("notes.txt", "x"), None);
        assert_eq!(
            uploaded_name("SKILL.md", "---\nname: bad name\n---\n"),
            None
        );
    }
}
