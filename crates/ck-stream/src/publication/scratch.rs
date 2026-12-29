use super::{ChargeError, Error, FRAME_BYTES, Ordering, Stream, Writer, charge};
use std::sync::Arc;

// A Rust allocation is at most isize::MAX bytes. Use the high bit for the budget so
// the decoder's separate quota costs no extra word in every table and scratch lease.
const ISOLATED: usize = 1 << (usize::BITS - 1);

/// Owns a reservation for external metadata capacity, not payload storage.
/// Charge allocated capacity before growing a scanner vector and retain the permit until
/// that capacity is freed. Drop releases the charge; failed growth leaves it unchanged.
pub struct MetadataPermit {
    stream: Arc<Stream>,
    /// A continuation reads the stored generation but pays for its own decoding tables.
    source: Option<Arc<Stream>>,
    tagged_bytes: usize,
}

impl MetadataPermit {
    /// Owning stream generation, used to reject cross-stream codec bookkeeping.
    pub fn stream_id(&self) -> u64 {
        self.source.as_ref().unwrap_or(&self.stream).id
    }

    /// Validate retained metadata even when its source span is empty.
    /// Completion preserves reads; expiry and eviction invalidate them.
    pub fn check_live(&self) -> Result<(), Error> {
        if self.stream.is_invalidated() || self.source.as_ref().is_some_and(|s| s.is_invalidated()) {
            Err(Error::Gone)
        } else {
            Ok(())
        }
    }

    pub fn bytes(&self) -> usize {
        self.tagged_bytes & !ISOLATED
    }

    /// Resize the charge. Growth requires a live stream; shrinking is always allowed. A terminal
    /// does not refuse growth. Quota failure terminates a running
    /// stream with `StorageExhausted`; after the terminal it fails only this call.
    pub fn resize(&mut self, bytes: usize) -> Result<(), Error> {
        let current = self.bytes();
        if bytes <= current {
            self.release(current - bytes);
        } else if self.tagged_bytes & ISOLATED != 0 {
            self.check_live()?;
            charge(&self.stream.decoding, bytes - current, super::DECODER_METADATA_BYTES)?;
        } else {
            let extra = bytes - current;
            let result = self.stream.with_metadata(|| {
                let mut state = self.stream.state.lock();
                self.check_live()?;
                if bytes >= ISOLATED {
                    return Err(Error::StorageExhausted.into());
                }
                self.stream.try_charge_metadata(extra)?;
                state.external_metadata += extra;
                Ok(())
            });
            if matches!(result, Err(Error::StoreFull | Error::StorageExhausted)) {
                self.stream.exhausted();
            }
            result?;
        }
        self.tagged_bytes = (self.tagged_bytes & ISOLATED) | bytes;
        Ok(())
    }

    fn release(&self, bytes: usize) {
        if self.tagged_bytes & ISOLATED != 0 {
            self.stream.decoding.fetch_sub(bytes, Ordering::AcqRel);
        } else {
            self.stream.state.lock().external_metadata -= bytes;
            self.stream.release_metadata(bytes);
        }
    }
}

impl Drop for MetadataPermit {
    fn drop(&mut self) {
        self.release(self.bytes());
    }
}

impl Writer {
    /// Decode this stream for a new request. Leases and positions still belong to the stored
    /// generation. Only the temporary decoding tables draw on the new exchange's budget.
    pub fn decoder_for(&self, target: &Writer) -> Result<Writer, Error> {
        if !Arc::ptr_eq(self.store(), target.store()) {
            return Err(Error::InvalidRecord);
        }
        let mut decoder = self.allocator();
        decoder.metadata_owner = Some(target.stream.clone());
        Ok(decoder)
    }

    /// Whether this writer decodes another exchange's stream (`decoder_for`).
    pub fn decodes_stored(&self) -> bool {
        self.metadata_owner.is_some()
    }

    /// Reserve external bookkeeping against the same quota as frame tables, indexes and readers.
    /// The permit owns its charge independently of this writer; zero bytes is valid.
    pub fn reserve_metadata(&mut self, bytes: usize) -> Result<MetadataPermit, Error> {
        {
            let state = self.stream.state.lock();
            if self.stream.invalidated.load(Ordering::Acquire) {
                return Err(Error::Gone);
            }
            if state.terminal.is_some() && self.producer {
                return Err(Error::Closed);
            }
        }
        let mut permit = MetadataPermit {
            stream: self.metadata_owner.as_ref().unwrap_or(&self.stream).clone(),
            source: self.metadata_owner.as_ref().map(|_| self.stream.clone()),
            tagged_bytes: if self.isolated { ISOLATED } else { 0 },
        };
        permit.resize(bytes)?;
        Ok(permit)
    }

