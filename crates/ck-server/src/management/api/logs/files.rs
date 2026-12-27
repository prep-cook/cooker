//! Log file names, rotation order and line timestamps.
use super::shared::{IoResult, Zone};
use crate::observability::logging::rotated_at;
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

pub(super) fn is_rotated(name: &str) -> bool {
    rotated_at(name, MAIN_LOG).is_some()
}

/// `main.log` and its rotations, oldest first.
pub(super) fn collect_log_files(dir: &Path) -> IoResult<Vec<PathBuf>> {
    let (mut rotations, mut main) = (Vec::new(), None);
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == MAIN_LOG {
            main = Some(dir.join(name));
        } else if let Some(at) = rotated_at(&name, MAIN_LOG) {
            rotations.push((at, dir.join(name)));
        }
    }
    rotations.sort();
    let older = rotations.into_iter().map(|(_, path)| path);
    Ok(older.chain(main).collect())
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
    fn only_the_writers_rotations_are_read_in_the_order_it_made_them() {
        let dir = std::env::temp_dir().join(format!("cooker-log-files-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let written = [
            "main-2026-10-02T10-20-30.200.log",
            "main-2026-10-02T10-20-31.000.log",
            "main-2026-10-02T10-20-30.100.log",
            "main.log",
        ];
        let others = [
            "main.log.1",
            "main-2026-10-02T10-20-30.log",
            "main-2026-10-02T10-20-30.1.log",
            "main-2026-10-02T10-20-30.1234.log",
            "main-2026-1-02T10-20-30.000.log",
            "main-2026-10-02T10-20-30.000.log.gz",
            "main-2026-13-02T10-20-30.000.log",
            "other.log",
        ];
        for name in written.iter().chain(&others) {
            std::fs::write(dir.join(name), b"").unwrap();
        }
        let files = collect_log_files(&dir).unwrap();
        let read: Vec<String> = files.iter().map(|p| base_name(p)).collect();
        assert_eq!(read, [written[2], written[0], written[1], written[3]]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn line_timestamps_follow_go() {
        assert!(parse_timestamp("[2026-10-02 10:20:30] [--------] [info ] x", None) > 0);
        assert_eq!(parse_timestamp("[2026-02-30 10:20:30] x", None), 0);
        assert_eq!(parse_timestamp("short", None), 0);
        assert_eq!(parse_timestamp("[2026-10-02 1é:20:30] x", None), 0);
    }
}
