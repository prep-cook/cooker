use std::{
    ops::Range,
    sync::{Arc, atomic::Ordering},
    task::Poll,
};

use super::{READER_BYTES, Stream, Writer};
use crate::{Error, FRAME_BYTES, Position, Record, Terminal};

pub enum Read {
    Record(Lease),
    Terminal(Terminal),
}

/// Independent complete-record cursor. A terminal is delivered once, followed by EOF.
pub struct Reader {
    stream: Arc<Stream>,
    next: u64,
    terminal_seen: bool,
    /// A client egress reader: waiting in `next` at the published end is demand
    /// (`Writer::demand`). Runtime readers, such as usage readers, wait without it.
    egress: bool,
    isolated: bool,
}

impl Reader {
    pub(crate) fn new(stream: Arc<Stream>, after: u64, egress: bool) -> Result<Self, Error> {
        let result = stream.with_metadata(|| {
            stream.retention.reading(&stream, |state| {
                if stream.invalidated.load(Ordering::Acquire) || after < state.base_sequence {
                    return (Err(Error::Gone.into()), false);
                }
                if after > state.next_sequence {
                    return (Err(Error::InvalidPosition.into()), false);
                }
                if let Err(error) = stream.try_charge_metadata(READER_BYTES) {
                    return (Err(error), false);
                }
                let idle = state.idle();
                if idle {
                    stream.idle.store(false, Ordering::Release);
                }
                state.readers += 1;
                (Ok(idle), true)
            })
        });
        if matches!(result, Err(Error::StoreFull | Error::StorageExhausted)) {
            stream.exhausted();
        }
        if result? {
            stream.retention.refresh(&stream);
        }
        Ok(Self {
            stream,
            next: after,
            terminal_seen: false,
            egress,
            isolated: false,
        })
    }

    /// Read one record at a time with a dedicated metadata budget. A full pool must not prevent
    /// final accounting. The reader's frame lists and the returned handle's decoding tables share
    /// a separate 8 MiB per stream. Payload storage stays in the pool.
    pub fn isolated_decoder(&mut self, owner: &Writer) -> Writer {
        self.isolated = true;
        let mut decoder = owner.allocator();
        decoder.isolated = true;
        decoder
    }

    pub fn try_next(&mut self) -> Poll<Option<Read>> {
        match self.try_next_checked() {
            Ok(read) => read,
            Err(Error::Gone) => self.terminal(Terminal::Gone),
            Err(_) => self.terminal(Terminal::StorageExhausted),
        }
    }

    /// A stored record can be present but too costly to pin. Let a decoder distinguish
    /// that temporary shortage from a terminal the producer wrote.
    pub fn try_next_checked(&mut self) -> Result<Poll<Option<Read>>, Error> {
        if self.terminal_seen {
            return Ok(Poll::Ready(None));
        }
        let stream = &self.stream;
        // Decide under the lock; build the lease after it, so the critical section moves
        // only a record and its frames.
        let step = stream.with_metadata(|| {
            stream.retention.reading(stream, |state| {
                if stream.invalidated.load(Ordering::Acquire) || self.next < state.base_sequence {
                    return (Ok(Step::Terminal(Terminal::Gone)), false);
                }
                // The index holds published records only.
                let index = state.records.partition_point(|run| run.next_sequence <= self.next);
                if let Some(record) = state
                    .records
                    .get(index)
                    .and_then(|run| run.record(stream.id, self.next))
                {
                    return match stream.pin(state, record, self.isolated) {
                        Ok(pinned) => (Ok(Step::Record(record, pinned)), true),
                        Err(error) => (Err(error), false),
                    };
                }
                match state.terminal {
                    Some(terminal) => (Ok(Step::Terminal(terminal)), false),
                    None => (Ok(Step::Pending), true),
                }
            })
        })?;
        Ok(match step {
            Step::Record(record, pinned) => {
                self.next += 1;
                Poll::Ready(Some(Read::Record(Lease {
                    stream: stream.clone(),
                    record,
                    pinned,
                })))
            }
            Step::Terminal(terminal) => self.terminal(terminal),
            Step::Pending => Poll::Pending,
        })
    }

    fn terminal(&mut self, terminal: Terminal) -> Poll<Option<Read>> {
        if terminal == Terminal::StorageExhausted {
            self.stream.finish(terminal);
        }
        self.terminal_seen = true;
        Poll::Ready(Some(Read::Terminal(terminal)))
    }

    pub async fn next(&mut self) -> Option<Read> {
        // A record already published costs no wakeup registration.
        if let Poll::Ready(value) = self.try_next() {
            return value;
        }
        loop {
            let stream = self.stream.clone();
            let notified = stream.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let _waiting = stream.notify.waiting();
            if let Poll::Ready(value) = self.try_next() {
                return value;
            }
            let _demand = self.egress.then(|| stream.egress_wait());
            notified.await;
            if let Poll::Ready(value) = self.try_next() {
                return value;
            }
        }
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        let idle = self.stream.retention.reading(&self.stream, |state| {
            state.readers -= 1;
            self.stream.release_metadata(READER_BYTES);
            let idle = state.idle();
            if idle {
                self.stream.idle.store(true, Ordering::Release);
            }
            (idle, true)
        });
        if idle {
            self.stream.retention.refresh(&self.stream);
        }
    }
}

