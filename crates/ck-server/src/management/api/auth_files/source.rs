//! Reading and writing credential files.
use crate::management::api::Management;
use std::path::Path;

// ---------------------------------------------------------------------------
// Files

/// Exclusive 0600 temp file, then rename: a crash never leaves a partial credential.
pub(in crate::management::api) fn write_file(dst: &Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let dir = dst.parent().unwrap_or(Path::new("."));
    let name = dst.file_name().unwrap_or_default().to_string_lossy();
    let mut n = 0u32;
    let (tmp, mut file) = loop {
        let tmp = dir.join(format!(".{name}.{}.{n}.upload", std::process::id()));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        match options.open(&tmp) {
            Ok(f) => break (tmp, f),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => n += 1,
            Err(e) => return Err(e),
        }
    };
    let result = file
        .write_all(data)
        .and_then(|()| file.sync_all())
        .and_then(|()| std::fs::rename(&tmp, dst));
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// Reads the source document from its durable owner, even without a working file.
pub(in crate::management::api) fn read_file(state: &Management, path: &Path) -> std::io::Result<Vec<u8>> {
    state
        .rt
        .store()
        .credential_backend()
        .read(path)
        .map_err(std::io::Error::other)?
        .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::NotFound))
}

/// Re-synthesizes the store from disk and the current config (callers hold `disk`).
pub(super) fn resync(state: &Management) {
    state.publish((*state.rt.config()).clone(), None);
}
