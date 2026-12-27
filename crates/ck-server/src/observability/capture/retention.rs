//! The held, exclusively provisioned Docker namespace is authority; key syntax is not.
use super::{directory as fd, *};
use std::collections::{HashSet, VecDeque};
use std::os::fd::AsRawFd;
use uuid::Variant;

const RAMFS_MAGIC: libc::c_long = 0x858458f6; // Linux magic.h, not exported by libc.
pub(super) const MAX_MEMBERS: usize = 256;
#[derive(Clone, Copy, Eq, PartialEq, Debug)]
pub(super) struct Key {
    pub ordinal: u64,
    pub capture: Uuid,
    pub request: Uuid,
}
impl Key {
    pub(super) fn name(self) -> String {
        format!("{:016x}.{}.{}", self.ordinal, self.capture.simple(), self.request)
    }
    pub(super) fn parse(name: &str) -> io::Result<Self> {
        let mut parts = name.split('.');
        let mut next = || parts.next().ok_or_else(fd::invalid);
        let ordinal = u64::from_str_radix(next()?, 16).map_err(|_| fd::invalid())?;
        let capture = Uuid::parse_str(next()?).map_err(|_| fd::invalid())?;
        let request = Uuid::parse_str(next()?).map_err(|_| fd::invalid())?;
        let key = Self {
            ordinal,
            capture,
            request,
        };
        if ordinal == 0
            || capture.get_version_num() != 4
            || request.get_version_num() != 7
            || [capture, request].iter().any(|x| x.get_variant() != Variant::RFC4122)
            || key.name() != name
        {
            return Err(fd::invalid());
        }
        Ok(key)
    }
    pub(super) fn export(self) -> String {
        format!(
            "obs1-{}-{}.log",
            self.capture.simple(),
            &self.request.simple().to_string()[24..]
        )
    }
}
#[derive(Clone)]
pub(super) struct Artifact {
    pub key: Key,
    pub file: Arc<File>,
    pub bytes: usize,
}
pub(super) struct Owner {
    top: File,
    anchor_name: String,
    anchor: File,
    root: File,
    pub stage: File,
    pub committed: File,
    mount: u64,
}
impl Owner {
    pub(super) fn open() -> io::Result<Self> {
        let top = File::open("/")?;
        let anchor = fd::directory(&top, "data")?;
        let mount = fd::mount(&anchor)?;
        let m = anchor.metadata()?;
        if mount == fd::mount(&top)? || (m.uid() != 0 && m.uid() != unsafe { libc::geteuid() }) || m.mode() & 0o022 != 0
        {
            return Err(fd::invalid());
        }
        let mut st = std::mem::MaybeUninit::uninit();
        if unsafe { libc::fstatfs(anchor.as_raw_fd(), st.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        if matches!(unsafe { st.assume_init() }.f_type, libc::TMPFS_MAGIC | RAMFS_MAGIC) {
            return Err(fd::invalid());
        }
        Self::from_anchor(top, "data".into(), anchor, mount)
    }
    #[cfg(test)]
    pub(super) fn fixture(path: &std::path::Path) -> io::Result<Self> {
        let top = File::open(path.parent().ok_or_else(fd::invalid)?)?;
        let name = path.file_name().and_then(|s| s.to_str()).ok_or_else(fd::invalid)?;
        let anchor = fd::directory(&top, name)?;
        let mount = fd::mount(&anchor)?;
        Self::from_anchor(top, name.to_owned(), anchor, mount)
    }
    fn from_anchor(top: File, anchor_name: String, anchor: File, mount: u64) -> io::Result<Self> {
        let root = fd::directory(&anchor, "observations")?;
        fd::private(&root, true, mount)?;
        if unsafe { libc::flock(root.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(io::Error::last_os_error());
        }
        if !fd::same(&anchor, &fd::directory(&top, &anchor_name)?)?
            || !fd::same(&root, &fd::directory(&anchor, "observations")?)?
        {
            return Err(fd::invalid());
        }
        let names = fd::names(&root, 2)?;
        if names.iter().any(|n| n != "stage" && n != "committed")
            || (!names.iter().any(|n| n == "stage") && !names.is_empty())
        {
            return Err(fd::invalid());
        }
        if names.is_empty() {
            fd::mkdir(&root, "stage")?;
            root.sync_all()?;
        }
        let stage = fd::directory(&root, "stage")?;
        fd::private(&stage, true, mount)?;
        if !names.iter().any(|n| n == "committed") {
            fd::names(&stage, 0)?;
            fd::mkdir(&root, "committed")?;
        }
        let committed = fd::directory(&root, "committed")?;
        fd::private(&committed, true, mount)?;
        let this = Self {
            top,
            anchor_name,
            anchor,
            root,
            stage,
            committed,
            mount,
        };
        this.verify()?;
        this.stage.sync_all()?;
        this.committed.sync_all()?;
        this.root.sync_all()?;
        this.anchor.sync_all()?;
        Ok(this)
    }
    pub(super) fn verify(&self) -> io::Result<()> {
        if !fd::same(&self.anchor, &fd::directory(&self.top, &self.anchor_name)?)? {
            return Err(fd::invalid());
        }
        let anchor = self.anchor.metadata()?;
        if (anchor.uid() != 0 && anchor.uid() != unsafe { libc::geteuid() }) || anchor.mode() & 0o022 != 0 {
            return Err(fd::invalid());
        }
        for (parent, name, held) in [
            (&self.anchor, "observations", &self.root),
            (&self.root, "stage", &self.stage),
            (&self.root, "committed", &self.committed),
        ] {
            if !fd::same(held, &fd::directory(parent, name)?)? {
                return Err(fd::invalid());
            }
            fd::private(held, true, self.mount)?;
        }
        Ok(())
    }
    pub(super) fn recover(&self, limit: usize) -> io::Result<VecDeque<Artifact>> {
        let mut artifacts = Vec::new();
        let mut requests = HashSet::new();
        let mut captures = HashSet::new();
        let mut ordinals = HashSet::new();
        // A crash can leave the just-renamed member before its oldest-first eviction.
        for name in fd::names(&self.committed, MAX_MEMBERS + 1)? {
            let key = Key::parse(&name)?;
            if !requests.insert(key.request) || !captures.insert(key.capture) || !ordinals.insert(key.ordinal) {
                return Err(fd::invalid());
            }
            let file = fd::member(&self.committed, &name)?;
            fd::private(&file, false, self.mount)?;
            let bytes = super::object::validate(&file, key.capture)?;
            file.sync_all()?;
            artifacts.push(Artifact {
                key,
                file: Arc::new(file),
                bytes,
            });
        }
        let stages = fd::names(&self.stage, 1)?;
        for name in &stages {
            let key = Key::parse(name)?;
            if requests.contains(&key.request) || captures.contains(&key.capture) || ordinals.contains(&key.ordinal) {
                return Err(fd::invalid());
            }
            fd::private(&fd::member(&self.stage, name)?, false, self.mount)?;
        }
        self.verify()?;
        for name in stages {
            fd::unlink(&self.stage, &name)?;
        }
        self.stage.sync_all()?;
        artifacts.sort_unstable_by_key(|a| a.key.ordinal);
        let mut artifacts: VecDeque<_> = artifacts.into();
        let mut bytes: usize = artifacts.iter().map(|a| a.bytes).sum();
        while bytes > limit || artifacts.len() > MAX_MEMBERS {
            let a = artifacts.pop_front().ok_or_else(fd::invalid)?;
            self.remove(&a)?;
            bytes -= a.bytes;
        }
        self.committed.sync_all()?;
        Ok(artifacts)
    }
    pub(super) fn remove(&self, a: &Artifact) -> io::Result<()> {
        self.verify()?;
        let name = a.key.name();
        let entry = fd::member(&self.committed, &name)?;
        if !fd::same(&entry, &a.file)? {
            return Err(fd::invalid());
        }
        fd::unlink(&self.committed, &name)
    }
    pub(super) fn reopen_stage(&self, key: Key) -> io::Result<File> {
        let file = fd::member(&self.stage, &key.name())?;
        fd::private(&file, false, self.mount)?;
        Ok(file)
    }
}

#[cfg(test)]
#[path = "retention_tests.rs"]
mod tests;