/// What one locked read step found.
enum Step {
    Record(Record, Pinned),
    Terminal(Terminal),
    Pending,
}

/// Pool frames a lease references, in record order.
pub(super) enum Pinned {
    /// Consecutive pool frames from `first` to `last`, rising or falling, as a writer usually
    /// takes them: no list to allocate, charge or free under the lock.
    Run {
        first: u32,
        last: u32,
    },
    Many(Box<[u32]>, bool),
}

impl Pinned {
    fn len(&self) -> usize {
        match self {
            Self::Run { first, last } => first.abs_diff(*last) as usize + 1,
            Self::Many(frames, _) => frames.len(),
        }
    }

    /// The pool frame holding the record's `index`th frame; `index` is below `len`.
    fn get(&self, index: usize) -> u32 {
        match self {
            Self::Run { first, last } if last >= first => first + index as u32,
            Self::Run { first, .. } => first - index as u32,
            Self::Many(frames, _) => frames[index],
        }
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = u32> + '_ {
        (0..self.len()).map(|index| self.get(index))
    }
}

/// Pins immutable published frames, including after invalidation. New access then returns Gone.
pub struct Lease {
    stream: Arc<Stream>,
    record: Record,
    pinned: Pinned,
}

impl Lease {
    pub fn record(&self) -> Record {
        self.record
    }

    /// The length of an end-exclusive byte span of this record, which may be empty anywhere
    /// through the record's end. `InvalidPosition` for a foreign or non-canonical position, a
    /// reversed range or one outside the record; `Gone` after invalidation.
    pub fn span_len(&self, range: Range<Position>) -> Result<u64, Error> {
        let id = self.stream.id;
        let start = range.start.byte(id)?;
        let end = range.end.byte(id)?;
        if start > end || start < self.record.start.byte(id)? || end > self.record.end.byte(id)? {
            return Err(Error::InvalidPosition);
        }
        if self.stream.invalidated.load(Ordering::Acquire) {
            return Err(Error::Gone);
        }
        Ok(end - start)
    }

    /// Borrow one frame span at a checked position. The borrow cannot outlive this lease.
    pub fn chunk(&self, position: Position) -> Result<&[u8], Error> {
        let byte = position.byte(self.stream.id)?;
        let begin = self.record.start.byte(self.stream.id)?;
        let end = self.record.end.byte(self.stream.id)?;
        if byte < begin || byte >= end {
            return Err(Error::InvalidPosition);
        }
        if self.stream.invalidated.load(Ordering::Acquire) {
            return Err(Error::Gone);
        }
        let frame = self.pinned.get((position.frame - self.record.start.frame) as usize);
        let len = (end - byte).min((FRAME_BYTES - position.offset as usize) as u64) as usize;
        // SAFETY: this lease pins all record frames until Drop. Publication made this span
        // immutable before lease registration; the pool Arc outlives the returned borrow.
        Ok(unsafe { self.stream.pool.slice(frame, position.offset as usize, len) })
    }

    pub fn visit(&self, mut visitor: impl FnMut(&[u8])) -> Result<(), Error> {
        // The lease's record and frames were validated when it was pinned, so walk them
        // directly; invalidation still ends the walk before each chunk, as `chunk` would.
        let mut offset = self.record.start.offset as usize;
        let mut remaining = self.record.len() as usize;
        for frame in self.pinned.iter() {
            if self.stream.invalidated.load(Ordering::Acquire) {
                return Err(Error::Gone);
            }
            let len = remaining.min(FRAME_BYTES - offset);
            // SAFETY: as in `chunk`; the span lies within this pinned frame and the record.
            visitor(unsafe { self.stream.pool.slice(frame, offset, len) });
            remaining -= len;
            offset = 0;
        }
        Ok(())
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        // Releasing a reference only raises the stream's reclaimable count, so eviction's
        // counted gain stays valid without the state lock or the retention fence.
        for frame in self.pinned.iter() {
            if self.stream.pool.release(frame) {
                // The stream had detached this frame; its last lease freed it.
                self.stream.detached.fetch_sub(1, Ordering::AcqRel);
                self.stream.release_frames(1);
            }
        }
        // Runs, the common case, own no list and take no lock.
        if let Pinned::Many(frames, isolated) = &mut self.pinned {
            let bytes = std::mem::size_of_val::<[u32]>(frames);
            drop(std::mem::take(frames));
            if *isolated {
                self.stream.decoding.fetch_sub(bytes, Ordering::AcqRel);
            } else {
                self.stream.state.lock().external_metadata -= bytes;
                self.stream.release_metadata(bytes);
            }
        }
    }
}
