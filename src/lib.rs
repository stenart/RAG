//! Local SQLite retrieval with optional OpenAI-compatible embeddings and chat.
//!
//! ```no_run
//! # fn main() -> anyhow::Result<()> {
//! let rag = rust_rag::Rag::open("rag.toml")?;
//! rag.index(Default::default())?;
//! for hit in rag.search("token budget", Some(3))? {
//!     println!("{}:{} {}", hit.path, hit.start_line, hit.text);
//! }
//! # Ok(()) }
//! ```
mod answer;
mod budget;
pub mod cache;
pub mod checkpoint;
mod chunk;
pub mod config;
pub mod credentials;
pub mod diagnostics;
pub mod discovery;
mod extract;
mod fit;
mod focus;
mod http;
mod incremental;
mod index;
mod injection;
mod model;
pub mod plugins;
mod portable;
mod progress;
pub mod relevance;
mod rerank;
#[cfg(feature = "plugins")]
mod runtime;
mod scan;
mod search;
pub mod settings;
mod store;
mod tokenize;
pub mod trust;
mod verify;
pub mod watch;
#[cfg(feature = "plugins")]
mod wiki_git;

use std::path::{Path, PathBuf};

use anyhow::Result;
use serde::Serialize;

pub use config::{CitationMode, Config, Mode};
pub use fit::{FitRequest, Fitted};
pub use index::{IndexReport, Skipped};
pub use injection::InjectedContext;
pub use progress::{IndexProgress, IndexStage};
pub use scan::Plan;
pub use search::Hit;
pub use verify::Verification;

#[derive(Debug, Default)]
pub struct IndexOptions {
    /// Force re-extraction and re-embedding of unchanged files.
    pub rebuild: bool,
    /// Omit malformed documents. Network, filesystem and database errors remain fatal.
    pub skip_errors: bool,
}

#[derive(Debug, Serialize)]
pub struct Answer {
    pub answer: String,
    /// Present only when a verification pass was requested.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verification: Option<Verification>,
    /// Source IDs for display, in order of first mention.
    pub citations: Vec<usize>,
    /// All evidence sent to chat, including uncited excerpts for auditing.
    pub sources: Vec<Hit>,
}

/// One indexed document, including files with no extractable chunks.
#[derive(Debug, Serialize)]
pub struct IndexedSource {
    /// Local path or remote document URL, expanded under the configured relative root when available.
    pub path: String,
    pub chunks: usize,
}

#[derive(Debug, Serialize)]
pub struct Status {
    pub database: PathBuf,
    pub mode: Mode,
    pub indexed: bool,
    pub settings_match: bool,
    pub files: usize,
    pub chunks: usize,
    pub dimension: Option<usize>,
    /// Source paths are private by default. Request them with `status_with_files(true)`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sources: Option<Vec<IndexedSource>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checkpoint: Option<checkpoint::Status>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub watch: Option<watch::Status>,
}

/// A blocking client. Each operation opens its own SQLite snapshot.
pub struct Rag {
    config: Config,
}

impl Rag {
    /// Open the configuration selected by RUST_RAG_CONFIG or the standard search paths.
    pub fn discover() -> Result<Self> {
        Self::new(Config::discover(None)?)
    }

