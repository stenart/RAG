//! Private per-database work journal. Its commits are independent of publication.
//! Every saved chunk belongs to a verified revision. No scan cursor is trusted
//! across processes because the directory or a paginated inventory may change.
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde::Serialize;
use std::{
    fs,
    path::{Path, PathBuf},
};

use crate::{
    Config,
    chunk::Chunker,
    extract::Section,
    model::Remote,
    progress::{IndexStage, Progress},
    watch,
};

const APPLICATION: i32 = 0x5241474a;
const SCHEMA: &str = "
PRAGMA application_id=0x5241474a;
CREATE TABLE job(
 id INTEGER PRIMARY KEY CHECK(id=1), run TEXT NOT NULL, signature TEXT NOT NULL,
 rebuild INTEGER NOT NULL, skip_errors INTEGER NOT NULL, stage TEXT NOT NULL, batches INTEGER NOT NULL DEFAULT 0, total INTEGER, processed INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE docs(
 id INTEGER PRIMARY KEY, source TEXT NOT NULL, identity TEXT NOT NULL, digest TEXT NOT NULL,
 done INTEGER NOT NULL DEFAULT 0, UNIQUE(source,identity)
);
CREATE TABLE parts(
 doc INTEGER NOT NULL REFERENCES docs(id) ON DELETE CASCADE,
 n INTEGER NOT NULL, location TEXT NOT NULL, first INTEGER NOT NULL, last INTEGER NOT NULL,
 content TEXT NOT NULL, vector BLOB, PRIMARY KEY(doc,n)
) WITHOUT ROWID;";

#[derive(Debug, Serialize)]
pub struct Status {
    pub completed: usize,
    pub batches: usize,
    pub total: Option<usize>,
    pub processed: usize,
    pub stage: String,
    pub rebuild: bool,
    pub resumable: bool,
}

/// A manual refresh has saved its work. Keep the error chain intact so that
/// observers can report the underlying cause without parsing the message.
#[derive(Debug)]
pub struct Interrupted(pub(crate) Option<(usize, usize)>);

impl std::fmt::Display for Interrupted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Index interrupted. Progress saved")?;
        if let Some((completed, batches)) = self.0 {
            write!(f, " ({completed} documents, {batches} embedding batches)")?;
        }
        write!(f, ". Run rust-rag index --resume")
    }
}

pub(crate) fn directory(database: &Path) -> Result<PathBuf> {
    let path = if database.try_exists()? {
        database.canonicalize()?
    } else {
        let dir = database.parent().context("missing database parent")?;
        dir.canonicalize()?
            .join(database.file_name().context("missing database filename")?)
    };
    let hash = blake3::hash(path.as_os_str().as_encoded_bytes());
    Ok(path.with_file_name(format!(".rust-rag-work-{}", &hash.to_hex()[..24])))
}

pub(crate) struct Lock {
    _guard: fs::File,
    pub dir: PathBuf,
}

/// Path-free so the same diagnosis can go to progress and watch observers.
#[derive(Debug)]
pub(crate) enum WriterLockError {
    Busy,
    Unavailable,
}

impl std::fmt::Display for WriterLockError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Busy => "index refresh already running for this database. Wait for the active index or watch refresh to finish and retry",
            Self::Unavailable => "cannot acquire the index writer lock. Check write permissions and file locking support in the database directory",
        })
    }
}

