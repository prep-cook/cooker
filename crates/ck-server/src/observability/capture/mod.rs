//! Blocking OBS-1 writer. Only the capture owner may stage or publish files.

mod directory;
pub(crate) mod dispatcher;
mod object;
pub(crate) mod projection;
mod retention;

use std::collections::HashMap;
use std::fmt;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Cursor, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde::Serialize;
use uuid::Uuid;

use projection::{HttpMethod, Record, Route};

const MEMORY_BYTES: usize = 64 << 10;
const CAPTURE_BYTES: usize = 1 << 20;
const CAPTURE_FRAMES: usize = 4096;
const IN_FLIGHT: usize = 32;
const BUDGET: &[u8] = b"{\"kind\":\"omitted\",\"reason\":\"budget\"}\n";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CaptureFailure {
    Revoked,
    AtCapacity,
    Discarded,
    StagingFailed,
    PublicationFailed,
}

impl fmt::Display for CaptureFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Revoked => "capture_revoked",
            Self::AtCapacity => "capture_at_capacity",
            Self::Discarded => "capture_discarded",
            Self::StagingFailed => "capture_staging_failed",
            Self::PublicationFailed => "capture_publication_failed",
        })
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) struct Epoch(Uuid);

#[derive(Clone, Copy)]
pub(crate) struct CaptureId(Uuid);

impl CaptureId {
    fn new() -> Self {
        Self(Uuid::new_v4())
    }
}

impl fmt::Display for CaptureId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.simple().fmt(f)
    }
}

type Slot = Arc<Mutex<Option<Spool>>>;

#[derive(Default)]
struct State {
    epoch: Option<Epoch>,
    active: HashMap<Uuid, Slot>,
}

pub(crate) struct CaptureWriter {
    root: PathBuf,
    state: Mutex<State>,
}

impl CaptureWriter {
    /// The caller owns the trusted parent chain and the retention of published files.
    pub(crate) fn new(root: PathBuf) -> Arc<Self> {
        Arc::new(Self {
            root,
            state: Mutex::default(),
        })
    }

    /// Snapshot without waiting on a publisher. Contention may omit a capture.
    pub(crate) fn epoch(&self) -> Option<Epoch> {
        self.state.try_lock().ok()?.epoch
    }

    pub(crate) fn set_enabled(&self, enabled: bool) {
        let revoked = {
            let mut state = self.state.lock().unwrap();
            if enabled {
                state.epoch.get_or_insert_with(|| Epoch(Uuid::new_v4()));
                return;
            }
            state.epoch = None;
            state.active.clone()
        };
        // Revoke under the same gate as publication, then close/unlink outside it.
        for (id, slot) in revoked {
            slot.lock().unwrap().take();
            self.state.lock().unwrap().active.remove(&id);
        }
    }

    /// Require the epoch from admission, not the epoch at the time delayed work runs.
    pub(crate) fn begin(
        self: &Arc<Self>,
        epoch: Epoch,
        route: Route,
        method: HttpMethod,
    ) -> Result<Capture, CaptureFailure> {
        let mut state = self.state.lock().unwrap();
        if state.epoch != Some(epoch) {
            return Err(CaptureFailure::Revoked);
        }
        if state.active.len() >= IN_FLIGHT {
            return Err(CaptureFailure::AtCapacity);
        }
        let id = CaptureId::new();
        let spool = Spool::new(id, route, method).map_err(|_| CaptureFailure::StagingFailed)?;
        let slot = Arc::new(Mutex::new(Some(spool)));
        state.active.insert(id.0, slot.clone());
        Ok(Capture {
            writer: self.clone(),
            epoch,
            id,
            slot,
        })
    }
}

pub(crate) struct Capture {
    writer: Arc<CaptureWriter>,
    epoch: Epoch,
    id: CaptureId,
    slot: Slot,
}

impl Capture {
    pub(crate) fn append(&mut self, record: Record) -> Result<(), CaptureFailure> {
        let mut slot = self.slot.lock().unwrap();
        self.check_epoch()?;
        let spool = slot.as_mut().ok_or(CaptureFailure::Discarded)?;
        if spool.append(&self.writer.root, self.id, record).is_err() {
            slot.take();
            return Err(CaptureFailure::StagingFailed);
        }
        Ok(())
    }

    pub(crate) fn finish(self) -> Result<CaptureId, CaptureFailure> {
        let mut slot = self.slot.lock().unwrap();
        self.check_epoch()?;
        let spool = slot.as_mut().ok_or(CaptureFailure::Discarded)?;
        let stage = spool
            .stage(&self.writer.root, self.id)
            .map_err(|_| CaptureFailure::StagingFailed)?;
        self.publish(stage)?;
        Ok(self.id)
    }

