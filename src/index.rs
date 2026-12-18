use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    time::Instant,
};

use anyhow::{Context, Result};
use rusqlite::{Connection, TransactionBehavior, params};
use serde::Serialize;

use crate::{
    chunk::{Chunk, Chunker},
    config::Config,
    extract::read_bytes,
    incremental::{self, Previous},
    model::Remote,
    progress::{IndexProgress, IndexStage, Progress},
    scan, store,
};

#[derive(Debug, Serialize, Default)]
pub struct IndexReport {
    pub updated: usize,
    pub unchanged: usize,
    /// Local files that required no read, hash, extraction or model call.
    pub metadata_reused: usize,
    pub removed: usize,
    pub chunks: usize,
    pub oversized: Vec<PathBuf>,
    pub skipped: Vec<Skipped>,
}

#[derive(Debug, Serialize)]
pub struct Skipped {
    pub path: PathBuf,
    pub error: String,
}

enum Input<'a> {
    Local(&'a Path),
    #[cfg(feature = "confluence")]
    Page(&'a crate::confluence::Page),
}

impl Input<'_> {
    fn path(&self) -> &Path {
        match self {
            Self::Local(path) => path,
            #[cfg(feature = "confluence")]
            Self::Page(page) => Path::new(&page.path),
        }
    }
}

struct Writer<'a> {
    db: &'a Connection,
    remote: Option<Remote>,
    dimension: Option<usize>,
    batch_size: usize,
}

impl Writer<'_> {
    fn insert(
        &mut self,
        file_id: i64,
        location: &str,
        chunks: &[Chunk],
        mut batch_update: impl FnMut(IndexStage, usize),
    ) -> Result<()> {
        let mut stmt = self.db.prepare_cached(
            "INSERT INTO chunks(file_id, location, start_line, end_line, text, embedding)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        )?;
        for batch in chunks.chunks(self.batch_size) {
            let vectors = if let Some(remote) = &self.remote {
                batch_update(IndexStage::Embedding, 0);
                let inputs: Vec<_> = batch.iter().map(|c| c.text.as_str()).collect();
                Some(remote.embed(&inputs, &mut self.dimension)?)
            } else {
                None
            };
            for (i, c) in batch.iter().enumerate() {
                let blob: Option<Vec<u8>> = vectors
                    .as_ref()
                    .map(|v| v[i].iter().flat_map(|x| x.to_le_bytes()).collect());
                stmt.execute(params![
                    file_id,
                    location,
                    c.start_line,
                    c.end_line,
                    c.text,
                    blob
                ])?;
            }
            batch_update(IndexStage::Writing, batch.len());
        }
        Ok(())
    }
}

