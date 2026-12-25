//! Log file names, rotation order and line timestamps.
use super::shared::{IoResult, Zone};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

pub(super) const MAIN_LOG: &str = "main.log";

/// `[2006-01-02 15:04:05` at the start of a line, in `zone`; 0 otherwise.
pub(crate) fn parse_timestamp(line: &str, zone: Zone) -> i64 {
    let b = line.as_bytes();
    let b = b.strip_prefix(b"[").unwrap_or(b);
    if b.len() < 19 {
        return 0;
    }
    let c = &b[..19];
    let digits = |r: std::ops::Range<usize>| -> Option<u32> {
        c[r].iter().try_fold(0u32, |acc, d| {
            d.is_ascii_digit().then(|| acc * 10 + u32::from(d - b'0'))
        })
    };
    if c[4] != b'-' || c[7] != b'-' || c[10] != b' ' || c[13] != b':' || c[16] != b':' {
        return 0;
    }
    let parsed = (|| {
        let date = chrono::NaiveDate::from_ymd_opt(digits(0..4)? as i32, digits(5..7)?, digits(8..10)?)?;
        let time = chrono::NaiveTime::from_hms_opt(digits(11..13)?, digits(14..16)?, digits(17..19)?)?;
        use chrono::TimeZone;
        let at = date.and_time(time);
        match zone {
            Some(fixed) => fixed.from_local_datetime(&at).earliest().map(|t| t.timestamp()),
            None => chrono::Local.from_local_datetime(&at).earliest().map(|t| t.timestamp()),
        }
    })();
    parsed.unwrap_or(0)
}

/// Go `rotationOrder`: `main.log.N` orders by N; lumberjack's
/// `main-2006-01-02T15-04-05.000.log` newest first.
fn rotation_order(name: &str) -> Option<i64> {
    if let Some(suffix) = name.strip_prefix("main.log.") {
        return suffix.parse::<i64>().ok();
    }
    let clean = name.strip_prefix("main-")?;
    let clean = clean.strip_suffix(".gz").unwrap_or(clean);
    let clean = clean.strip_suffix(".log")?;
    let clean = clean.split('.').next().unwrap_or_default();
    let b = clean.as_bytes();
    if b.len() != 19 || b[4] != b'-' || b[7] != b'-' || b[10] != b'T' || b[13] != b'-' || b[16] != b'-' {
        return None;
    }
    let t = chrono::NaiveDateTime::parse_from_str(clean, "%Y-%m-%dT%H-%M-%S").ok()?;
    use chrono::TimeZone;
    let local = chrono::Local.from_local_datetime(&t).earliest()?;
    Some(i64::MAX - local.timestamp())
}

pub(super) fn is_rotated(name: &str) -> bool {
    rotation_order(name).is_some()
}

/// Go `collectLogFiles`: `main.log` and its rotations, oldest first.
pub(super) fn collect_log_files(dir: &Path) -> IoResult<Vec<PathBuf>> {
    let mut found: Vec<(i64, PathBuf)> = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == MAIN_LOG {
            found.push((0, dir.join(name)));
        } else if let Some(order) = rotation_order(&name) {
            found.push((order, dir.join(name)));
        }
    }
    found.sort_by_key(|(order, _)| *order);
    Ok(found.into_iter().rev().map(|(_, p)| p).collect())
}

pub(super) fn base_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

pub(super) fn mod_nanos(meta: &std::fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos() as i64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotation_names_and_timestamps_follow_go() {
        assert_eq!(rotation_order("main.log.3"), Some(3));
        assert_eq!(rotation_order("main.log.x"), None);
        assert!(rotation_order("main-2026-10-02T10-20-30.123.log").is_some());
        assert!(rotation_order("main-2026-10-02T10-20-30.log.gz").is_some());
        assert_eq!(rotation_order("main-2026-13-02T10-20-30.log"), None);
        assert_eq!(rotation_order("other.log"), None);
        assert!(parse_timestamp("[2026-10-02 10:20:30] [--------] [info ] x", None) > 0);
        assert_eq!(parse_timestamp("[2026-02-30 10:20:30] x", None), 0);
        assert_eq!(parse_timestamp("short", None), 0);
        assert_eq!(parse_timestamp("[2026-10-02 1é:20:30] x", None), 0);
    }
}
