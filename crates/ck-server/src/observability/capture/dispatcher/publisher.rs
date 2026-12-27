//! The worker's side: publishing one exchange, and the latch for the first failure.
use super::super::retention::{Key, MAX_MEMBERS};
use super::*;

impl Shared {
    pub(super) fn latch(&self, operation: &'static str, error: &io::Error) {
        // Only the first failure is kept.
        let _ = self.failure.set((operation, error.kind(), error.raw_os_error()));
    }
    /// Logs the failure once. An error's own text can quote a stored record, so only its
    /// kind and OS code are written.
    pub(super) fn warn(&self) {
        if let Some(&(operation, kind, os_error)) = self.failure.get() {
            self.warned.call_once(|| {
                tracing::warn!(
                    operation,
                    ?kind,
                    os_error,
                    "request records are unavailable until restart"
                );
            });
        }
    }
    pub(super) fn fail(&self, operation: &'static str, error: &io::Error) {
        let active = {
            let mut gate = self.gate.lock().unwrap();
            // Revoke before exposing the failure to any thread that could log it.
            gate.epoch = None;
            self.latch(operation, error);
            std::mem::take(&mut gate.active)
        };
        revoke(active);
        self.warn();
    }
    pub(super) fn run(&self, rx: mpsc::Receiver<Job>) {
        while let Ok(job) = rx.recv() {
            if let Err(error) = self.publish(job) {
                self.fail("publish a request record", &error);
                self.drops.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
    fn publish(&self, job: Job) -> io::Result<()> {
        let key = {
            let gate = self.gate.lock().unwrap();
            if gate.epoch != Some(job.epoch) {
                return Ok(());
            }
            let key = Key {
                ordinal: gate
                    .committed
                    .back()
                    .map_or(0, |a| a.key.ordinal)
                    .checked_add(1)
                    .ok_or_else(fd::invalid)?,
                capture: Uuid::new_v4(),
                request: job.request,
            };
            if gate
                .committed
                .iter()
                .any(|a| a.key.request == key.request || a.key.capture == key.capture)
            {
                return Err(fd::invalid());
            }
            key
        };
        let owner = self.owner.lock().unwrap().clone().ok_or_else(fd::invalid)?;
        owner.verify()?;
        let name = key.name();
        Key::parse(&name)?;
        let mut out = fd::create(&owner.stage, &name)?;
        let complete = object::write(&mut out, key.capture, job.route, job.records.try_iter())?;
        if complete {
            out.sync_all()?;
        }
        drop(out);
        if !complete {
            owner.verify()?;
            fd::unlink(&owner.stage, &name)?;
            owner.stage.sync_all()?;
            self.drops.fetch_add(1, Ordering::Relaxed);
            return Ok(());
        }
        let file = owner.reopen_stage(key)?;
        let bytes = object::validate(&file, key.capture)?;
        #[cfg(test)]
        {
            let hook = self.staged.lock().unwrap().take();
            if let Some(hook) = hook {
                hook(job.request);
            }
        }
        owner.verify()?;
        let published = {
            let gate = self.gate.lock().unwrap();
            if gate.epoch == Some(job.epoch) {
                fd::publish(&owner.stage, &owner.committed, &name)?;
                true
            } else {
                false
            }
        };
        if !published {
            fd::unlink(&owner.stage, &name)?;
            owner.stage.sync_all()?;
            return Ok(());
        }
        owner.stage.sync_all()?;
        owner.committed.sync_all()?;
        owner.verify()?;
        self.index(
            &owner,
            Artifact {
                key,
                file: Arc::new(file),
                bytes,
            },
        )
    }
    fn index(&self, owner: &Owner, artifact: Artifact) -> io::Result<()> {
        let bytes = artifact.bytes;
        // Only this worker mutates membership. Keep the old descriptor index intact
        // during durable eviction; configuration can tighten the limit meanwhile.
        let mut evicted = 0;
        loop {
            let removed = {
                let mut gate = self.gate.lock().unwrap();
                let mut total = gate.bytes + bytes;
                let mut n = gate.committed.len() + 1;
                let mut count = 0;
                for a in &gate.committed {
                    if total <= gate.limit && n <= MAX_MEMBERS {
                        break;
                    }
                    total -= a.bytes;
                    n -= 1;
                    count += 1;
                }
                if count <= evicted {
                    for _ in 0..evicted {
                        let a = gate.committed.pop_front().unwrap();
                        gate.bytes -= a.bytes;
                    }
                    gate.committed.push_back(artifact);
                    gate.bytes += bytes;
                    return Ok(());
                }
                gate.committed.range(evicted..count).cloned().collect::<Vec<_>>()
            };
            for a in &removed {
                owner.remove(a)?;
            }
            owner.committed.sync_all()?;
            evicted += removed.len();
        }
    }
}
