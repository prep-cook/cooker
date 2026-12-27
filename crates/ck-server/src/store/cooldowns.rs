//! The saving of cooldown snapshots, one behind another and off the request path.

use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, SystemTime};

use ck_quota::upstream::Record;

/// Durable cooldown snapshots while persistence is on.
pub trait Backend: Send + Sync {
    fn load(&self) -> Result<Vec<Record>, String>;
    /// Saves the complete live set; records no longer present are cleared.
    fn save(&self, records: Vec<Record>, now: SystemTime) -> Result<(), String>;
}

/// The rest after a save. A save holds the store's owner gate across several syncs, so
/// saving again at once would starve every other writer.
const SAVE_PAUSE: Duration = Duration::from_secs(1);

/// One in-flight save and one replaceable snapshot; disk I/O never holds the queue lock.
/// Saves are at least [`SAVE_PAUSE`] apart, except the last one at shutdown.
pub struct Writer {
    state: Arc<(Mutex<WriteState>, Condvar)>,
    thread: Option<std::thread::JoinHandle<()>>,
}

#[derive(Default)]
struct WriteState {
    pending: Option<(Vec<Record>, SystemTime)>,
    writing: bool,
    stopping: bool,
    /// The latest attempt's failure; a later successful checkpoint clears it.
    failed: Option<String>,
}

impl Writer {
    pub fn new(backend: Arc<dyn Backend>) -> Self {
        let state = Arc::new((Mutex::new(WriteState::default()), Condvar::new()));
        let shared = state.clone();
        let thread = std::thread::spawn(move || {
            let (lock, ready) = &*shared;
            loop {
                let mut state = lock.lock().unwrap_or_else(PoisonError::into_inner);
                while state.pending.is_none() && !state.stopping {
                    state = ready.wait(state).unwrap_or_else(PoisonError::into_inner);
                }
                let Some((records, now)) = state.pending.take() else {
                    break;
                };
                state.writing = true;
                drop(state);
                let result = backend.save(records, now);
                if let Err(error) = &result {
                    tracing::warn!(%error, "failed to persist cooldown state");
                }
                let mut state = lock.lock().unwrap_or_else(PoisonError::into_inner);
                state.failed = result.err();
                state.writing = false;
                ready.notify_all();
                // Snapshots queued meanwhile replace one another; stopping ends the rest.
                drop(ready.wait_timeout_while(state, SAVE_PAUSE, |state| !state.stopping));
            }
        });
        Self {
            state,
            thread: Some(thread),
        }
    }

    pub fn save(&self, records: Vec<Record>, now: SystemTime) {
        let (lock, ready) = &*self.state;
        lock.lock().unwrap_or_else(PoisonError::into_inner).pending = Some((records, now));
        ready.notify_all();
    }

    #[cfg(test)]
    pub fn flush(&self) {
        let (lock, ready) = &*self.state;
        let mut state = lock.lock().unwrap_or_else(PoisonError::into_inner);
        while state.pending.is_some() || state.writing {
            state = ready.wait(state).unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// Drains the queued snapshot, joins the thread and reports whether the last
    /// checkpoint attempt failed, so a lost final checkpoint is not a clean stop.
    pub fn stop(mut self) -> Result<(), String> {
        self.join();
        let failed = self
            .state
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .failed
            .take();
        failed.map_or(Ok(()), Err)
    }

    fn join(&mut self) {
        let (lock, ready) = &*self.state;
        lock.lock().unwrap_or_else(PoisonError::into_inner).stopping = true;
        ready.notify_all();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        self.join();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use ck_quota::upstream::Quota;

    use super::*;

    #[test]
    fn writer_coalesces_ordered_snapshots_and_drains_on_drop() {
        struct Gated {
            entered: mpsc::Sender<()>,
            release: Mutex<mpsc::Receiver<()>>,
            saved: Mutex<Vec<String>>,
        }
        impl Backend for Gated {
            fn load(&self) -> Result<Vec<Record>, String> {
                Ok(Vec::new())
            }
            fn save(&self, records: Vec<Record>, _: SystemTime) -> Result<(), String> {
                if self.saved.lock().unwrap().is_empty() {
                    self.entered.send(()).unwrap();
                    self.release.lock().unwrap().recv().unwrap();
                }
                self.saved.lock().unwrap().push(records[0].model.clone());
                Ok(())
            }
        }
        let (entered, ready) = mpsc::channel();
        let (release, gate) = mpsc::channel();
        let backend = Arc::new(Gated {
            entered,
            release: Mutex::new(gate),
            saved: Mutex::new(Vec::new()),
        });
        let writer = Writer::new(backend.clone());
        let snapshot = |model: &str| {
            vec![Record {
                model: model.into(),
                ..Record::default()
            }]
        };
        writer.save(snapshot("first"), SystemTime::now());
        ready.recv_timeout(Duration::from_secs(5)).unwrap();
        writer.save(snapshot("superseded"), SystemTime::now());
        writer.save(snapshot("latest"), SystemTime::now());
        release.send(()).unwrap();
        writer.flush();
        assert_eq!(*backend.saved.lock().unwrap(), ["first", "latest"]);
        writer.save(snapshot("on-drop"), SystemTime::now());
        drop(writer);
        assert_eq!(*backend.saved.lock().unwrap(), ["first", "latest", "on-drop"]);
    }

    #[test]
    fn saves_are_spaced_and_stopping_cuts_the_pause_short() {
        use std::time::Instant;
        struct Timed(mpsc::Sender<Instant>);
        impl Backend for Timed {
            fn load(&self) -> Result<Vec<Record>, String> {
                Ok(Vec::new())
            }
            fn save(&self, _: Vec<Record>, _: SystemTime) -> Result<(), String> {
                self.0.send(Instant::now()).map_err(|e| e.to_string())
            }
        }
        let (saved, saves) = mpsc::channel();
        let writer = Writer::new(Arc::new(Timed(saved)));
        let save = || writer.save(Vec::new(), SystemTime::now());
        let next = || saves.recv_timeout(Duration::from_secs(5)).unwrap();
        save();
        let first = next();
        save();
        assert!(next() - first >= SAVE_PAUSE);
        save();
        let stopping = Instant::now();
        writer.stop().unwrap();
        assert!(stopping.elapsed() < SAVE_PAUSE, "stop waited out the pause");
        assert!(saves.try_recv().is_ok(), "the queued snapshot was saved");
    }

    #[test]
    fn a_record_saves_its_times_as_rfc_3339() {
        for (nanos, text) in [
            (120_000_000, r#""2026-09-21T14:13:20.12Z""#),
            (0, r#""2026-09-21T14:13:20Z""#),
        ] {
            let quota = Quota {
                next_recover_at: Some(SystemTime::UNIX_EPOCH + Duration::new(1_790_000_000, nanos)),
                ..Quota::default()
            };
            let json = serde_json::to_string(&quota).unwrap();
            assert_eq!(json, format!(r#"{{"exceeded":false,"next_recover_at":{text}}}"#));
            assert_eq!(serde_json::from_str::<Quota>(&json).unwrap(), quota);
        }
        let none = serde_json::to_string(&Quota::default()).unwrap();
        assert_eq!(none, r#"{"exceeded":false,"next_recover_at":"0001-01-01T00:00:00Z"}"#);
        assert_eq!(serde_json::from_str::<Quota>(&none).unwrap(), Quota::default());
    }
}
