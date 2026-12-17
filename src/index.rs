use std::{collections::HashMap, path::PathBuf};

use anyhow::{Context, Result};
use rusqlite::{Connection, TransactionBehavior, params};
use serde::Serialize;

use crate::{
    chunk::{Chunk, Chunker},
    config::Config,
    extract::read_bytes,
    model::Remote,
    scan, store,
};

#[derive(Debug, Serialize, Default)]
pub struct IndexReport {
    pub updated: usize,
    pub unchanged: usize,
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

struct Writer<'a> {
    db: &'a Connection,
    remote: Option<Remote>,
    dimension: Option<usize>,
    batch_size: usize,
}

impl Writer<'_> {
    fn insert(&mut self, file_id: i64, location: &str, chunks: &[Chunk]) -> Result<()> {
        let mut stmt = self.db.prepare_cached(
            "INSERT INTO chunks(file_id, location, start_line, end_line, text, embedding)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        )?;
        for batch in chunks.chunks(self.batch_size) {
            let vectors = if let Some(remote) = &self.remote {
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
        }
        Ok(())
    }
}

pub(crate) fn refresh(cfg: &Config, rebuild: bool, skip_errors: bool) -> Result<IndexReport> {
    let bytes = cfg.tokenizer_bytes()?;
    let signature = cfg.signature(bytes.as_deref())?;
    let chunker = Chunker::new(bytes.as_deref(), cfg.chunking.size, cfg.chunking.overlap)?;
    let plan = scan::discover(cfg)?;
    let remote = cfg
        .vectors()
        .then(|| Remote::new(cfg, &cfg.embeddings, "embeddings"))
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
    let mut old = tx
        .prepare("SELECT path, digest FROM files")?
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
        .collect::<rusqlite::Result<HashMap<_, _>>>()?;
    let mut report = IndexReport {
        oversized: plan.oversized,
        ..Default::default()
    };

    for path in plan.files {
        let name = path.to_str().context("non-UTF-8 path")?;
        let source = scan::read_limited(&path, cfg.files.max_bytes)
            .with_context(|| format!("cannot read {name}"))?;
        let digest = blake3::hash(&source).to_hex().to_string();
        if reuse && old.get(name) == Some(&digest) {
            old.remove(name);
            report.unchanged += 1;
            continue;
        }
        let sections = match read_bytes(&path, &source) {
            Ok(sections) => sections,
            Err(error) if skip_errors => {
                // Leave this path in 'old' so stale chunks cannot survive.
                report.skipped.push(Skipped {
                    path,
                    error: format!("{error:#}"),
                });
                continue;
            }
            Err(error) => {
                return Err(error).with_context(|| {
                    format!(
                        "cannot extract {name} (use --skip-errors to omit unreadable documents)"
                    )
                });
            }
        };
        if old.remove(name).is_some() {
            tx.execute("DELETE FROM files WHERE path = ?1", [name])?;
        }
        tx.execute(
            "INSERT INTO files(path, digest) VALUES (?1, ?2)",
            [name, &digest],
        )?;
        let file_id = tx.last_insert_rowid();
        for section in sections {
            let chunks = chunker
                .split(&section.text)
                .with_context(|| format!("cannot chunk {name}"))?;
            writer
                .insert(file_id, &section.location, &chunks)
                .with_context(|| format!("cannot index {name}"))?;
        }
        report.updated += 1;
    }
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