    /// Reserve unpublished source bytes without borrowing the writer for the lease lifetime.
    /// Scratch shares the exchange's frame and metadata quotas but has no canonical positions,
    /// records, sequence numbers or committed end. A lease shorter than a frame packs into the
    /// stream's open scratch frame; a frame is charged once and returns to the pool when the
    /// last lease in it drops. Longer leases take whole frames of their own.
    /// Zero length is invalid; `max_event_bytes` applies to canonical records, not scratch.
    /// Pool/quota failures roll back frames and terminate a running stream with
    /// `StorageExhausted`; after the terminal they fail only this call.
    pub fn begin_scratch(&mut self, len: usize) -> Result<ScratchReservation, Error> {
        let result = self.stream.with_metadata(|| self.reserve_scratch(len));
        if matches!(result, Err(Error::StoreFull | Error::StorageExhausted | Error::Io(_))) {
            self.stream.exhausted();
        }
        result
    }

    fn reserve_scratch(&self, len: usize) -> Result<ScratchReservation, ChargeError> {
        if len == 0 {
            return Err(Error::InvalidRecord.into());
        }
        let mut state = self.stream.state.lock();
        if self.stream.invalidated.load(Ordering::Acquire) {
            return Err(Error::Gone.into());
        }
        if state.terminal.is_some() && self.producer {
            return Err(Error::Closed.into());
        }
        let shared = state
            .scratch_open
            .filter(|&(_, used)| len < FRAME_BYTES && len <= FRAME_BYTES - used);
        let count = if shared.is_some() { 0 } else { len.div_ceil(FRAME_BYTES) };
        if let Some((frame, used)) = shared {
            // The locked owner prefaults the pages this lease reaches; eviction cannot help,
            // as it punches nothing.
            self.inner.pool.prefault(frame, used + len).map_err(Error::Io)?;
        }
        let (mut frames, bytes) = self.scratch_quota(count)?;
        if let Some((frame, used)) = shared {
            // The leases already in this frame release it only under this lock, and the
            // release that frees it clears `scratch_open`, so it is still allocated. Each
            // lease spans at least one byte, so its references never saturate.
            self.inner.pool.retain(frame);
            frames.push(frame);
            state.scratch_open = Some((frame, used + len));
        }
        state.external_metadata += bytes;
        state.scratch_frames += count;
        drop(state);
        let mut lease = ScratchLease {
            metadata: MetadataPermit {
                stream: self.stream.clone(),
                source: None,
                tagged_bytes: bytes,
            },
            frames,
            // The quota check bounded `count` by `max_frames`.
            pending: count as u32,
            base: shared.map_or(0, |(_, used)| used as u32),
            len,
        };
        for taken in 0..count {
            // Cache eviction may lock stream state. The quota is reserved, but no lock is held.
            let needed = (len - taken * FRAME_BYTES).min(FRAME_BYTES);
            let frame = self.inner.allocate(self.id(), count - taken, needed)?;
            // The charge moves from the reservation to the held frame.
            lease.pending -= 1;
            lease.frames.push(frame);
            let mut state = self.stream.state.lock();
            if self.stream.invalidated.load(Ordering::Acquire) {
                return Err(Error::Gone.into());
            }
            if state.terminal.is_some() && self.producer {
                return Err(Error::Closed.into());
            }
            if len < FRAME_BYTES {
                // The previous open frame stays allocated while its own leases hold it.
                state.scratch_open = Some((frame, len));
            }
        }
        Ok(ScratchReservation { lease, written: 0 })
    }

    /// Charge `count` more frames and one lease's bookkeeping to the exchange quotas, and
    /// allocate the lease's frame list. On failure nothing stays charged.
    fn scratch_quota(&self, count: usize) -> Result<(Vec<u32>, usize), ChargeError> {
        self.stream.charge_frames(count)?;
        let charged = self.lease_bookkeeping(count);
        if charged.is_err() {
            self.stream.release_frames(count);
        }
        charged
    }

    fn lease_bookkeeping(&self, count: usize) -> Result<(Vec<u32>, usize), ChargeError> {
        let available = self.stream.metadata_available();
        let overhead = std::mem::size_of::<ScratchReservation>();
        // A shared lease takes no new frame but still lists the one it packs into.
        let listed = count.max(1);
        let bytes = listed
            .checked_mul(std::mem::size_of::<u32>())
            .and_then(|bytes| bytes.checked_add(overhead))
            .ok_or(Error::StorageExhausted)?;
        if bytes > available {
            return Err(Error::StorageExhausted.into());
        }
        let mut frames = Vec::new();
        frames.try_reserve_exact(listed).map_err(|_| Error::StorageExhausted)?;
        let bytes = frames.capacity() * std::mem::size_of::<u32>() + overhead;
        self.stream.try_charge_metadata(bytes)?;
        Ok((frames, bytes))
    }
}

/// Exclusive, unpublished scratch storage. Dropping an incomplete reservation releases its frames.
/// Writes go directly into the pool; no payload is retained on the heap.
pub struct ScratchReservation {
    lease: ScratchLease,
    written: usize,
}