impl Lock {
    pub fn acquire(cfg: &Config) -> Result<Self> {
        let db = &cfg.paths.database;
        fs::create_dir_all(db.parent().context("missing database directory")?)?;
        let dir = directory(db)?;
        if !dir.try_exists()? {
            let builder = &mut fs::DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            if let Err(e) = builder.create(&dir)
                && e.kind() != std::io::ErrorKind::AlreadyExists
            {
                return Err(e.into());
            }
        }
        let info = dir.symlink_metadata()?;
        ensure!(info.is_dir(), "unsafe checkpoint directory");
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            ensure!(
                info.mode() & 0o077 == 0,
                "checkpoint directory must be private"
            );
        }
        let path = dir.join("writer.lock");
        ensure!(!path.is_symlink(), "unsafe index lock");
        // Windows cannot lock an append-only handle. Opening an existing
        // lock file must neither truncate it nor replace its identity.
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&path)
            .with_context(|| format!("cannot open {}", path.display()))
            .context(WriterLockError::Unavailable)?;
        match file.try_lock() {
            Ok(()) => {}
            Err(fs::TryLockError::WouldBlock) => anyhow::bail!(WriterLockError::Busy),
            Err(fs::TryLockError::Error(e)) => {
                return Err(e)
                    .with_context(|| format!("cannot lock {}", path.display()))
                    .context(WriterLockError::Unavailable);
            }
        }
        Ok(Self { _guard: file, dir })
    }
}

fn flags(write: bool) -> OpenFlags {
    let f = if write {
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE
    } else {
        OpenFlags::SQLITE_OPEN_READ_ONLY
    };
    f | OpenFlags::SQLITE_OPEN_NOFOLLOW
}

fn published(live: &Connection, run: &str) -> Result<bool> {
    let exists: bool = live.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='published_runs')",
        [],
        |r| r.get(0),
    )?;
    Ok(exists
        && live.query_row(
            "SELECT EXISTS(SELECT 1 FROM published_runs WHERE run=?1)",
            [run],
            |r| r.get(0),
        )?)
}

/// Only expose counts, never checkpoint contents or source identifiers.
pub fn status(cfg: &Config) -> Result<Option<Status>> {
    let path = &cfg.paths.database;
    if !path.parent().is_some_and(Path::is_dir) {
        return Ok(None);
    }
    let dir = directory(path)?;
    if !dir.try_exists()? || !dir.symlink_metadata()?.is_dir() {
        return Ok(None);
    }
    let file = dir.join("manual.sqlite3");
    if !file.try_exists()? {
        return Ok(None);
    }
    let db = Connection::open_with_flags(file, flags(false))?;
    ensure!(
        db.pragma_query_value(None, "application_id", |r| r.get::<_, i32>(0))? == APPLICATION,
        "invalid checkpoint"
    );
    let job = db
        .query_row(
            "SELECT run,signature,stage,batches,rebuild,
                (SELECT count(*) FROM docs WHERE done=1),total,processed FROM job",
            [],
            |r| {
                let report = Status {
                    stage: r.get(2)?,
                    batches: r.get(3)?,
                    rebuild: r.get(4)?,
                    completed: r.get(5)?,
                    total: r.get(6)?,
                    processed: r.get(7)?,
                    resumable: false,
                };
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, report))
            },
        )
        .optional()?;
    let Some((run, sig, mut report)) = job else {
        return Ok(None);
    };
    if path.try_exists()? && published(&crate::store::open(path, false)?, &run)? {
        return Ok(None);
    }
    report.resumable = cfg.signature(cfg.tokenizer_bytes()?.as_deref())? == sig;
    Ok(Some(report))
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Mode<'a> {
    Manual,
    Resume,
    Watch(&'a str),
}

pub(crate) struct Journal {
    db: Connection,
    file: PathBuf,
    pub rebuild: bool,
    pub skip_errors: bool,
    pub resumed: bool,
    run: String,
    scope: String,
}