    /// Open a single trusted file in isolation. Use `discover` to layer user and project settings.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Self::new(Config::load(path)?)
    }

    pub fn new(config: Config) -> Result<Self> {
        config.validate()?;
        Ok(Self { config })
    }

    /// Preview eligible paths without parsing documents, writing to disk or calling models.
    pub fn plan(&self) -> Result<Plan> {
        scan::discover(&self.config, |_, _| {})
    }

    /// Refresh the index atomically, removing files that have left the corpus.
    pub fn index(&self, options: IndexOptions) -> Result<IndexReport> {
        self.index_with_progress(options, |_| {})
    }

    /// Observe discovery, file and batch progress on the indexing thread.
    /// Callbacks should return promptly. Counts are provisional until `IndexStage::Done`.
    pub fn index_with_progress(
        &self,
        options: IndexOptions,
        mut notify: impl FnMut(IndexProgress<'_>),
    ) -> Result<IndexReport> {
        index::refresh(
            &self.config,
            options.rebuild,
            options.skip_errors,
            &mut notify,
        )
    }

    pub fn status(&self) -> Result<Status> {
        self.status_with_files(false)
    }

    /// Continue a previous manual refresh, keeping only work still valid for this corpus.
    pub fn resume_index(
        &self,
        skip_errors: bool,
        mut notify: impl FnMut(IndexProgress<'_>),
    ) -> Result<IndexReport> {
        index::resume(&self.config, skip_errors, &mut notify)
    }

    /// Publish a standalone read-only copy of the last complete index.
    /// Local sources must have been indexed with `paths.relative_root`.
    pub fn snapshot(&self, dest: &Path) -> Result<()> {
        portable::snapshot(&self.config, dest)
    }

    /// Optionally list sources and counts from the same committed snapshot.
    /// Reads only the index, without rescanning or fetching documents.
    pub fn status_with_files(&self, include_files: bool) -> Result<Status> {
        let mut status = Status {
            database: self.config.paths.database.clone(),
            mode: self.config.retrieval.mode,
            indexed: false,
            settings_match: false,
            files: 0,
            chunks: 0,
            dimension: None,
            sources: include_files.then(Vec::new),
            checkpoint: checkpoint::status(&self.config).unwrap_or_default(),
            watch: watch::status(&self.config).unwrap_or_default(),
        };
        if status.database.try_exists()? {
            let mut db = store::open(&status.database, false)?;
            let tx = db.transaction()?;
            if let Some(meta) = store::metadata(&tx)? {
                status.indexed = true;
                status.dimension = meta.dimension;
                status.settings_match = portable::compatible(
                    &self.config,
                    &meta,
                    self.config.tokenizer_bytes()?.as_deref(),
                )?;
                if let Some(sources) = &mut status.sources {
                    let mut stmt = tx.prepare(
                        "SELECT f.path, (SELECT count(*) FROM chunks c WHERE c.file_id = f.id)
                         FROM files f ORDER BY f.path",
                    )?;
                    let mut rows = stmt.query([])?;
                    while let Some(row) = rows.next()? {
                        let chunks = row.get(1)?;
                        sources.push(IndexedSource {
                            path: portable::expand(&self.config, row.get(0)?, meta.snapshot)?,
                            chunks,
                        });
                        status.chunks += chunks;
                    }
                    status.files = sources.len();
                } else {
                    (status.files, status.chunks) = store::counts(&tx)?;
                }
            }
        }
        Ok(status)
    }

    pub fn search(&self, query: &str, top_k: Option<usize>) -> Result<Vec<Hit>> {
        search::retrieve(
            &self.config,
            query,
            top_k,
            self.config.tokenizer_bytes()?.as_deref(),
            None,
        )
    }

    /// Retrieve and format a bounded, untrusted reference block without calling chat.
    pub fn context(&self, question: &str) -> Result<InjectedContext> {
        injection::build(&self.config, question)
    }

    /// Locally fit the complete OpenCode prompt into its effective model window.
    pub fn fit(&self, request: FitRequest) -> Result<Fitted> {
        fit::fit(&self.config, request)
    }

    /// Answer from selected passages. With `ask.verify`, send the draft back
    /// to the same endpoint for review before rendering local references.
    pub fn ask(&self, question: &str, top_k: Option<usize>) -> Result<Answer> {
        let sources = search::for_answer(&self.config, question, top_k)?;
        let settings = &self.config.ask;
        if sources.is_empty() {
            return Ok(Answer {
                answer: "No matching passages found in the index.".to_owned(),
                verification: settings.verify.then_some(Verification::NoMatches),
                citations: vec![],
                sources,
            });
        }
        let remote = model::Remote::new(&self.config, &self.config.chat, "chat")?;
        remote.answer(question, sources, settings)
    }
}
