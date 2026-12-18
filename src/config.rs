use std::{
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use reqwest::Url;
use serde::{Deserialize, Serialize};

use crate::trust::Source;

mod providers;
pub use providers::{Provider, ProviderKind};

pub const EXAMPLE: &str = include_str!("../rag.example.toml");

#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub paths: Paths,
    pub network: Network,
    pub files: Files,
    pub confluence: Confluence,
    pub plugins: std::collections::BTreeMap<String, crate::plugins::Instance>,
    pub watch: crate::watch::Settings,
    pub chunking: Chunking,
    pub retrieval: Retrieval,
    pub ask: AskSettings,
    pub adaptive: crate::relevance::Adaptive,
    pub deduplication: crate::relevance::Deduplication,
    pub cache: crate::cache::CacheSettings,
    pub injection: Injection,
    pub providers: std::collections::BTreeMap<String, Provider>,
    pub embeddings: Model,
    pub chat: Model,
    pub reranker: Reranker,
    pub context_limit: usize,
    pub timeout_seconds: u64,
    pub embedding_batch_size: usize,
    #[serde(skip)]
    pub(crate) sources: Vec<PathBuf>,
    #[serde(skip)]
    pub(crate) selected: Option<PathBuf>,
}

/// Shared HTTP policy for Rust requests, including remote tokenization.
#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Network {
    /// "system" (default), "direct", or a fixed HTTP(S) proxy URL.
    pub proxy: String,
}

impl Default for Network {
    fn default() -> Self {
        Self {
            proxy: "system".to_owned(),
        }
    }
}

impl Network {
    fn validate(&self) -> Result<()> {
        if !matches!(self.proxy.as_str(), "system" | "direct") {
            ensure!(
                Url::parse(&self.proxy).is_ok_and(|url| valid_url(&url) && url.path() == "/"),
                "network.proxy must be system, direct, or an HTTP(S) proxy URL without credentials, path, query or fragment"
            );
        }
        Ok(())
    }
}

fn valid_url(url: &Url) -> bool {
    matches!(url.scheme(), "https" | "http")
        && url.host().is_some()
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none()
}

#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Paths {
    pub roots: Vec<PathBuf>,
    /// Common base for portable local file keys. Resolve it in the declaring TOML.
    pub relative_root: Option<PathBuf>,
    pub database: PathBuf,
    /// Directory of installed source plugin packages, one subdirectory per ID.
    pub plugins: PathBuf,
    pub tokenizer: Option<PathBuf>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Files {
    pub exclude: Vec<String>,
    pub extensions: Option<Vec<String>>,
    pub max_bytes: u64,
    #[serde(skip_serializing)]
    pub respect_ignore_files: bool,
    #[serde(skip_serializing)]
    pub fast_incremental: bool,
}

/// Optional on-premises Confluence Data Center source. Store only credential
/// references in TOML. The plugin never receives the bearer token.
#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Confluence {
    pub enabled: bool,
    pub base_url: String,
    pub spaces: Vec<String>,
    pub api_key_env: Option<String>,
    pub api_key_keyring: Option<String>,
    pub component: Option<PathBuf>,
    pub component_sha256: Option<String>,
    pub page_size: u32,
    pub max_pages: usize,
    pub attachments: crate::plugins::Attachments,
    pub retry: crate::plugins::Retry,
}

impl Default for Confluence {
    fn default() -> Self {
        Self {
            enabled: false,
            base_url: String::new(),
            spaces: vec![],
            api_key_env: None,
            api_key_keyring: None,
            component: None,
            component_sha256: None,
            page_size: 50,
            max_pages: 10_000,
            attachments: Default::default(),
            retry: Default::default(),
        }
    }
}

impl Confluence {
    /// Reuse URL-scoped OS credentials and bearer-token validation.
    pub fn credentials(&self) -> Model {
        Model {
            base_url: self.base_url.clone(),
            api_key_env: self.api_key_env.clone(),
            api_key_keyring: self.api_key_keyring.clone(),
            ..Default::default()
        }
    }

