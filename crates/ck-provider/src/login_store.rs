//! Shared persistence contract for provider logins.
use std::path::{Path, PathBuf};

/// Wraps a provider login's final merge/write in its durable owner's file transaction.
pub type LoginSave =
    std::sync::Arc<dyn Fn(&[PathBuf], &mut dyn FnMut() -> Result<(), String>) -> Result<(), String> + Send + Sync>;

pub fn save_login<T>(
    save: Option<&LoginSave>,
    paths: &[PathBuf],
    write: impl FnOnce() -> Result<T, String>,
) -> Result<T, String> {
    let Some(save) = save else {
        return write();
    };
    let mut write = Some(write);
    let mut result = None;
    save(paths, &mut || {
        let write = write.take().ok_or("credential writer invoked twice")?;
        result = Some(write()?);
        Ok(())
    })?;
    result.ok_or_else(|| "credential writer was not invoked".into())
}

/// Replaces a credential atomically, syncing the private file and its directory.
pub(crate) fn write_private(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};

    let directory = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(directory)?;
    let mut nonce = [0u8; 8];
    getrandom::fill(&mut nonce).map_err(std::io::Error::other)?;
    let suffix: String = nonce.iter().map(|b| format!("{b:02x}")).collect();
    let temporary = directory.join(format!(".credential-{suffix}.tmp"));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temporary)?;
    let result = (|| {
        file.write_all(contents)?;
        file.sync_all()?;
        std::fs::rename(&temporary, path)?;
        std::fs::File::open(directory)?.sync_all()
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

#[cfg(test)]
#[test]
fn private_credential_writer_replaces_files_and_cleans_up_failures() {
    use std::os::unix::fs::PermissionsExt;
    let root = std::env::temp_dir().join(format!("ck-credential-{}", uuid::Uuid::new_v4()));
    let path = root.join("private/record.json");
    write_private(&path, b"first").unwrap();
    assert_eq!(std::fs::metadata(&root).unwrap().permissions().mode() & 0o777, 0o700);
    assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
    write_private(&path, b"second").unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), b"second");
    assert!(write_private(path.parent().unwrap(), b"cannot replace a directory").is_err());
    assert_eq!(std::fs::read_dir(&root).unwrap().count(), 1);
    assert_eq!(std::fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
    std::fs::remove_dir_all(root).unwrap();
}
