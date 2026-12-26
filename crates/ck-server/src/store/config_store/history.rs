// Unchanged but for paths.
use super::*;

impl ConfigStore {
    /// The state the store held after `rev`, with secrets hidden (history keeps no
    /// secrets): [`Self::replace`] restores it with the current secrets.
    pub fn state_at(&self, rev: u64) -> anyhow::Result<Vec<Resource>> {
        let state = self.current();
        anyhow::ensure!(rev >= 1 && rev <= state.rev(), "no revision {rev}");
        let mut latest = std::collections::BTreeMap::new();
        for (_, changes) in state.changes.range(..=rev) {
            for change in changes.iter() {
                latest.insert((change.kind, &change.id), change.after.as_ref());
            }
        }
        let mut out = Vec::new();
        let mut bytes = 0usize;
        for ((kind, id), after) in latest {
            let Some(after) = after else { continue };
            anyhow::ensure!(out.len() < resources::MAX_RESOURCES, "revision exceeds resource limit");
            bytes = bytes.saturating_add(after.len());
            anyhow::ensure!(bytes <= resources::MAX_STATE_BYTES, "revision exceeds state size limit");
            let stored: Stored = serde_json::from_str(after)?;
            let mut r = Resource::new(kind, id, stored.ord, stored.spec);
            r.description = stored.description;
            out.push(resources::redacted(&r));
        }
        out.sort_by(|a, b| (a.kind, a.ord, &a.id).cmp(&(b.kind, b.ord, &b.id)));
        Ok(out)
    }

    /// Revisions, newest first: at most `limit`, older than `before` when given. Never
    /// over 501: the largest page and the one that tells that older ones follow.
    // ponytail: revision history grows with operator writes; add pruning when storage warrants it.
    pub fn revisions(&self, limit: u32, before: Option<u64>) -> anyhow::Result<Vec<Revision>> {
        let state = self.current();
        let before = before.unwrap_or(i64::MAX as u64).min(i64::MAX as u64);
        Ok(state
            .revisions
            .range(..before)
            .rev()
            .take(limit.min(501) as usize)
            .map(|(_, revision)| revision.as_ref().clone())
            .collect())
    }

    /// Numbers of the revisions from `from` up, oldest first: at most `limit`.
    pub fn revision_numbers_from(&self, from: u64, limit: usize) -> Vec<u64> {
        let state = self.current();
        state.revisions.range(from..).take(limit).map(|(rev, _)| *rev).collect()
    }

    /// One revision and what it changed.
    pub fn revision(&self, rev: u64) -> anyhow::Result<Option<(Revision, Vec<Change>)>> {
        let state = self.current();
        let Some(revision) = state.revisions.get(&rev) else {
            return Ok(None);
        };
        let mut changes = Vec::new();
        let mut bytes = 0usize;
        for change in state.changes.get(&rev).into_iter().flat_map(|changes| changes.iter()) {
            let ck_utils::config_db::HistoryChange {
                kind,
                id,
                before,
                after,
            } = change;
            let kind = *kind;
            bytes = bytes
                .saturating_add(before.as_ref().map_or(0, String::len))
                .saturating_add(after.as_ref().map_or(0, String::len));
            anyhow::ensure!(
                bytes <= resources::MAX_STATE_BYTES * 2 && changes.len() < resources::MAX_RESOURCES * 2,
                "revision exceeds state size limit"
            );
            let parse = |t: Option<String>| -> anyhow::Result<Option<Json>> {
                t.map(|text| {
                    let stored: Stored = serde_json::from_str(&text)?;
                    let mut r = Resource::new(kind, id, stored.ord, stored.spec);
                    r.description = stored.description;
                    let r = resources::redacted(&r);
                    Ok(serde_json::to_value(Stored {
                        ord: r.ord,
                        description: r.description,
                        spec: r.spec,
                    })?)
                })
                .transpose()
            };
            let before = parse(before.clone())?;
            let after = parse(after.clone())?;
            changes.push(Change {
                kind,
                id: id.clone(),
                before,
                after,
            });
        }
        Ok(Some((revision.as_ref().clone(), changes)))
    }
}

/// What history stores of a resource.
#[derive(Serialize, Deserialize)]
struct Stored {
    ord: i64,
    #[serde(default)]
    description: String,
    spec: Json,
}

/// The plain texts with a secret or a card number that `state` and its history hold, stored
/// before such text was refused. The history alone misses a text it keeps as `$secret`.
pub(super) fn sensitive_texts(state: &State) -> std::collections::HashSet<String> {
    let texts = |r: &Resource| -> Vec<String> {
        resources::sensitive_text(r)
            .into_iter()
            .map(|(_, text)| text.into_owned())
            .collect()
    };
    let changes = state.changes.values().flat_map(|changes| changes.iter());
    let past = changes.flat_map(|change| {
        let sides = change.before.iter().chain(&change.after);
        sides
            .filter_map(|text| serde_json::from_str::<Stored>(text).ok())
            .flat_map(|stored| {
                let mut r = Resource::new(change.kind, &change.id, stored.ord, stored.spec);
                r.description = stored.description;
                texts(&r)
            })
    });
    past.chain(state.resources.iter().flat_map(texts)).collect()
}

pub(super) fn shown_change(before: Option<&Resource>, after: Option<&Resource>) -> Change {
    let side = |r: Option<&Resource>| {
        r.map(|r| {
            let r = resources::redacted(r);
            serde_json::to_value(Stored {
                ord: r.ord,
                description: r.description,
                spec: r.spec,
            })
            .expect("JSON")
        })
    };
    let r = after.or(before).expect("a change has a side");
    Change {
        kind: r.kind,
        id: r.id.clone(),
        before: side(before),
        after: side(after),
    }
}
