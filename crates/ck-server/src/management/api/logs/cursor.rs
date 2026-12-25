//! The cursor that resumes a log read.
use super::files::{MAIN_LOG, base_name, is_rotated, mod_nanos};
use super::read::{Output, complete_boundary, read_complete};
use super::shared::{IoResult, Zone, not_found};
use base64::Engine;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

const CURSOR_VERSION: i64 = 1;

const FINGERPRINT_MAX: u64 = 4 * 1024;

#[derive(Serialize, Deserialize, Default, Clone)]
#[serde(default)]
pub(super) struct Cursor {
    v: i64,
    file: String,
    offset: i64,
    size: i64,
    #[serde(rename = "modTime")]
    mod_time: i64,
    #[serde(rename = "modTimeUnixNano", skip_serializing_if = "is_zero")]
    mod_time_unix_nano: i64,
    #[serde(rename = "latestTimestamp")]
    pub(super) latest_timestamp: i64,
    fingerprint: String,
}

fn is_zero(v: &i64) -> bool {
    *v == 0
}

impl Cursor {
    fn boundary(&self) -> i64 {
        if self.offset == 0 && self.size > 0 {
            self.size
        } else {
            self.offset
        }
    }

    fn mod_nanos(&self) -> i64 {
        if self.mod_time_unix_nano > 0 {
            self.mod_time_unix_nano
        } else {
            self.mod_time.saturating_mul(1_000_000_000)
        }
    }
}

pub(super) fn decode_cursor(raw: &str) -> Option<Cursor> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    let data = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(raw)
        .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(raw))
        .ok()?;
    let c: Cursor = serde_json::from_slice(&data).ok()?;
    let valid = c.v == CURSOR_VERSION
        && allowed_cursor_file(&c.file)
        && c.offset >= 0
        && c.size >= 0
        && c.mod_time >= 0
        && c.latest_timestamp >= 0
        && !c.fingerprint.trim().is_empty();
    valid.then_some(c)
}

fn allowed_cursor_file(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains(['/', '\\'])
        && (name == MAIN_LOG || is_rotated(name))
}

/// Go `logFileFingerprint`: SHA-256 over the first and last 4 KiB before `boundary`.
fn fingerprint(path: &Path, boundary: i64) -> IoResult<String> {
    let mut file = std::fs::File::open(path)?;
    let meta = file.metadata()?;
    if meta.is_dir() || boundary < 0 || boundary as u64 > meta.len() {
        return Err(std::io::Error::other("invalid fingerprint boundary"));
    }
    let boundary = boundary as u64;
    let mut hash = Sha256::new();
    hash.update(format!("log-cursor-v1:{boundary}:"));
    let head = boundary.min(FINGERPRINT_MAX);
    let mut buf = vec![0u8; head as usize];
    file.read_exact(&mut buf)?;
    hash.update(&buf);
    let tail_start = boundary - boundary.min(FINGERPRINT_MAX);
    hash.update(format!(":{tail_start}:"));
    file.seek(SeekFrom::Start(tail_start))?;
    let mut buf = vec![0u8; (boundary - tail_start) as usize];
    file.read_exact(&mut buf)?;
    hash.update(&buf);
    Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&hash.finalize()[..12]))
}

/// Go `newLogCursor`.
fn new_cursor(path: &Path, offset: i64, latest: i64) -> IoResult<String> {
    let meta = std::fs::metadata(path)?;
    let size = meta.len() as i64;
    if meta.is_dir() || offset < 0 || offset > size {
        return Err(std::io::Error::other("invalid cursor offset"));
    }
    let probe = Cursor {
        offset,
        size,
        ..Cursor::default()
    };
    let fingerprint = fingerprint(path, probe.boundary())?;
    let nanos = mod_nanos(&meta);
    let cursor = Cursor {
        v: CURSOR_VERSION,
        file: base_name(path),
        offset,
        size,
        mod_time: nanos.div_euclid(1_000_000_000),
        mod_time_unix_nano: nanos,
        latest_timestamp: latest,
        fingerprint,
    };
    let json = serde_json::to_vec(&cursor).map_err(std::io::Error::other)?;
    Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(json))
}

/// `(matches, truncated)`.
fn matches_cursor(path: &Path, c: &Cursor) -> IoResult<(bool, bool)> {
    let meta = std::fs::metadata(path)?;
    if meta.is_dir() {
        return Err(std::io::Error::other("invalid log file"));
    }
    let size = meta.len() as i64;
    if size < c.offset || size < c.boundary() {
        return Ok((false, true));
    }
    Ok((fingerprint(path, c.boundary())? == c.fingerprint, false))
}

fn changed_after(path: &Path, c: &Cursor) -> bool {
    std::fs::metadata(path).is_ok_and(|m| !m.is_dir() && m.len() > 0 && mod_nanos(&m) > c.mod_nanos())
}

