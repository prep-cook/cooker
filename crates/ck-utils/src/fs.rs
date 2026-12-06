//! Private-file and ownership effects shared by [`crate::JsonFile`] and
//! [`crate::config_db`], from 546ca49d `crates/ck-server/src/store/config_store/published.rs`
//! and `crates/ck-exec/src/codex_siwc_bind.rs`. `what` names the file in refusals.

use std::fs::File;
use std::io;
use std::path::Path;

// From 546ca49d crates/ck-server/src/store/config_store/published.rs.
pub(crate) fn private_dir(path: &Path, what: &str) -> io::Result<()> {
    let mut options = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        options.mode(0o700);
    }
    match options.create(path) {
        Err(error) if error.kind() != io::ErrorKind::AlreadyExists => return Err(error),
        _ => {}
    }
    let metadata = std::fs::symlink_metadata(path)?;
    if !metadata.is_dir() || !owned(&metadata) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("unsafe {what}"),
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

// From 546ca49d published.rs `private_file`; `create_new` because every temporary name is fresh.
pub(crate) fn private_file(path: &Path, what: &str) -> io::Result<File> {
    let mut options = std::fs::OpenOptions::new();
    // Readable too: the config store copies a just-installed snapshot from this handle.
    options.read(true).write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let file = options.open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || !owned(&metadata) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("unsafe {what}"),
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(file)
}

/// No group or other permission bits: every save creates the file with mode 0600.
pub(crate) fn private(metadata: &std::fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        metadata.permissions().mode() & 0o077 == 0
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        true
    }
}

// From 546ca49d published.rs `owned`.
pub(crate) fn owned(metadata: &std::fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        // SAFETY: geteuid has no preconditions or mutable process state.
        metadata.uid() == unsafe { libc::geteuid() }
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        true
    }
}

// From 546ca49d crates/ck-exec/src/codex_siwc_bind.rs `open_lock`, plus O_NOFOLLOW and the
// owner check of published.rs `ownership`.
pub(crate) fn open_lock_file(path: &Path, what: &str) -> io::Result<File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let file = options.open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || !owned(&metadata) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("unsafe {what}"),
        ));
    }
    Ok(file)
}

// From 546ca49d codex_siwc_bind.rs `try_lock`/`lock`: `false` when another holder has it.
#[cfg(unix)]
pub(crate) fn try_lock(file: &File) -> io::Result<bool> {
    use std::os::fd::AsRawFd;
    loop {
        // SAFETY: a valid open descriptor; flock touches no memory.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Ok(true);
        }
        let error = io::Error::last_os_error();
        match error.kind() {
            io::ErrorKind::Interrupted => continue,
            io::ErrorKind::WouldBlock => return Ok(false),
            _ => return Err(error),
        }
    }
}

// From 546ca49d codex_siwc_bind.rs `unlock`.
#[cfg(unix)]
pub(crate) fn unlock(file: &File) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    loop {
        // SAFETY: a valid open descriptor; flock touches no memory.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) } == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

// The workspace builds for Linux; other platforms refuse ownership instead of saving unguarded.
#[cfg(not(unix))]
pub(crate) fn try_lock(_: &File) -> io::Result<bool> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "file ownership is unsupported on this platform",
    ))
}

#[cfg(not(unix))]
pub(crate) fn unlock(_: &File) -> io::Result<()> {
    Ok(())
}
