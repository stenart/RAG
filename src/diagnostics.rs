//! Offline checks by default. Online requests use synthetic evidence, never a
//! search result. Keep arbitrary paths, config values and server errors out of
//! both the terminal report and its machine-readable equivalent.
use std::{fmt, fs, path::Path};

use anyhow::{Result, ensure};
use serde::Serialize;

use crate::{
    Config, Hit, cache, chunk,
    config::{Model, TokenizerSource},
    credentials,
    model::Remote,
    rerank, store,
};

#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Pass,
    Warn,
    Error,
    Skip,
}

use Status::{Error, Pass, Skip, Warn};

#[derive(Debug, Serialize)]
pub struct Check {
    pub name: String,
    pub status: Status,
    pub message: String,
}

#[derive(Debug, Serialize)]
pub struct Report {
    ok: bool,
    online: bool,
    pub checks: Vec<Check>,
}

impl Report {
    pub fn is_ok(&self) -> bool {
        self.ok
    }

    fn new(online: bool) -> Self {
        Self {
            ok: true,
            online,
            checks: vec![],
        }
    }

    fn add(&mut self, name: impl Into<String>, status: Status, message: impl Into<String>) {
        self.ok &= status != Error;
        self.checks.push(Check {
            name: name.into(),
            status,
            message: message.into(),
        });
    }
}

impl fmt::Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mode = if self.online { "online" } else { "offline" };
        writeln!(f, "Rust RAG diagnostics ({mode})")?;
        for check in &self.checks {
            let label = match check.status {
                Pass => "PASS",
                Warn => "WARN",
                Error => "ERROR",
                Skip => "SKIP",
            };
            writeln!(f, "[{label}] {}  {}", check.name, check.message)?;
        }
        Ok(())
    }
}

/// A safe report when loading or authorizing a configuration failed.
pub fn failure(online: bool, name: &'static str, message: &'static str) -> Report {
    let mut report = Report::new(online);
    report.add(name, Error, message);
    report
}

const QUERY: &str = "Which color is the sky?";
const TEXT: &str = "The sky is blue.";

fn sample() -> Hit {
    Hit {
        id: 1,
        path: String::new(),
        location: String::new(),
        start_line: 1,
        end_line: 1,
        score: 1.,
        text: TEXT.into(),
    }
}

fn tokenizer(path: &Path) -> Result<Vec<u8>> {
    ensure!(path.is_file(), "not a regular tokenizer file");
    let bytes = fs::read(path)?;
    chunk::load_tokenizer(&bytes)?
        .count(TEXT, true)
        .map_err(|_| anyhow::anyhow!("tokenizer failed on sample text"))?;
    Ok(bytes)
}

fn check_counter(
    report: &mut Report,
    section: &str,
    source: Option<TokenizerSource>,
    path: Option<&Path>,
    shared: &Result<Option<Vec<u8>>>,
) {
    let name = format!("{section}.tokenizer");
    if source == Some(TokenizerSource::Remote) {
        report.add(
            name,
            if report.online { Pass } else { Skip },
            "Remote counting configured. The online model probe verifies it.",
        );
    } else if let Some(path) = path {
        if tokenizer(path).is_ok() {
            report.add(name, Pass, "Model-specific tokenizer JSON loaded.");
        } else {
            report.add(
                name,
                Error,
                "Check the tokenizer override path and JSON format.",
            );
        }
    } else {
        match shared {
            Ok(Some(_)) => report.add(name, Pass, "Using the shared tokenizer JSON."),
            Err(_) => report.add(name, Error, "Fix paths.tokenizer or set an override."),
            Ok(None) if source == Some(TokenizerSource::Local) => report.add(
                name,
                Error,
                "Local tokenization needs a tokenizer JSON here or in paths.tokenizer.",
            ),
            Ok(None) => report.add(
                name,
                Warn,
                "Using UTF-8 byte estimates. Set a tokenizer for model counts.",
            ),
        }
    }
}

