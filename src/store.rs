use std::{fs, path::Path, time::Duration};

use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior};

const APP_ID: i32 = 0x52414731;
const LIVE_VERSION: i32 = 2;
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

// SQLite cannot drop a column's UNIQUE constraint in place. Keep every file
// ID stable so chunks, FTS rows and incremental metadata survive the upgrade.
fn migrate_v1(db: &mut Connection) -> Result<()> {
    // DROP TABLE would otherwise cascade deletes into all dependent tables.
    // If migration fails, open() drops this connection after rolling back.
    db.pragma_update(None, "foreign_keys", false)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute_batch(
        "CREATE TABLE files_next (
             id INTEGER PRIMARY KEY, path TEXT NOT NULL, digest TEXT NOT NULL
         );
         INSERT INTO files_next(id,path,digest) SELECT id,path,digest FROM files;
         DROP TABLE files;
         ALTER TABLE files_next RENAME TO files;
         CREATE INDEX files_path ON files(path);",
    )?;
    let valid: bool = tx.query_row(
        "SELECT NOT EXISTS(SELECT 1 FROM pragma_foreign_key_check)",
        [],
        |r| r.get(0),
    )?;
    ensure!(valid, "index migration found invalid foreign keys");
    tx.pragma_update(None, "user_version", LIVE_VERSION)?;
    tx.commit()?;
    db.pragma_update(None, "foreign_keys", true)?;
    Ok(())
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
        tx.pragma_update(None, "user_version", LIVE_VERSION)?;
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
        matches!(version, 1 | LIVE_VERSION),
        "unsupported index format {version}. Choose a new database path"
    );
    if write {
        // Readers can still search the last committed snapshot during a refresh.
        db.pragma_update(None, "journal_mode", "WAL")?;
        if version == 1 {
            migrate_v1(&mut db).context("cannot upgrade index for overlapping source URLs")?;
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    fn legacy(path: &Path) -> Result<Connection> {
        let db = Connection::open(path)?;
        db.execute_batch(include_str!("schema.sql"))?;
        db.execute_batch(
            "DROP TABLE files;
             CREATE TABLE files(id INTEGER PRIMARY KEY, path TEXT NOT NULL UNIQUE, digest TEXT NOT NULL);
             CREATE TABLE file_sources(
                 file_id INTEGER PRIMARY KEY REFERENCES files(id) ON DELETE CASCADE,
                 source TEXT NOT NULL, identity TEXT NOT NULL, UNIQUE(source,identity));
             INSERT INTO files VALUES(17,'https://wiki.example/page','revision');
             INSERT INTO file_sources VALUES(17,'first','page');
             INSERT INTO chunks(id,file_id,location,start_line,end_line,text)
                 VALUES(42,17,'Overview',1,1,'juniper');",
        )?;
        Ok(db)
    }

    fn version(db: &Connection) -> Result<i32> {
        Ok(db.pragma_query_value(None, "user_version", |r| r.get(0))?)
    }

    #[test]
    fn upgrade_preserves_file_identity_search_and_cascades() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("legacy.sqlite3");
        drop(legacy(&path)?);
        assert_eq!(version(&open(&path, false)?)?, 1);
        let db = open(&path, true)?;
        assert_eq!(version(&db)?, LIVE_VERSION);
        let id: i64 = db.query_row(
            "SELECT c.id FROM terms JOIN chunks c ON c.id=terms.rowid
             JOIN files f ON f.id=c.file_id JOIN file_sources s ON s.file_id=f.id
             WHERE terms MATCH 'juniper' AND f.id=17 AND f.digest='revision'
                 AND s.source='first' AND s.identity='page'",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(id, 42);
        db.execute_batch(
            "INSERT INTO files VALUES(18,'https://wiki.example/page','other');
             INSERT INTO file_sources VALUES(18,'second','page');
             DELETE FROM files WHERE id=17;",
        )?;
        assert_eq!(counts(&db)?, (1, 0));
        let source: String = db.query_row("SELECT source FROM file_sources", [], |r| r.get(0))?;
        assert_eq!(source, "second");
        let hits: i64 = db.query_row(
            "SELECT count(*) FROM terms WHERE terms MATCH 'juniper'",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(hits, 0);
        Ok(())
    }

    #[test]
    fn failed_upgrade_leaves_legacy_schema_and_rows_intact() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("legacy.sqlite3");
        legacy(&path)?.execute_batch(
            "PRAGMA foreign_keys=OFF;
             INSERT INTO file_sources VALUES(99,'missing','dangling');",
        )?;
        assert!(open(&path, true).is_err());
        let db = Connection::open(&path)?;
        assert_eq!(version(&db)?, 1);
        assert_eq!(counts(&db)?, (1, 1));
        assert!(
            db.execute(
                "INSERT INTO files(path,digest) SELECT path,digest FROM files",
                []
            )
            .is_err()
        );
        Ok(())
    }
}
