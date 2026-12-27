//! The size-rotated log file (Go's lumberjack) and the CLI process rotations.

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// lumberjack.Logger with Go's settings, except the CLI process output can cap
/// its rotations synchronously without starting another cleaner timer.
pub(super) struct RotatingFile {
    pub(super) path: PathBuf,
    pub(super) file: Option<File>,
    pub(super) size: u64,
    pub(super) rotation_budget: Option<u64>,
}

impl RotatingFile {
    #[cfg(test)]
    pub(super) fn new(path: PathBuf) -> Self {
        Self {
            path,
            file: None,
            size: 0,
            rotation_budget: None,
        }
    }

    pub(super) fn write(&mut self, p: &[u8], max: u64) -> io::Result<usize> {
        let len = p.len() as u64;
        if len > max {
            return Err(io::Error::other(format!(
                "write length {len} exceeds maximum file size {max}"
            )));
        }
        if self.file.is_none() {
            self.open_existing_or_new(len, max)?;
        }
        if self.size + len > max {
            self.rotate()?;
        }
        let file = self.file.as_mut().ok_or_else(|| io::Error::other("log file closed"))?;
        let n = file.write(p)?;
        self.size += n as u64;
        Ok(n)
    }

    pub(super) fn open_existing_or_new(&mut self, len: u64, max: u64) -> io::Result<()> {
        let info = match std::fs::metadata(&self.path) {
            Ok(info) => info,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return self.open_new(),
            Err(e) => return Err(io::Error::new(e.kind(), format!("error getting log file info: {e}"))),
        };
        if info.len() + len >= max {
            return self.rotate();
        }
        match OpenOptions::new().append(true).open(&self.path) {
            Ok(file) => {
                self.file = Some(file);
                self.size = info.len();
                if let Some(budget) = self.rotation_budget {
                    prune_process_rotations(&self.path, budget);
                }
                Ok(())
            }
            // lumberjack: an existing file that cannot be opened is replaced.
            Err(_) => self.open_new(),
        }
    }

    fn rotate(&mut self) -> io::Result<()> {
        self.file = None;
        self.open_new()
    }

    fn open_new(&mut self) -> io::Result<()> {
        let dir = self.path.parent().unwrap_or(Path::new("."));
        create_dir(dir)
            .map_err(|e| io::Error::new(e.kind(), format!("can't make directories for new logfile: {e}")))?;
        let previous = std::fs::metadata(&self.path).ok();
        if previous.is_some() {
            std::fs::rename(&self.path, backup_name(&self.path, chrono::Utc::now()))
                .map_err(|e| io::Error::new(e.kind(), format!("can't rename log file: {e}")))?;
        }
        let mut options = OpenOptions::new();
        // Append, so that a writer goes on at the new end after `DELETE /admin/v0/logs`
        // truncates the file.
        options.create(true).append(true);
        // lumberjack: 0600, or the mode of the file being rotated. Windows has no
        // mode bits (Go's mode is ignored there).
        #[cfg(unix)]
        {
            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
            options.mode(previous.map_or(0o600, |info| info.permissions().mode() & 0o7777));
        }
        let file = options
            .open(&self.path)
            .map_err(|e| io::Error::new(e.kind(), format!("can't open new logfile: {e}")))?;
        self.file = Some(file);
        self.size = 0;
        if let Some(budget) = self.rotation_budget {
            prune_process_rotations(&self.path, budget);
        }
        Ok(())
    }
}

const ROTATION_TIME: &str = "%Y-%m-%dT%H-%M-%S%.3f";

/// When the writer rotated `name` out of `base`: the UTC time that [`backup_name`] put in
/// the name. `None` for any other file.
pub(crate) fn rotated_at(name: &str, base: &str) -> Option<chrono::NaiveDateTime> {
    let (stem, ext) = base.rfind('.').map_or((base, ""), |i| (&base[..i], &base[i..]));
    let timestamp = name.strip_prefix(stem)?.strip_prefix('-')?.strip_suffix(ext)?;
    let at = chrono::NaiveDateTime::parse_from_str(timestamp, ROTATION_TIME).ok()?;
    // Parsing alone accepts missing milliseconds and unpadded fields.
    (at.format(ROTATION_TIME).to_string() == timestamp).then_some(at)
}

