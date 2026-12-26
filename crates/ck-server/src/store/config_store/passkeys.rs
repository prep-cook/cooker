//! The dashboard's passkeys. They are committed like credential documents: under the owner gate
//! and in the published snapshot, but in no configuration revision, export or import. Restoring
//! a configuration revision therefore neither removes a passkey nor brings one back.
use super::*;

pub const MAX_PASSKEYS: usize = 16;

/// A verified enrolment. The store adds the id, the creation time and the revision.
pub struct NewPasskey {
    pub rp_id: String,
    pub credential_id: Vec<u8>,
    pub user_handle: Vec<u8>,
    pub label: String,
    /// The layout of `record`.
    pub record_version: u32,
    /// JSON of the public credential.
    pub record: String,
}

impl ConfigStore {
    /// Oldest first.
    pub fn passkeys(&self) -> Vec<Passkey> {
        let mut passkeys: Vec<_> = self.current().passkeys.values().cloned().collect();
        passkeys.sort_by(|a, b| (&a.created_at, &a.id).cmp(&(&b.created_at, &b.id)));
        passkeys
    }

    pub fn add_passkey(&self, new: NewPasskey) -> Result<Passkey, CommitError> {
        if ck_config::sensitive::found(&new.label) {
            return Err(CommitError::sensitive(None, "/label".to_owned()));
        }
        self.write_passkeys(|passkeys| {
            if passkeys
                .values()
                .any(|held| held.rp_id == new.rp_id && held.credential_id == new.credential_id)
            {
                return Err(CommitError::new(
                    409,
                    "passkey_exists",
                    None,
                    "this passkey is already enrolled",
                ));
            }
            if passkeys.len() >= MAX_PASSKEYS {
                let message = format!("{MAX_PASSKEYS} passkeys are enrolled, the most allowed; delete one first");
                return Err(CommitError::new(409, "passkey_limit", None, message));
            }
            let passkey = Passkey {
                id: uuid::Uuid::new_v4().to_string(),
                rp_id: new.rp_id,
                credential_id: new.credential_id,
                user_handle: new.user_handle,
                label: new.label,
                record_version: new.record_version,
                record: new.record,
                created_at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                rev: 1,
            };
            passkeys.insert(passkey.id.clone(), passkey.clone());
            Ok(passkey)
        })
    }

    /// Replaces the public credential of the passkey at `rev`, as a sign-in does with its
    /// counter, and raises the revision.
    pub fn update_passkey(
        &self,
        id: &str,
        rev: u64,
        record_version: u32,
        record: String,
    ) -> Result<Passkey, CommitError> {
        self.write_passkeys(|passkeys| {
            let passkey = passkey_at(passkeys, id, rev)?;
            passkey.record_version = record_version;
            passkey.record = record;
            passkey.rev += 1;
            Ok(passkey.clone())
        })
    }

    pub fn delete_passkey(&self, id: &str, rev: u64) -> Result<(), CommitError> {
        self.write_passkeys(|passkeys| {
            passkey_at(passkeys, id, rev)?;
            passkeys.remove(id);
            Ok(())
        })
    }

    /// Success means the change is in the published snapshot. After an error the store still
    /// shows the state before it; as for every commit, a change that reached the recovery
    /// checkpoint is completed by the next write.
    fn write_passkeys<T>(
        &self,
        edit: impl FnOnce(&mut BTreeMap<String, Passkey>) -> Result<T, CommitError>,
    ) -> Result<T, CommitError> {
        let mut pending = self.writer().map_err(CommitError::db)?;
        let mut candidate = self.current().as_ref().clone();
        let edited = edit(&mut candidate.passkeys)?;
        self.accept(candidate, &mut pending).map_err(CommitError::db)?;
        Ok(edited)
    }
}

fn passkey_at<'a>(
    passkeys: &'a mut BTreeMap<String, Passkey>,
    id: &str,
    rev: u64,
) -> Result<&'a mut Passkey, CommitError> {
    let passkey = passkeys
        .get_mut(id)
        .ok_or_else(|| CommitError::new(404, "not_found", None, "no such passkey"))?;
    if passkey.rev != rev {
        return Err(CommitError::new(
            412,
            "precondition_failed",
            None,
            "the passkey changed since it was read",
        ));
    }
    Ok(passkey)
}
