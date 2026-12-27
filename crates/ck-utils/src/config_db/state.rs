//! Lossless accepted state. SQLite is a bootstrap decoder and fresh image
//! encoder, never a source for online business queries or candidates.
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use ck_config::resources::{Kind, Resource};
use rusqlite::{Connection, params};
use serde::Serialize;

use super::passkeys::{self, Passkey};
use super::schema::{all, initialize, stored_kind};

#[derive(Clone)]
pub struct Document {
    pub bytes: Arc<Vec<u8>>,
    pub rev: i64,
}

#[derive(Clone)]
pub struct HistoryChange {
    pub kind: Kind,
    pub id: String,
    pub before: Option<String>,
    pub after: Option<String>,
}

#[derive(Clone)]
pub struct State {
    pub resources: Arc<Vec<Resource>>,
    pub revisions: BTreeMap<u64, Arc<Revision>>,
    pub changes: BTreeMap<u64, Arc<Vec<HistoryChange>>>,
    pub documents: BTreeMap<String, Document>,
    pub metadata: BTreeMap<String, String>,
    pub cooldowns: BTreeMap<String, String>,
    /// What each client key with a limit has used, by its id.
    pub key_usage: BTreeMap<String, String>,
    /// What all requests of a day used and would have cost, by its date (`YYYY-MM-DD`).
    pub usage_days: BTreeMap<String, Arc<str>>,
    pub passkeys: BTreeMap<String, Passkey>,
}

impl State {
    /// Called only while bootstrapping (or explicitly seeding a test fixture).
    pub fn decode(conn: &Connection) -> anyhow::Result<Self> {
        let resources = Arc::new(all(conn)?);
        let mut query = conn.prepare("SELECT rev, at, actor, message, digest FROM revision ORDER BY rev")?;
        let revisions = query
            .query_map([], |r| {
                let rev = r.get::<_, i64>(0)? as u64;
                Ok((
                    rev,
                    Arc::new(Revision {
                        rev,
                        at: r.get(1)?,
                        actor: r.get(2)?,
                        message: r.get(3)?,
                        digest: r.get(4)?,
                    }),
                ))
            })?
            .collect::<Result<BTreeMap<_, _>, _>>()?;
        let mut changes: BTreeMap<u64, Arc<Vec<HistoryChange>>> = BTreeMap::new();
        let mut query = conn.prepare("SELECT rev, kind, id, before, after FROM change ORDER BY rev, kind, id")?;
        for row in query.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)? as u64,
                HistoryChange {
                    kind: stored_kind(&r.get::<_, String>(1)?)?,
                    id: r.get(2)?,
                    before: r.get(3)?,
                    after: r.get(4)?,
                },
            ))
        })? {
            let (rev, change) = row?;
            Arc::make_mut(changes.entry(rev).or_default()).push(change);
        }
        let mut query = conn.prepare("SELECT name, bytes, rev FROM credential_document ORDER BY name")?;
        let documents = query
            .query_map([], |r| {
                Ok((
                    r.get(0)?,
                    Document {
                        bytes: Arc::new(r.get(1)?),
                        rev: r.get(2)?,
                    },
                ))
            })?
            .collect::<Result<_, _>>()?;
        let mut query = conn.prepare("SELECT name, value FROM credential_meta ORDER BY name")?;
        let metadata = query
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<_, _>>()?;
        let mut query = conn.prepare("SELECT id, record FROM credential_cooldown ORDER BY id")?;
        let cooldowns = query
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<_, _>>()?;
        let mut query = conn.prepare("SELECT id, record FROM client_key_usage ORDER BY id")?;
        let key_usage = query
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<_, _>>()?;
        let mut query = conn.prepare("SELECT day, record FROM usage_day ORDER BY day")?;
        let usage_days = query
            .query_map([], |r| Ok((r.get(0)?, Arc::from(r.get::<_, String>(1)?))))?
            .collect::<Result<_, _>>()?;
        Ok(Self {
            resources,
            revisions,
            changes,
            documents,
            metadata,
            cooldowns,
            key_usage,
            usage_days,
            passkeys: passkeys::read(conn)?,
        })
    }

    pub fn rev(&self) -> u64 {
        self.revisions.last_key_value().map_or(0, |(rev, _)| *rev)
    }

    pub fn put_document(&mut self, name: String, bytes: Option<Vec<u8>>) {
        match bytes {
            Some(bytes) => {
                if self.documents.get(&name).is_some_and(|held| *held.bytes == bytes) {
                    return;
                }
                let rev = self.documents.get(&name).map_or(1, |held| held.rev + 1);
                self.documents.insert(
                    name,
                    Document {
                        bytes: Arc::new(bytes),
                        rev,
                    },
                );
            }
            None => {
                self.documents.remove(&name);
            }
        }
    }
}

