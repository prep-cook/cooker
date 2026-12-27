//! What the client keys with a limit have used. It is saved like the cooldowns: under the owner
//! gate and in the published snapshot, but in no configuration revision or export.
use super::*;

impl ck_quota::Store for ConfigStore {
    fn load(&self) -> std::io::Result<ck_quota::Image> {
        (self.current().key_usage.iter())
            .map(|(id, record)| Ok((id.clone(), serde_json::from_str(record)?)))
            .collect()
    }

    fn save(&self, image: &ck_quota::Image) -> std::io::Result<()> {
        let save = || -> anyhow::Result<()> {
            let mut pending = self.writer()?;
            let mut candidate = self.current().as_ref().clone();
            candidate.key_usage = (image.iter())
                .map(|(id, record)| Ok((id.clone(), serde_json::to_string(record)?)))
                .collect::<anyhow::Result<_>>()?;
            retain_counted(&mut candidate);
            self.accept(candidate, &mut pending)
        };
        save().map_err(|error| {
            tracing::error!(
                error = format!("{error:#}"),
                "client key usage was not saved; keys with a token limit are refused until it is"
            );
            std::io::Error::other(error)
        })
    }
}

/// Drops the count of every key that `state` no longer limits, or limits over another period:
/// a key deleted, or a limit removed, never finds its old count again.
pub(super) fn retain_counted(state: &mut State) {
    let State {
        resources, key_usage, ..
    } = state;
    // Read once: this runs under the writer lock, which credential refreshes wait for.
    let periods: BTreeMap<&str, &Json> = (resources.iter())
        .filter(|r| r.kind == Kind::ClientKey)
        .filter_map(|r| Some((r.id.as_str(), r.spec.pointer("/limit/reset")?)))
        .collect();
    key_usage.retain(|id, record| {
        let reset = periods.get(id.as_str()).copied();
        let held = serde_json::from_str::<Json>(record).ok();
        reset.is_some() && reset == held.as_ref().and_then(|held| held.get("reset"))
    });
}
