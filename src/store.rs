use std::{fs, path::Path, time::Duration};

use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior};

const APP_ID: i32 = 0x52414731;
// Keep snapshots readable with the same query schema, but impossible to open
// for indexing, including from earlier CLI versions that know only APP_ID.
pub(crate) const SNAPSHOT_ID: i32 = 0x52414753;

pub(crate) struct Metadata {
    pub signature: String,
    pub dimension: Option<usize>,
    pub snapshot: bool,
}

pub(crate) fn is_snapshot(db: &Connection) -> Result<bool> {
    let id: i32 = db.pragma_query_value(None, "application_id", |r| r.get(0))?;
    Ok(id == SNAPSHOT_ID)
}

pub(crate) fn open(path: &Path, write: bool) -> Result<Connection> {
    let mut db = if write {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
        }
        Connection::open(path)
    } else {
        Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
    }
    .with_context(|| {
        format!(
            "cannot open index {}. Run rust-rag index to create it",
            path.display()
        )
    })?;
    db.busy_timeout(Duration::from_secs(10))?;
    db.pragma_update(None, "foreign_keys", true)?;
    let id: i32 = db.pragma_query_value(None, "application_id", |r| r.get(0))?;
    if write && id == 0 {
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let empty: bool =
            tx.query_row("SELECT NOT EXISTS(SELECT 1 FROM sqlite_schema)", [], |r| {
                r.get(0)
            })?;
        ensure!(
            empty,
            "refusing to modify unrelated database {}",
            path.display()
        );
        tx.execute_batch(include_str!("schema.sql"))?;
        tx.commit()?;
    } else if id == SNAPSHOT_ID {
        ensure!(!write, "cannot index a read-only snapshot");
        db.pragma_update(None, "trusted_schema", false)?;
    } else {
        ensure!(
            id == APP_ID,
            "{} is not a Rust RAG database",
            path.display()
        );
    }
    let version: i32 = db.pragma_query_value(None, "user_version", |r| r.get(0))?;
    ensure!(
        version == 1,
        "unsupported index format {version}. Choose a new database path"
    );
    if write {
        // Readers can still search the last committed snapshot during a refresh.
        db.pragma_update(None, "journal_mode", "WAL")?;
    }
    Ok(db)
}

pub(crate) fn metadata(db: &Connection) -> Result<Option<Metadata>> {
    let snapshot = is_snapshot(db)?;
    Ok(db
        .query_row(
            "SELECT signature, dimension FROM metadata WHERE id = 1",
            [],
            |r| {
                Ok(Metadata {
                    signature: r.get(0)?,
                    dimension: r.get(1)?,
                    snapshot,
                })
            },
        )
        .optional()?)
}

pub(crate) fn counts(db: &Connection) -> Result<(usize, usize)> {
    Ok(db.query_row(
        "SELECT (SELECT count(*) FROM files), (SELECT count(*) FROM chunks)",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?)
}
