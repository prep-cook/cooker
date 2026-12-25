//! The log directory size cleaner.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, PoisonError};

use ck_config::gostr::GoStr;

use super::rotation::is_process_rotation;
use super::{CLEANER, CLEANER_INTERVAL, LOG_FILE, OUTPUT, Output};

pub(super) struct Cleaner {
    stop: Arc<(Mutex<bool>, Condvar)>,
    thread: std::thread::JoinHandle<()>,
}

impl Cleaner {
    /// Wakes the cleaner, then waits for at most its in-progress size check.
    fn stop(self) {
        *self.stop.0.lock().unwrap_or_else(PoisonError::into_inner) = true;
        self.stop.1.notify_all();
        let _ = self.thread.join();
    }
}

/// Go `configureLogDirCleanerLocked`: stops and joins the running cleaner, then
/// starts one that runs now and every minute when the limit is positive.
pub(super) fn start_cleaner(dir: &Path, max_total_mb: i64, protected: Option<PathBuf>) {
    let mut cleaner = CLEANER.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(previous) = cleaner.take() {
        previous.stop();
    }
    let Some(max_bytes) = u64::try_from(max_total_mb)
        .ok()
        .filter(|&mb| mb > 0)
        .map(|mb| mb * 1024 * 1024)
    else {
        return;
    };
    let dir = dir.to_owned();
    let stop = Arc::new((Mutex::new(false), Condvar::new()));
    let signal = stop.clone();
    let spawned = std::thread::Builder::new()
        .name("log-dir-cleaner".into())
        .spawn(move || {
            let (stopped, wake) = &*signal;
            loop {
                if *stopped.lock().unwrap_or_else(PoisonError::into_inner) {
                    return;
                }
                match enforce_size_limit(
                    &dir,
                    max_bytes,
                    protected.as_deref(),
                    LOG_FILE.get().map(PathBuf::as_path),
                ) {
                    Ok(0) => {}
                    Ok(deleted) => tracing::debug!(
                        "logging: removed {deleted} old log file(s) to enforce log directory size limit"
                    ),
                    Err(error) => tracing::warn!("logging: failed to enforce log directory size limit: {error}"),
                }
                let guard = stopped.lock().unwrap_or_else(PoisonError::into_inner);
                drop(
                    wake.wait_timeout_while(guard, CLEANER_INTERVAL, |stopped| !*stopped)
                        .unwrap_or_else(PoisonError::into_inner),
                );
            }
        });
    match spawned {
        Ok(thread) => *cleaner = Some(Cleaner { stop, thread }),
        Err(error) => tracing::warn!("logging: failed to start the log directory cleaner: {error}"),
    }
}

/// Stops the log directory cleaner and waits for it, so no log cleanup runs after
/// its owner stopped. Blocking: waits for at most one in-progress size check.
pub fn stop_cleaner() {
    let cleaner = CLEANER.lock().unwrap_or_else(PoisonError::into_inner).take();
    if let Some(cleaner) = cleaner {
        cleaner.stop();
    }
}

fn canonical_log_path(path: &Path) -> io::Result<PathBuf> {
    match std::fs::canonicalize(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => std::path::absolute(path),
        result => result,
    }
}