    fn validate(&self) -> Result<()> {
        let auth = self.credentials();
        auth.validate("confluence")?;
        if !self.enabled {
            return Ok(());
        }
        ensure!(
            cfg!(feature = "plugins"),
            "Confluence is enabled. Build rust-rag with --features confluence to use this source"
        );
        ensure!(
            matches!((&self.component, &self.component_sha256), (None, None))
                || (self.component.is_some()
                    && self.component_sha256.as_ref().is_some_and(|s| {
                        s.len() == 64 && s.bytes().all(|c| c.is_ascii_hexdigit())
                    })),
            "a custom confluence.component requires a matching 64-digit confluence.component_sha256"
        );
        let url = auth.endpoint_url("confluence")?;
        ensure!(
            url.scheme() == "https" || crate::credentials::loopback(&url),
            "confluence.base_url requires HTTPS except on loopback"
        );
        ensure!(
            auth.api_key_env.is_some() || auth.api_key_keyring.is_some(),
            "set confluence.api_key_env or confluence.api_key_keyring to supply a personal access token"
        );
        let mut keys = std::collections::BTreeSet::new();
        ensure!(
            !self.spaces.is_empty()
                && self.spaces.iter().all(|key| !key.is_empty()
                    && key.len() <= 255
                    && !key.chars().any(|c| c.is_control() || c.is_whitespace())
                    && keys.insert(key.to_lowercase())),
            "confluence.spaces must contain distinct nonempty space keys"
        );
        ensure!(
            (1..=200).contains(&self.page_size),
            "confluence.page_size must be 1..=200"
        );
        ensure!(
            (1..=1_000_000).contains(&self.max_pages),
            "confluence.max_pages must be 1..=1000000"
        );
        Ok(())
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Chunking {
    pub size: usize,
    pub overlap: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    Lexical,
    Vector,
    Hybrid,
}

#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Retrieval {
    pub mode: Mode,
    pub top_k: usize,
}

/// How the chat model should attribute the evidence behind an answer.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum CitationMode {
    /// Cite substantive claims and explicit source requests. Keep simple answers clean.
    #[default]
    Auto,
    /// Request citations and always show a source list when there is evidence.
    Always,
    /// Request an answer without citations and suppress the source list.
    Never,
}

#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AskSettings {
    pub citations: CitationMode,
    /// Check the draft against the same passages in a second chat request.
    pub verify: bool,
    /// Ask compatible endpoints for a JSON object in the review response.
    pub verify_json_mode: bool,
    /// Drop incidental partial keyword matches relative to the strongest BM25 score.
    pub min_lexical_ratio: f64,
}

impl Default for AskSettings {
    fn default() -> Self {
        Self {
            citations: CitationMode::Auto,
            verify: false,
            verify_json_mode: true,
            min_lexical_ratio: 0.001,
        }
    }
}

/// Presentation settings for automatic OpenCode context. These never change the index.
#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Injection {
    pub enabled: bool,
    pub context_limit: Option<usize>,
    pub tokenizer: Option<PathBuf>,
    pub top_k: Option<usize>,
    pub max_context_chars: usize,
    pub max_context_tokens: Option<usize>,
    pub min_score: Option<f64>,
    pub stop_words: Vec<String>,
}

pub(crate) const DEFAULT_STOP_WORDS: &str = "a an and are as at be by can could did do does for from has have how i in is it me my of on or our please should that the their there these this to was we what when where which who why will with would you your";

impl Default for Injection {
    fn default() -> Self {
        Self {
            enabled: true,
            context_limit: None,
            tokenizer: None,
            top_k: None,
            max_context_chars: 6000,
            max_context_tokens: None,
            min_score: None,
            stop_words: DEFAULT_STOP_WORDS
                .split_whitespace()
                .map(str::to_owned)
                .collect(),
        }
    }
}