pub(super) fn is_process_rotation(name: &str, base: &str) -> bool {
    rotated_at(name, base).is_some()
}

/// Runs only at startup/reconfiguration and rotation, under the writer's lock.
/// Excluding the base filename keeps the open file out of both deletion and budget.
/// Cleanup is best-effort: it must not fail log writes or log reconfiguration.
pub(super) fn prune_process_rotations(path: &Path, max_bytes: u64) {
    let Ok(entries) = std::fs::read_dir(path.parent().unwrap_or(Path::new("."))) else {
        return;
    };
    let base = path.file_name().unwrap_or_default().to_string_lossy();
    let mut files = Vec::new();
    let mut total = 0u64;
    for entry in entries.flatten() {
        if !is_process_rotation(&entry.file_name().to_string_lossy(), &base) {
            continue;
        }
        let Ok(info) = entry.metadata() else { continue };
        if !info.is_file() {
            continue;
        }
        total += info.len();
        files.push((info.modified().ok(), info.len(), entry.path()));
    }
    files.sort_by_key(|(modified, _, _)| *modified);
    for (_, size, path) in files {
        if total <= max_bytes {
            break;
        }
        match std::fs::remove_file(path) {
            Ok(()) => total -= size,
            Err(e) if e.kind() == io::ErrorKind::NotFound => total -= size,
            Err(_) => continue,
        }
    }
}

/// `os.MkdirAll(dir, 0755)`.
pub(super) fn create_dir(dir: &Path) -> io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o755);
    builder.create(dir)
}

/// lumberjack `backupName`: `main.log` -> `main-2006-01-02T15-04-05.000.log`.
pub(super) fn backup_name(path: &Path, now: chrono::DateTime<chrono::Utc>) -> PathBuf {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let (stem, ext) = match name.rfind('.') {
        Some(i) => (&name[..i], &name[i..]),
        None => (&name[..], ""),
    };
    path.with_file_name(format!("{stem}-{}{ext}", now.format(ROTATION_TIME)))
}

#[cfg(test)]
mod tests {
    use super::super::MAIN_LOG;
    use super::super::tests::scratch;
    use super::*;
    use std::time::Duration;

