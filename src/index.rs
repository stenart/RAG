use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::Serialize;

use crate::{
    checkpoint::{Journal, Lock, Mode, Writer},
    chunk::Chunker,
    config::Config,
    extract::read_bytes,
    incremental::{self, Previous},
    model::Remote,
    portable,
    progress::{IndexProgress, IndexStage, Progress},
    scan, store, watch,
};

#[derive(Debug, Serialize, Default)]
pub struct IndexReport {
    pub updated: usize,
    pub unchanged: usize,
    pub metadata_reused: usize,
    pub removed: usize,
    pub chunks: usize,
    pub oversized: Vec<PathBuf>,
    pub skipped: Vec<Skipped>,
    pub resumed: bool,
    pub recovered: usize,
    pub recovered_vectors: usize,
}
#[derive(Debug, Serialize)]
pub struct Skipped {
    pub path: PathBuf,
    pub error: String,
}

enum Input {
    Local(PathBuf, String),
    #[cfg(feature = "plugins")]
    Remote(String, Box<crate::runtime::Item>),
}
impl Input {
    fn descriptor(&self) -> (&str, &str, &Path) {
        match self {
            Self::Local(path, key) => ("local", key, path),
            #[cfg(feature = "plugins")]
            Self::Remote(source, item) => (source, &item.id, Path::new(&item.path)),
        }
    }
}

