//! Blocking OBS-1 writer. Only the capture owner may stage or publish files.

mod directory;
pub(crate) mod dispatcher;
mod object;
pub(crate) mod projection;
mod retention;

use std::fs::File;
use std::io::{self, Cursor, Write};
use std::os::unix::fs::MetadataExt;
use std::sync::{Arc, Mutex};

use serde::Serialize;
use uuid::Uuid;

use projection::{HttpMethod, Record, Route};

const CAPTURE_BYTES: usize = 1 << 20;
const CAPTURE_FRAMES: usize = 4096;
const IN_FLIGHT: usize = 32;
/// Room the writer keeps free under `CAPTURE_BYTES`; recovery accepts the same sizes.
const BUDGET: &[u8] = b"{\"kind\":\"omitted\",\"reason\":\"budget\"}\n";

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) struct Epoch(Uuid);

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

    fn bytes(&self) -> &[u8] {
        &self.data[..self.len]
    }
}

#[cfg(test)]
mod tests;
