//! Portable local keys and standalone, read-only SQLite exports.
use std::{
    fs,
    path::{Component, Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OpenFlags, params};
use serde_json::{Value, json};
use tempfile::NamedTempFile;

use crate::{Config, store};

// Normalize configuration paths without requiring the original checkout to
// exist on the reader's machine. Indexing also checks physical containment.
fn normalize(path: &Path) -> PathBuf {
    let mut result = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir if result.file_name().is_some() => {
                result.pop();
            }
            _ => result.push(part),
        }
    }
    result
}

// Validate the serialized representation on every platform, including when
// inspecting an index produced on another OS. Path::components alone would
// accept Windows drive letters and backslash traversal on Unix.
fn validate_key(key: &str) -> Result<()> {
    ensure!(
        key.split('/').all(|part| {
            !part.is_empty()
                && !part.ends_with(['.', ' '])
                && !part.contains(['\\', ':'])
                && !part.chars().any(char::is_control)
        }),
        "invalid portable file path"
    );
    Ok(())
}

fn relative_key(base: &Path, path: &Path, allow_base: bool) -> Result<String> {
    let relative = path
        .strip_prefix(base)
        .context("every indexed path must be inside paths.relative_root")?;
    if allow_base && relative.as_os_str().is_empty() {
        return Ok(".".to_owned());
    }
    let raw = relative.to_str().context("non-UTF-8 relative path")?;
    let key = raw.replace(std::path::MAIN_SEPARATOR, "/");
    validate_key(&key)?;
    Ok(key)
}

pub(crate) fn signature_roots(cfg: &Config) -> Result<Value> {
    let Some(base) = &cfg.paths.relative_root else {
        // Keep the original root array and signature for all existing configs.
        return Ok(serde_json::to_value(&cfg.paths.roots)?);
    };
    let base = normalize(base);
    let roots = cfg
        .paths
        .roots
        .iter()
        .map(|root| relative_key(&base, &normalize(root), true))
        .collect::<Result<Vec<_>>>()?;
    Ok(json!({"relative": roots}))
}

/// The scanner supplies canonical local paths and does not follow nested links.
/// A symlink in an explicitly named root must still resolve under the real base.
pub(crate) fn storage_key(cfg: &Config, path: &Path) -> Result<String> {
    let Some(base) = &cfg.paths.relative_root else {
        return Ok(path.to_str().context("non-UTF-8 path")?.to_owned());
    };
    let base = base
        .canonicalize()
        .context("cannot open paths.relative_root")?;
    relative_key(&base, path, false)
}

fn remote(key: &str) -> Result<bool> {
    if !key.starts_with("https://") && !key.starts_with("http://") {
        return Ok(false);
    }
    let url = reqwest::Url::parse(key).context("invalid source URL")?;
    ensure!(
        url.host().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && !key.chars().any(char::is_control),
        "invalid source URL"
    );
    Ok(true)
}

/// Expand only local keys. This constructs a citation without opening the
/// document or following any links in the recipient's checkout.
pub(crate) fn expand(cfg: &Config, key: String, snapshot: bool) -> Result<String> {
    if remote(&key)? || (!snapshot && cfg.paths.relative_root.is_none()) {
        return Ok(key);
    }
    validate_key(&key)?;
    let Some(base) = &cfg.paths.relative_root else {
        return Ok(key);
    };
    let path = normalize(base).join(key.replace('/', std::path::MAIN_SEPARATOR_STR));
    Ok(path
        .to_str()
        .context("non-UTF-8 paths.relative_root")?
        .to_owned())
}

pub(crate) fn citation_key<'a>(cfg: &Config, path: &'a Path) -> Option<&'a str> {
    if path.is_relative() {
        return path.to_str();
    }
    let base = normalize(cfg.paths.relative_root.as_deref()?);
    path.strip_prefix(base).ok()?.to_str()
}

// Snapshots carry a query compatibility identifier, never the source config.
// Lexical searches work on every export. Vector queries must use the same
// endpoint and model, and search checks the returned dimension as usual.
fn query_signature(cfg: &Config) -> Result<String> {
    let model = cfg.vectors().then_some((
        cfg.embeddings.base_url.trim_end_matches('/'),
        &cfg.embeddings.model,
    ));
    Ok(blake3::hash(&serde_json::to_vec(&model)?)
        .to_hex()
        .to_string())
}

