use super::{Arc, Error, Frame, Index, Ordering, READER_BYTES, Reader, State, Stream, VecDeque, Writer, charge};

pub(super) struct Expansion {
    stored: usize,
    upload: Arc<Stream>,
}

impl Writer {
    /// Build a fresh request from an exclusive upload and a stored exchange in this store.
    /// Only during expansion must the target fit alongside both inputs.
    pub fn expand_from<T, E: From<Error>>(
        &mut self,
        upload: &Writer,
        request: &Writer,
        response: &Writer,
        expand: impl FnOnce(&mut Writer, &mut Reader, &mut Reader) -> Result<T, E>,
    ) -> Result<T, E> {
        for source in [upload, request, response] {
            if !Arc::ptr_eq(source.store(), self.store()) {
                return Err(Error::InvalidRecord.into());
            }
        }
        let records = |source: &Writer| {
            // Other readers can release slots on the stored exchange.
            Reader::new(source.stream.clone(), 0, false).map_err(|error| match error {
                Error::StorageExhausted => Error::StoreFull,
                other => other,
            })
        };
        let mut earlier = records(request)?;
        let mut answer = records(response)?;
        // These readers pin both sets of tables. Concurrent readers and their
        // temporary allocations do not belong to this expansion.
        let pinned = |source: &Writer| source.stream.state.lock().reclaimable_metadata() + READER_BYTES;
        let stored = pinned(request) + pinned(response);
        self.stream.state.lock().expansion = Some(Expansion {
            stored,
            upload: upload.stream.clone(),
        });
        let result = expand(self, &mut earlier, &mut answer);
        self.stream.state.lock().expansion = None;
        result
    }
}

#[derive(Debug)]
pub(super) enum ChargeError {
    Failed(Error),
    Pressure(usize),
}

impl From<Error> for ChargeError {
    fn from(error: Error) -> Self {
        Self::Failed(error)
    }
}

impl Stream {
    /// Retry only a store shortage. The attempt must drop its stream lock and any
    /// retention fence before eviction, then check liveness again on retry.
    pub(super) fn with_metadata<T>(&self, mut attempt: impl FnMut() -> Result<T, ChargeError>) -> Result<T, Error> {
        loop {
            match attempt() {
                Ok(value) => return Ok(value),
                Err(ChargeError::Failed(error)) => return Err(error),
                Err(ChargeError::Pressure(bytes)) => {
                    if self.is_invalidated() {
                        return Err(Error::Gone);
                    }
                    if !self.retention.make_room(self.id, bytes) {
                        return Err(self.metadata_shortage(bytes));
                    }
                }
            }
        }
    }

    fn metadata_shortage(&self, bytes: usize) -> Error {
        if let Some(inputs) = &self.state.lock().expansion {
            // Copying the upload releases its document before expansion finishes.
            let upload = inputs.upload.quota().metadata.load(Ordering::Acquire);
            let target = self.quota().metadata.load(Ordering::Acquire);
            let available = self.limits.total_metadata_bytes.saturating_sub(inputs.stored + upload);
            if target + bytes > available {
                return Error::StorageExhausted;
            }
        }
        Error::StoreFull
    }

    /// For charges made without a stream lock.
    pub(super) fn charge_metadata(&self, bytes: usize) -> Result<(), Error> {
        self.with_metadata(|| self.try_charge_metadata(bytes))
    }

    pub(super) fn try_charge_metadata(&self, bytes: usize) -> Result<(), ChargeError> {
        let exchange = &self.quota().metadata;
        charge(exchange, bytes, self.limits.max_metadata_bytes)?;
        if charge(&self.retention.metadata, bytes, self.limits.total_metadata_bytes).is_err() {
            exchange.fetch_sub(bytes, Ordering::AcqRel);
            return Err(ChargeError::Pressure(bytes));
        }
        Ok(())
    }

    /// Exchange metadata bytes not yet charged.
    pub(super) fn metadata_available(&self) -> usize {
        self.limits
            .max_metadata_bytes
            .saturating_sub(self.quota().metadata.load(Ordering::Acquire))
    }

    pub(super) fn release_metadata(&self, bytes: usize) {
        if bytes != 0 {
            self.quota().metadata.fetch_sub(bytes, Ordering::AcqRel);
            self.retention.metadata.fetch_sub(bytes, Ordering::AcqRel);
        }
    }
}

/// The fewest entries a metadata table grows by, so small tables do not reallocate per push.
pub(super) const MIN_GROWTH: usize = 4;

/// Leave a quarter spare where possible so pushes normally cost amortized O(1).
pub(super) fn table_capacity<T>(entries: &VecDeque<T>, needed: usize, budget: usize) -> Result<usize, ChargeError> {
    if needed <= entries.capacity() {
        return Ok(entries.capacity());
    }
    let maximum = budget / size_of::<T>();
    if needed > maximum {
        return Err(Error::StorageExhausted.into());
    }
    Ok(needed.saturating_add((needed / 4).max(MIN_GROWTH)).min(maximum))
}

/// Charge both tables together so spare frame entries cannot crowd out a required index entry.
pub(super) fn reserve_metadata(
    stream: &Stream,
    state: &mut State,
    frames: usize,
    records: usize,
) -> Result<(), ChargeError> {
    if frames <= state.frames.capacity() && records <= state.records.capacity() {
        return Ok(());
    }
    let before = Stream::tables(state);
    let budget = stream.metadata_available() + before;
    let min_frames = frames.max(state.frames.capacity());
    let min_records = records.max(state.records.capacity());
    let frame_budget = budget.saturating_sub(min_records * size_of::<Index>());
    let frame_cap = table_capacity(&state.frames, frames, frame_budget)?;
    let record_budget = budget.saturating_sub(frame_cap * size_of::<Frame>());
    let record_cap = table_capacity(&state.records, records, record_budget)?;
    let growth = |f, r| f * size_of::<Frame>() + r * size_of::<Index>() - before;
    let preferred = growth(frame_cap, record_cap);
    let required = growth(min_frames, min_records);
    let (frame_cap, record_cap, charged) = match stream.try_charge_metadata(preferred) {
        Ok(()) => (frame_cap, record_cap, preferred),
        Err(ChargeError::Pressure(_)) if preferred > required => {
            stream.try_charge_metadata(required)?;
            (min_frames, min_records, required)
        }
        Err(error) => return Err(error),
    };
    let reserved = state
        .frames
        .try_reserve_exact(frame_cap - state.frames.len())
        .and_then(|()| state.records.try_reserve_exact(record_cap - state.records.len()));
    // An allocation failure can still leave the first table larger.
    let retained = Stream::tables(state) - before;
    if retained > charged {
        // The capacity exists either way; the next charge sees the ceiling exceeded.
        stream
            .retention
            .metadata
            .fetch_add(retained - charged, Ordering::AcqRel);
        stream.quota().metadata.fetch_add(retained - charged, Ordering::AcqRel);
    } else {
        stream.release_metadata(charged - retained);
    }
    reserved.map_err(|_| Error::StorageExhausted.into())
}
