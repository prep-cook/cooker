//! One replaceable scanner; each reserved refresh is owned separately by the runtime.

use std::collections::HashMap;
use std::panic::AssertUnwindSafe;
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::{Duration, Instant};

use ck_config::Config;
use ck_provider::credential::{Credential, Source};
use ck_provider::exec::ExecError;
use futures_util::FutureExt;
use tokio::sync::{Semaphore, watch};
use tokio::task::AbortHandle;

use super::credential_store::refresh::is_stale_refresh_reservation;
use super::credential_store::{QueuedRefresh, RefreshAdmission, RefreshTrigger, Rejections};
use super::refresh_state::RefreshState;
use crate::Runtime;

const HORIZON: Duration = Duration::from_secs(600);
const COALESCE: Duration = Duration::from_secs(1);
const REFRESH_JOB_BOUND: Duration = Duration::from_secs(if cfg!(test) { 2 } else { 300 });
const REFRESH_FAILURE_BACKOFF: Duration = Duration::from_secs(300);

#[derive(Default)]
pub(super) struct ProactiveRefresh {
    scanner: Mutex<Option<AbortHandle>>,
    state: Mutex<RefreshState>,
    jobs_ended: watch::Sender<()>,
    workers: Mutex<Option<(usize, Arc<Semaphore>)>>,
    #[cfg(test)]
    scan_clock: std::sync::OnceLock<(tokio::time::Instant, chrono::DateTime<chrono::Utc>)>,
}

impl ProactiveRefresh {
    pub(super) fn stop(&self) {
        if let Some(scanner) = self.scanner.lock().unwrap_or_else(PoisonError::into_inner).take() {
            scanner.abort();
        }
    }

    fn workers(&self, cfg: &Config) -> Arc<Semaphore> {
        let limit = cfg
            .document
            .get("oauth")
            .and_then(|o| o.get("auth-auto-refresh-workers"))
            .and_then(serde_yaml_ng::Value::as_i64)
            .filter(|n| *n > 0)
            .map_or(16, |n| (n as usize).min(Semaphore::MAX_PERMITS));
        let mut workers = self.workers.lock().unwrap_or_else(PoisonError::into_inner);
        if workers.as_ref().is_none_or(|(previous, _)| *previous != limit) {
            *workers = Some((limit, Arc::new(Semaphore::new(limit))));
        }
        workers.as_ref().unwrap().1.clone()
    }
}

impl Drop for ProactiveRefresh {
    fn drop(&mut self) {
        self.stop();
    }
}

