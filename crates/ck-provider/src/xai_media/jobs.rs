//! Video job bindings, admission and billing.

use super::*;

/// How long a job is remembered after its last create or poll.
const JOB_TTL: Duration = Duration::from_secs(3 * 3600);

/// The most jobs and pending creates the table holds. A create beyond it is refused with
/// 503 before anything is sent, so no upstream job exists that cooker could not track.
pub(crate) const JOB_CAPACITY: usize = 4096;

type Clock = Arc<dyn Fn() -> Instant + Send + Sync>;

/// The caller a cooker-issued job id belongs to: the client key that matched and the
/// access provider that accepted it. Process memory only; never logged or sent.
fn owner(caller: &Caller) -> String {
    format!("{}\u{0}{}", caller.provider, caller.principal)
}

/// What a job makes: a poll of one kind never finds a job of the other.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobKind {
    Image,
    Video,
    /// A deferred Chat completion (X11).
    Chat,
}

impl JobKind {
    const fn name(self) -> &'static str {
        match self {
            Self::Image => "image",
            Self::Video => "video",
            Self::Chat => "chat",
        }
    }
}

/// The credential and the model a job was created on, which every poll of it is pinned to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JobBinding {
    pub credential: String,
    pub model: String,
}

/// Whether `record` was created or polled within [`JOB_TTL`] of `now`.
fn live(now: Instant, record: &Job) -> bool {
    now.saturating_duration_since(record.at) < JOB_TTL
}

/// One job's record: whether it was charged, when it was created or last polled, how many
/// requests hold an [`Admission`] to it, and where its polls go.
struct Job {
    kind: JobKind,
    charged: bool,
    at: Instant,
    in_flight: usize,
    binding: JobBinding,
}

#[derive(Default)]
struct Table {
    /// Keyed by (owner, job id): another caller's id is not found.
    jobs: HashMap<(String, String), Job>,
    /// Creates sent or about to be sent whose response has not named the job yet.
    pending: usize,
}

/// The video, deferred image and deferred Chat jobs this process created, in
/// one table and one capacity. A job id belongs to the caller that
/// created it; any other caller, an expired id or one this process never issued is not found.
/// A job is charged at the first poll that reports usage and never again. A job missing here
/// may already have been charged by an earlier process, so its poll is refused rather than risk
/// a second charge. A record unpolled for [`JOB_TTL`] admits no new poll, but stays while any
/// admitted request holds it, so expiry can only refuse a poll, never erase a charge another
/// admitted poll settles against. The table holds at most `capacity` jobs and pending creates.
// ponytail: process memory, so a job created before a restart cannot be polled through cooker.
// No store on this path outlives the process: the usage queue is in memory, and SQLite holds
// configuration and credentials only. A durable job ledger (F06-1) lifts this; its store awaits
// an owner decision.
#[derive(Clone)]
pub struct VideoJobs {
    table: Arc<Mutex<Table>>,
    clock: Clock,
    capacity: usize,
}

impl Default for VideoJobs {
    fn default() -> Self {
        Self::with_clock(Arc::new(Instant::now), JOB_CAPACITY)
    }
}