fn empty_main(c: &Cursor) -> bool {
    c.file == MAIN_LOG && c.offset == 0 && c.size == 0
}

/// Go `locateLogCursorFile`.
fn locate(files: &[PathBuf], c: &Cursor) -> IoResult<Option<usize>> {
    let is_main = |p: &PathBuf| base_name(p) == MAIN_LOG;
    let mut defer_empty_main = false;
    if let Some(index) = files.iter().position(|p| base_name(p) == c.file) {
        match matches_cursor(&files[index], c) {
            Err(e) if not_found(&e) => return Ok(None),
            Err(e) => return Err(e),
            Ok((true, false)) => {
                let defer = empty_main(c) && files.iter().any(|p| !is_main(p) && changed_after(p, c));
                if defer {
                    defer_empty_main = true;
                } else if reset_ambiguous_empty_main(files, index, c) {
                    return Ok(None);
                } else {
                    return Ok(Some(index));
                }
            }
            Ok(_) => {}
        }
    }
    if c.file != MAIN_LOG || (c.offset == 0 && c.size == 0 && !defer_empty_main) {
        return Ok(None);
    }
    let check = |i: usize| -> IoResult<Option<bool>> {
        match matches_cursor(&files[i], c) {
            Err(e) if not_found(&e) => Ok(None),
            Err(e) => Err(e),
            Ok((_, true)) => Ok(None),
            Ok((m, false)) => Ok(Some(m)),
        }
    };
    if c.offset == 0 && c.size == 0 {
        for (i, file) in files.iter().enumerate() {
            if is_main(file) || !changed_after(file, c) {
                continue;
            }
            if check(i)? == Some(true) {
                return Ok(Some(i));
            }
        }
        return Ok(None);
    }
    for i in (0..files.len()).rev() {
        if is_main(&files[i]) {
            continue;
        }
        if check(i)? == Some(true) {
            return Ok(Some(i));
        }
    }
    Ok(None)
}

/// Go `shouldResetAmbiguousEmptyMainCursor`.
fn reset_ambiguous_empty_main(files: &[PathBuf], main: usize, c: &Cursor) -> bool {
    if !empty_main(c) {
        return false;
    }
    let Ok(meta) = std::fs::metadata(&files[main]) else {
        return false;
    };
    if meta.is_dir() || (meta.len() as i64 == c.size && mod_nanos(&meta) == c.mod_nanos()) {
        return false;
    }
    files.iter().enumerate().any(|(i, p)| {
        i != main
            && base_name(p) != MAIN_LOG
            && std::fs::metadata(p).is_ok_and(|m| !m.is_dir() && m.len() > 0)
            && !changed_after(p, c)
    })
}

/// Go `cursorForLatestLogFile`.
pub(super) fn cursor_for_latest(files: &[PathBuf], latest: i64) -> IoResult<String> {
    for path in files.iter().rev() {
        let cursor = complete_boundary(path).and_then(|b| new_cursor(path, b, latest));
        match cursor {
            Err(e) if not_found(&e) => continue,
            r => return r,
        }
    }
    Ok(String::new())
}

/// Go `readLogFilesFromCursor`: `(output, reset)`.
pub(super) fn read_from_cursor(
    dir: &Path,
    files: &[PathBuf],
    raw: &str,
    limit: usize,
    zone: Zone,
) -> IoResult<(Output, bool)> {
    let Some(c) = decode_cursor(raw) else {
        return Ok((Output::default(), true));
    };
    let mut out = Output {
        latest: c.latest_timestamp,
        next: raw.to_owned(),
        ..Output::default()
    };
    if !allowed_cursor_file(&c.file) || std::path::absolute(dir).is_err() {
        return Ok((out, true));
    }
    let Some(start) = locate(files, &c)? else {
        return Ok((out, true));
    };
    let (mut current, mut current_offset, mut advanced) = (files[start].clone(), c.offset, false);
    for (i, path) in files.iter().enumerate().skip(start) {
        let remaining = if limit > 0 {
            if out.lines.len() >= limit {
                break;
            }
            limit - out.lines.len()
        } else {
            0
        };
        let offset = if i == start { c.offset } else { 0 };
        let read = match read_complete(path, offset, -1, remaining, zone) {
            Err(e) if not_found(&e) => return Ok((out, true)),
            r => r?,
        };
        if !read.lines.is_empty() {
            out.lines.extend(read.lines);
            out.latest = out.latest.max(read.latest);
            current = path.clone();
            current_offset = read.end_offset;
            advanced = true;
        }
        if read.hit_limit {
            break;
        }
    }
    if !advanced {
        return Ok((out, false));
    }
    match new_cursor(&current, current_offset, out.latest) {
        Ok(next) => out.next = next,
        Err(e) if not_found(&e) => return Ok((out, true)),
        Err(e) => return Err(e),
    }
    Ok((out, false))
}
