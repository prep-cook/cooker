//! The rows of `dashboard_passkey`, by their management id.
use std::collections::BTreeMap;

use rusqlite::{Connection, params};

/// One passkey of the dashboard's administrator. It holds no private key: that stays in the
/// authenticator. No `Debug`, so that no log line can hold a credential id.
#[derive(Clone, PartialEq, Eq)]
pub struct Passkey {
    /// The id management shows; unrelated to `credential_id`.
    pub id: String,
    /// The host name the passkey was enrolled for.
    pub rp_id: String,
    pub credential_id: Vec<u8>,
    pub user_handle: Vec<u8>,
    pub label: String,
    /// The layout of `record`.
    pub record_version: u32,
    /// JSON of the public credential: key, algorithm, counter and backup flags.
    pub record: String,
    pub created_at: String,
    /// 1 when added. A sign-in rewrites `record` and leaves this alone.
    pub rev: u64,
}

pub(super) fn read(conn: &Connection) -> rusqlite::Result<BTreeMap<String, Passkey>> {
    let mut query = conn.prepare(
        "SELECT id, rp_id, credential_id, user_handle, label, record_version, record, created_at, rev \
         FROM dashboard_passkey ORDER BY id",
    )?;
    let rows = query.query_map([], |r| {
        Ok(Passkey {
            id: r.get(0)?,
            rp_id: r.get(1)?,
            credential_id: r.get(2)?,
            user_handle: r.get(3)?,
            label: r.get(4)?,
            record_version: r.get(5)?,
            record: r.get(6)?,
            created_at: r.get(7)?,
            rev: r.get::<_, i64>(8)? as u64,
        })
    })?;
    rows.map(|row| row.map(|passkey| (passkey.id.clone(), passkey)))
        .collect()
}

pub(super) fn write(conn: &Connection, passkeys: &BTreeMap<String, Passkey>) -> anyhow::Result<()> {
    let mut insert = conn.prepare(
        "INSERT INTO dashboard_passkey\
         (id,rp_id,credential_id,user_handle,label,record_version,record,created_at,rev) \
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
    )?;
    for passkey in passkeys.values() {
        insert.execute(params![
            passkey.id,
            passkey.rp_id,
            passkey.credential_id,
            passkey.user_handle,
            passkey.label,
            passkey.record_version,
            passkey.record,
            passkey.created_at,
            i64::try_from(passkey.rev)?
        ])?;
    }
    Ok(())
}