// Read the health, metadata and row counts from a single snapshot. Pass only
// the expected dimension to the probe so it can detect a replaced model.
fn check_index(
    report: &mut Report,
    cfg: &Config,
    shared: &Result<Option<Vec<u8>>>,
) -> Result<Option<usize>> {
    let path = &cfg.paths.database;
    if !path.try_exists()? {
        report.add("index", Warn, "No index yet. Run rust-rag index.");
        return Ok(None);
    }
    ensure!(path.is_file(), "invalid database path");
    let mut db = store::open(path, false)?;
    let tx = db.transaction()?;
    let check: String = tx.query_row("PRAGMA quick_check(1)", [], |r| r.get(0))?;
    ensure!(check == "ok", "SQLite quick check failed");
    let Some(meta) = store::metadata(&tx)? else {
        report.add("index", Warn, "No completed index. Run rust-rag index.");
        return Ok(None);
    };
    let (files, chunks) = store::counts(&tx)?;
    report.add(
        "index",
        Pass,
        format!("SQLite quick check passed. {files} files, {chunks} chunks."),
    );
    let Ok(bytes) = shared else {
        report.add(
            "index.settings",
            Skip,
            "Fix paths.tokenizer to verify the index settings.",
        );
        return Ok(None);
    };
    if !crate::portable::compatible(cfg, &meta, bytes.as_deref())? {
        report.add(
            "index.settings",
            Error,
            if meta.snapshot {
                "Snapshot embedding model mismatch. Check embeddings settings or use lexical retrieval."
            } else {
                "Index settings changed. Run rust-rag index."
            },
        );
        return Ok(None);
    }
    if chunks == 0 {
        report.add(
            "index.settings",
            Warn,
            "Empty index. Check roots and rust-rag index --dry-run.",
        );
    } else if cfg.vectors() && meta.dimension.unwrap_or(0) == 0 {
        report.add(
            "index.settings",
            Error,
            "Missing vector dimension. Run rust-rag index --rebuild.",
        );
        return Ok(None);
    } else {
        report.add(
            "index.settings",
            Pass,
            "Settings match the completed index.",
        );
    }
    Ok(meta.dimension)
}

fn check_model(
    report: &mut Report,
    cfg: &Config,
    section: &str,
    model: &Model,
    shared: &Result<Option<Vec<u8>>>,
    probe: impl FnOnce() -> Result<()>,
) {
    let start = report.checks.len();
    let endpoint = format!("{section}.endpoint");
    let credential = format!("{section}.credential");
    if let Ok(url) = model.endpoint_url(section)
        && !model.model.trim().is_empty()
    {
        if url.scheme() == "http" && !credentials::loopback(&url) {
            let level = if model.api_key_keyring.is_some() {
                Error
            } else {
                Warn
            };
            report.add(
                endpoint,
                level,
                "Plain HTTP outside loopback. Use HTTPS for privacy and OS credentials.",
            );
        } else {
            report.add(endpoint, Pass, "Model and endpoint configured.");
        }
        if model.api_key_keyring.is_some() {
            report.add(
                credential,
                if report.online { Pass } else { Skip },
                "OS keyring configured. The online model probe verifies access.",
            );
        } else if model.api_key_env.is_none() {
            report.add(credential, Pass, "No API key configured.");
        } else if credentials::resolve(model, section, &url).is_ok() {
            report.add(credential, Pass, "Valid API key in environment.");
        } else {
            report.add(
                credential,
                Error,
                "Check the provider's api_key_env and set a nonempty key without whitespace.",
            );
        }
    } else {
        report.add(
            endpoint,
            Error,
            "Set model and provider. Use a valid HTTP(S) base_url without credentials for custom providers.",
        );
    }
    let limit = model.context_limit.unwrap_or(cfg.context_limit);
    report.add(
        format!("{section}.context"),
        Pass,
        format!("Configured window of {limit} tokens."),
    );
    check_counter(
        report,
        section,
        model.tokenizer_source,
        model.tokenizer.as_deref(),
        shared,
    );

    let name = format!("{section}.probe");
    if !report.online {
        report.add(
            name,
            Skip,
            "Run rust-rag doctor --online to send a synthetic request.",
        );
    } else if report.checks[start..].iter().any(|c| c.status == Error) {
        report.add(name, Skip, "Resolve the model configuration errors first.");
    } else {
        match probe() {
            Ok(()) => report.add(name, Pass, "Synthetic request and response checks passed."),
            Err(e) => {
                let message = provider_error(&e).unwrap_or_else(||
                    "Probe failed. Check credentials, endpoint, model, tokenizer and context limit.".into());
                report.add(name, Error, message);
            }
        }
    }
}

