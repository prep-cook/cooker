//! Shared mmap stream bytes, position-based publication, reader leases and retention.
//! No workspace dependencies; no HTTP, credentials, provider dispatch or durable state.
//! Codecs own record syntax. This crate publishes only fully written reservations.

mod cache;
mod limits;
mod pool;
mod position;
mod publication;

pub use cache::{Clock, ManualClock, MonotonicClock, Store};
pub use limits::{Config, Limits, MAX_POOL_BYTES, MAX_STREAM_FRAMES};
pub use position::{Position, Record};
pub use publication::{Lease, MetadataPermit, Read, Reader, Reservation, ScratchLease, ScratchReservation, Writer};

/// Logical frame size (Settled 81): four pages on 4 KiB-page hosts, one on 16 KiB-page hosts.
// ponytail: on 64 KiB-page hosts a frame is sub-page; the pool maps, backs and punches by
// the host page, so decay reclaims only whole pages of free frames. Upgrade path: size
// frames from the host page at startup if those hosts matter.
pub const FRAME_BYTES: usize = 16_384;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Terminal {
    Done,
    /// The client cancelled the exchange explicitly.
    Cancelled,
    /// The client of a live session or Responses WebSocket turn disconnected (Settled 55, 56).
    ClientDisconnected,
    Shutdown,
    UpstreamError,
    StorageExhausted,
    Gone,
    /// The writer was dropped without a terminal, e.g. its producer task aborted or panicked.
    ProducerLost,
}

#[derive(Debug)]
pub enum Error {
    Gone,
    /// No slot, frame or metadata space remains in the shared store after eviction.
    StoreFull,
    StorageExhausted,
    InvalidPosition,
    InvalidRecord,
    IncompleteRecord,
    Closed,
    Io(std::io::Error),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Gone => f.write_str("stream.gone"),
            Self::StoreFull | Self::StorageExhausted => f.write_str("stream.storage_exhausted"),
            Self::InvalidPosition => f.write_str("invalid stream position"),
            Self::InvalidRecord => f.write_str("invalid record length or alignment"),
            Self::IncompleteRecord => f.write_str("record reservation is not completely written"),
            Self::Closed => f.write_str("stream is terminal"),
            Self::Io(error) => write!(f, "stream storage I/O error: {error}"),
        }
    }
}
impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}
