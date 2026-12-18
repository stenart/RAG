//! Optional persistent cache for normalized embeddings and remote tokenizer replies.
//! The index, chat responses, prompts and reranker scores stay outside this database.
use std::{
    fs,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};

use crate::{
    Config,
    config::{Model, TokenizerSource},
    http::Endpoint,
};

const APP_ID: i32 = 0x52414743; // RAGC
const VERSION: i32 = 1;

#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CacheSettings {
    pub enabled: bool,
    pub path: Option<PathBuf>,
    pub max_entries: usize,
    pub ttl_seconds: u64,
}

impl Default for CacheSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            path: None,
            max_entries: 10_000,
            ttl_seconds: 86_400,
        }
    }
}

impl CacheSettings {
    pub(crate) fn validate(&self, database: &Path) -> Result<()> {
        ensure!(
            (1..=1_000_000).contains(&self.max_entries),
            "cache.max_entries must be 1..=1000000"
        );
        ensure!(
            self.ttl_seconds > 0 && i64::try_from(self.ttl_seconds).is_ok(),
            "cache.ttl_seconds must be a positive signed 64-bit integer"
        );
        if let Some(path) = &self.path {
            // Opening either database may overwrite SQLite's auxiliary files.
            // Configuration validation must not follow untrusted paths on disk.
            let reserved = |db: &Path, other: &Path| {
                ["", "-journal", "-wal", "-shm"].into_iter().any(|suffix| {
                    let mut name = db.as_os_str().to_owned();
                    name.push(suffix);
                    Path::new(&name) == other
                        || (cfg!(windows) && name.eq_ignore_ascii_case(other.as_os_str()))
                })
            };
            ensure!(
                !reserved(database, path) && !reserved(path, database),
                "cache.path must differ from paths.database and avoid both databases' SQLite sidecars"
            );
        }
        Ok(())
    }
}

pub fn path(cfg: &Config) -> PathBuf {
    cfg.cache.path.clone().unwrap_or_else(|| {
        let mut path = cfg.paths.database.as_os_str().to_owned();
        path.push(".cache.sqlite3");
        path.into()
    })
}

#[derive(Debug, Serialize)]
pub struct CacheStats {
    pub enabled: bool,
    pub path: PathBuf,
    pub embeddings: usize,
    pub token_counts: usize,
    pub expired: usize,
}

fn now() -> Result<i64> {
    Ok(SystemTime::now()
        .duration_since(UNIX_EPOCH)?
        .as_secs()
        .try_into()?)
}

fn open(cfg: &Config, flags: OpenFlags) -> Result<Connection> {
    cfg.cache.validate(&cfg.paths.database)?;
    let path = path(cfg);
    if path.try_exists()? {
        ensure!(
            path.symlink_metadata()?.is_file(),
            "cache path must be a regular file"
        );
    }
    let create = flags.contains(OpenFlags::SQLITE_OPEN_CREATE);
    if create {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        // Keep newly created cache files private even under a permissive umask.
        #[cfg(unix)]
        {
            use std::{io::ErrorKind, os::unix::fs::OpenOptionsExt};
            if let Err(e) = fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .mode(0o600)
                .open(&path)
                && e.kind() != ErrorKind::AlreadyExists
            {
                return Err(e.into());
            }
        }
    }
    let mut db = Connection::open_with_flags(&path, flags | OpenFlags::SQLITE_OPEN_NOFOLLOW)
        .with_context(|| format!("cannot open cache {}", path.display()))?;
    db.busy_timeout(Duration::from_secs(10))?;
    db.pragma_update(None, "trusted_schema", false)?;
    let id =
        |db: &Connection| db.pragma_query_value(None, "application_id", |r| r.get::<_, i32>(0));
    if create && id(&db)? == 0 {
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        // A concurrent opener may already have initialized this database.
        if id(&tx)? == 0 {
            let empty: bool =
                tx.query_row("SELECT NOT EXISTS(SELECT 1 FROM sqlite_schema)", [], |r| {
                    r.get(0)
                })?;
            ensure!(
                empty,
                "refusing to modify unrelated database {}",
                path.display()
            );
            tx.execute_batch(
                "CREATE TABLE entries(
                    id INTEGER PRIMARY KEY,
                    scope BLOB NOT NULL,
                    kind TEXT NOT NULL,
                    key BLOB UNIQUE NOT NULL,
                    value BLOB NOT NULL,
                    checksum BLOB NOT NULL,
                    created INTEGER NOT NULL
                ) STRICT;
                CREATE INDEX cache_created ON entries(created);
                CREATE INDEX cache_scope ON entries(scope);",
            )?;
            tx.pragma_update(None, "application_id", APP_ID)?;
            tx.pragma_update(None, "user_version", VERSION)?;
        }
        tx.commit()?;
    }
    ensure!(
        id(&db)? == APP_ID,
        "{} is not a Rust RAG cache",
        path.display()
    );
    let version: i32 = db.pragma_query_value(None, "user_version", |r| r.get(0))?;
    ensure!(version == VERSION, "unsupported cache format {version}");
    if !flags.contains(OpenFlags::SQLITE_OPEN_READ_ONLY) {
        db.pragma_update(None, "secure_delete", true)?;
    }
    Ok(db)
}