fn provider_error(error: &anyhow::Error) -> Option<String> {
    if let Some(err) = error.downcast_ref::<crate::tokenize::SchemaError>() {
        Some(err.to_string())
    } else if let Some(err) = error.downcast_ref::<crate::http::StatusError>() {
        Some(format!("Model request returned HTTP {}.", err.status))
    } else if error.is::<reqwest::Error>() {
        Some("Request failed. Check connectivity, TLS trust and proxy settings.".into())
    } else if error.is::<serde_json::Error>() {
        Some("Invalid JSON response. Check the provider's API format and routes.".into())
    } else {
        None
    }
}

/// A safe error for index observers. The original cause chain may contain
/// private document paths, response data or endpoint URLs.
pub fn index_error(error: &anyhow::Error) -> String {
    if let Some(lock) = error.downcast_ref::<crate::checkpoint::WriterLockError>() {
        return lock.to_string();
    }
    if let Some(message) = provider_error(error) {
        return message;
    }
    if error.is::<crate::trust::Untrusted>() {
        "Project trust required. Review rust-rag --json config-path and rust-rag trust status."
    } else if error.is::<rusqlite::Error>() {
        "Database operation failed. Check permissions, free space and other writers."
    } else if error.is::<std::io::Error>() {
        "File operation failed. Check the configured paths and permissions."
    } else if error.is::<std::str::Utf8Error>() {
        "A document is not valid UTF-8. Check the configured extensions."
    } else {
        "Index failed. Check rust-rag status and run rust-rag index --resume if available."
    }
    .into()
}