pub(crate) fn compatible(
    cfg: &Config,
    meta: &store::Metadata,
    tokenizer: Option<&[u8]>,
) -> Result<bool> {
    if meta.snapshot {
        return Ok(!cfg.vectors() || meta.signature == query_signature(cfg)?);
    }
    Ok(meta.signature == cfg.signature(tokenizer)?)
}

/// Check before taking writer locks, requesting credentials or touching the
/// work database. store::open checks again before enabling WAL on a writer.
pub(crate) fn ensure_writable(cfg: &Config) -> Result<()> {
    let path = &cfg.paths.database;
    if path.try_exists()? {
        let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        ensure!(
            !store::is_snapshot(&db)?,
            "cannot index a read-only snapshot"
        );
    }
    Ok(())
}

/// Copy only the live query rows from a single read transaction. Rebuilding
/// FTS and omitting the auxiliary tables also avoids carrying deleted content,
/// file identities, checkpoints and WAL sidecars into the shareable file.
pub(crate) fn snapshot(cfg: &Config, dest: &Path) -> Result<()> {
    ensure!(!dest.try_exists()?, "snapshot destination already exists");
    // An old journal or WAL for a previously deleted database could be
    // replayed when opening the recipient's copy for the first time.
    for suffix in ["-wal", "-shm", "-journal"] {
        let mut path = dest.as_os_str().to_owned();
        path.push(suffix);
        ensure!(
            !Path::new(&path).try_exists()?,
            "snapshot destination has existing SQLite sidecars"
        );
    }
    let mut source = store::open(&cfg.paths.database, false)?;
    let read = source.transaction()?;
    let meta = store::metadata(&read)?.context("no completed index to export")?;
    ensure!(!meta.snapshot, "already a read-only snapshot");
    ensure!(
        compatible(cfg, &meta, cfg.tokenizer_bytes()?.as_deref())?,
        "index settings have changed. Run rust-rag index before exporting"
    );

    let dir = dest
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(dir)?;
    let tmp = NamedTempFile::new_in(dir)?.into_temp_path();
    let mut output = Connection::open(&tmp)?;
    output.pragma_update(None, "foreign_keys", true)?;
    let write = output.transaction()?;
    write.execute_batch(include_str!("schema.sql"))?;
    write.pragma_update(None, "application_id", store::SNAPSHOT_ID)?;
    write.execute(
        "INSERT INTO metadata(id,signature,dimension) VALUES(1,?1,?2)",
        params![query_signature(cfg)?, meta.dimension],
    )?;
    {
        let mut files = read.prepare("SELECT id,path FROM files ORDER BY id")?;
        let mut rows = files.query([])?;
        let mut insert = write.prepare("INSERT INTO files(id,path,digest) VALUES(?1,?2,'')")?;
        while let Some(row) = rows.next()? {
            let key = row.get_ref(1)?.as_str()?;
            if !remote(key)? {
                validate_key(key)
                    .context("set paths.relative_root and reindex before exporting local files")?;
            }
            insert.execute(params![row.get::<_, i64>(0)?, key])?;
        }
    }
    {
        let mut chunks = read.prepare(
            "SELECT id,file_id,location,start_line,end_line,text,embedding FROM chunks ORDER BY id",
        )?;
        let mut rows = chunks.query([])?;
        let mut insert = write.prepare(
            "INSERT INTO chunks(id,file_id,location,start_line,end_line,text,embedding)
             VALUES(?1,?2,?3,?4,?5,?6,?7)",
        )?;
        while let Some(row) = rows.next()? {
            insert.execute(params![
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get_ref(2)?.as_str()?,
                row.get::<_, i64>(3)?,
                row.get::<_, i64>(4)?,
                row.get_ref(5)?.as_str()?,
                row.get_ref(6)?.as_blob_or_null()?,
            ])?;
        }
    }
    write.commit()?;
    drop(output);
    tmp.persist_noclobber(dest)
        .context("cannot publish snapshot")?;
    Ok(())
}
