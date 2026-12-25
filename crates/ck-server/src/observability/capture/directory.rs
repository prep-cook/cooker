//! Linux descriptor-relative membership. All member names are single components.
use std::ffi::{CStr, CString};
use std::fs::File;
use std::io;
use std::mem::MaybeUninit;
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd};
use std::os::unix::fs::MetadataExt;

pub(super) fn invalid() -> io::Error {
    io::ErrorKind::InvalidData.into()
}
fn component(name: &str) -> io::Result<CString> {
    if name.is_empty() || name.contains('/') || name == ".." {
        return Err(invalid());
    }
    CString::new(name).map_err(|_| invalid())
}
fn check(rc: libc::c_int) -> io::Result<libc::c_int> {
    if rc < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(rc)
    }
}
fn open(dir: &File, name: &str, flags: i32) -> io::Result<File> {
    let name = component(name)?;
    // SAFETY: borrowed live directory and NUL-terminated component; transfer the new fd once.
    let fd = check(unsafe {
        libc::openat(
            dir.as_raw_fd(),
            name.as_ptr(),
            flags | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK,
            0o600,
        )
    })?;
    Ok(unsafe { File::from_raw_fd(fd) })
}
pub(super) fn directory(dir: &File, name: &str) -> io::Result<File> {
    open(dir, name, libc::O_DIRECTORY)
}
pub(super) fn member(dir: &File, name: &str) -> io::Result<File> {
    // Inspect without opening a potentially invalid special file for I/O.
    let entry = open(dir, name, libc::O_PATH)?;
    if !entry.metadata()?.is_file() {
        return Err(invalid());
    }
    let file = open(dir, name, libc::O_RDONLY)?;
    if !same(&entry, &file)? {
        return Err(invalid());
    }
    Ok(file)
}
pub(super) fn create(dir: &File, name: &str) -> io::Result<File> {
    open(dir, name, libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL)
}
pub(super) fn mkdir(dir: &File, name: &str) -> io::Result<()> {
    let name = component(name)?;
    check(unsafe { libc::mkdirat(dir.as_raw_fd(), name.as_ptr(), 0o700) })?;
    Ok(())
}
pub(super) fn unlink(dir: &File, name: &str) -> io::Result<()> {
    let name = component(name)?;
    check(unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), 0) })?;
    Ok(())
}
pub(super) fn publish(stage: &File, committed: &File, name: &str) -> io::Result<()> {
    let name = component(name)?;
    check(unsafe {
        libc::renameat2(
            stage.as_raw_fd(),
            name.as_ptr(),
            committed.as_raw_fd(),
            name.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    })?;
    Ok(())
}
pub(super) fn names(dir: &File, limit: usize) -> io::Result<Vec<String>> {
    struct Listing(*mut libc::DIR);
    impl Drop for Listing {
        fn drop(&mut self) {
            unsafe {
                libc::closedir(self.0);
            }
        }
    }
    // Use a fresh open description, not a dup sharing the directory cursor.
    let fresh = directory(dir, ".")?;
    let list = unsafe { libc::fdopendir(fresh.as_raw_fd()) };
    if list.is_null() {
        return Err(io::Error::last_os_error());
    }
    let _ = fresh.into_raw_fd();
    let list = Listing(list);
    let mut names = Vec::new();
    loop {
        // SAFETY: private DIR stream; copy the entry before the next readdir.
        unsafe {
            *libc::__errno_location() = 0;
        }
        let entry = unsafe { libc::readdir(list.0) };
        if entry.is_null() {
            let err = io::Error::last_os_error();
            return if err.raw_os_error() == Some(0) {
                Ok(names)
            } else {
                Err(err)
            };
        }
        let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) }
            .to_str()
            .map_err(|_| invalid())?;
        if matches!(name, "." | "..") {
            continue;
        }
        if names.len() == limit {
            return Err(invalid());
        }
        names.push(name.to_owned());
    }
}
pub(super) fn mount(file: &File) -> io::Result<u64> {
    let mut st = MaybeUninit::<libc::statx>::uninit();
    check(unsafe {
        libc::statx(
            file.as_raw_fd(),
            c"".as_ptr(),
            libc::AT_EMPTY_PATH,
            libc::STATX_MNT_ID,
            st.as_mut_ptr(),
        )
    })?;
    let st = unsafe { st.assume_init() };
    if st.stx_mask & libc::STATX_MNT_ID == 0 {
        return Err(invalid());
    }
    Ok(st.stx_mnt_id)
}
pub(super) fn private(file: &File, dir: bool, mount_id: u64) -> io::Result<()> {
    let m = file.metadata()?;
    if m.uid() != unsafe { libc::geteuid() }
        || m.gid() != unsafe { libc::getegid() }
        || mount(file)? != mount_id
        || if dir {
            !m.is_dir() || m.mode() & 0o7777 != 0o700
        } else {
            !m.is_file() || m.mode() & 0o7777 != 0o600 || m.nlink() != 1
        }
    {
        return Err(invalid());
    }
    Ok(())
}
pub(super) fn same(a: &File, b: &File) -> io::Result<bool> {
    let a_meta = a.metadata()?;
    let b_meta = b.metadata()?;
    Ok(a_meta.ino() == b_meta.ino() && a_meta.dev() == b_meta.dev() && mount(a)? == mount(b)?)
}