/// Go `enforceLogDirSizeLimit`: deletes the oldest `*.log` / `*.log.gz` files (by
/// modification time, never `protected`) and the selected process-log family until
/// their combined size is within `max_bytes`. No other files outside `dir` qualify.
pub(super) fn enforce_size_limit(
    dir: &Path,
    max_bytes: u64,
    protected: Option<&Path>,
    process_log: Option<&Path>,
) -> io::Result<usize> {
    let protected = protected.map(canonical_log_path).transpose()?;
    let dir = canonical_log_path(dir)?;
    let process_log = process_log.map(canonical_log_path).transpose()?;
    let process_dir = process_log
        .as_deref()
        .and_then(Path::parent)
        .map(canonical_log_path)
        .transpose()?;
    let process_dir = process_dir.as_deref();
    let mut dirs = vec![dir.clone()];
    if let Some(parent) = process_dir
        && parent != dir
    {
        dirs.push(parent.to_owned());
    }
    let mut files = Vec::new();
    let mut total = 0u64;
    for scan_dir in dirs {
        let entries = match std::fs::read_dir(&scan_dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        for entry in entries.flatten() {
            let filename = entry.file_name();
            let name = filename.to_string_lossy();
            let normal_log = scan_dir == dir && {
                let name = name.trim().go_lower();
                name.ends_with(".log") || name.ends_with(".log.gz")
            };
            let process_file = process_log.as_ref().is_some_and(|path| {
                if Some(scan_dir.as_path()) != process_dir {
                    return false;
                }
                let base = path.file_name().unwrap_or_default().to_string_lossy();
                name == base || is_process_rotation(&name, &base)
            });
            if !normal_log && !process_file {
                continue;
            }
            let Ok(info) = entry.metadata() else { continue };
            if !info.is_file() {
                continue;
            }
            total += info.len();
            files.push((info.modified().ok(), info.len(), entry.path()));
        }
    }
    if total <= max_bytes {
        return Ok(0);
    }
    files.sort_by_key(|(modified, _, _)| *modified);
    let mut deleted = 0;
    for (_, size, path) in files {
        if total <= max_bytes {
            break;
        }
        let Ok(canonical) = canonical_log_path(&path) else {
            continue;
        };
        if protected.as_ref().is_some_and(|p| *p == canonical) {
            continue;
        }
        // Serialize deletion with rotation/reconfiguration only for --log-file.
        // A previous cleaner generation must not unlink the newly active output.
        let output = process_log
            .as_ref()
            .map(|_| OUTPUT.lock().unwrap_or_else(PoisonError::into_inner));
        if output.as_ref().is_some_and(|output| match &**output {
            Output::ProcessFile(file) | Output::File(file) => {
                canonical_log_path(&file.path).is_ok_and(|active| active == canonical)
            }
            Output::Stdout => false,
        }) {
            continue;
        }
        let removed = std::fs::remove_file(&path);
        drop(output);
        if let Err(error) = removed {
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            tracing::warn!("logging: failed to remove old log file: {name}: {error}");
            continue;
        }
        total -= size;
        deleted += 1;
    }
    Ok(deleted)
}

#[cfg(test)]
mod tests {
    use super::super::MAIN_LOG;
    use super::super::rotation::create_dir;
    use super::super::tests::scratch;
    use super::*;
    use std::fs::File;
    use std::time::Duration;

    #[test]
    fn cleaner_removes_oldest_logs_but_keeps_main_log() {
        let dir = scratch("clean");
        let dir = dir.as_path();
        let at = |secs: u64| std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000 + secs);
        let put = |name: &str, len: usize, secs: u64| {
            let path = dir.join(name);
            std::fs::write(&path, vec![b'x'; len]).unwrap();
            File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(at(secs))
                .unwrap();
        };
        put(MAIN_LOG, 400, 0); // oldest, but protected
        put("main-2026-01-01T00-00-00.000.log", 300, 1);
        put("error-a.log.gz", 300, 2);
        put("v1-responses-b.LOG", 300, 3);
        put("notes.txt", 5000, 0); // not a log
        // Total 1300 > 800: drop the two oldest unprotected logs.
        let protected = dir.join(MAIN_LOG);
        assert_eq!(enforce_size_limit(dir, 800, Some(&protected), None).unwrap(), 2);
        let mut left: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        assert_eq!(left, ["main.log", "notes.txt", "v1-responses-b.LOG"]);
        // Within the limit nothing happens; a missing directory is not an error.
        assert_eq!(enforce_size_limit(dir, 800, Some(&protected), None).unwrap(), 0);
        assert_eq!(enforce_size_limit(&dir.join("none"), 1, None, None).unwrap(), 0);
    }

    #[test]
    fn cleaner_shares_budget_with_only_the_selected_process_log_family() {
        let root = scratch("process-budget");
        let logs = root.join("logs");
        create_dir(&logs).unwrap();
        let cli = root.join("process output.txt");
        let put = |path: &Path, size: usize, seconds: u64| {
            std::fs::write(path, vec![b'x'; size]).unwrap();
            File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000 + seconds))
                .unwrap();
        };
        put(&cli, 200, 0); // oldest, protected despite exceeding a smaller budget
        let old_cli = root.join("process output-2026-01-01T00-00-00.001.txt");
        let old_main = logs.join("main-2026-01-02T00-00-00.002.log");
        let new_cli = root.join("process output-2026-01-03T00-00-00.003.txt");
        put(&old_cli, 300, 1);
        put(&old_main, 300, 2);
        put(&logs.join(MAIN_LOG), 400, 3);
        put(&new_cli, 200, 4);
        let unrelated = root.join("unrelated.log");
        let near_match = root.join("process output-not-a-timestamp.txt");
        put(&unrelated, 5000, 0);
        put(&near_match, 5000, 0);
        // Combined 1400 > 800, though each directory separately fits 800.
        assert_eq!(enforce_size_limit(&logs, 800, Some(&cli), Some(&cli)).unwrap(), 2);
        assert!(!old_cli.exists() && !old_main.exists());
        assert!(new_cli.exists() && logs.join(MAIN_LOG).exists() && cli.exists());
        assert!(unrelated.exists() && near_match.exists());
        assert_eq!(enforce_size_limit(&logs, 800, Some(&cli), Some(&cli)).unwrap(), 0);
        // A missing normal log directory must not disable external rotations.
        assert_eq!(
            enforce_size_limit(&root.join("missing"), 200, Some(&cli), Some(&cli)).unwrap(),
            1
        );
        assert!(cli.exists() && !new_cli.exists());
        let _ = std::fs::remove_dir_all(root);
    }
}