    #[test]
    fn rotating_file_follows_lumberjack() {
        let dir = scratch("rotate");
        let path = dir.join("logs").join(MAIN_LOG);
        let mut file = RotatingFile::new(path.clone());
        // New file: directory created, mode 0600.
        assert_eq!(file.write(b"12345", 10).unwrap(), 5);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
        // size + len == max fits; one more byte rotates.
        file.write(b"67890", 10).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"1234567890");
        file.write(b"x", 10).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"x");
        let rotated: Vec<String> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n != MAIN_LOG)
            .collect();
        assert_eq!(rotated.len(), 1);
        let name = &rotated[0];
        assert!(
            name.starts_with("main-")
                && name.ends_with(".log")
                && name.len() == "main-2006-01-02T15-04-05.000.log".len(),
            "{name}"
        );
        assert_eq!(std::fs::read(path.with_file_name(name)).unwrap(), b"1234567890");
        // Oversized writes fail without touching the file.
        assert!(file.write(b"0123456789ab", 10).is_err());
        // Reopening: an existing file where size + len >= max rotates first.
        let mut reopened = RotatingFile::new(path.clone());
        std::fs::write(&path, b"123456789").unwrap();
        reopened.write(b"z", 10).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"z");
        // Below the limit it appends.
        let mut appended = RotatingFile::new(path.clone());
        appended.write(b"w", 10).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"zw");
    }

    #[test]
    fn a_truncated_log_is_written_from_its_start() {
        let path = scratch("truncated").join(MAIN_LOG);
        let mut file = RotatingFile::new(path.clone());
        file.write(b"old line", 100).unwrap();
        // As `DELETE /admin/v0/logs` does, beside the open writer.
        File::options().write(true).open(&path).unwrap().set_len(0).unwrap();
        file.write(b"new", 100).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"new");
    }

    #[test]
    fn process_rotations_prune_on_open_and_rotation_without_touching_active_or_other_logs() {
        let dir = scratch("process-rotation-default");
        create_dir(&dir).unwrap();
        let path = dir.join("process.txt");
        let older = dir.join("process-2001-09-09T01-46-40.000.txt");
        let newer = dir.join("process-2001-09-09T01-46-41.000.txt");
        for (file, contents, seconds) in [(&older, "123", 1_000_000_000), (&newer, "45", 1_000_000_001)] {
            std::fs::write(file, contents).unwrap();
            File::options()
                .write(true)
                .open(file)
                .unwrap()
                .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(seconds))
                .unwrap();
        }
        let unrelated = dir.join("main.log");
        let malformed = dir.join("process-not-a-timestamp.txt");
        std::fs::write(&unrelated, b"unlimited Go logs").unwrap();
        std::fs::write(&malformed, b"not a rotation").unwrap();
        std::fs::write(&path, b"a").unwrap();
        let mut file = RotatingFile::new(path.clone());
        file.rotation_budget = Some(4);
        file.write(b"b", 10).unwrap();
        assert!(
            !older.exists() && newer.exists(),
            "startup must remove oldest rotations only"
        );
        // Filesystem mtimes can share a tick; give rotations distinct ages.
        File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1_000_000_002))
            .unwrap();
        file.write(b"123456789", 10).unwrap();
        assert!(newer.exists(), "two 2-byte rotations fit the 4-byte budget exactly");
        assert_eq!(
            std::fs::read(&path).unwrap(),
            b"123456789",
            "active file can exceed rotation budget"
        );
        File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1_000_000_003))
            .unwrap();
        // Distinct millisecond backup names, as in production's 10 MiB rotations.
        std::thread::sleep(Duration::from_millis(2));
        file.write(b"xy", 10).unwrap();
        assert!(!newer.exists());
        assert_eq!(
            std::fs::read(&path).unwrap(),
            b"xy",
            "the active writer must stay linked"
        );
        assert!(
            std::fs::read_dir(&dir)
                .unwrap()
                .all(|entry| { !is_process_rotation(&entry.unwrap().file_name().to_string_lossy(), "process.txt") })
        );
        assert_eq!(std::fs::read(&unrelated).unwrap(), b"unlimited Go logs");
        assert_eq!(std::fs::read(&malformed).unwrap(), b"not a rotation");
        drop(file);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn process_pruning_does_not_drop_a_line_when_directory_scanning_fails() {
        use std::os::unix::fs::PermissionsExt;

        let dir = scratch("process-prune-denied");
        let path = dir.join("process.log");
        let mut file = RotatingFile::new(path.clone());
        file.rotation_budget = Some(4);
        file.write(b"a", 1).unwrap();
        // Write + search permits rotation but not enumeration by the cleaner.
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o300)).unwrap();
        let denied = std::fs::read_dir(&dir).is_err();
        let result = file.write(b"b", 1);
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        // Root can bypass mode bits; ordinary users exercise the failure path.
        if denied {
            result.unwrap();
            assert_eq!(std::fs::read(&path).unwrap(), b"b");
        }
        drop(file);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn backup_names_use_utc_milliseconds() {
        let at = chrono::DateTime::parse_from_rfc3339("2026-10-03T04:05:06.789Z")
            .unwrap()
            .to_utc();
        assert_eq!(
            backup_name(Path::new("/l/main.log"), at),
            PathBuf::from("/l/main-2026-10-03T04-05-06.789.log")
        );
    }
}
