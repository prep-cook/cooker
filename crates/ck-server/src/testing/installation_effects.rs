// Source: prep-cook/cooker 546ca49d crates/ck-server/src/testing/installation_effects.rs.
// Changed: the publication stages `BeforeReplace` and `AfterReplace` are ck-utils'
// `config_db::installation` (where the publication runs, lane L2); `CredentialBatchProbed`
// and `LoginRepairBusy` come with the management API (lane L10).
//! One-shot, destination-scoped filesystem effect faults/barriers. Test builds
//! only: callers exercise actual public commands, never private state layouts.
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

#[derive(Clone, Copy, Hash, PartialEq, Eq)]
pub(crate) enum Stage {
    RuntimeDerivedTail,
    CredentialBatchProbed,
    LoginRepairBusy,
}

type Effect = Box<dyn FnOnce() -> std::io::Result<()> + Send>;
type Key = (PathBuf, Stage);
fn effects() -> &'static Mutex<HashMap<Key, Effect>> {
    static EFFECTS: OnceLock<Mutex<HashMap<Key, Effect>>> = OnceLock::new();
    EFFECTS.get_or_init(Mutex::default)
}

pub(crate) struct Guard(Key);
impl Drop for Guard {
    fn drop(&mut self) {
        let removed = effects().lock().unwrap().remove(&self.0);
        drop(removed);
    }
}

pub(crate) fn once(path: &Path, stage: Stage, effect: impl FnOnce() -> std::io::Result<()> + Send + 'static) -> Guard {
    let key = (path.to_owned(), stage);
    assert!(
        effects()
            .lock()
            .unwrap()
            .insert(key.clone(), Box::new(effect))
            .is_none()
    );
    Guard(key)
}

pub(crate) fn run(path: &Path, stage: Stage) -> std::io::Result<()> {
    let effect = effects().lock().unwrap().remove(&(path.to_owned(), stage));
    if let Some(effect) = effect {
        effect()?;
    }
    Ok(())
}