pub(crate) fn refresh(
    cfg: &Config,
    rebuild: bool,
    skip: bool,
    notify: &mut dyn FnMut(IndexProgress<'_>),
) -> Result<IndexReport> {
    run(cfg, Mode::Manual, rebuild, skip, notify)
}
pub(crate) fn resume(
    cfg: &Config,
    skip: bool,
    notify: &mut dyn FnMut(IndexProgress<'_>),
) -> Result<IndexReport> {
    run(cfg, Mode::Resume, false, skip, notify)
}
pub(crate) fn scheduled(
    cfg: &Config,
    scope: &str,
    notify: &mut dyn FnMut(IndexProgress<'_>),
) -> Result<IndexReport> {
    run(cfg, Mode::Watch(scope), false, false, notify)
}

fn run(
    cfg: &Config,
    mode: Mode<'_>,
    rebuild: bool,
    skip: bool,
    notify: &mut dyn FnMut(IndexProgress<'_>),
) -> Result<IndexReport> {
    let _span = tracing::info_span!("index", rebuild, skip, vectors = cfg.vectors()).entered();
    let mut progress = Progress::new(notify);
    tracing::info!("starting index refresh");
    portable::ensure_writable(cfg)?;
    let lock = Lock::acquire(cfg)?;
    let bytes = cfg.tokenizer_bytes()?;
    let signature = cfg.signature(bytes.as_deref())?;
    if mode == Mode::Resume {
        // Journal::open must perform the first read with write access so
        // SQLite can recover a hot rollback journal after process death.
        ensure!(
            lock.dir.join("manual.sqlite3").try_exists()?,
            "no unfinished index to resume. Run rust-rag index"
        );
    }
    let mut db = store::open(&cfg.paths.database, true)?;
    let scope = if let Mode::Watch(name) = mode {
        name
    } else {
        "*"
    };
    let meta = store::metadata(&db)?;
    let matches = meta.as_ref().is_some_and(|m| m.signature == signature);
    ensure!(
        scope == "*" || matches,
        "index settings have changed. A complete refresh is required"
    );
    let journal = Journal::open(&lock, &db, mode, &signature, rebuild, skip)?;
    let result = publish(
        cfg,
        scope,
        &journal,
        &mut db,
        bytes.as_deref(),
        &signature,
        &mut progress,
    );
    match result {
        Ok(report) => {
            journal.finish();
            tracing::info!(
                updated = report.updated,
                unchanged = report.unchanged,
                removed = report.removed,
                recovered = report.recovered,
                chunks = report.chunks,
                "index committed"
            );
            progress.update(IndexStage::Done, None, None);
            Ok(report)
        }
        Err(error) => {
            journal.failed(&progress);
            tracing::error!(stage=?progress.stage, completed=progress.completed,total=progress.total,"index refresh failed");
            progress.errors += 1;
            progress.update(IndexStage::Failed, None, None);
            if matches!(mode, Mode::Watch(_)) {
                return Err(error);
            }
            let counts = crate::checkpoint::status(cfg)
                .ok()
                .flatten()
                .map(|s| (s.completed, s.batches));
            Err(error).context(crate::checkpoint::Interrupted(counts))
        }
    }
}

// Additive migration. Reading a legacy database still works before its first
// refresh, and failure rolls back both the migration and new indexed content.
const SCHEMA:&str="
CREATE TABLE IF NOT EXISTS file_stamps(file_id INTEGER PRIMARY KEY REFERENCES files(id) ON DELETE CASCADE,stamp TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS file_sources(
 file_id INTEGER PRIMARY KEY REFERENCES files(id) ON DELETE CASCADE,
 source TEXT NOT NULL, identity TEXT NOT NULL, UNIQUE(source,identity));
INSERT OR IGNORE INTO file_sources SELECT id,
 CASE WHEN path LIKE 'https://%' OR path LIKE 'http://%' THEN 'confluence' ELSE 'local' END,path FROM files;
CREATE TABLE IF NOT EXISTS published_runs(scope TEXT PRIMARY KEY, run TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS index_policy(id INTEGER PRIMARY KEY CHECK(id=1),chunking TEXT,embedding TEXT,base TEXT);
CREATE TABLE IF NOT EXISTS skipped_sources(source TEXT,identity TEXT,digest TEXT,PRIMARY KEY(source,identity));";

fn recipe(cfg: &Config, bytes: Option<&[u8]>) -> Result<[String; 3]> {
    let chunks = serde_json::to_vec(&(
        &cfg.chunking,
        bytes.map(|b| blake3::hash(b).to_hex().to_string()),
    ))?;
    let model = serde_json::to_vec(&cfg.vectors().then_some((
        cfg.embeddings.base_url.trim_end_matches('/'),
        &cfg.embeddings.model,
    )))?;
    let base = serde_json::to_vec(&cfg.paths.relative_root)?;
    Ok([chunks, model, base].map(|v| blake3::hash(&v).to_hex().to_string()))
}

type Key = (String, String);

fn previous(db: &Connection, scope: &str) -> Result<HashMap<Key, Previous>> {
    Ok(db
        .prepare(
            "SELECT x.source,x.identity,f.id,f.digest,s.stamp
        FROM files f JOIN file_sources x ON f.id=x.file_id LEFT JOIN file_stamps s ON s.file_id=f.id
        WHERE ?1='*' OR x.source=?1",
        )?
        .query_map([scope], |r| {
            Ok((
                (r.get(0)?, r.get(1)?),
                Previous {
                    id: r.get(2)?,
                    digest: r.get(3)?,
                    stamp: r.get(4)?,
                },
            ))
        })?
        .collect::<rusqlite::Result<_>>()?)
}

fn publish(
    cfg: &Config,
    scope: &str,
    journal: &Journal,
    db: &mut Connection,
    bytes: Option<&[u8]>,
    signature: &str,
    progress: &mut Progress<'_>,
) -> Result<IndexReport> {
    progress.update(IndexStage::Scanning, None, None);
    let chunker = Chunker::new(bytes, cfg.chunking.size, cfg.chunking.overlap)?;
    let plan = if matches!(scope, "*" | "local") {
        scan::discover(cfg, |eligible, oversized| {
            progress.total = eligible;
            progress.oversized = oversized;
            progress.update(IndexStage::Scanning, None, None);
        })?
    } else {
        scan::Plan::default()
    };
    let mut inputs = Vec::with_capacity(plan.files.len());
    for path in plan.files {
        let key = portable::storage_key(cfg, &path)?;
        inputs.push(Input::Local(path, key));
    }
    progress.oversized = plan.oversized.len();
    #[cfg(feature = "plugins")]
    let mut clients = HashMap::new();
    #[cfg(feature = "plugins")]
    for (name, instance) in crate::plugins::instances(cfg)? {
        if scope != "*" && scope != name {
            continue;
        }
        let mut client = crate::runtime::Source::open(cfg, &name, &instance)?;
        for item in client.list()? {
            inputs.push(Input::Remote(name.clone(), Box::new(item)));
        }
        clients.insert(name, (client, instance.attachments.max_bytes));
        progress.total = inputs.len();
        progress.update(IndexStage::Scanning, None, None);
    }
    progress.total = inputs.len();
    journal.inventory(progress.total)?;
    progress.update(IndexStage::Preparing, None, None);
    for path in &plan.oversized {
        progress.update(
            IndexStage::Preparing,
            Some(path),
            Some("exceeds files.max_bytes"),
        );
    }
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute_batch(SCHEMA)?;
    let meta = store::metadata(&tx)?;
    let legacy_match = meta.as_ref().is_some_and(|m| m.signature == signature);
    let policy = recipe(cfg, bytes)?;
    let prior = tx
        .query_row(
            "SELECT chunking,embedding,base FROM index_policy WHERE id=1",
            [],
            |r| Ok([r.get::<_, String>(0)?, r.get(1)?, r.get(2)?]),
        )
        .optional()?;
    // Membership changes do not invalidate existing extractions. Embedding
    // changes reuse stored text even if a model needs a different dimension.
    let compatible = |i: usize| prior.as_ref().map_or(legacy_match, |p| p[i] == policy[i]);
    let reuse_chunks = !journal.rebuild && compatible(0);
    let same_model = !journal.rebuild && compatible(1);
    let mut writer = Writer {
        live: &tx,
        remote: None,
        batch: cfg.embedding_batch_size,
        dimension: meta.filter(|_| same_model).and_then(|m| m.dimension),
    };
    let mut old = previous(&tx, scope)?;
    #[cfg(feature = "plugins")]
    let rejected: HashMap<Key, String> = tx
        .prepare("SELECT source,identity,digest FROM skipped_sources WHERE ?1='*' OR source=?1")?
        .query_map([scope], |r| Ok(((r.get(0)?, r.get(1)?), r.get(2)?)))?
        .collect::<rusqlite::Result<_>>()?;
    tx.execute(
        "DELETE FROM skipped_sources WHERE ?1='*' OR source=?1",
        [scope],
    )?;
    let mut report = IndexReport {
        oversized: plan.oversized,
        resumed: journal.resumed,
        ..Default::default()
    };
    progress.start_files();
    for input in &inputs {
        if watch::cancelled() {
            watch::check_cancelled()?;
        }
        let (source, key, path) = input.descriptor();
        let tuple = (source.to_owned(), key.to_owned());
        let prior = old.get(&tuple);
        let reusable = prior.filter(|_| reuse_chunks);
        let _span = tracing::debug_span!("file", number = progress.completed + 1).entered();
        progress.update(IndexStage::Indexing, Some(path), None);
        // None means no extraction, including metadata-only changes.
        let changed = match input {
            Input::Local(path, name) => {
                let content = incremental::inspect(
                    &tx,
                    path,
                    reusable,
                    cfg.files.max_bytes,
                    cfg.files.fast_incremental && compatible(2),
                    &mut report.metadata_reused,
                )
                .with_context(|| format!("cannot read {name}"))?;
                if let Some(content) = content {
                    let doc = if let Some(doc) = journal.find(source, key, &content.digest)? {
                        progress.recovered += 1;
                        doc
                    } else {
                        let sections = match read_bytes(path, &content.bytes) {
                            Ok(sections) => sections,
                            Err(e) if journal.skip_errors => {
                                skip(&mut report, progress, path, format!("{e:#}"));
                                continue;
                            }
                            Err(e) => {
                                return Err(e).with_context(|| {
                                    format!("cannot extract {name} (use --skip-errors to omit unreadable documents)")
                                });
                            }
                        };
                        journal.extract(source, key, &content.digest, &chunker, sections)?
                    };
                    Some((name.clone(), content.digest, content.stamp, doc))
                } else {
                    None
                }
            }
            #[cfg(feature = "plugins")]
            Input::Remote(_, item) => {
                let (client, limit) = clients.get_mut(source).context("missing plugin instance")?;
                let rejected_digest = |digest: &str| format!("{limit}:{digest}");
                if item.oversized
                    || (!journal.rebuild
                        && rejected.get(&tuple) == Some(&rejected_digest(&item.digest)))
                {
                    remember_skip(&tx, source, key, &rejected_digest(&item.digest))?;
                    let reason = if item.oversized {
                        "attachment exceeds the configured size limit"
                    } else {
                        "previously skipped revision (use --rebuild to retry)"
                    };
                    skip(&mut report, progress, path, reason.to_owned());
                    continue;
                } else if reusable.is_some_and(|p| p.digest == item.digest) {
                    None
                } else if let Some(doc) = journal.find(source, key, &item.digest)? {
                    progress.recovered += 1;
                    Some((item.path.clone(), item.digest.clone(), None, doc))
                } else {
                    let (current, body) = client
                        .fetch(item)
                        .with_context(|| format!("cannot fetch {}", item.path))?;
                    ensure!(current.id == item.id, "plugin changed document identity");
                    let sections = if let Some(filename) = &current.filename {
                        let parsed = if current.oversized {
                            Err(anyhow::anyhow!(
                                "attachment exceeds the configured size limit"
                            ))
                        } else {
                            read_bytes(Path::new(filename), &body)
                        };
                        match parsed {
                            Ok(mut sections) => {
                                for section in &mut sections {
                                    section.location =
                                        format!("{} · {}", current.location, section.location);
                                }
                                sections
                            }
                            Err(e) => {
                                remember_skip(&tx, source, key, &rejected_digest(&current.digest))?;
                                skip(&mut report, progress, path, format!("{e:#}"));
                                continue;
                            }
                        }
                    } else {
                        vec![crate::extract::Section {
                            location: current.location,
                            text: String::from_utf8(body).context("plugin text must be UTF-8")?,
                        }]
                    };
                    let doc = journal.extract(source, key, &current.digest, &chunker, sections)?;
                    Some((current.path, current.digest, None, doc))
                }
            }
        };
        let (name, digest, stamp, doc) = match changed {
            Some(data) => data,
            None if same_model => {
                old.remove(&tuple);
                report.unchanged += 1;
                progress.finish_file(path, None);
                continue;
            }
            None => {
                let prev = prior.context("missing reusable chunks")?;
                let doc = if let Some(doc) = journal.find(source, key, &prev.digest)? {
                    progress.recovered += 1;
                    doc
                } else {
                    journal.copy_text(source, key, &prev.digest, &tx, prev.id)?
                };
                let stamp = tx
                    .query_row(
                        "SELECT stamp FROM file_stamps WHERE file_id=?1",
                        [prev.id],
                        |r| r.get(0),
                    )
                    .optional()?;
                (path_for_reuse(input), prev.digest.clone(), stamp, doc)
            }
        };
        if let Some(p) = old.remove(&tuple) {
            tx.execute("DELETE FROM files WHERE id=?1", [p.id])?;
        }
        // An old URL can acquire a different identity after a move, a plugin
        // migration or a source rename. Never delete an unrelated live source.
        if let Some(existing) = tx
            .query_row("SELECT id FROM files WHERE path=?1", [&name], |r| {
                r.get::<_, i64>(0)
            })
            .optional()?
        {
            let replaced = old
                .iter()
                .find(|(_, p)| p.id == existing)
                .map(|(k, _)| k.clone())
                .context("two sources claimed the same citation URL or file path")?;
            old.remove(&replaced);
            tx.execute("DELETE FROM files WHERE id=?1", [existing])?;
        }
        tx.execute(
            "INSERT INTO files(path,digest) VALUES(?1,?2)",
            [&name, &digest],
        )?;
        let file = tx.last_insert_rowid();
        tx.execute(
            "INSERT INTO file_sources(file_id,source,identity) VALUES(?1,?2,?3)",
            params![file, source, key],
        )?;
        incremental::save(&tx, file, stamp.as_deref())?;
        if cfg.vectors() && writer.remote.is_none() {
            writer.remote = Some(Remote::for_index(cfg, journal.rebuild)?);
        }
        journal
            .publish(doc, file, &mut writer, path, progress)
            .with_context(|| format!("cannot index {name}"))?;
        report.updated += 1;
        progress.finish_file(path, None);
    }
    progress.update(IndexStage::Committing, None, None);
    report.removed = old.len();
    for p in old.values() {
        tx.execute("DELETE FROM files WHERE id=?1", [p.id])?;
    }
    report.chunks = store::counts(&tx)?.1;
    report.recovered = progress.recovered;
    report.recovered_vectors = progress.recovered_vectors;
    let dimension = writer.dimension.filter(|_| report.chunks > 0);
    tx.execute(
        "INSERT OR REPLACE INTO metadata(id,signature,dimension) VALUES(1,?1,?2)",
        params![signature, dimension],
    )?;
    tx.execute(
        "INSERT OR REPLACE INTO index_policy VALUES(1,?1,?2,?3)",
        params![policy[0], policy[1], policy[2]],
    )?;
    #[cfg(feature = "plugins")]
    for (client, _) in clients.values() {
        client.recheck()?;
    }
    journal.mark_published(&tx)?;
    watch::check_cancelled()?;
    tx.commit()?;
    Ok(report)
}

fn path_for_reuse(input: &Input) -> String {
    match input {
        Input::Local(_, name) => name.clone(),
        #[cfg(feature = "plugins")]
        Input::Remote(_, item) => item.path.clone(),
    }
}

#[cfg(feature = "plugins")]
fn remember_skip(db: &Connection, source: &str, key: &str, digest: &str) -> Result<()> {
    db.execute(
        "INSERT INTO skipped_sources VALUES(?1,?2,?3)",
        [source, key, digest],
    )?;
    Ok(())
}

fn skip(report: &mut IndexReport, progress: &mut Progress<'_>, path: &Path, error: String) {
    progress.finish_file(path, Some(&error));
    report.skipped.push(Skipped {
        path: path.to_owned(),
        error,
    });
}