impl ScratchReservation {
    /// Borrow only initialized bytes, clipped to their frame boundary.
    /// The borrow excludes appends until it ends; unwritten capacity is never readable.
    pub fn chunk(&self, offset: usize) -> Result<&[u8], Error> {
        let stream = &self.lease.metadata.stream;
        if stream.invalidated.load(Ordering::Acquire) {
            return Err(Error::Gone);
        }
        if offset >= self.written {
            return Err(Error::InvalidPosition);
        }
        let (frame, frame_offset, len) = self.lease.locate(offset, self.written);
        // SAFETY: the reservation owns these initialized bytes. Rust excludes write's
        // mutable borrow while this slice is live, and the reservation pins the mapping.
        Ok(unsafe { stream.pool.slice(frame, frame_offset, len) })
    }

    /// Append bytes within the declared length. Overrun leaves the reservation unchanged.
    pub fn write(&mut self, mut bytes: &[u8]) -> Result<(), Error> {
        let stream = &self.lease.metadata.stream;
        let _state = stream.state.lock();
        if stream.invalidated.load(Ordering::Acquire) {
            return Err(Error::Gone);
        }
        if bytes.len() > self.lease.len - self.written {
            return Err(Error::InvalidPosition);
        }
        while !bytes.is_empty() {
            let (frame, offset, len) = self.lease.locate(self.written, self.written + bytes.len());
            // SAFETY: this reservation exclusively owns its span of these frames, which no other
            // lease overlaps; mutable access excludes prefix borrows, and writes only extend
            // the initialized prefix.
            unsafe { stream.pool.write(frame, offset, &bytes[..len]) };
            self.written += len;
            bytes = &bytes[len..];
        }
        Ok(())
    }

    /// Freeze exactly the initialized bytes without publishing a canonical record or copying payload.
    /// An incomplete reservation returns `IncompleteRecord` and releases its frames.
    pub fn complete(self) -> Result<ScratchLease, Error> {
        {
            let stream = &self.lease.metadata.stream;
            let _state = stream.state.lock();
            if stream.invalidated.load(Ordering::Acquire) {
                return Err(Error::Gone);
            }
            if self.written != self.lease.len {
                return Err(Error::IncompleteRecord);
            }
        }
        Ok(self.lease)
    }
}

/// Immutable source bytes addressed by lease-local byte offsets, never canonical `Position`.
/// The lease pins its frames and mapping through writer/store drop and invalidation.
/// Invalidation rejects new borrows with `Gone`; existing borrows remain valid until they end.
/// Leases may share a frame, but each reads and writes only its own span.
pub struct ScratchLease {
    metadata: MetadataPermit,
    frames: Vec<u32>,
    /// Frames charged to the stream but not yet allocated, at most `max_frames`.
    pending: u32,
    /// Offset of byte 0 in the first frame, below `FRAME_BYTES`: nonzero only for a lease
    /// packed into a shared one. Both fit in the word one count took before, so the lease
    /// size, which the metadata quota charges, is unchanged.
    base: u32,
    len: usize,
}

impl ScratchLease {
    /// Owning stream generation; scratch offsets belong only to this lease.
    pub fn stream_id(&self) -> u64 {
        self.metadata.stream_id()
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The frame, in-frame offset and length of lease bytes `offset..end`, clipped to the
    /// frame boundary. A packed lease lies within one frame, so `base + len <= FRAME_BYTES`.
    fn locate(&self, offset: usize, end: usize) -> (u32, usize, usize) {
        let at = self.base as usize + offset;
        let frame_offset = at % FRAME_BYTES;
        let len = (end - offset).min(FRAME_BYTES - frame_offset);
        (self.frames[at / FRAME_BYTES], frame_offset, len)
    }

    /// Borrow from `offset` up to the frame boundary or lease end. The borrow pins this lease.
    /// An offset at or beyond the exclusive end returns `InvalidPosition`.
    pub fn chunk(&self, offset: usize) -> Result<&[u8], Error> {
        let stream = &self.metadata.stream;
        if stream.invalidated.load(Ordering::Acquire) {
            return Err(Error::Gone);
        }
        if offset >= self.len {
            return Err(Error::InvalidPosition);
        }
        let (frame, frame_offset, len) = self.locate(offset, self.len);
        // SAFETY: complete consumed the only writer after initializing the entire span.
        // This lease references every frame it spans until drop and retains the pool mapping.
        Ok(unsafe { stream.pool.slice(frame, frame_offset, len) })
    }
}

impl Drop for ScratchLease {
    fn drop(&mut self) {
        let stream = &self.metadata.stream;
        let mut state = stream.state.lock();
        for frame in self.frames.drain(..) {
            // A shared frame is charged once, until its last lease releases it.
            if stream.pool.release(frame) {
                state.scratch_frames -= 1;
                stream.release_frames(1);
                if state.scratch_open.is_some_and(|(open, _)| open == frame) {
                    state.scratch_open = None;
                }
            }
        }
        state.scratch_frames -= self.pending as usize;
        stream.release_frames(self.pending as usize);
    }
}