/// Omission preserves legacy local JSON / byte estimates. Neither explicit
/// choice ever falls back to an estimate when a tokenizer is unavailable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum TokenizerSource {
    Local,
    Remote,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Model {
    pub provider: String,
    // Effective settings populated only after merging the provider layers.
    #[serde(skip)]
    pub provider_kind: ProviderKind,
    #[serde(skip)]
    pub base_url: String,
    pub model: String,
    #[serde(skip)]
    pub api_key_env: Option<String>,
    /// Account label for an API key in the OS password store, scoped to base_url.
    #[serde(skip)]
    pub api_key_keyring: Option<String>,
    pub context_limit: Option<usize>,
    pub tokenizer: Option<PathBuf>,
    pub tokenizer_source: Option<TokenizerSource>,
    pub tokenize_endpoint: Option<String>,
    pub tokenize_field: Option<String>,
}

impl Model {
    pub fn is_anthropic(&self) -> bool {
        self.provider_kind == ProviderKind::Anthropic
    }

    pub(crate) fn endpoint_url(&self, section: &str) -> Result<Url> {
        ensure!(
            !self.base_url.is_empty() || !matches!(section, "chat" | "embeddings" | "reranker"),
            "configure {section}.provider with the name of a built-in or custom provider"
        );
        let url = Url::parse(&self.base_url)
            .with_context(|| format!("configure {section}.base_url with an HTTP(S) URL"))?;
        ensure!(
            !self.base_url.chars().any(char::is_control) && valid_url(&url),
            "{section}.base_url must be an HTTP(S) URL without credentials, query, or fragment"
        );
        Ok(url)
    }

    pub(crate) fn validate(&self, section: &str) -> Result<()> {
        ensure!(
            self.api_key_env.is_none() || self.api_key_keyring.is_none(),
            "choose only one of {section}.api_key_env and {section}.api_key_keyring"
        );
        if let Some(account) = &self.api_key_keyring {
            ensure!(
                !account.is_empty()
                    && account.trim() == account
                    && !account.chars().any(char::is_control),
                "{section}.api_key_keyring must be a nonempty account name with no surrounding whitespace"
            );
        }
        if let Some(name) = &self.api_key_env {
            ensure!(
                !name.is_empty()
                    && name.trim() == name
                    && !name.contains('=')
                    && !name.chars().any(char::is_control),
                "{section}.api_key_env must be an environment variable name"
            );
        }
        let configured = self.tokenize_endpoint.is_some() || self.tokenize_field.is_some();
        ensure!(
            !configured || self.tokenizer_source == Some(TokenizerSource::Remote),
            "set {section}.tokenizer_source = \"remote\" when configuring a tokenizer endpoint or field"
        );
        if let Some(path) = self.tokenize_endpoint.as_deref() {
            ensure!(
                path.starts_with('/')
                    && !path.starts_with("//")
                    && path.len() > 1
                    && !path.contains(['?', '#', '\\'])
                    && !path.chars().any(|c| c.is_control() || c.is_whitespace())
                    && !path.split('/').any(|s| matches!(s, "." | "..")),
                "{section}.tokenize_endpoint must be a path on the model host, such as /v1/tokenize"
            );
        }
        if let Some(field) = self.tokenize_field.as_deref() {
            ensure!(
                !self.is_anthropic(),
                "remove {section}.tokenize_field for Anthropic, which counts structured messages"
            );
            ensure!(
                matches!(field, "text" | "prompt" | "content" | "input" | "messages"),
                "{section}.tokenize_field must be text, prompt, content, input or messages"
            );
        }
        Ok(())
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RerankApi {
    #[default]
    Rerank,
    Chat,
}

#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Reranker {
    pub enabled: bool,
    pub api: RerankApi,
    pub candidates: usize,
    pub top_k: Option<usize>,
    pub min_score: Option<f64>,
    #[serde(flatten)]
    pub endpoint: Model,
}

impl Default for Reranker {
    fn default() -> Self {
        Self {
            enabled: false,
            api: RerankApi::Rerank,
            candidates: 30,
            top_k: None,
            min_score: None,
            endpoint: Model::default(),
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            paths: Paths::default(),
            network: Network::default(),
            files: Files::default(),
            confluence: Confluence::default(),
            plugins: Default::default(),
            watch: Default::default(),
            chunking: Chunking::default(),
            retrieval: Retrieval::default(),
            ask: AskSettings::default(),
            adaptive: Default::default(),
            deduplication: Default::default(),
            cache: Default::default(),
            injection: Injection::default(),
            providers: providers::defaults(),
            embeddings: Model::default(),
            chat: Model::default(),
            reranker: Reranker::default(),
            context_limit: 32768,
            timeout_seconds: 90,
            embedding_batch_size: 16,
            sources: Vec::new(),
            selected: None,
        }
    }
}

impl Default for Paths {
    fn default() -> Self {
        Self {
            roots: vec![".".into()],
            relative_root: None,
            database: ".rust-rag/index.sqlite3".into(),
            plugins: "plugins".into(),
            tokenizer: None,
        }
    }
}

impl Default for Files {
    fn default() -> Self {
        Self {
            exclude: vec![],
            extensions: None,
            max_bytes: 16 * 1024 * 1024,
            respect_ignore_files: true,
            fast_incremental: true,
        }
    }
}

impl Default for Chunking {
    fn default() -> Self {
        Self {
            size: 1200,
            overlap: 150,
        }
    }
}

impl Default for Retrieval {
    fn default() -> Self {
        Self {
            mode: Mode::Lexical,
            top_k: 5,
        }
    }
}

// Merge only keys present in the TOML. Applying serde defaults to each layer
// first would replace inherited settings with defaults such as an empty model.
fn overlay(base: &mut toml::Table, layer: &toml::Table) {
    for (name, value) in layer {
        if let (Some(toml::Value::Table(lower)), toml::Value::Table(upper)) =
            (base.get_mut(name), value)
        {
            overlay(lower, upper);
        } else {
            // Ordered lists (including roots and exclusions) replace as a unit.
            base.insert(name.clone(), value.clone());
        }
    }
}

type LayerTables<'a> = Vec<(&'a Source, toml::Table)>;