/// One stored revision.
#[derive(Debug, Clone, Serialize)]
pub struct Revision {
    pub rev: u64,
    pub at: String,
    pub actor: String,
    pub message: String,
    pub digest: String,
}

impl State {
    pub fn encode(&self, destination: &Path) -> anyhow::Result<()> {
        anyhow::ensure!(
            std::fs::metadata(destination)?.len() == 0,
            "encoder output must be a new empty file"
        );
        let mut conn = Connection::open_with_flags(destination, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        initialize(&mut conn, true, true)?;
        #[cfg(any(test, feature = "testing"))]
        if let Some(directory) = destination.parent() {
            super::installation::run(directory, super::installation::Stage::Encoding)?;
        }
        self.write_rows(&mut conn)?;
        conn.close().map_err(|(_, error)| error)?;
        Ok(())
    }

    pub fn write_rows(&self, conn: &mut Connection) -> anyhow::Result<()> {
        let tx = conn.transaction()?;
        {
            let mut insert = tx.prepare(
                "INSERT INTO resource(kind,id,ord,spec,description,rev,created_rev) VALUES (?1,?2,?3,?4,?5,?6,?7)",
            )?;
            for resource in self.resources.iter() {
                insert.execute(params![
                    resource.kind.name(),
                    resource.id,
                    resource.ord,
                    resource.spec.to_string(),
                    resource.description,
                    i64::try_from(resource.rev)?,
                    i64::try_from(resource.created_rev)?
                ])?;
            }
        }
        {
            let mut insert = tx.prepare("INSERT INTO revision(rev,at,actor,message,digest) VALUES (?1,?2,?3,?4,?5)")?;
            for revision in self.revisions.values() {
                insert.execute(params![
                    i64::try_from(revision.rev)?,
                    revision.at,
                    revision.actor,
                    revision.message,
                    revision.digest
                ])?;
            }
        }
        {
            let mut insert = tx.prepare("INSERT INTO change(rev,kind,id,before,after) VALUES (?1,?2,?3,?4,?5)")?;
            for (rev, changes) in &self.changes {
                for change in changes.iter() {
                    insert.execute(params![
                        i64::try_from(*rev)?,
                        change.kind.name(),
                        change.id,
                        change.before,
                        change.after
                    ])?;
                }
            }
        }
        {
            let mut insert = tx.prepare("INSERT INTO credential_document(name,bytes,rev) VALUES (?1,?2,?3)")?;
            for (name, document) in &self.documents {
                insert.execute(params![name, document.bytes.as_slice(), document.rev])?;
            }
        }
        {
            let mut insert = tx.prepare("INSERT INTO credential_meta(name,value) VALUES (?1,?2)")?;
            for (name, value) in &self.metadata {
                insert.execute(params![name, value])?;
            }
        }
        {
            let mut insert = tx.prepare("INSERT INTO credential_cooldown(id,record) VALUES (?1,?2)")?;
            for (id, record) in &self.cooldowns {
                insert.execute(params![id, record])?;
            }
        }
        {
            let mut insert = tx.prepare("INSERT INTO client_key_usage(id,record) VALUES (?1,?2)")?;
            for (id, record) in &self.key_usage {
                insert.execute(params![id, record])?;
            }
        }
        {
            let mut insert = tx.prepare("INSERT INTO usage_day(day,record) VALUES (?1,?2)")?;
            for (day, record) in &self.usage_days {
                insert.execute(params![day, &**record])?;
            }
        }
        passkeys::write(&tx, &self.passkeys)?;
        tx.commit()?;
        Ok(())
    }
}
