//! What the client keys with a limit have used. It is saved like the cooldowns: under the owner
//! gate and in the published snapshot, but in no configuration revision or export.
use super::*;

impl ck_quota::Store for ConfigStore {
    fn load(&self) -> std::io::Result<ck_quota::Image> {
        let mut image = ck_quota::Image::new();
        for (id, record) in &self.current().key_usage {
            match serde_json::from_str(record) {
                Ok(count) => {
                    image.insert(id.clone(), count);
                }
                Err(_) => tracing::warn!(key_id = %id, "unreadable client key count; starting at zero"),
            }
        }
        Ok(image)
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
                "client key usage was not saved; keys with a limit are refused until it is"
            );
            std::io::Error::other(error)
        })
    }
}

/// Drops the count of every key that `state` no longer limits, or limits in another unit or period:
/// a key deleted, or a limit removed, never finds its old count again.
pub(super) fn retain_counted(state: &mut State) {
    let State {
        resources, key_usage, ..
    } = state;
    // Read once: this runs under the writer lock, which credential refreshes wait for.
    let limits: BTreeMap<_, _> = (resources.iter())
        .filter(|r| r.kind == Kind::ClientKey)
        .filter_map(|r| Some((r.id.as_str(), r.spec.get("limit")?)))
        .collect();
    key_usage.retain(|id, record| {
        let Some(limit) = limits.get(id.as_str()) else {
            return false;
        };
        let unit = if limit.get("usd").is_some() {
            "nano_usd"
        } else {
            "tokens"
        };
        serde_json::from_str::<Json>(record).is_ok_and(|held| held["unit"] == unit && held["reset"] == limit["reset"])
    });
}