impl Config {
    /// Merge user defaults with the selected project or an explicit override.
    pub fn discover(explicit: Option<&Path>) -> Result<Self> {
        crate::discovery::select(explicit)?
            .context(
                "no rag.toml found. Run rust-rag init, rust-rag init --user, or specify --config",
            )?
            .load()
    }

    /// Parse exactly one file without consulting the user's environment.
    /// Use `Config::discover(Some(path))` for the CLI's layered --config behavior.
    pub fn load(path: impl AsRef<Path>) -> Result<Self> {
        Self::parse(&[Source::read(path.as_ref())?])
    }

    /// The paths used by this configuration, lowest priority first.
    pub fn sources(&self) -> &[PathBuf] {
        &self.sources
    }

    fn draft_sources(layers: &[(PathBuf, String)]) -> Vec<Source> {
        layers
            .iter()
            .map(|(path, raw)| Source {
                selected: path.clone(),
                file: path.clone(),
                raw: raw.clone(),
            })
            .collect()
    }

    /// Validate in-memory drafts in increasing priority order. This does not
    /// read the listed files or grant trust to any layer.
    pub fn validate_layers(layers: &[(PathBuf, String)]) -> Result<Self> {
        Self::parse(&Self::draft_sources(layers))
    }

    /// Values for the editor, including built-in providers. Paths remain as
    /// written. Use validate_layers before saving to check cross-field rules.
    pub fn merged_layers(layers: &[(PathBuf, String)]) -> Result<toml::Table> {
        Ok(Self::merge(&Self::draft_sources(layers))?.0)
    }

