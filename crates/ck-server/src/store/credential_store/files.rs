//! Private files of the working directory.

use super::*;

fn create_dir(dir: &Path) -> anyhow::Result<()> {
    let mut create = std::fs::DirBuilder::new();
    create.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut create, 0o700);
    create.create(dir)?;
    anyhow::ensure!(
        std::fs::symlink_metadata(dir)?.file_type().is_dir(),
        "credential working directory is not a directory"
    );
    Ok(())
}

pub(super) fn private_dir(dir: &Path) -> anyhow::Result<()> {
    create_dir(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        if std::fs::metadata(dir)?.permissions().mode() & 0o777 != 0o700 {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
        }
    }
    Ok(())
}

pub(super) fn materialize(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    // Avoid replacing equal files: provenance and file times
    // remain stable when a config-only reload hydrates the credential cache.
    if std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_file())
        && std::fs::read(path).ok().as_deref() == Some(bytes)
    {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        create_dir(parent)?;
    }
    atomic_write(path, bytes).map_err(anyhow::Error::msg)
}

/// Go `atomicWriteFile`: a 0600 temp file beside `path`, renamed over it.
pub(crate) fn atomic_write(path: &Path, data: &[u8]) -> Result<(), String> {
    use std::io::Write as _;
    let dir = match path.parent() {
        Some(d) if !d.as_os_str().is_empty() => d,
        _ => Path::new("."),
    };
    create_private_dir(dir).map_err(|e| format!("create auth directory: {}", path_error("mkdir", dir, &e)))?;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    // Like Go `os.CreateTemp`: a fresh name until one is unused.
    let mut attempt = 0u32;
    let (tmp_path, mut tmp) = loop {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos());
        let candidate = dir.join(format!(".credential-{}{nanos}{attempt}.tmp", std::process::id()));
        match options.open(&candidate) {
            Ok(file) => break (candidate, file),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && attempt < 10_000 => attempt += 1,
            Err(e) => {
                return Err(format!("create temp auth file: {}", path_error("open", &candidate, &e)));
            }
        }
    };
    let result = tmp
        .write_all(data)
        .map_err(|e| format!("write temp auth file: {}", path_error("write", &tmp_path, &e)))
        .and_then(|()| {
            drop(tmp);
            std::fs::rename(&tmp_path, path).map_err(|e| format!("rename temp auth file: {e}"))
        });
    let _ = std::fs::remove_file(&tmp_path);
    result
}

/// `os.MkdirAll(dir, 0o700)`.
fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir)
}

/// Go's `*fs.PathError` text: `op path: errno`.
fn path_error(op: &str, path: &Path, e: &std::io::Error) -> String {
    format!("{op} {}: {}", path.display(), errno_text(e))
}

/// Go's `syscall.Errno` text: strerror in lower case, without Rust's suffix.
fn errno_text(e: &std::io::Error) -> String {
    let text = e.to_string();
    let text = text.split(" (os error").next().unwrap_or_default();
    let mut chars = text.chars();
    chars
        .next()
        .map_or_else(String::new, |c| c.to_lowercase().chain(chars).collect())
}

pub(super) fn remove(path: &Path) -> anyhow::Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("remove credential working file {}", path.display())),
    }
}

pub(super) fn json_files(dir: &Path) -> anyhow::Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(out),
        Err(e) => return Err(e).with_context(|| format!("read credential directory {}", dir.display())),
    };
    for entry in entries {
        let entry = entry?;
        let ty = entry.file_type()?;
        if ty.is_dir() {
            out.extend(json_files(&entry.path())?);
        } else if (ty.is_file() || (ty.is_symlink() && std::fs::metadata(entry.path()).is_ok_and(|m| m.is_file())))
            && entry
                .path()
                .extension()
                .is_some_and(|ext| ext.as_encoded_bytes().eq_ignore_ascii_case(b"json"))
        {
            out.push(entry.path());
        }
    }
    out.sort();
    Ok(out)
}