/// Diagnose an already authorized configuration. With `online`, send a small
/// synthetic request to each active model via the regular budgeted transport.
pub fn doctor(mut cfg: Config, online: bool) -> Report {
    if cfg.validate().is_err() {
        return failure(
            online,
            "config",
            "Invalid settings. Run rust-rag config validate.",
        );
    }
    let mut report = Report::new(online);
    report.add("config", Pass, "Configuration validated.");
    if !cfg.paths.roots.is_empty() {
        let excluded = ["pdf", "docx", "xlsx"]
            .into_iter()
            .filter(|ext| !crate::scan::supported(&cfg, Path::new(&format!("document.{ext}"))))
            .collect::<Vec<_>>();
        if excluded.is_empty() {
            report.add(
                "files.documents",
                Pass,
                format!(
                    "PDF, DOCX and XLSX enabled. Maximum file size is {} bytes.",
                    cfg.files.max_bytes
                ),
            );
        } else {
            report.add("files.documents", Warn, format!(
                "files.extensions excludes {}. Remove the allowlist or add the desired formats.", excluded.join(", ")));
        }
        if cfg.files.respect_ignore_files {
            report.add(
                "files.ignore",
                Pass,
                "Directory scans honor .gitignore and .ignore, including ancestor rules.",
            );
        } else {
            report.add(
                "files.ignore",
                Warn,
                "Ignore files are disabled. Review index --dry-run before indexing.",
            );
        }
    }
    if let Ok(instances) = crate::plugins::instances(&cfg) {
        for (i, name) in instances.keys().enumerate() {
            let (level, message) = match crate::plugins::authorize(&cfg, name) {
                Ok(_) => (
                    Pass,
                    "Plugin permissions approved. Only indexing contacts the source.",
                ),
                Err(_) => (
                    Warn,
                    "Review the component and permissions with rust-rag plugins list and approve the instance before indexing.",
                ),
            };
            report.add(format!("plugins[{i}]"), level, message);
        }
    }
    match crate::checkpoint::status(&cfg) {
        Ok(Some(state)) => {
            let next = if state.resumable {
                "Run rust-rag index --resume to continue."
            } else {
                "Settings changed. Run rust-rag index for a fresh scan."
            };
            report.add(
                "index.checkpoint",
                Warn,
                format!(
                    "Saved {} documents and {} embedding batches. {next}",
                    state.completed, state.batches
                ),
            );
        }
        Err(_) => report.add(
            "index.checkpoint",
            Warn,
            "Cannot read private indexing checkpoint.",
        ),
        _ => {}
    }
    match crate::watch::status(&cfg) {
        Ok(Some(state)) => {
            let failures = state.sources.values().filter(|s| s.error.is_some()).count();
            let level = if !state.running || state.paused || failures > 0 {
                Warn
            } else {
                Pass
            };
            report.add(
                "watch",
                level,
                format!(
                    "Running {}, paused {}, sources with errors {}. See rust-rag status.",
                    state.running, state.paused, failures
                ),
            );
        }
        Err(_) => report.add("watch", Warn, "Cannot read watch health."),
        _ => {}
    }
    for (i, root) in cfg.paths.roots.iter().enumerate() {
        let name = format!("paths.roots[{i}]");
        if (root.is_dir() && fs::read_dir(root).is_ok())
            || (root.is_file() && fs::File::open(root).is_ok())
        {
            report.add(name, Pass, "Root is accessible.");
        } else {
            report.add(name, Error, "Check the root path and read permissions.");
        }
    }
    let shared = cfg.paths.tokenizer.as_deref().map(tokenizer).transpose();
    match &shared {
        Ok(Some(_)) => report.add("paths.tokenizer", Pass, "Shared tokenizer JSON loaded."),
        Ok(None) => report.add("paths.tokenizer", Pass, "Chunking uses Unicode characters."),
        Err(_) => report.add(
            "paths.tokenizer",
            Error,
            "Check the shared tokenizer path and JSON format.",
        ),
    }
    let expected_dimension = check_index(&mut report, &cfg, &shared).unwrap_or_else(|_| {
        report.add(
            "index",
            Error,
            "Cannot verify the index. Check paths.database, permissions and SQLite format.",
        );
        None
    });
    if cfg.cache.enabled {
        match cache::stats(&cfg) {
            Ok(stats) => report.add(
                "cache",
                Pass,
                format!(
                    "{} embeddings, {} token counts, {} expired entries.",
                    stats.embeddings, stats.token_counts, stats.expired
                ),
            ),
            Err(_) => report.add(
                "cache",
                Error,
                "Check the cache path, permissions and database format.",
            ),
        }
        // Probes must exercise the live endpoints and leave no cached samples.
        cfg.cache.enabled = false;
    } else {
        report.add("cache", Skip, "Persistent caching disabled.");
    }
    let proxy = match cfg.network.proxy.as_str() {
        "system" => "system",
        "direct" => "direct",
        _ => "explicit",
    };
    report.add(
        "network",
        Pass,
        format!("System TLS roots and hostname verification. Proxy mode {proxy}."),
    );
    let limit = cfg.injection.context_limit.unwrap_or(cfg.context_limit);
    report.add(
        "injection.context",
        Pass,
        format!("OpenCode window up to {limit} tokens."),
    );
    check_counter(
        &mut report,
        "injection",
        None,
        cfg.injection.tokenizer.as_deref(),
        &shared,
    );

    if cfg.vectors() {
        let mut dimension = None;
        check_model(
            &mut report,
            &cfg,
            "embeddings",
            &cfg.embeddings,
            &shared,
            || {
                let vectors =
                    Remote::new(&cfg, &cfg.embeddings, "embeddings")?.embed(&[TEXT], &mut None)?;
                dimension = vectors.first().map(Vec::len);
                Ok(())
            },
        );
        if let Some(size) = dimension {
            if expected_dimension.is_some_and(|expected| size != expected) {
                report.add("embeddings.dimension", Error, "The model dimension changed. Verify the model and run rust-rag index --rebuild.");
            } else {
                report.add(
                    "embeddings.dimension",
                    Pass,
                    format!("Model returned {size}-dimensional vectors."),
                );
            }
        }
    } else {
        report.add("embeddings", Skip, "Lexical mode.");
    }
    if cfg.reranker.enabled {
        check_model(
            &mut report,
            &cfg,
            "reranker",
            &cfg.reranker.endpoint,
            &shared,
            || {
                rerank::rerank(&cfg, QUERY, vec![sample()], 1)?;
                Ok(())
            },
        );
    } else {
        report.add("reranker", Skip, "Reranking disabled.");
    }
    if cfg.chat.base_url.is_empty() && cfg.chat.model.is_empty() {
        report.add("chat", Skip, "Chat model for rust-rag ask is unconfigured.");
    } else {
        check_model(&mut report, &cfg, "chat", &cfg.chat, &shared, || {
            Remote::new(&cfg, &cfg.chat, "chat")?.answer(QUERY, vec![sample()], &cfg.ask)?;
            Ok(())
        });
    }
    report
}