impl VideoJobs {
    pub(crate) fn with_clock(clock: Clock, capacity: usize) -> Self {
        Self {
            table: Arc::default(),
            clock,
            capacity,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Table> {
        self.table.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// A slot for a create of a `kind` job `caller` is about to send on `binding`, or `None` when
    /// the table is full of live jobs and pending creates.
    pub(crate) fn reserve(&self, caller: &Caller, kind: JobKind, binding: JobBinding) -> Option<Slot> {
        let now = (self.clock)();
        let mut table = self.lock();
        if table.jobs.len() + table.pending >= self.capacity {
            table.jobs.retain(|_, record| record.in_flight > 0 || live(now, record));
        }
        if table.jobs.len() + table.pending >= self.capacity {
            return None;
        }
        table.pending += 1;
        Some(Slot {
            jobs: self.clone(),
            owner: owner(caller),
            kind,
            binding: Some(binding),
        })
    }

    /// Where `caller`'s live `kind` job `job` is polled, or `None` when it is not theirs, of the
    /// other kind, expired or unknown.
    pub fn binding(&self, caller: &Caller, kind: JobKind, job: &str) -> Option<JobBinding> {
        let now = (self.clock)();
        let key = (owner(caller), job.trim().to_owned());
        let table = self.lock();
        let record = table.jobs.get(&key)?;
        (record.kind == kind && live(now, record)).then(|| record.binding.clone())
    }

    /// A poll's admission to `caller`'s live `kind` job, which restarts its expiry; `None` when
    /// the job is not theirs, of the other kind, expired or unknown.
    pub(crate) fn admit(&self, caller: &Caller, kind: JobKind, job: &str) -> Option<Admission> {
        self.admit_matching(caller, kind, job, |_| true)
    }

    pub(super) fn admit_matching(
        &self,
        caller: &Caller,
        kind: JobKind,
        job: &str,
        matches: impl FnOnce(&JobBinding) -> bool,
    ) -> Option<Admission> {
        let job = job.trim();
        if job.is_empty() {
            return None;
        }
        let now = (self.clock)();
        let key = (owner(caller), job.to_owned());
        let mut table = self.lock();
        let record = table.jobs.get_mut(&key)?;
        if record.kind != kind || !live(now, record) || !matches(&record.binding) {
            return None;
        }
        record.at = now;
        record.in_flight += 1;
        Some(Admission {
            jobs: self.clone(),
            key,
        })
    }
}

#[cfg(test)]
impl VideoJobs {
    /// Records `job` as `caller` created it on no particular credential, as a create's response
    /// does.
    pub(crate) fn created(&self, caller: &Caller, job: &str) -> Option<Admission> {
        let binding = JobBinding {
            credential: String::new(),
            model: String::new(),
        };
        self.reserve(caller, JobKind::Video, binding)?.created(job)
    }
}

/// A create's reserved place in the table, from before its send until its response names the
/// job. Dropped unused, as when the create fails, it frees the place.
pub(crate) struct Slot {
    jobs: VideoJobs,
    owner: String,
    kind: JobKind,
    /// Taken when the slot becomes a job.
    binding: Option<JobBinding>,
}

impl Slot {
    /// Records the job the create's response named in this slot; its admission settles a usage
    /// the create reported. `None` for a response naming no job, which frees the slot.
    pub(crate) fn created(mut self, job: &str) -> Option<Admission> {
        let job = job.trim();
        if job.is_empty() {
            return None;
        }
        let binding = self.binding.take()?;
        let now = (self.jobs.clock)();
        let key = (self.owner.clone(), job.to_owned());
        let mut table = self.jobs.lock();
        table.pending = table.pending.saturating_sub(1);
        // A job id the upstream repeats keeps the charge it already has.
        let record = table.jobs.entry(key.clone()).or_insert(Job {
            kind: self.kind,
            charged: false,
            at: now,
            in_flight: 0,
            binding: binding.clone(),
        });
        record.at = now;
        record.binding = binding;
        record.in_flight += 1;
        Some(Admission {
            jobs: self.jobs.clone(),
            key,
        })
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        if self.binding.is_some() {
            let mut table = self.jobs.lock();
            table.pending = table.pending.saturating_sub(1);
        }
    }
}

/// One request's hold on a job's record: the record outlives expiry until every admission to it
/// is dropped.
pub(crate) struct Admission {
    jobs: VideoJobs,
    key: (String, String),
}

impl Admission {
    /// Claims the job's charge for a report recorded where nothing can fail: true only for the
    /// first settlement that finds the job uncharged, which marks it charged.
    pub(crate) fn settle(&self) -> bool {
        self.settle_with(|| Ok::<_, std::convert::Infallible>(()))
            .unwrap_or_else(|never| match never {})
    }

    /// Charges the job with `publish`: when the job is uncharged, `publish` runs under the table
    /// lock and its success marks the job charged. A concurrent settlement waits for that
    /// outcome, so it charges the job itself when `publish` fails rather than having skipped a
    /// charge nobody makes.
    pub(crate) fn settle_with<E>(&self, publish: impl FnOnce() -> Result<(), E>) -> Result<bool, E> {
        let mut table = self.jobs.lock();
        // The admission keeps the record; a missing one charges nothing.
        let Some(record) = table.jobs.get_mut(&self.key) else {
            return Ok(false);
        };
        if record.charged {
            return Ok(false);
        }
        publish()?;
        record.charged = true;
        Ok(true)
    }
}

impl Drop for Admission {
    fn drop(&mut self) {
        if let Some(record) = self.jobs.lock().jobs.get_mut(&self.key) {
            record.in_flight = record.in_flight.saturating_sub(1);
        }
    }
}

/// The job table as a video or deferred image response's [`video::Ledger`]: an accepted job takes
/// the create's reserved slot, and a reported usage is the job's charge only when its admission
/// settles it first. Both routes settle against the same [`VideoJobs`], so one job is charged once whichever
/// route polls it.
pub(super) struct JobLedger {
    /// A create's reserved slot, until the response names the job.
    pub(super) slot: Option<Slot>,
    /// The poll's admission, or the accepted job's.
    pub(super) admission: Option<Admission>,
}

impl video::Ledger for JobLedger {
    fn accepted(&mut self, job: &str) {
        self.admission = self.slot.take().and_then(|slot| slot.created(job));
    }

    /// The codec binds a poll's answer to the polled job, so the admission is the job's.
    fn charge(&mut self, _: &str, publish: &mut dyn FnMut() -> codec::Result<()>) -> codec::Result<bool> {
        match &self.admission {
            Some(admission) => admission.settle_with(publish),
            None => Ok(false),
        }
    }
}

/// The 404 for a poll of a `kind` job [`VideoJobs`] does not know for this caller, in the error
/// shape OpenAI and xAI give an unknown ID. It is the request's fault: no other credential is tried.
pub(crate) fn unknown_job(kind: JobKind, job: &str) -> ExecError {
    let message = match kind {
        JobKind::Video => {
            format!("Video job '{job}' does not exist for this API key, or has expired. Create the video again.")
        }
        JobKind::Image => {
            format!("Image job '{job}' does not exist for this API key, or has expired. Create the image again.")
        }
        JobKind::Chat => {
            format!(
                "Deferred completion '{job}' does not exist for this API key, or has expired. Create the completion again."
            )
        }
    };
    let body = serde_json::json!({"error": {"message": message, "type": "invalid_request_error", "param": null, "code": null}});
    ExecError::local(404, FailureScope::Request, body.to_string())
}

/// The 503 for a create while the job table is full: nothing is sent, so no upstream job
/// exists. It is the request's fault for routing: no other credential is tried or cooled.
pub(crate) fn jobs_full(kind: JobKind) -> ExecError {
    let kind = kind.name();
    let message = format!("Too many {kind} jobs are being tracked. Retry after polling or waiting out existing jobs.");
    let code = format!("{kind}_jobs_full");
    let body = serde_json::json!({"error": {"message": message, "type": "server_error", "param": null, "code": code}});
    ExecError::local(503, FailureScope::Request, body.to_string())
}