impl Runtime {
    /// Starts the scanner for a bound local server. Replacement stops scanning, not grants.
    pub fn start_auto_refresh(self: &Arc<Self>) {
        let mut scanner = self
            .proactive_refresh
            .scanner
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if self.codex_refreshes.admission_closed.is_cancelled() {
            return;
        }
        if let Some(previous) = scanner.take() {
            previous.abort();
        }
        let weak = Arc::downgrade(self);
        let task = self.codex_refreshes.tasks.spawn(async move {
            while AssertUnwindSafe(scan_loop(weak.clone())).catch_unwind().await.is_err() {
                tracing::error!("credential refresh scanner panicked; restarting");
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        });
        *scanner = Some(task.abort_handle());
    }
}

async fn scan_loop(weak: Weak<Runtime>) {
    let Some(rt) = weak.upgrade() else { return };
    let mut store = rt.store.subscribe();
    let mut config = rt.subscribe_config();
    let mut unauthorized = rt.store.subscribe_unauthorized();
    let mut jobs_ended = rt.proactive_refresh.jobs_ended.subscribe();
    drop(rt);
    while let Some(rt) = weak.upgrade() {
        if rt.codex_refreshes.admission_closed.is_cancelled() {
            return;
        }
        store.borrow_and_update();
        while config.try_next().is_some() {}
        unauthorized.borrow_and_update();
        jobs_ended.borrow_and_update();
        let (jobs, wake) = scan(&rt, &config.current().config);
        drop(rt);
        if !jobs.is_empty() {
            // Dropping a join handle stops only the scanner's wait, not the tracked job.
            futures_util::future::join_all(jobs.into_iter().map(|job| tokio::time::timeout(REFRESH_JOB_BOUND, job)))
                .await;
            continue;
        }
        let deadline = async {
            match wake {
                Some(at) => tokio::time::sleep_until(at.into()).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            () = deadline => {},
            changed = store.changed() => {
                if changed.is_err() { return; }
                tokio::time::sleep(COALESCE).await;
            },
            changed = config.next() => {
                if changed.is_none() { return; }
                tokio::time::sleep(COALESCE).await;
            },
            changed = unauthorized.changed() => if changed.is_err() { return; },
            changed = jobs_ended.changed() => {
                if changed.is_err() { return; }
                tokio::time::sleep(COALESCE).await;
            },
        }
    }
}

fn scan(rt: &Arc<Runtime>, cfg: &Arc<Config>) -> (Vec<tokio::task::JoinHandle<()>>, Option<Instant>) {
    // A 401 recorded on a revision after this round's snapshot must survive the round.
    let rejected = rt.store.unauthorized();
    let snapshot = rt.store.registered_snapshot();
    let revisions: HashMap<_, _> = snapshot.iter().map(|(c, _)| (c.id.as_str(), c.revision)).collect();
    rt.store.forget_stale_unauthorized(&rejected, &revisions);
    let mut state = rt
        .proactive_refresh
        .state
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    state.reconcile(&revisions);
    let workers = rt.proactive_refresh.workers(cfg);
    let (now, wall) = (Instant::now(), chrono::Utc::now());
    #[cfg(test)]
    let (now, wall) = rt
        .proactive_refresh
        .scan_clock
        .get()
        .map_or((now, wall), |&(start, wall)| {
            let now = tokio::time::Instant::now();
            (now.into_std(), wall + chrono::TimeDelta::from_std(now - start).unwrap())
        });
    let mut wake = None;
    let mut soonest = |at| wake = Some(wake.map_or(at, |previous: Instant| previous.min(at)));
    let mut jobs = Vec::new();
    for (credential, registered) in &snapshot {
        if rt.codex_refreshes.admission_closed.is_cancelled() {
            break;
        }
        if !refresh_candidate(credential) || rt.store.tokens_rejected(credential) {
            continue;
        }
        let trigger = if let Some(at) = unauthorized_at(rt, credential, &rejected) {
            if at > now {
                soonest(at);
                continue;
            }
            RefreshTrigger::Unauthorized
        } else {
            let horizon = chrono::Duration::from_std(HORIZON).unwrap_or_default();
            let eventually = wall + chrono::Duration::days(36_500);
            if rt.executors.needs_prepare_at(credential, cfg, eventually) {
                soonest(now + HORIZON);
            }
            match rt.executors.prepare_due(credential, cfg, wall, horizon) {
                Some(at) if at <= wall => RefreshTrigger::Due,
                Some(at) => {
                    soonest(now + (at - wall).to_std().unwrap_or_default());
                    continue;
                }
                None => continue,
            }
        };
        let identity = QueuedRefresh {
            revision: credential.revision,
            registered: *registered,
            trigger,
        };
        if state.reserve(&credential.id, identity, now) {
            let reservation = Reservation {
                rt: rt.clone(),
                credential: credential.clone(),
                identity,
                ended: false,
            };
            jobs.push(
                rt.codex_refreshes
                    .tasks
                    .spawn(run_job(reservation, cfg.clone(), workers.clone())),
            );
        } else if let Some(at) = state.retry_at(&credential.id, identity).filter(|at| *at > now) {
            soonest(at);
        }
    }
    (jobs, wake)
}

pub(super) fn refresh_candidate(credential: &Credential) -> bool {
    !credential.disabled
        && matches!(credential.source, Source::File(_))
        && ck_provider::registry::dynamic::auth_kind(credential) != Some("apikey")
}

fn unauthorized_at(rt: &Runtime, credential: &Credential, rejected: &Rejections) -> Option<Instant> {
    let (revision, noted) = rejected.pending.get(&credential.id)?;
    if *revision != credential.revision || !rt.executors.has_refresh_credential(credential) {
        return None;
    }
    Some(
        rejected
            .refreshed
            .get(&credential.id)
            .filter(|(r, t)| *r <= *revision && noted.saturating_duration_since(*t) < REFRESH_FAILURE_BACKOFF)
            .map_or(*noted, |_| *noted + REFRESH_FAILURE_BACKOFF),
    )
}

async fn run_job(mut reservation: Reservation, cfg: Arc<Config>, workers: Arc<Semaphore>) {
    let rt = reservation.rt.clone();
    let credential = reservation.credential.clone();
    let identity = reservation.identity;
    let worker = tokio::select! {
        biased;
        () = rt.codex_refreshes.shutdown.cancelled() => return,
        permit = workers.acquire_owned() => permit,
    };
    let rejected = identity.trigger == RefreshTrigger::Unauthorized;
    let prepare = AssertUnwindSafe(rt.prepare_credential_with(
        &credential.id,
        &cfg,
        rejected.then_some(identity.revision),
        false,
        rejected.then_some(&*credential),
        Some(identity),
    ))
    .catch_unwind();
    tokio::pin!(prepare);
    let result = match tokio::time::timeout(REFRESH_JOB_BOUND, &mut prepare).await {
        Ok(result) => result,
        Err(_) => {
            tracing::warn!("credential refresh exceeded worker bound; the transaction remains owned");
            drop(worker);
            prepare.await
        }
    };
    match result {
        Ok(result) => reservation.record(&cfg, result),
        Err(_) => {
            tracing::error!("credential refresh job panicked");
            reservation.record(
                &cfg,
                Err(ExecError::local(
                    500,
                    ck_provider::exec::FailureScope::Request,
                    "credential refresh job panicked",
                )),
            );
        }
    }
}

struct Reservation {
    rt: Arc<Runtime>,
    credential: Arc<Credential>,
    identity: QueuedRefresh,
    ended: bool,
}

impl Reservation {
    fn record(&mut self, cfg: &Config, result: Result<RefreshAdmission, ExecError>) {
        let id = &self.credential.id;
        let store = &self.rt.store;
        if result.as_ref().is_err_and(is_stale_refresh_reservation) {
            return;
        }
        let Some((current, registered)) = store.get_registered(id) else {
            return;
        };
        let next_identity = QueuedRefresh {
            revision: current.revision,
            registered,
            ..self.identity
        };
        let belongs = match &result {
            Ok(RefreshAdmission::Committed(prepared, _)) => prepared.revision == current.revision,
            Ok(RefreshAdmission::Discarded(_)) => false,
            Err(_) => self.identity.same_credential(next_identity),
        };
        if !belongs {
            return;
        }
        if result.is_ok() && self.identity.trigger == RefreshTrigger::Unauthorized {
            store.forget_unauthorized(id, self.identity.revision);
        }
        let ineffective = result.is_ok() && self.rt.executors.needs_prepare(&current, cfg);
        let mut state = self
            .rt
            .proactive_refresh
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        state.finish(
            id,
            self.identity,
            next_identity,
            result.as_ref().err(),
            ineffective,
            Instant::now(),
        );
        self.ended = true;
        if let Err(error) = result {
            tracing::warn!(status = error.status, "credential refresh failed");
        }
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        if !self.ended {
            self.rt
                .proactive_refresh
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .release(&self.credential.id, self.identity);
        }
        self.rt.proactive_refresh.jobs_ended.send_replace(());
    }
}

#[cfg(test)]
#[path = "proactive_refresh_tests.rs"]
mod tests;
