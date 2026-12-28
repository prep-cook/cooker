//! What the client keys with a limit have used. It is saved like the cooldowns: under the owner
//! gate and in the published snapshot, but in no configuration revision or export.
use super::*;

impl ck_quota::Store for ConfigStore {
    fn generation(&self) -> u64 {
        self.current().rev()
    }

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
            let limits = limits(&candidate.resources);
            candidate.key_usage.retain(|id, _| image.contains_key(id));
            for (id, record) in image {
                if limits.get(id.as_str()) == Some(&(record.unit, record.reset))
                    && record.generation >= candidate.key_resets.get(id).copied().unwrap_or_default()
                {
                    candidate.key_usage.insert(id.clone(), serde_json::to_string(record)?);
                }
            }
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

fn limits(resources: &[Resource]) -> BTreeMap<&str, (ck_quota::Unit, ck_quota::Reset)> {
    resources
        .iter()
        .filter(|r| r.kind == Kind::ClientKey)
        .filter_map(|r| {
            let limit = r.spec.get("limit")?;
            let unit = if limit.get("usd").is_some() {
                ck_quota::Unit::NanoUsd
            } else {
                ck_quota::Unit::Tokens
            };
            let reset = serde_json::from_value(limit["reset"].clone()).ok()?;
            Some((r.id.as_str(), (unit, reset)))
        })
        .collect()
}

/// Record a reset even if the count exists only in a save waiting for the owner gate.
pub(super) fn retain_counted(state: &mut State, previous: &[Resource]) {
    let rev = state.rev();
    let before = limits(previous);
    let now = limits(&state.resources);
    state.key_resets.retain(|id, _| now.contains_key(id.as_str()));
    state.key_usage.retain(|id, _| now.contains_key(id.as_str()));
    for (id, limit) in now {
        if before.get(id) != Some(&limit) {
            state.key_usage.remove(id);
            state.key_resets.insert(id.to_owned(), rev);
        }
    }
}