    fn merge(sources: &[Source]) -> Result<(toml::Table, LayerTables<'_>)> {
        ensure!(!sources.is_empty(), "missing configuration");
        let mut tables = Vec::new();
        let mut merged = toml::Table::new();
        merged.insert(
            "providers".into(),
            toml::Value::try_from(providers::defaults())?,
        );
        for source in sources {
            // Do not display whole TOML lines, which can contain credentials.
            let table: toml::Table =
                toml::from_str(&source.raw).map_err(|e: toml::de::Error| {
                    let at = e
                        .span()
                        .map(|span| {
                            let line = source.raw.as_bytes()[..span.start]
                                .iter()
                                .filter(|&&b| b == b'\n')
                                .count()
                                + 1;
                            format!(" at line {line}")
                        })
                        .unwrap_or_default();
                    anyhow::anyhow!(
                        "invalid config {}{at}: {}",
                        source.file.display(),
                        e.message()
                    )
                })?;
            providers::prepare_layer(&mut merged, &table).map_err(|error| {
                anyhow::anyhow!("invalid config {}: {error}", source.file.display())
            })?;
            // Check the schema of each source, even if a later file would mask
            // an invalid type. Check constraints across fields after merging.
            if sources.len() > 1 {
                Self::decode(table.clone(), &source.file)?;
            }
            // Credentials and manifest paths belong to the plugin layer
            // which supplied them. Never forward a PAT to a new endpoint.
            if let Some(instances) = table.get("plugins").and_then(toml::Value::as_table) {
                for (id, value) in instances {
                    if let Some(lower) = merged
                        .get_mut("plugins")
                        .and_then(|p| p.get_mut(id))
                        .and_then(toml::Value::as_table_mut)
                    {
                        if ["plugin", "manifest", "base_url", "repository"]
                            .iter()
                            .any(|key| value.get(*key).is_some_and(|v| Some(v) != lower.get(*key)))
                        {
                            lower.remove("credentials");
                        } else if let Some(slots) =
                            value.get("credentials").and_then(toml::Value::as_table)
                            && let Some(inherited) = lower
                                .get_mut("credentials")
                                .and_then(toml::Value::as_table_mut)
                        {
                            inherited.retain(|k, _| !slots.contains_key(k));
                        }
                    }
                }
            }
            overlay(&mut merged, &table);
            tables.push((source, table));
        }
        Ok((merged, tables))
    }

    pub(crate) fn parse(sources: &[Source]) -> Result<Self> {
        let primary = sources.last().context("missing configuration")?;
        let (merged, tables) = Self::merge(sources)?;
        let mut cfg = Self::decode(merged, &primary.file)?;
        // Each path belongs to the file which supplied that key. Paths from
        // built-in defaults use the topmost file, including the default root.
        let resolve = |entry: &mut PathBuf, section: &str, key: &str| -> Result<()> {
            ensure!(!entry.as_os_str().is_empty(), "paths cannot be empty");
            let origin = tables
                .iter()
                .rev()
                .find(|(_, table)| table.get(section).and_then(|v| v.get(key)).is_some())
                .map(|(src, _)| *src)
                .unwrap_or(primary);
            let dir = origin.file.parent().context("missing config directory")?;
            *entry = dir.join(&*entry);
            Ok(())
        };
        for root in &mut cfg.paths.roots {
            resolve(root, "paths", "roots")?;
        }
        resolve(&mut cfg.paths.database, "paths", "database")?;
        resolve(&mut cfg.paths.plugins, "paths", "plugins")?;
        for (entry, section, key) in [
            (&mut cfg.paths.relative_root, "paths", "relative_root"),
            (&mut cfg.cache.path, "cache", "path"),
            (&mut cfg.confluence.component, "confluence", "component"),
            (&mut cfg.paths.tokenizer, "paths", "tokenizer"),
            (&mut cfg.injection.tokenizer, "injection", "tokenizer"),
            (&mut cfg.chat.tokenizer, "chat", "tokenizer"),
            (&mut cfg.embeddings.tokenizer, "embeddings", "tokenizer"),
            (
                &mut cfg.reranker.endpoint.tokenizer,
                "reranker",
                "tokenizer",
            ),
        ] {
            if let Some(path) = entry {
                resolve(path, section, key)?;
            }
        }
        cfg.resolve_providers(&tables)?;
        for (name, plugin) in &mut cfg.plugins {
            if let Some(path) = &mut plugin.manifest {
                let file = tables
                    .iter()
                    .rev()
                    .find(|(_, t)| {
                        t.get("plugins")
                            .and_then(|p| p.get(name))
                            .and_then(|v| v.get("manifest"))
                            .is_some()
                    })
                    .context("missing manifest layer")?
                    .0;
                ensure!(!path.as_os_str().is_empty(), "empty plugin manifest path");
                *path = file
                    .file
                    .parent()
                    .context("missing configuration directory")?
                    .join(&*path);
            }
        }
        cfg.sources = sources.iter().map(|s| s.file.clone()).collect();
        cfg.selected = Some(primary.selected.clone());
        cfg.validate()?;
        Ok(cfg)
    }

