//! What the requests of each day used and would have cost. It is saved like the key counts:
//! under the owner gate and in the published snapshot, but in no configuration revision or export.
use super::*;

impl ConfigStore {
    /// Every saved day by its date, as JSON.
    pub(crate) fn usage_days(&self) -> BTreeMap<String, Arc<str>> {
        self.current().usage_days.clone()
    }

    /// Replaces the `changed` days and deletes those before `first`.
    pub(crate) fn save_usage_days(&self, changed: BTreeMap<String, Arc<str>>, first: &str) -> anyhow::Result<()> {
        let mut pending = self.writer()?;
        let mut candidate = self.current().as_ref().clone();
        candidate.usage_days.extend(changed);
        candidate.usage_days.retain(|day, _| day.as_str() >= first);
        self.accept(candidate, &mut pending)
    }
}