pub(crate) fn refresh(
    cfg: &Config,
    rebuild: bool,
    skip_errors: bool,
    notify: &mut dyn FnMut(IndexProgress<'_>),
) -> Result<IndexReport> {
    let _span =
        tracing::info_span!("index", rebuild, skip_errors, vectors = cfg.vectors()).entered();
    let mut progress = Progress::new(notify);
    tracing::info!("starting index refresh");
    // Run in a separate frame so a failed transaction is dropped before we
    // notify the observer. No successful completion is emitted before commit.
    let result = run(cfg, rebuild, skip_errors, &mut progress);
    match &result {
        Ok(report) => {
            tracing::info!(
                updated = report.updated,
                unchanged = report.unchanged,
                removed = report.removed,
                skipped = report.skipped.len(),
                chunks = report.chunks,
                "index committed"
            );
            progress.update(IndexStage::Done, None, None);
        }
        Err(_) => {
            tracing::error!(stage = ?progress.stage, completed = progress.completed,
                total = progress.total, "index refresh failed");
            progress.errors += 1;
            progress.update(IndexStage::Failed, None, None);
        }
    }
    result
}

fn run(
    cfg: &Config,
    rebuild: bool,
    skip_errors: bool,
    progress: &mut Progress<'_>,
) -> Result<IndexReport> {
    progress.update(IndexStage::Scanning, None, None);
    let bytes = cfg.tokenizer_bytes()?;
    let signature = cfg.signature(bytes.as_deref())?;
    let chunker = Chunker::new(bytes.as_deref(), cfg.chunking.size, cfg.chunking.overlap)?;
    let plan = scan::discover(cfg, |eligible, oversized| {
        progress.total = eligible;
        progress.oversized = oversized;
        progress.update(IndexStage::Scanning, None, None);
    })?;
    progress.total = plan.files.len();
    progress.oversized = plan.oversized.len();
    let inputs = plan.files.iter().map(|path| Input::Local(path));
    #[cfg(feature = "confluence")]
    let mut wiki = cfg
        .confluence
        .enabled
        .then(|| crate::confluence::Wiki::open(cfg))
        .transpose()?;
    #[cfg(feature = "confluence")]
    let pages = if let Some(client) = &mut wiki {
        tracing::info!("listing Confluence pages");
        client.list(cfg, |count| {
            progress.total = plan.files.len() + count;
            progress.update(IndexStage::Scanning, None, None);
        })?
    } else {
        Vec::new()
    };
    #[cfg(feature = "confluence")]
    let inputs = inputs.chain(pages.iter().map(Input::Page));
    progress.update(IndexStage::Preparing, None, None);
    for path in &plan.oversized {
        progress.update(
            IndexStage::Preparing,
            Some(path),
            Some("exceeds files.max_bytes"),
        );
    }
    let remote = cfg
        .vectors()
        .then(|| Remote::for_index(cfg, rebuild))
        .transpose()?;
    let mut db = store::open(&cfg.paths.database, true)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let meta = store::metadata(&tx)?;
    let reuse = !rebuild && meta.as_ref().is_some_and(|m| m.signature == signature);
    let mut writer = Writer {
        db: &tx,
        remote,
        dimension: meta.filter(|_| reuse).and_then(|m| m.dimension),
        batch_size: cfg.embedding_batch_size,
    };
    // Added lazily inside the refresh transaction. An existing v1 database
    // remains searchable while a first pass seeds its metadata cache.
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS file_stamps (
        file_id INTEGER PRIMARY KEY REFERENCES files(id) ON DELETE CASCADE,
        stamp TEXT NOT NULL
    )",
    )?;
    let mut old = tx
        .prepare(
            "SELECT f.path, f.id, f.digest, s.stamp FROM files f
                  LEFT JOIN file_stamps s ON s.file_id = f.id",
        )?
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                Previous {
                    id: r.get(1)?,
                    digest: r.get(2)?,
                    stamp: r.get(3)?,
                },
            ))
        })?
        .collect::<rusqlite::Result<HashMap<_, _>>>()?;
    let mut report = IndexReport {
        oversized: plan.oversized,
        ..Default::default()
    };

    tracing::debug!(
        reuse,
        previous_files = old.len(),
        "index transaction opened"
    );
    progress.start_files();
    for input in inputs {
        let _file = tracing::debug_span!("file", number = progress.completed + 1).entered();
        let started = Instant::now();
        let path = input.path();
        progress.update(IndexStage::Indexing, Some(path), None);
        let name = path.to_str().context("non-UTF-8 path")?;
        let previous = old.get(name).filter(|_| reuse);
        let changed = match input {
            Input::Local(path) => {
                let content = incremental::inspect(
                    &tx,
                    path,
                    previous,
                    cfg.files.max_bytes,
                    cfg.files.fast_incremental,
                    &mut report.metadata_reused,
                )
                .with_context(|| format!("cannot read {name}"))?;
                if let Some(content) = content {
                    tracing::debug!(bytes = content.bytes.len(), "extracting document");
                    match read_bytes(path, &content.bytes) {
                        Ok(sections) => Some((content.digest, content.stamp, sections)),
                        Err(error) if skip_errors => {
                            // Leave this path in 'old' so stale chunks cannot survive.
                            let error = format!("{error:#}");
                            tracing::warn!("skipping document after extraction error");
                            progress.finish_file(path, Some(&error));
                            report.skipped.push(Skipped {
                                path: path.to_owned(),
                                error,
                            });
                            continue;
                        }
                        Err(error) => {
                            tracing::error!("document extraction failed");
                            return Err(error).with_context(|| format!(
                                "cannot extract {name} (use --skip-errors to omit unreadable documents)"));
                        }
                    }
                } else {
                    None
                }
            }
            #[cfg(feature = "confluence")]
            Input::Page(page) if previous.is_some_and(|p| p.digest == page.digest) => None,
            #[cfg(feature = "confluence")]
            Input::Page(page) => {
                // Partial syncs must roll back, even with --skip-errors.
                let client = wiki.as_mut().context("missing Confluence connector")?;
                Some((page.digest.clone(), None, client.fetch(page)?))
            }
        };
        let Some((digest, stamp, sections)) = changed else {
            old.remove(name);
            report.unchanged += 1;
            progress.finish_file(path, None);
            continue;
        };
        if old.remove(name).is_some() {
            tx.execute("DELETE FROM files WHERE path = ?1", [name])?;
        }
        tx.execute(
            "INSERT INTO files(path, digest) VALUES (?1, ?2)",
            [name, &digest],
        )?;
        let file_id = tx.last_insert_rowid();
        incremental::save(&tx, file_id, stamp.as_deref())?;
        let section_count = sections.len();
        let before = progress.chunks;
        for (section_index, section) in sections.into_iter().enumerate() {
            let chunks = chunker
                .split(&section.text)
                .with_context(|| format!("cannot chunk {name}"))?;
            tracing::trace!(
                section = section_index + 1,
                chunks = chunks.len(),
                "split section"
            );
            let mut written = 0;
            writer
                .insert(file_id, &section.location, &chunks, |stage, count| {
                    // There is no batch for an empty section.
                    written += count;
                    progress.chunks += count;
                    progress.fraction = (section_index as f64
                        + written as f64 / chunks.len() as f64)
                        / section_count as f64;
                    // finish_file will report the final batch with the file
                    // included in the completed count.
                    if progress.fraction < 1.0 {
                        progress.update(stage, Some(path), None);
                    }
                })
                .with_context(|| {
                    format!(
                        "cannot index {name} (section {}, {} chunks written in section)",
                        section_index + 1,
                        written
                    )
                })?;
        }
        report.updated += 1;
        tracing::debug!(
            sections = section_count,
            chunks = progress.chunks - before,
            elapsed_ms = started.elapsed().as_millis() as u64,
            "file staged"
        );
        progress.finish_file(path, None);
    }
    progress.update(IndexStage::Committing, None, None);
    tracing::debug!(
        removed = old.len(),
        "pruning stale files and committing index"
    );
    for path in old.keys() {
        tx.execute("DELETE FROM files WHERE path = ?1", [path])?;
    }
    report.removed = old.len();
    report.chunks = store::counts(&tx)?.1;
    let dimension = writer.dimension.filter(|_| report.chunks > 0);
    tx.execute(
        "INSERT OR REPLACE INTO metadata(id, signature, dimension) VALUES (1, ?1, ?2)",
        params![signature, dimension],
    )?;
    tx.commit()?;
    Ok(report)
}