    fn decode(table: toml::Table, file: &Path) -> Result<Self> {
        table.try_into().map_err(|e: toml::de::Error| {
            anyhow::anyhow!("invalid config {}: {}", file.display(), e.message())
        })
    }

    /// Validate settings without opening the configured paths or contacting providers.
    pub fn validate(&self) -> Result<()> {
        self.adaptive.validate()?;
        self.deduplication.validate()?;
        self.cache.validate(&self.paths.database)?;
        self.confluence.validate()?;
        self.watch.validate()?;
        crate::plugins::validate(self)?;
        crate::scan::exclusions(self)?;
        ensure!(
            !self.paths.roots.is_empty()
                || self.confluence.enabled
                || self.plugins.values().any(|p| p.enabled),
            "paths.roots must include a file or directory unless a source plugin is enabled"
        );
        ensure!(
            self.files.max_bytes > 0 && self.files.max_bytes < u64::MAX,
            "invalid files.max_bytes"
        );
        if let Some(exts) = &self.files.extensions {
            ensure!(
                !exts.is_empty()
                    && exts
                        .iter()
                        .all(|e| !e.trim_start_matches('.').is_empty()
                            && !e.contains(['/', '\\', '*'])),
                "files.extensions must be a nonempty array of file extensions"
            );
        }
        ensure!(
            (1..=65536).contains(&self.chunking.size) && self.chunking.overlap < self.chunking.size,
            "chunking.size must be 1..=65536 and chunking.overlap must be smaller"
        );
        ensure!(
            (1..=128).contains(&self.embedding_batch_size),
            "embedding_batch_size must be 1..=128"
        );
        ensure!(
            (1..=3600).contains(&self.timeout_seconds),
            "timeout_seconds must be 1..=3600"
        );
        self.top_k(self.injection.top_k)?;
        self.top_k(Some(self.retrieval.top_k))?;
        self.top_k(self.reranker.top_k)?;
        ensure!(
            (0.0..=1.0).contains(&self.ask.min_lexical_ratio),
            "ask.min_lexical_ratio must be between 0 and 1"
        );
        ensure!(
            (1..=200).contains(&self.reranker.candidates),
            "reranker.candidates must be 1..=200"
        );
        ensure!(
            self.reranker.min_score.is_none_or(f64::is_finite),
            "reranker.min_score must be finite"
        );
        self.network.validate()?;
        self.validate_models()?;
        for limit in [
            Some(self.context_limit),
            self.embeddings.context_limit,
            self.chat.context_limit,
            self.reranker.endpoint.context_limit,
            self.injection.context_limit,
        ]
        .into_iter()
        .flatten()
        {
            ensure!(limit > 0, "context_limit must be positive");
        }
        ensure!(
            (1..=131072).contains(&self.injection.max_context_chars),
            "injection.max_context_chars must be 1..=131072"
        );
        if let Some(limit) = self.injection.max_context_tokens {
            ensure!(limit > 0, "injection.max_context_tokens must be positive");
        }
        ensure!(
            self.injection.min_score.is_none_or(f64::is_finite),
            "injection.min_score must be finite"
        );
        Ok(())
    }

    pub(crate) fn top_k(&self, override_k: Option<usize>) -> Result<usize> {
        let k = override_k
            .or(self.reranker.top_k.filter(|_| self.reranker.enabled))
            .unwrap_or(self.retrieval.top_k);
        ensure!((1..=50).contains(&k), "top_k must be 1..=50");
        Ok(k)
    }

