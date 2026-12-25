//! Exchange-sized bounded handoff. Only the owned worker touches staging files.
use super::{
    directory as fd,
    projection::*,
    retention::{Artifact, Key, MAX_MEMBERS, Owner},
    *,
};
use std::collections::VecDeque;
use std::os::unix::fs::FileExt;
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    mpsc,
};
use std::thread::JoinHandle;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

#[derive(Clone, Copy)]
pub(crate) struct Snapshot(Epoch, Uuid);
impl Snapshot {
    pub(crate) fn insert(rt: &crate::Runtime, id: &str, request: &mut axum::extract::Request) {
        if let Some(epoch) = rt.observation.get().and_then(|owner| owner.snapshot())
            && let Ok(id) = Uuid::parse_str(id)
        {
            request.extensions_mut().insert(Self(epoch, id));
        }
    }
}
pub(crate) struct Dispatcher {
    shared: Arc<Shared>,
    tx: Mutex<Option<mpsc::SyncSender<Job>>>,
    worker: Mutex<Option<JoinHandle<()>>>,
    slots: Arc<Semaphore>,
    commercial: bool,
    /// Whether this server has an observation directory: without one no record is kept.
    pub(crate) kept: bool,
    #[cfg(test)]
    joining: Mutex<Option<mpsc::Sender<()>>>,
}
#[cfg(test)]
type StagedHook = Box<dyn FnOnce(Uuid) + Send>;
struct Shared {
    owner: Mutex<Option<Arc<Owner>>>,
    gate: Mutex<Gate>,
    unavailable: AtomicBool,
    #[cfg(test)]
    staged: Mutex<Option<StagedHook>>,
    drops: AtomicU64,
}
#[derive(Default)]
struct Gate {
    epoch: Option<Epoch>,
    stopped: bool,
    committed: VecDeque<Artifact>,
    active: Vec<std::sync::Weak<Exchange>>,
    bytes: usize,
    limit: usize,
}
struct Job {
    route: Route,
    epoch: Epoch,
    request: Uuid,
    records: mpsc::Receiver<Record>,
    _permit: OwnedSemaphorePermit,
}
pub(crate) struct Exchange {
    route: Route,
    pub(crate) ended: tokio_util::sync::CancellationToken,
    owner: Arc<Dispatcher>,
    job: Mutex<Option<Job>>,
    records: std::sync::RwLock<Option<mpsc::SyncSender<Record>>>,
    completed: std::sync::atomic::AtomicU32,
    lost: AtomicBool,
    dispatched: std::sync::atomic::AtomicU32,
}
impl Dispatcher {
    pub(crate) fn new(cfg: &ck_config::Config) -> Arc<Self> {
        Self::with_owner(Owner::open(), cfg)
    }
    /// Retention under a private directory holding `observations`, for tests that need no /data.
    #[cfg(test)]
    pub(crate) fn fixture(root: &std::path::Path, cfg: &ck_config::Config) -> Arc<Self> {
        Self::with_owner(Owner::fixture(root), cfg)
    }
    pub(super) fn with_owner(owner: io::Result<Owner>, cfg: &ck_config::Config) -> Arc<Self> {
        let limit = retention_limit(cfg);
        // A server without a usable directory keeps no record; any other error is a failure.
        let kept = !matches!(&owner, Err(e) if matches!(
            e.kind(),
            io::ErrorKind::NotFound
                | io::ErrorKind::NotADirectory
                | io::ErrorKind::PermissionDenied
                | io::ErrorKind::InvalidData
        ));
        let owner = owner.ok().map(Arc::new);
        let recovered = owner.as_ref().ok_or_else(fd::invalid).and_then(|o| o.recover(limit));
        let unavailable = recovered.is_err();
        let committed = recovered.unwrap_or_default();
        let bytes = committed.iter().map(|a| a.bytes).sum();
        let shared = Arc::new(Shared {
            owner: Mutex::new(owner),
            unavailable: AtomicBool::new(unavailable),
            #[cfg(test)]
            staged: Default::default(),
            gate: Mutex::new(Gate {
                committed,
                bytes,
                limit,
                ..Default::default()
            }),
            drops: AtomicU64::default(),
        });
        let (tx, rx) = mpsc::sync_channel(8);
        let owned = shared.clone();
        let worker = std::thread::Builder::new()
            .name("obs1-publisher".into())
            .spawn(move || {
                while let Ok(job) = rx.recv() {
                    if owned.publish(job).is_err() {
                        owned.fail();
                        owned.drops.fetch_add(1, Ordering::Relaxed);
                    }
                }
            })
            .ok();
        if worker.is_none() {
            shared.fail();
        }
        let this = Arc::new(Self {
            shared,
            kept,
            tx: Mutex::new(Some(tx)),
            worker: Mutex::new(worker),
            slots: Arc::new(Semaphore::new(IN_FLIGHT)),
            #[cfg(test)]
            joining: Default::default(),
            commercial: cfg.document["server"]["commercial-mode"].as_bool() == Some(true),
        });
        this.configure(cfg);
        this
    }
    pub(crate) fn enabled(&self, cfg: &ck_config::Config) -> bool {
        !self.commercial && cfg.document["observability"]["logs"]["request-log"].as_bool() == Some(true)
    }
    pub(crate) fn configure(&self, cfg: &ck_config::Config) {
        let mut gate = self.shared.gate.lock().unwrap();
        gate.limit = retention_limit(cfg);
        if !gate.stopped && !self.shared.unavailable.load(Ordering::Acquire) && self.enabled(cfg) {
            gate.epoch.get_or_insert_with(|| Epoch(Uuid::new_v4()));
        } else {
            gate.epoch = None;
            let active = std::mem::take(&mut gate.active);
            drop(gate);
            revoke(active);
        }
    }
    pub(crate) fn snapshot(&self) -> Option<Epoch> {
        self.shared.gate.try_lock().ok()?.epoch
    }
    pub(crate) fn admit(self: &Arc<Self>, snapshot: Snapshot) -> Option<Arc<Exchange>> {
        self.admit_route(snapshot, Route::ChatCompletions)
    }
    pub(crate) fn admit_count(
        self: &Arc<Self>,
        snapshot: Snapshot,
        attempt: std::num::NonZeroU32,
        sent: Fact,
        rejection: Rejection,
    ) -> Option<Arc<Exchange>> {
        let exchange = self.admit_route(snapshot, Route::CountTokens)?;
        exchange.record(Record {
            view: View::UpstreamRequest { attempt },
            fact: sent,
        });
        exchange.record(Record {
            view: View::UpstreamResponse { attempt },
            fact: Fact::CountNeutral { rejection },
        });
        exchange.dispatched.store(1, Ordering::Relaxed);
        exchange.completed.store(1, Ordering::Release);
        Some(exchange)
    }
    pub(crate) fn admit_native(
        self: &Arc<Self>,
        snapshot: Snapshot,
        _: ck_provider::codec::AcceptedNativeStream,
    ) -> Option<Arc<Exchange>> {
        self.admit_route(snapshot, Route::Responses)
    }
    fn admit_route(self: &Arc<Self>, Snapshot(epoch, request): Snapshot, route: Route) -> Option<Arc<Exchange>> {
        if self.snapshot() != Some(epoch) {
            return None;
        }
        let permit = self
            .slots
            .clone()
            .try_acquire_owned()
            .map_err(|_| self.shared.drops.fetch_add(1, Ordering::Relaxed))
            .ok()?;
        let (tx, records) = mpsc::sync_channel(CAPTURE_FRAMES - 1);
        let exchange = Arc::new(Exchange {
            route,
            ended: Default::default(),
            records: std::sync::RwLock::new(Some(tx)),
            completed: Default::default(),
            owner: self.clone(),
            job: Mutex::new(Some(Job {
                route,
                request,
                epoch,
                records,
                _permit: permit,
            })),
            lost: AtomicBool::new(false),
            dispatched: Default::default(),
        });
        let mut gate = self.shared.gate.try_lock().ok()?;
        if gate.epoch != Some(epoch) {
            return None;
        }
        gate.active
            .retain(|w| w.upgrade().is_some_and(|e| !e.ended.is_cancelled()));
        gate.active.push(Arc::downgrade(&exchange));
        Some(exchange)
    }
    pub(crate) fn read(&self, request: &str) -> io::Result<Option<(String, Vec<u8>)>> {
        if self.shared.unavailable.load(Ordering::Acquire) {
            return Err(fd::invalid());
        }
        let owner = self.shared.owner.lock().unwrap().clone().ok_or_else(fd::invalid)?;
        if let Err(e) = owner.verify() {
            self.shared.fail();
            return Err(e);
        }
        let admitted = {
            let gate = self.shared.gate.lock().unwrap();
            if gate.stopped || self.shared.unavailable.load(Ordering::Acquire) {
                return Err(fd::invalid());
            }
            gate.committed
                .iter()
                .rev()
                .find(|a| {
                    a.key.request.to_string() == request
                        || (request.len() == 8 && a.key.request.simple().to_string().ends_with(request))
                })
                .map(|a| (a.key.export(), a.file.clone(), a.bytes))
        };
        let Some((name, file, bytes)) = admitted else {
            return Ok(None);
        };
        let mut data = vec![0; bytes];
        file.read_exact_at(&mut data, 0)?;
        Ok(Some((name, data)))
    }
    pub(crate) fn stop(&self) {
        let active = {
            let mut gate = self.shared.gate.lock().unwrap();
            gate.stopped = true;
            gate.epoch = None;
            std::mem::take(&mut gate.active)
        };
        revoke(active);
        self.tx.lock().unwrap().take();
    }
    pub(crate) fn join(&self) {
        self.stop();
        let mut worker = self.worker.lock().unwrap();
        if let Some(worker) = worker.take() {
            #[cfg(test)]
            if let Some(joining) = self.joining.lock().unwrap().take() {
                joining.send(()).unwrap();
            }
            let _ = worker.join();
        }
        self.shared.owner.lock().unwrap().take();
    }
}
fn revoke(active: Vec<std::sync::Weak<Exchange>>) {
    for exchange in active.into_iter().filter_map(|weak| weak.upgrade()) {
        exchange.discard();
        exchange.records.write().unwrap().take();
        exchange.job.lock().unwrap().take();
    }
}
impl Drop for Exchange {
    fn drop(&mut self) {
        self.ended.cancel();
    }
}
impl Drop for Dispatcher {
    fn drop(&mut self) {
        self.join();
    }
}
impl Exchange {
    pub(crate) fn discard(&self) {
        self.ended.cancel();
        if !self.lost.swap(true, Ordering::Relaxed) {
            self.owner.shared.drops.fetch_add(1, Ordering::Relaxed);
        }
        if let Ok(mut tx) = self.records.try_write() {
            tx.take();
            if let Ok(mut job) = self.job.try_lock() {
                job.take();
            }
        }
    }
    pub(crate) fn record(&self, record: Record) {
        if self.lost.load(Ordering::Relaxed) {
            return;
        }
        let sent = self
            .records
            .try_read()
            .ok()
            .and_then(|tx| Some(tx.as_ref()?.try_send(record).is_ok()))
            == Some(true);
        if !sent {
            self.discard();
        }
    }
    pub(crate) fn finish(&self) {
        self.ended.cancel();
        if self.lost.load(Ordering::Relaxed) {
            return;
        }
        if let Ok(mut tx) = self.records.try_write() {
            tx.take();
        } else {
            self.discard();
            return;
        }
        if let Ok(mut held) = self.job.try_lock()
            && let Some(job) = held.take()
            && let Ok(tx) = self.owner.tx.try_lock()
            && let Some(tx) = tx.as_ref()
            && tx.try_send(job).is_ok()
        {
            return;
        }
        self.discard();
    }
}
fn retention_limit(cfg: &ck_config::Config) -> usize {
    cfg.document["observability"]["logs"]["logs-max-total-size-mb"]
        .as_u64()
        .filter(|n| *n > 0)
        .unwrap_or(32)
        .saturating_mul(1 << 20)
        .min(usize::MAX as u64) as usize
}
impl Shared {
    fn fail(&self) {
        self.unavailable.store(true, Ordering::Release);
        let active = {
            let mut gate = self.gate.lock().unwrap();
            gate.epoch = None;
            std::mem::take(&mut gate.active)
        };
        revoke(active);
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
                capture: CaptureId::new().0,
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
impl Exchange {
    pub(crate) fn attempt(
        &self,
        config_generation: u64,
        generation: u64,
        target: u32,
        public: u32,
        model: SelectedModel,
    ) -> Option<std::num::NonZeroU32> {
        self.gateway_attempt(
            config_generation,
            generation,
            target,
            Some(public),
            model,
            OutboundModel::Unavailable,
        )
    }
    pub(crate) fn gateway_attempt(
        &self,
        config_generation: u64,
        generation: u64,
        target: u32,
        public: Option<u32>,
        model: SelectedModel,
        outbound_model: OutboundModel,
    ) -> Option<std::num::NonZeroU32> {
        let n = std::num::NonZeroU32::new(self.dispatched.fetch_add(1, Ordering::Relaxed).checked_add(1)?)?;
        self.record(Record {
            view: View::UpstreamRequest { attempt: n },
            fact: Fact::GatewayAttempt {
                config_generation,
                store_generation: generation,
                selected_target: target,
                public_model: public,
                selected_model: model,
                physical_sends: PhysicalSends::Unknown,
                outbound_model,
            },
        });
        Some(n)
    }
    pub(crate) fn settled(
        &self,
        attempt: std::num::NonZeroU32,
        ok: bool,
        failure: Option<AttemptFailure>,
        debit: Option<ck_quota::Usage>,
        outcome: &ck_data_control::Outcome,
    ) {
        let charged = outcome.settlement.and_then(Result::ok).and_then(|s| match s.charge {
            ck_quota::Charge::Reported(n) => Some(n),
            ck_quota::Charge::Unreported => None,
        });
        self.record(Record {
            view: View::UpstreamResponse { attempt },
            fact: Fact::AttemptResult {
                outcome: if ok { Outcome::Completed } else { Outcome::Failed },
                failure,
                reported_total: debit.and_then(|d| d.total),
                charged,
                live_revision: outcome.revisions.live,
                saved_revision: outcome.revisions.saved,
            },
        });
        self.completed.fetch_add(1, Ordering::Release);
    }
    pub(crate) fn emission(&self, kind: u32) {
        use ck_provider::codec::event::Kind;
        let class = [
            Kind::ResponseStart,
            Kind::ItemStart,
            Kind::ItemEnd,
            Kind::BlockStart,
            Kind::BlockEnd,
            Kind::Chunk,
            Kind::ToolStart,
            Kind::ToolEnd,
            Kind::ToolResult,
            Kind::Usage,
            Kind::Done,
            Kind::Error,
            Kind::Cancelled,
        ]
        .into_iter()
        .find(|k| *k as u32 == kind)
        .map(|k| match k {
            Kind::Chunk | Kind::ItemStart | Kind::ItemEnd => EventClass::Content,
            _ => EventClass::from(k),
        })
        .unwrap_or(EventClass::Other);
        self.record(Record {
            view: View::ClientResponse,
            fact: Fact::Event { class },
        });
    }
    pub(crate) fn delivery(&self, terminal: Delivery) {
        // A dropped body does not prove that its finalizer has settled. Omit rather than publish a partial exchange.
        self.record(Record {
            view: View::ClientResponse,
            fact: Fact::Delivery { terminal },
        });
        let dispatched = self.dispatched.load(Ordering::Acquire);
        if dispatched == 0 || self.completed.load(Ordering::Acquire) != dispatched {
            self.discard();
        }
        self.finish();
    }
}

mod exchange;
pub(crate) mod realtime;

#[cfg(test)]
#[path = "dispatcher_tests.rs"]
mod tests;