/// Report live entries without creating files, pruning expired rows or opening credentials.
pub fn stats(cfg: &Config) -> Result<CacheStats> {
    cfg.cache.validate(&cfg.paths.database)?;
    let mut result = CacheStats {
        enabled: cfg.cache.enabled,
        path: path(cfg),
        embeddings: 0,
        token_counts: 0,
        expired: 0,
    };
    if result.path.try_exists()? {
        let db = open(cfg, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let time = now()?;
        (result.embeddings, result.token_counts, result.expired) = db.query_row(
            "SELECT count(*) FILTER (WHERE kind='embedding' AND created > ?1 AND created <= ?2),
                    count(*) FILTER (WHERE kind='tokens' AND created > ?1 AND created <= ?2),
                    count(*) FILTER (WHERE created <= ?1 OR created > ?2)
             FROM entries",
            params![time - cfg.cache.ttl_seconds as i64, time],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
    }
    Ok(result)
}

/// Clear entries only from an existing, recognized cache. Never remove the file or index.
pub fn clear(cfg: &Config) -> Result<usize> {
    if !path(cfg).try_exists()? {
        return Ok(0);
    }
    let db = open(cfg, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    Ok(db.execute("DELETE FROM entries", [])?)
}

pub(crate) struct Cache {
    db: Connection,
    scope: blake3::Hash,
    keys: blake3::Hasher,
    ttl: i64,
    capacity: usize,
}

impl Cache {
    pub fn new(
        cfg: &Config,
        model: &Model,
        endpoint: &Endpoint,
        section: &str,
        rebuild: bool,
    ) -> Result<Self> {
        let db = open(
            cfg,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE,
        )?;
        let scope = blake3::hash(&serde_json::to_vec(&(
            section,
            model.base_url.trim_end_matches('/'),
            &model.model,
        ))?);
        let mut keys = blake3::Hasher::new_derive_key("rust-rag cache v1");
        // Counts produced before automatic schema selection may have been
        // measured with a different default request field.
        if model.tokenizer_source == Some(TokenizerSource::Remote) && model.tokenize_field.is_none()
        {
            keys.update(b"auto-field-v1");
        }
        keys.update(scope.as_bytes());
        endpoint.scope_key(&mut keys);
        // Local tokenization is always recomputed before consulting the embedding cache.
        // Changes to the remote tokenizer request invalidate both counts and vectors.
        keys.update(&serde_json::to_vec(&(
            model.tokenizer_source == Some(TokenizerSource::Remote),
            &model.tokenize_endpoint,
            &model.tokenize_field,
        ))?);
        let cache = Self {
            db,
            scope,
            keys,
            ttl: cfg.cache.ttl_seconds as i64,
            capacity: cfg.cache.max_entries,
        };
        let tx = cache.db.unchecked_transaction()?;
        if rebuild {
            // A provider can replace a model without changing its ID. Drop old query
            // vectors alongside document vectors and token counts for that endpoint.
            tx.execute("DELETE FROM entries WHERE scope=?1", [scope.as_bytes()])?;
        }
        cache.prune(&tx, now()?)?;
        tx.commit()?;
        Ok(cache)
    }

    fn prune(&self, db: &Connection, time: i64) -> Result<()> {
        db.execute(
            "DELETE FROM entries WHERE created <= ?1 OR created > ?2",
            params![time - self.ttl, time],
        )?;
        // Evict the oldest insertions first. Hits never extend the original TTL.
        db.execute(
            "DELETE FROM entries WHERE id IN (SELECT id FROM entries ORDER BY id
             LIMIT max((SELECT count(*) FROM entries) - ?1, 0))",
            [self.capacity],
        )?;
        Ok(())
    }

    fn key(&self, kind: &str, text: &str) -> blake3::Hash {
        self.keys
            .clone()
            .update(kind.as_bytes())
            .update(text.as_bytes())
            .finalize()
    }

    fn checksum(&self, key: &blake3::Hash, value: &[u8]) -> blake3::Hash {
        self.keys
            .clone()
            .update(b"check")
            .update(key.as_bytes())
            .update(value)
            .finalize()
    }

    fn get(&self, kind: &str, text: &str) -> Result<Option<Vec<u8>>> {
        let time = now()?;
        let key = self.key(kind, text);
        let row: Option<(Vec<u8>, Vec<u8>)> = self.db.prepare_cached(
            "SELECT value, checksum FROM entries WHERE key=?1 AND kind=?2
             AND created > ?3 AND created <= ?4 AND length(value) <= 67108864 AND length(checksum)=32"
        )?.query_row(
            params![key.as_bytes(), kind, time - self.ttl, time],
            |r| Ok((r.get(0)?, r.get(1)?)),
        ).optional()?;
        Ok(row.and_then(|(value, checksum)| {
            (self.checksum(&key, &value).as_bytes().as_slice() == checksum).then_some(value)
        }))
    }

    fn put<'a>(&self, kind: &str, pairs: impl Iterator<Item = (&'a str, Vec<u8>)>) -> Result<()> {
        let tx = self.db.unchecked_transaction()?;
        let time = now()?;
        let mut insert = tx.prepare_cached(
            "INSERT OR REPLACE INTO entries(scope,kind,key,value,checksum,created)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        )?;
        for (text, value) in pairs {
            let key = self.key(kind, text);
            let checksum = self.checksum(&key, &value);
            insert.execute(params![
                self.scope.as_bytes(),
                kind,
                key.as_bytes(),
                value,
                checksum.as_bytes(),
                time
            ])?;
        }
        drop(insert);
        self.prune(&tx, time)?;
        tx.commit()?;
        Ok(())
    }

    pub fn embedding(&self, text: &str, dimension: Option<usize>) -> Result<Option<Vec<f32>>> {
        let Some(value) = self.get("embedding", text)? else {
            return Ok(None);
        };
        let (words, tail) = value.as_chunks::<4>();
        if words.is_empty() || !tail.is_empty() || dimension.is_some_and(|d| d != words.len()) {
            return Ok(None);
        }
        let vector: Vec<_> = words.iter().map(|b| f32::from_le_bytes(*b)).collect();
        let squared_norm = vector.iter().map(|&v| f64::from(v).powi(2)).sum::<f64>();
        Ok(((squared_norm - 1.0).abs() < 1e-5).then_some(vector))
    }

    pub fn save_embeddings(&self, texts: &[&str], vectors: &[Vec<f32>]) -> Result<()> {
        self.put(
            "embedding",
            texts.iter().copied().zip(vectors).map(|(text, vector)| {
                (text, vector.iter().flat_map(|x| x.to_le_bytes()).collect())
            }),
        )
    }

    pub fn tokens(&self, text: &str) -> Result<Option<(usize, Option<usize>)>> {
        let Some(value) = self.get("tokens", text)? else {
            return Ok(None);
        };
        let ([count, limit], []) = value.as_chunks::<8>() else {
            return Ok(None);
        };
        let count = usize::try_from(u64::from_le_bytes(*count))?;
        let limit = usize::try_from(u64::from_le_bytes(*limit))?;
        Ok((count > 0 || text.is_empty()).then_some((count, (limit != 0).then_some(limit))))
    }

    pub fn save_tokens(&self, text: &str, count: usize, limit: Option<usize>) -> Result<()> {
        let mut value = (count as u64).to_le_bytes().to_vec();
        value.extend_from_slice(&(limit.unwrap_or_default() as u64).to_le_bytes());
        self.put("tokens", std::iter::once((text, value)))
    }
}