impl Journal {
    pub fn open(
        lock: &Lock,
        live: &Connection,
        mode: Mode<'_>,
        signature: &str,
        rebuild: bool,
        skip_errors: bool,
    ) -> Result<Self> {
        let scope = match mode {
            Mode::Watch(s) => format!("watch-{}", blake3::hash(s.as_bytes()).to_hex()),
            Mode::Manual | Mode::Resume => "manual".to_owned(),
        };
        let file = lock.dir.join(format!("{scope}.sqlite3"));
        let exists = file.try_exists()?;
        ensure!(
            mode != Mode::Resume || exists,
            "no unfinished index to resume. Run rust-rag index"
        );
        ensure!(!file.is_symlink(), "unsafe checkpoint path");
        let db = Connection::open_with_flags(&file, flags(true))?;
        db.pragma_update(None, "foreign_keys", true)?;
        db.pragma_update(None, "trusted_schema", false)?;
        db.pragma_update(None, "synchronous", "FULL")?;
        if !exists || db.pragma_query_value(None, "page_count", |r| r.get::<_, usize>(0))? == 0 {
            let tx = db.unchecked_transaction()?;
            tx.execute_batch(SCHEMA)?;
            tx.commit()?;
        }
        ensure!(
            db.pragma_query_value(None, "application_id", |r| r.get::<_, i32>(0))? == APPLICATION,
            "invalid index checkpoint"
        );
        if mode != Mode::Manual
            && let Some((run, sig, original_rebuild, original_skip)) = db
                .query_row(
                    "SELECT run,signature,rebuild,skip_errors FROM job",
                    [],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, bool>(2)?,
                            r.get::<_, bool>(3)?,
                        ))
                    },
                )
                .optional()?
        {
            if sig == signature && !published(live, &run)? {
                return Ok(Self {
                    db,
                    file,
                    rebuild: original_rebuild,
                    skip_errors: skip_errors || original_skip,
                    resumed: true,
                    run,
                    scope,
                });
            }
            ensure!(
                mode != Mode::Resume,
                "index already published or incompatible checkpoint. Run rust-rag index to start a new incremental refresh"
            );
        }
        ensure!(
            mode != Mode::Resume,
            "no unfinished index to resume. Run rust-rag index"
        );
        let tx = db.unchecked_transaction()?;
        tx.execute_batch("DELETE FROM docs; DELETE FROM job;")?;
        let run = tx.query_row(
            "INSERT INTO job(id,run,signature,rebuild,skip_errors,stage)
            VALUES(1,hex(randomblob(16)),?1,?2,?3,'scanning') RETURNING run",
            params![signature, rebuild, skip_errors],
            |r| r.get(0),
        )?;
        tx.commit()?;
        Ok(Self {
            db,
            file,
            rebuild,
            skip_errors,
            resumed: false,
            run,
            scope,
        })
    }

    pub fn inventory(&self, total: usize) -> Result<()> {
        let tx = self.db.unchecked_transaction()?;
        if self.resumed {
            // Count only documents revalidated against this inventory. Keep
            // the parts themselves available for recovery by identity/digest.
            tx.execute("UPDATE docs SET done=0 WHERE done<>0", [])?;
        }
        tx.execute(
            "UPDATE job SET stage='indexing', total=?1, processed=0",
            [total],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn failed(&self, progress: &Progress<'_>) {
        let _ = self.db.execute(
            "UPDATE job SET stage=?1, processed=?2",
            params![
                format!("{:?}", progress.stage).to_lowercase(),
                progress.completed
            ],
        );
    }

    pub fn mark_published(&self, live: &Connection) -> Result<()> {
        live.execute(
            "INSERT OR REPLACE INTO published_runs(scope,run) VALUES(?1,?2)",
            [&self.scope, &self.run],
        )?;
        Ok(())
    }

    pub fn finish(self) {
        // The atomic publication marker makes an interrupted cleanup harmless.
        drop(self.db);
        if fs::remove_file(self.file).is_err() {
            tracing::warn!("could not remove published checkpoint");
        }
    }

    pub fn find(&self, source: &str, key: &str, digest: &str) -> Result<Option<i64>> {
        if !self.resumed {
            return Ok(None);
        }
        Ok(self
            .db
            .query_row(
                "SELECT id FROM docs WHERE source=?1 AND identity=?2 AND digest=?3",
                params![source, key, digest],
                |r| r.get(0),
            )
            .optional()?)
    }

    fn stage(
        &self,
        source: &str,
        key: &str,
        digest: &str,
        write: impl FnOnce(&Connection, i64) -> Result<()>,
    ) -> Result<i64> {
        let tx = self.db.unchecked_transaction()?;
        tx.execute(
            "INSERT OR REPLACE INTO docs(source,identity,digest) VALUES(?1,?2,?3)",
            [source, key, digest],
        )?;
        let doc = tx.last_insert_rowid();
        write(&tx, doc)?;
        tx.commit()?;
        Ok(doc)
    }

    pub fn extract(
        &self,
        source: &str,
        key: &str,
        digest: &str,
        chunker: &Chunker,
        sections: Vec<Section>,
    ) -> Result<i64> {
        self.stage(source, key, digest, |tx, doc| {
            let mut insert = tx.prepare(
                "INSERT INTO parts(doc,n,location,first,last,content) VALUES(?1,?2,?3,?4,?5,?6)",
            )?;
            let mut n = 0usize;
            for section in sections {
                for part in chunker.split(&section.text)? {
                    insert.execute(params![
                        doc,
                        n,
                        section.location,
                        part.start_line,
                        part.end_line,
                        part.text
                    ])?;
                    n += 1;
                }
            }
            Ok(())
        })
    }

    /// Embedding model changes can reuse extracted, already chunked text.
    pub fn copy_text(
        &self,
        source: &str,
        key: &str,
        digest: &str,
        live: &Connection,
        file: i64,
    ) -> Result<i64> {
        self.stage(source, key, digest, |tx, doc| {
            let mut insert = tx.prepare(
                "INSERT INTO parts(doc,n,location,first,last,content) VALUES(?1,?2,?3,?4,?5,?6)",
            )?;
            let mut stmt = live.prepare(
                "SELECT location,start_line,end_line,text FROM chunks WHERE file_id=?1 ORDER BY id",
            )?;
            let mut rows = stmt.query([file])?;
            let mut n = 0;
            while let Some(row) = rows.next()? {
                insert.execute(params![
                    doc,
                    n,
                    row.get::<_, rusqlite::types::Value>(0)?,
                    row.get::<_, rusqlite::types::Value>(1)?,
                    row.get::<_, rusqlite::types::Value>(2)?,
                    row.get::<_, rusqlite::types::Value>(3)?
                ])?;
                n += 1;
            }
            Ok(())
        })
    }

    fn save_vectors(
        &self,
        doc: i64,
        indices: &[usize],
        batch: &[(usize, String)],
        vectors: &[Vec<f32>],
        received: bool,
    ) -> Result<()> {
        let tx = self.db.unchecked_transaction()?;
        {
            let mut stmt =
                tx.prepare("UPDATE parts SET vector=?1 WHERE doc=?2 AND n=?3 AND vector IS NULL")?;
            for (&i, vector) in indices.iter().zip(vectors) {
                let blob: Vec<_> = vector.iter().flat_map(|x| x.to_le_bytes()).collect();
                stmt.execute(params![blob, doc, batch[i].0])?;
            }
        }
        if received {
            tx.execute("UPDATE job SET batches=batches+1", [])?;
        }
        tx.commit()?;
        Ok(())
    }

    /// The main transaction only sees completed items. Uncommitted text and
    /// validated vectors stay resumable even with the model cache disabled.
    pub fn publish(
        &self,
        doc: i64,
        file: i64,
        writer: &mut Writer<'_>,
        path: &Path,
        progress: &mut Progress<'_>,
    ) -> Result<()> {
        let total: usize =
            self.db
                .query_row("SELECT count(*) FROM parts WHERE doc=?1", [doc], |r| {
                    r.get(0)
                })?;
        let mut written = 0;
        if let Some(remote) = &writer.remote {
            let (count, min, max): (usize, Option<usize>, Option<usize>) = self.db.query_row(
                "SELECT count(vector), min(length(vector)), max(length(vector))
                 FROM parts WHERE doc=?1",
                [doc],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?;
            if let Some(size) = min {
                ensure!(
                    size > 0
                        && size % 4 == 0
                        && min == max
                        && writer.dimension.is_none_or(|d| d == size / 4),
                    "incompatible saved embeddings"
                );
                writer.dimension = Some(size / 4);
                progress.recovered_vectors += count;
                progress.chunks += count;
                written = count;
            }
            let mut next = 0;
            while written < total {
                if watch::cancelled() {
                    watch::check_cancelled()?;
                }
                let pending = self
                    .db
                    .prepare_cached(
                        "SELECT n,content FROM parts WHERE doc=?1 AND n>=?2
                     AND vector IS NULL ORDER BY n LIMIT ?3",
                    )?
                    .query_map(params![doc, next, writer.batch], |r| {
                        Ok((r.get::<_, usize>(0)?, r.get::<_, String>(1)?))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                next = pending.last().context("missing checkpoint chunks")?.0 + 1;
                let texts: Vec<_> = pending.iter().map(|(_, s)| s.as_str()).collect();
                progress.fraction = written as f64 / total as f64;
                progress.update(IndexStage::Embedding, Some(path), None);
                let mut saved = 0;
                let vectors =
                    remote.embed_observed(&texts, &mut writer.dimension, |indices, values| {
                        self.save_vectors(doc, indices, &pending, values, true)?;
                        saved += indices.len();
                        Ok(())
                    })?;
                if saved != pending.len() {
                    let all = (0..pending.len()).collect::<Vec<_>>();
                    self.save_vectors(doc, &all, &pending, &vectors, false)?;
                }
                progress.chunks += pending.len();
                written += pending.len();
                if written < total {
                    progress.fraction = written as f64 / total as f64;
                    progress.update(IndexStage::Writing, Some(path), None);
                }
            }
        } else {
            progress.chunks += total;
        }
        let mut insert = writer.live.prepare_cached(
            "INSERT INTO chunks(file_id,location,start_line,end_line,text,embedding)
             VALUES(?1,?2,?3,?4,?5,?6)",
        )?;
        let mut select = self.db.prepare_cached(
            "SELECT location,first,last,content,vector FROM parts WHERE doc=?1 ORDER BY n",
        )?;
        let mut rows = select.query([doc])?;
        while let Some(row) = rows.next()? {
            insert.execute(params![
                file,
                row.get::<_, rusqlite::types::Value>(0)?,
                row.get::<_, rusqlite::types::Value>(1)?,
                row.get::<_, rusqlite::types::Value>(2)?,
                row.get::<_, rusqlite::types::Value>(3)?,
                row.get::<_, rusqlite::types::Value>(4)?
            ])?;
        }
        let tx = self.db.unchecked_transaction()?;
        tx.execute("UPDATE docs SET done=1 WHERE id=?1", [doc])?;
        tx.execute("UPDATE job SET processed=?1", [progress.completed + 1])?;
        tx.commit()?;
        Ok(())
    }
}

pub(crate) struct Writer<'a> {
    pub live: &'a Connection,
    pub remote: Option<Remote>,
    pub dimension: Option<usize>,
    pub batch: usize,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn writer_lock_has_read_access_and_preserves_existing_contents() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut cfg = Config::default();
        cfg.paths.database = root.path().join("knowledge.sqlite3");
        let lock_path = Lock::acquire(&cfg)?.dir.join("writer.lock");
        fs::write(&lock_path, b"existing")?;

        // Append-only descriptors cannot be locked on Windows. Reading the
        // same handle catches a regression even on hosts where flock succeeds.
        let lock = Lock::acquire(&cfg)?;
        let mut contents = String::new();
        (&lock._guard).read_to_string(&mut contents)?;
        assert_eq!(contents, "existing");
        Ok(())
    }

    #[test]
    fn inaccessible_lock_reports_io_failure_without_claiming_another_writer() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut cfg = Config::default();
        cfg.paths.database = root.path().join("knowledge.sqlite3");
        let file = Lock::acquire(&cfg)?.dir.join("writer.lock");
        fs::remove_file(&file)?;
        fs::create_dir(&file)?;
        let error = Lock::acquire(&cfg).err().context("unexpected writer")?;
        assert!(error.is::<std::io::Error>());
        let safe = crate::diagnostics::index_error(&error);
        assert!(safe.contains("permissions"));
        assert!(!safe.contains("already running"));
        assert!(!safe.contains("writer.lock"));
        Ok(())
    }
}
