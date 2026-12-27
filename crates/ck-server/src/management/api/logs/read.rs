//! Reading complete lines and the tail of the log.
use super::cursor::new_cursor;
use super::files::parse_timestamp;
use super::shared::{IoResult, Zone, not_found};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

pub(super) const MAX_LINE: usize = 8 * 1024 * 1024;

#[derive(Default)]
pub(super) struct LineRead {
    pub(super) lines: Vec<String>,
    pub(super) end_offset: i64,
    pub(super) latest: i64,
    pub(super) hit_limit: bool,
}

fn line_too_long() -> std::io::Error {
    std::io::Error::other(format!("log line exceeds {MAX_LINE} bytes"))
}

/// Go `readCompleteLogLines`: newline-terminated lines in `[offset, max)`.
pub(super) fn read_complete(path: &Path, offset: i64, max: i64, limit: usize, zone: Zone) -> IoResult<LineRead> {
    let mut file = std::fs::File::open(path)?;
    let meta = file.metadata()?;
    if meta.is_dir() || offset < 0 {
        return Err(std::io::Error::other("invalid log offset"));
    }
    let size = meta.len() as i64;
    let max = if max < 0 || max > size { size } else { max };
    if offset > max {
        return Err(std::io::Error::other("invalid log offset"));
    }
    file.seek(SeekFrom::Start(offset as u64))?;
    let mut data = vec![0u8; (max - offset) as usize];
    file.read_exact(&mut data)?;
    let mut out = LineRead {
        end_offset: offset,
        ..LineRead::default()
    };
    let mut start = 0usize;
    while let Some(i) = data[start..].iter().position(|b| *b == b'\n') {
        if i > MAX_LINE {
            return Err(line_too_long());
        }
        let text = String::from_utf8_lossy(&data[start..start + i]);
        let text = text.trim_end_matches('\r').to_owned();
        out.latest = out.latest.max(parse_timestamp(&text, zone));
        out.lines.push(text);
        start += i + 1;
        out.end_offset = offset + start as i64;
        if limit > 0 && out.lines.len() >= limit {
            out.hit_limit = true;
            return Ok(out);
        }
    }
    if data.len() - start > MAX_LINE {
        return Err(line_too_long());
    }
    Ok(out)
}

/// Go `completeLogBoundary`: just past the last newline.
pub(super) fn complete_boundary(path: &Path) -> IoResult<i64> {
    let mut file = std::fs::File::open(path)?;
    let meta = file.metadata()?;
    if meta.is_dir() {
        return Err(std::io::Error::other("invalid log file"));
    }
    let mut pos = meta.len();
    let mut buf = vec![0u8; 32 * 1024];
    while pos > 0 {
        let chunk = (buf.len() as u64).min(pos);
        pos -= chunk;
        file.seek(SeekFrom::Start(pos))?;
        file.read_exact(&mut buf[..chunk as usize])?;
        if let Some(i) = buf[..chunk as usize].iter().rposition(|b| *b == b'\n') {
            return Ok((pos + i as u64 + 1) as i64);
        }
    }
    Ok(0)
}

/// Go `tailStartOffset`: where the last `limit` lines before `boundary` start.
pub(super) fn tail_start(path: &Path, boundary: i64, limit: usize) -> IoResult<i64> {
    if limit == 0 {
        return Ok(0);
    }
    let mut file = std::fs::File::open(path)?;
    let mut pos = boundary as u64;
    let mut breaks = 0usize;
    let mut buf = vec![0u8; 32 * 1024];
    while pos > 0 {
        let chunk = (buf.len() as u64).min(pos);
        pos -= chunk;
        file.seek(SeekFrom::Start(pos))?;
        file.read_exact(&mut buf[..chunk as usize])?;
        let mut data = &buf[..chunk as usize];
        while let Some(i) = data.iter().rposition(|b| *b == b'\n') {
            breaks += 1;
            if breaks > limit {
                return Ok((pos + i as u64 + 1) as i64);
            }
            data = &data[..i];
        }
    }
    Ok(0)
}

#[derive(Default)]
pub(super) struct Output {
    pub(super) lines: Vec<String>,
    pub(super) latest: i64,
    pub(super) next: String,
}

/// Go `tailLogFiles`.
pub(super) fn tail(files: &[PathBuf], limit: usize, fallback: i64, zone: Zone) -> IoResult<Output> {
    tail_with(files, limit, fallback, zone, read_tail)
}

fn read_tail(path: &Path, limit: usize, zone: Zone) -> IoResult<LineRead> {
    let boundary = complete_boundary(path)?;
    if boundary == 0 {
        return Ok(LineRead::default());
    }
    let start = tail_start(path, boundary, limit)?;
    read_complete(path, start, boundary, limit, zone)
}

fn tail_with(
    files: &[PathBuf],
    limit: usize,
    fallback: i64,
    zone: Zone,
    mut read: impl FnMut(&Path, usize, Zone) -> IoResult<LineRead>,
) -> IoResult<Output> {
    let mut out = Output {
        latest: fallback,
        ..Output::default()
    };
    let mut newest = None;
    for path in files.iter().rev() {
        let remaining = if limit > 0 {
            if out.lines.len() >= limit {
                break;
            }
            limit - out.lines.len()
        } else {
            0
        };
        let read = match read(path, remaining, zone) {
            Err(e) if not_found(&e) => continue,
            r => r?,
        };
        newest.get_or_insert((path, read.end_offset));
        if read.lines.is_empty() {
            continue;
        }
        let mut lines = read.lines;
        lines.append(&mut out.lines);
        out.lines = lines;
        out.latest = out.latest.max(read.latest);
    }
    if let Some((path, end)) = newest {
        match new_cursor(path, end, out.latest) {
            Ok(next) => out.next = next,
            Err(e) if not_found(&e) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::management::api::logs::{cursor::read_from_cursor, files::MAIN_LOG};
    use std::io::Write as _;

    #[test]
    fn logs_tail_marker_leaves_appends_for_the_next_read() {
        let dir = tempfile::tempdir().unwrap();
        let files = [dir.path().join(MAIN_LOG)];
        for (before, tail) in [("first\n", vec!["first"]), ("", vec![])] {
            std::fs::write(&files[0], before).unwrap();
            let initial = tail_with(&files, 1, 0, None, |path, limit, zone| {
                let read = read_tail(path, limit, zone)?;
                std::fs::OpenOptions::new()
                    .append(true)
                    .open(path)?
                    .write_all(b"later\n")?;
                Ok(read)
            })
            .unwrap();
            assert_eq!(initial.lines, tail);
            let (page, reset) = read_from_cursor(&files, &initial.next, 1, None).unwrap();
            assert!(!reset);
            assert_eq!(page.lines, ["later"]);
        }
    }
}
