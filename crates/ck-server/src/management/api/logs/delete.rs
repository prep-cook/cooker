//! Log deletion.
use super::files::{MAIN_LOG, is_rotated};
use super::shared::{Refusal, not_found, setting};
use crate::management::api::Management;

/// Go `DeleteLogs`: truncates `main.log`, removes its rotations.
/// Answers how many rotations were removed.
pub(crate) fn clear(state: &Management) -> Result<usize, Refusal> {
    if !setting(state, "logging-to-file") {
        return Err(Refusal::logging_disabled());
    }
    let dir = state.log_dir.clone();
    let entries = match std::fs::read_dir(&dir) {
        Ok(e) => e,
        Err(e) if not_found(&e) => return Err(Refusal::missing("log directory not found")),
        Err(e) => return Err(Refusal::failed(format!("failed to list log directory: {e}"))),
    };
    let mut names: Vec<String> = entries
        .flatten()
        .filter(|e| !e.file_type().is_ok_and(|t| t.is_dir()))
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    let mut removed = 0;
    for name in names {
        let path = dir.join(&name);
        if name == MAIN_LOG {
            let truncated = std::fs::OpenOptions::new()
                .write(true)
                .open(&path)
                .and_then(|f| f.set_len(0));
            if let Err(e) = truncated
                && !not_found(&e)
            {
                return Err(Refusal::failed(format!("failed to truncate log file: {e}")));
            }
        } else if is_rotated(&name) {
            match std::fs::remove_file(&path) {
                Ok(()) => removed += 1,
                Err(e) if not_found(&e) => removed += 1,
                Err(e) => return Err(Refusal::failed(format!("failed to remove {name}: {e}"))),
            }
        }
    }
    Ok(removed)
}