    pub(crate) fn vectors(&self) -> bool {
        self.retrieval.mode != Mode::Lexical
    }

    // Only settings affecting indexed content belong here. The chat model, key,
    // ranking, batch size and top_k can change freely between invocations.
    pub(crate) fn signature(&self, tokenizer: Option<&[u8]>) -> Result<String> {
        let model = self.vectors().then(|| {
            (
                self.embeddings.base_url.trim_end_matches('/'),
                &self.embeddings.model,
            )
        });
        let digest = tokenizer.map(crate::chunk::tokenizer_signature);
        let bytes = serde_json::to_vec(&(
            1,
            crate::portable::signature_roots(self)?,
            &self.files,
            &self.chunking,
            digest,
            model,
        ))?;
        // The default scope remains byte-compatible with pre-connector indexes.
        // A disabled or retargeted connector must never serve stale wiki pages.
        let mut hash = blake3::Hasher::new();
        hash.update(&bytes);
        if !self.files.respect_ignore_files {
            hash.update(b"no-ignore-files");
        }
        if self.confluence.enabled || self.plugins.values().any(|p| p.enabled) {
            hash.update(crate::plugins::signature(self)?.as_bytes());
        }
        Ok(hash.finalize().to_hex().to_string())
    }

    pub(crate) fn tokenizer_bytes(&self) -> Result<Option<Vec<u8>>> {
        self.paths
            .tokenizer
            .as_ref()
            .map(|path| {
                fs::read(path).with_context(|| format!("cannot read tokenizer {}", path.display()))
            })
            .transpose()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn editor_preview_and_config_share_the_same_provider_merge() -> Result<()> {
        let drafts = [
            (
                "user/rag.toml".into(),
                "[providers.shared]\nbase_url = 'https://models.invalid/v1'\napi_key_env = 'SHARED_KEY'\ntokenizer = 'tokens.json'\n[chat]\nprovider = 'shared'".into(),
            ),
            (
                "project/rag.toml".into(),
                "[providers.shared]\napi_key_keyring = 'office'\n[chat]\nmodel = 'chat-model'".into(),
            ),
        ];
        let preview = Config::merged_layers(&drafts)?;
        let provider = &preview["providers"]["shared"];
        assert_eq!(provider["tokenizer"].as_str(), Some("tokens.json"));
        assert_eq!(provider["api_key_keyring"].as_str(), Some("office"));
        assert!(provider.get("api_key_env").is_none());
        let cfg = Config::validate_layers(&drafts)?;
        assert_eq!(cfg.chat.api_key_keyring.as_deref(), Some("office"));
        assert!(cfg.chat.api_key_env.is_none());
        assert_eq!(
            cfg.chat.tokenizer.as_deref(),
            Some(Path::new("user/tokens.json"))
        );
        assert_eq!(cfg.chat.model, "chat-model");
        Ok(())
    }

    #[test]
    fn plugin_directory_follows_the_declaring_layer_or_primary_by_default() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let user = root.join("user");
        let project = root.join("project");
        let parse = |defaults: &str, overrides: &str| {
            let layer = |dir: &Path, raw: &str| Source {
                selected: dir.join("rag.toml"),
                file: dir.join("rag.toml"),
                raw: raw.into(),
            };
            Config::parse(&[layer(&user, defaults), layer(&project, overrides)])
        };
        assert_eq!(parse("", "")?.paths.plugins, project.join("plugins"));
        let shared = "[paths]\nplugins = 'shared packages'";
        assert_eq!(
            parse(shared, "[paths]\nroots = ['docs']")?.paths.plugins,
            user.join("shared packages")
        );
        assert_eq!(
            parse(shared, "[paths]\nplugins = 'connectors'")?
                .paths
                .plugins,
            project.join("connectors")
        );
        let absolute = format!("[paths]\nplugins = {}", toml::Value::try_from(&user)?);
        assert_eq!(parse("", &absolute)?.paths.plugins, user);
        assert!(parse(shared, "[paths]\nplugins = ''").is_err());
        Ok(())
    }
}