    fn publish(&self, stage: &Stage) -> Result<(), CaptureFailure> {
        let final_name = self.writer.root.join(format!("obs1-{}.jsonl", self.id));
        let state = self.writer.state.lock().unwrap();
        if state.epoch != Some(self.epoch) {
            return Err(CaptureFailure::Revoked);
        }
        // Install the complete file atomically, without overwriting an existing artifact.
        fs::hard_link(&stage.path, final_name).map_err(|_| CaptureFailure::PublicationFailed)
    }

    fn check_epoch(&self) -> Result<(), CaptureFailure> {
        if self.writer.state.lock().unwrap().epoch != Some(self.epoch) {
            return Err(CaptureFailure::Revoked);
        }
        Ok(())
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.slot.lock().unwrap().take();
        self.writer.state.lock().unwrap().active.remove(&self.id.0);
    }
}

#[derive(Serialize)]
#[serde(untagged)]
enum Line<'a> {
    Envelope {
        schema: &'static str,
        capture_id: &'a str,
        route: Route,
        method: HttpMethod,
    },
    Record {
        seq: usize,
        #[serde(flatten)]
        record: Record,
    },
}

struct Frame {
    data: [u8; 512],
    len: usize,
}

impl Frame {
    fn encode(line: Line<'_>) -> io::Result<Self> {
        let mut data = [0; 512];
        let mut out = Cursor::new(data.as_mut_slice());
        serde_json::to_writer(&mut out, &line)?;
        out.write_all(b"\n")?;
        let len = out.position() as usize;
        Ok(Self { data, len })
    }

    fn budget() -> Self {
        let mut data = [0; 512];
        data[..BUDGET.len()].copy_from_slice(BUDGET);
        Self {
            data,
            len: BUDGET.len(),
        }
    }

    fn bytes(&self) -> &[u8] {
        &self.data[..self.len]
    }
}

struct Spool {
    storage: Storage,
    bytes: usize,
    frames: usize,
    capped: bool,
}

enum Storage {
    Memory(Vec<u8>),
    Staged(Stage),
}

impl Spool {
    fn new(id: CaptureId, route: Route, method: HttpMethod) -> io::Result<Self> {
        let frame = Frame::encode(Line::Envelope {
            schema: "obs1.v1",
            capture_id: id.0.simple().encode_lower(&mut [0; 32]),
            route,
            method,
        })?;
        let mut memory = Vec::with_capacity(MEMORY_BYTES);
        memory.extend_from_slice(frame.bytes());
        Ok(Self {
            storage: Storage::Memory(memory),
            bytes: frame.len,
            frames: 1,
            capped: false,
        })
    }

    fn append(&mut self, root: &Path, id: CaptureId, record: Record) -> io::Result<()> {
        if self.capped {
            return Ok(());
        }
        let frame = Frame::encode(Line::Record {
            seq: self.frames,
            record,
        })?;
        // Reserve one complete omission frame. Never write a record prefix for truncation.
        let frame = if self.frames + 1 >= CAPTURE_FRAMES || self.bytes + frame.len + BUDGET.len() > CAPTURE_BYTES {
            self.capped = true;
            Frame::budget()
        } else {
            frame
        };
        match &mut self.storage {
            Storage::Memory(memory) if self.bytes + frame.len <= MEMORY_BYTES => {
                memory.extend_from_slice(frame.bytes());
            }
            _ => self.stage(root, id)?.file.write_all(frame.bytes())?,
        }
        self.bytes += frame.len;
        self.frames += 1;
        Ok(())
    }

    fn stage(&mut self, root: &Path, id: CaptureId) -> io::Result<&mut Stage> {
        if let Storage::Memory(memory) = &self.storage {
            let mut stage = Stage::new(root, id)?;
            stage.file.write_all(memory)?;
            self.storage = Storage::Staged(stage);
        }
        let Storage::Staged(stage) = &mut self.storage else {
            unreachable!();
        };
        Ok(stage)
    }
}

struct Stage {
    dir: PathBuf,
    path: PathBuf,
    file: File,
}

impl Stage {
    fn new(root: &Path, id: CaptureId) -> io::Result<Self> {
        let metadata = fs::symlink_metadata(root)?;
        // SAFETY: geteuid has no preconditions.
        if !metadata.is_dir() || metadata.uid() != unsafe { libc::geteuid() } || metadata.mode() & 0o022 != 0 {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let dir = root.join(format!(".obs1-stage-{id}"));
        DirBuilder::new().mode(0o700).create(&dir)?;
        let path = dir.join("records");
        match OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path) {
            Ok(file) => Ok(Self { dir, path, file }),
            Err(error) => {
                let _ = fs::remove_dir(dir);
                Err(error)
            }
        }
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
        let _ = fs::remove_dir(&self.dir);
    }
}

#[cfg(test)]
mod tests;
