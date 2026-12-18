//! One ordered field catalog for the terminal editor and the annotated TOML.
//! Read values from Rust defaults, never from a user's active configuration.

use crate::{
    Config,
    config::{CitationMode, Provider, RerankApi},
    plugins::Instance,
};
use std::fmt::Write as _;

pub struct Field {
    pub path: &'static str,
    /// TOML literal, or an empty string when the setting is optional.
    pub default: String,
    pub help: &'static str,
}

fn literal(value: &impl serde::Serialize) -> String {
    toml::Value::try_from(value)
        .expect("serializable configuration default")
        .to_string()
}

pub fn fields() -> Vec<Field> {
    let c = Config::default();
    let p = Provider::default();
    let i = Instance::default();
    let mut list = Vec::new();
    macro_rules! field {
        ($name:expr, $value:expr, $help:literal) => {
            list.push(Field {
                path: $name,
                default: literal(&$value),
                help: $help,
            })
        };
    }
    macro_rules! optional {
        ($name:expr, $value:expr, $help:literal) => {
            list.push(Field {
                path: $name,
                default: $value.as_ref().map(literal).unwrap_or_default(),
                help: $help,
            })
        };
    }
    field!(
        "context_limit",
        c.context_limit,
        "Total tokens available per model request, including room for the reply."
    );
    field!(
        "timeout_seconds",
        c.timeout_seconds,
        "HTTP request timeout in seconds."
    );
    field!(
        "embedding_batch_size",
        c.embedding_batch_size,
        "Maximum inputs per embedding batch. The token budget can split batches further."
    );
    field!(
        "network.proxy",
        c.network.proxy,
        "Use system proxy settings and environment, direct for no proxy, or an HTTP(S) URL. TLS uses system trust roots."
    );
    field!(
        "paths.roots",
        c.paths.roots,
        "Files and directories to index. Use [] for remote sources only."
    );
    field!(
        "paths.database",
        c.paths.database,
        "SQLite index on a local disk. Share a copy with rust-rag snapshot."
    );
    field!(
        "paths.plugins",
        c.paths.plugins,
        "Directory of plugin packages, each with a manifest and an external Wasm component."
    );
    optional!(
        "paths.relative_root",
        c.paths.relative_root,
        "Store paths relative to this directory. Snapshot readers can set their own root."
    );
    optional!(
        "paths.tokenizer",
        c.paths.tokenizer,
        "Shared Hugging Face tokenizer JSON for chunking and local token counting."
    );
    field!(
        "files.exclude",
        c.files.exclude,
        "Glob patterns relative to each root. Use **/ to match at any depth."
    );
    optional!(
        "files.extensions",
        c.files.extensions,
        "Replace the built-in list of document, Markdown and source extensions."
    );
    field!(
        "files.max_bytes",
        c.files.max_bytes,
        "Skip larger local files. Check the selection with index --dry-run."
    );
    field!(
        "files.respect_ignore_files",
        c.files.respect_ignore_files,
        "Honor ignore rules such as .gitignore and .ignore."
    );
    field!(
        "files.fast_incremental",
        c.files.fast_incremental,
        "Reuse unchanged file metadata. Disable to hash all files on unreliable filesystems."
    );
    field!(
        "watch.local_interval_seconds",
        c.watch.local_interval_seconds,
        "Seconds between local scans by rust-rag watch."
    );
    field!(
        "watch.remote_interval_seconds",
        c.watch.remote_interval_seconds,
        "Seconds between remote source refreshes unless the instance overrides this."
    );
    field!(
        "watch.max_backoff_seconds",
        c.watch.max_backoff_seconds,
        "Maximum scheduler backoff in seconds after repeated failures."
    );
    field!(
        "chunking.size",
        c.chunking.size,
        "Chunk length in Unicode characters or tokens with paths.tokenizer."
    );
    field!(
        "chunking.overlap",
        c.chunking.overlap,
        "Units shared by adjacent chunks. Must be less than size."
    );
    field!(
        "retrieval.mode",
        c.retrieval.mode,
        "Choose lexical for local SQLite FTS5, vector for embeddings or hybrid for both."
    );
    field!(
        "retrieval.top_k",
        c.retrieval.top_k,
        "Default number of passages to return."
    );
    field!(
        "ask.citations",
        match c.ask.citations {
            CitationMode::Auto => "auto",
            CitationMode::Always => "always",
            CitationMode::Never => "never",
        },
        "Use auto for selective citations, always to list sources or never to hide them."
    );
    field!(
        "ask.verify",
        c.ask.verify,
        "Send the draft and evidence to the chat model for a second pass. Override with --verify or --no-verify."
    );
    field!(
        "ask.verify_json_mode",
        c.ask.verify_json_mode,
        "Request JSON mode on compatible OpenAI endpoints. All reviewers must return a valid verdict."
    );
    field!(
        "ask.min_lexical_ratio",
        c.ask.min_lexical_ratio,
        "Discard weak keyword matches relative to the best score. Zero disables this filter. Reranking bypasses it."
    );
    field!(
        "adaptive.enabled",
        c.adaptive.enabled,
        "Filter weak automatic OpenCode context. Manual search and ask bypass these filters."
    );
    field!(
        "adaptive.skip_greetings",
        c.adaptive.skip_greetings,
        "Skip retrieval for greetings and short social messages."
    );
    field!(
        "adaptive.min_cosine",
        c.adaptive.min_cosine,
        "Minimum cosine similarity before hybrid fusion. Use -1 to disable."
    );
    field!(
        "adaptive.min_relative_score",
        c.adaptive.min_relative_score,
        "Minimum fraction of the best positive relevance score. Zero disables."
    );
    field!(
        "deduplication.enabled",
        c.deduplication.enabled,
        "Keep the highest-ranked occurrence of repeated passages."
    );
    field!(
        "deduplication.similarity",
        c.deduplication.similarity,
        "Word trigram Jaccard threshold. Use 1 for exact matches only."
    );
    field!(
        "deduplication.overfetch",
        c.deduplication.overfetch,
        "Local candidate multiplier from 1 through 16 before deduplication."
    );
    field!(
        "cache.enabled",
        c.cache.enabled,
        "Persist unencrypted embeddings and remote token counts on disk."
    );
    optional!(
        "cache.path",
        c.cache.path,
        "Custom cache file. Otherwise append .cache.sqlite3 to the database path."
    );
    field!(
        "cache.max_entries",
        c.cache.max_entries,
        "Maximum number of cached results."
    );
    field!(
        "cache.ttl_seconds",
        c.cache.ttl_seconds,
        "Seconds to keep cached results."
    );
    field!(
        "injection.enabled",
        c.injection.enabled,
        "Let OpenCode retrieve supporting passages before generation."
    );
    optional!(
        "injection.context_limit",
        c.injection.context_limit,
        "Override the global context window for the assembled OpenCode prompt."
    );
    optional!(
        "injection.tokenizer",
        c.injection.tokenizer,
        "Local JSON for OpenCode prompt fitting. Otherwise use paths.tokenizer or byte estimates."
    );
    optional!(
        "injection.top_k",
        c.injection.top_k,
        "Override the active retrieval count for automatic context."
    );
    field!(
        "injection.max_context_chars",
        c.injection.max_context_chars,
        "Maximum characters of retrieved context. A full conversation can reduce this further."
    );
    optional!(
        "injection.max_context_tokens",
        c.injection.max_context_tokens,
        "Additional token ceiling for just the injected references."
    );
    optional!(
        "injection.min_score",
        c.injection.min_score,
        "Optional score floor. Choose a value for the active retrieval method."
    );
    field!(
        "injection.stop_words",
        c.injection.stop_words,
        "Words excluded from automatic keyword queries. Use [] to keep all words."
    );

    macro_rules! counting {
        ($prefix:literal,$model:expr) => {
            optional!(concat!($prefix,".context_limit"), $model.context_limit, "Override the inherited total token window. Model settings take precedence over provider and global values.");
            optional!(concat!($prefix,".tokenizer"), $model.tokenizer, "Local tokenizer JSON. Overrides paths.tokenizer for this model or provider.");
            optional!(concat!($prefix,".tokenizer_source"), $model.tokenizer_source, "Use local to require JSON or remote for the provider's token API. Without a choice, use local JSON or a UTF-8 byte estimate.");
            optional!(concat!($prefix,".tokenize_endpoint"), $model.tokenize_endpoint, "Remote only. Absolute path on this provider's host. Defaults normally resolve to /v1/tokenize or /v1/messages/count_tokens for Claude.");
            optional!(concat!($prefix,".tokenize_field"), $model.tokenize_field, "OpenAI-compatible remote input field. Use text, prompt, input, content or messages for chat templates. Omit for Claude.");
        };
    }
    field!(
        "providers.<id>.type",
        p.kind,
        "Protocol for a custom provider. Choose openai-compatible or anthropic."
    );
    field!(
        "providers.<id>.base_url",
        p.base_url,
        "API root including version prefix. Use HTTPS for remote systems."
    );
    optional!(
        "providers.<id>.api_key_env",
        p.api_key_env,
        "Environment variable name. Choose one credential source or omit both for a keyless custom server."
    );
    optional!(
        "providers.<id>.api_key_keyring",
        p.api_key_keyring,
        "OS password store account. Save the secret once with rust-rag credential set provider.local."
    );
    counting!("providers.<id>", p);
    macro_rules! role {
        ($name:literal,$model:expr) => {
            field!(concat!($name,".provider"), $model.provider, "Required provider ID for this model. Use openai, claude for chat, or a named custom provider.");
            field!(concat!($name,".model"), $model.model, "Model ID as advertised by the selected provider. Replace the sample before use.");
            counting!($name, $model);
        };
    }
    role!("embeddings", c.embeddings);
    role!("chat", c.chat);
    field!(
        "reranker.enabled",
        c.reranker.enabled,
        "Send the question and candidates for reranking, even in lexical mode."
    );
    field!(
        "reranker.api",
        match c.reranker.api {
            RerankApi::Rerank => "rerank",
            RerankApi::Chat => "chat",
        },
        "Choose rerank for a native /rerank endpoint or chat for model-based scoring."
    );
    field!(
        "reranker.candidates",
        c.reranker.candidates,
        "Maximum number of candidates considered before reranking."
    );
    optional!(
        "reranker.top_k",
        c.reranker.top_k,
        "Override retrieval.top_k when reranking is enabled."
    );
    optional!(
        "reranker.min_score",
        c.reranker.min_score,
        "Drop reranked passages below this model-specific score."
    );
    role!("reranker", c.reranker.endpoint);

    macro_rules! source {
        ($name:literal,$src:expr) => {
            field!(
                concat!($name, ".enabled"),
                $src.enabled,
                "Enable this source after installing the plugin and reviewing its permissions."
            );
            field!(
                concat!($name, ".base_url"),
                $src.base_url,
                "Site URL including any deployment path. GitHub Wiki uses https://github.com."
            );
            field!(
                concat!($name, ".spaces"),
                $src.spaces,
                "Distinct Confluence space keys to include."
            );
            field!(
                concat!($name, ".page_size"),
                $src.page_size,
                "Items per listing request, from 1 through 200."
            );
            field!(
                concat!($name, ".max_pages"),
                $src.max_pages,
                "Limit the number of pages in a sync."
            );
        };
    }
    macro_rules! options {
        ($name:literal,$src:expr) => {
            field!(
                concat!($name, ".attachments.enabled"),
                $src.attachments.enabled,
                "Index supported Confluence attachments incrementally with local extractors."
            );
            field!(
                concat!($name, ".attachments.extensions"),
                $src.attachments.extensions,
                "Allowed attachment formats. Remove formats to narrow access."
            );
            field!(
                concat!($name, ".attachments.max_bytes"),
                $src.attachments.max_bytes,
                "Maximum download size per attachment in bytes."
            );
            field!(
                concat!($name, ".attachments.max_attachments"),
                $src.attachments.max_attachments,
                "Maximum total attachments per source sync."
            );
            field!(
                concat!($name, ".retry.max_retries"),
                $src.retry.max_retries,
                "Retries after a transient change during a fetch. Zero disables retries."
            );
            field!(
                concat!($name, ".retry.initial_delay_seconds"),
                $src.retry.initial_delay_seconds,
                "Seconds to wait before retrying a changed item."
            );
            field!(
                concat!($name, ".retry.max_delay_seconds"),
                $src.retry.max_delay_seconds,
                "Maximum retry delay in seconds for a changed item."
            );
        };
    }
    field!(
        "plugins.<name>.plugin",
        i.plugin,
        "Installed package ID. Give each instance its own table name."
    );
    source!("plugins.<name>", i);
    optional!(
        "plugins.<name>.manifest",
        i.manifest,
        "Explicit package manifest instead of paths.plugins/<plugin>/manifest.toml."
    );
    optional!(
        "plugins.<name>.repository",
        i.repository,
        "GitHub.com Wiki repository in owner/name form. Omit for Confluence."
    );
    optional!(
        "plugins.<name>.interval_seconds",
        i.interval_seconds,
        "Override watch.remote_interval_seconds for this instance."
    );
    field!(
        "plugins.<name>.settings",
        i.settings,
        "Additional plugin-specific settings passed to Wasm. Never put secrets here."
    );
    let slot = crate::plugins::Credential::default();
    optional!(
        "plugins.<name>.credentials.<slot>.env",
        slot.env,
        "Bind this manifest slot to an environment variable instead of the OS store."
    );
    optional!(
        "plugins.<name>.credentials.<slot>.keyring",
        slot.keyring,
        "OS password store account. Required unbound slots receive an account automatically."
    );
    options!("plugins.<name>", i);
    source!("confluence", c.confluence);
    optional!(
        "confluence.api_key_env",
        c.confluence.api_key_env,
        "Environment variable holding the Confluence personal access token."
    );
    optional!(
        "confluence.api_key_keyring",
        c.confluence.api_key_keyring,
        "Alternative OS password store account for the Confluence token."
    );
    optional!(
        "confluence.component",
        c.confluence.component,
        "Legacy override for the Confluence Wasm component path."
    );
    optional!(
        "confluence.component_sha256",
        c.confluence.component_sha256,
        "Expected SHA-256 digest for a legacy component override."
    );
    options!("confluence", c.confluence);
    list
}

fn example(field: &Field) -> &str {
    match field.path {
        "files.exclude" => r#"["**/private/**", "**/secrets.*", "**/*.min.js", "**/*.lock"]"#,
        "files.extensions" => r#"["pdf", "docx", "xlsx", "md", "rs", "py", "ts"]"#,
        "paths.relative_root" => r#"".""#,
        "cache.path" => r#"".rust-rag/model-cache.sqlite3""#,
        "injection.max_context_tokens" => "1200",
        "providers.<id>.base_url" => r#""http://127.0.0.1:1234/v1""#,
        "providers.<id>.api_key_env" => r#""RUST_RAG_API_KEY""#,
        "providers.<id>.api_key_keyring" => r#""work-models""#,
        "embeddings.model" => r#""text-embedding-3-small""#,
        "chat.model" => r#""gpt-4o-mini""#,
        "reranker.model" => r#""bge-reranker-v2-m3""#,
        "plugins.<name>.plugin" => r#""confluence""#,
        "plugins.<name>.manifest" => r#""plugins/confluence/manifest.toml""#,
        "plugins.<name>.repository" => r#""owner/repository""#,
        "plugins.<name>.interval_seconds" => "1800",
        "plugins.<name>.credentials.<slot>.env" | "confluence.api_key_env" => r#""CONFLUENCE_PAT""#,
        "plugins.<name>.credentials.<slot>.keyring" | "confluence.api_key_keyring" => {
            r#""company-wiki""#
        }
        "confluence.component" => r#""plugins/confluence/confluence.wasm""#,
        "confluence.component_sha256" => r#""replace-with-64-hex-digits""#,
        key if key.ends_with(".provider") => r#""local""#,
        key if key.ends_with(".base_url") => r#""https://wiki.example.org/confluence""#,
        key if key.ends_with(".spaces") => r#"["ENG", "OPS"]"#,
        _ if !field.default.is_empty() => &field.default,
        key => match key.rsplit('.').next().unwrap() {
            "context_limit" => "8192",
            "top_k" => "3",
            "min_score" => "0.35",
            "tokenizer" => r#""models/tokenizer.json""#,
            "tokenizer_source" => r#""remote""#,
            "tokenize_endpoint" => r#""/tokenize""#,
            "tokenize_field" if key == "chat.tokenize_field" => r#""messages""#,
            "tokenize_field" => r#""prompt""#,
            _ => panic!("missing TOML example for {key}"),
        },
    }
}

/// Produce a complete, deterministic starter configuration without any user data.
pub fn generate() -> String {
    let mut out = String::from(
        "# Rust RAG · generated with rust-rag config generate\n\
         # Copy to rag.toml and adjust the examples. Index and search start in local lexical mode.\n\
         # Use single quotes for Windows paths. Relative paths start at the file that declares them.\n\
         # User files merge before project settings unless RUST_RAG_MERGE_CONFIG=0.\n\
         # Review all active files with rust-rag --json config-path before granting trust.\n\
         # Validate with rust-rag config validate. Keep API keys and tokens out of TOML.\n",
    );
    let mut previous = "";
    for field in fields() {
        let (section, key) = field.path.rsplit_once('.').unwrap_or(("", field.path));
        let disabled = section.starts_with("plugins.") || section.starts_with("confluence");
        if section != previous {
            out.push('\n');
            match section {
                "providers.<id>" => {
                    out.push_str("# Built-ins have fixed endpoints. Only override credentials and model defaults.\n");
                    for id in ["openai","claude"] {
                        let cfg = Config::default();
                        let builtin = &cfg.providers[id];
                        writeln!(out,"# [providers.{id}]  # {}\n# api_key_env = {}", builtin.base_url, literal(builtin.api_key_env.as_ref().unwrap())).unwrap();
                    }
                    out.push_str("# This example shares a local server. Point each model at a provider that supports it.\n");
                }
                "plugins.<name>" => out.push_str(
                    "# Optional sources · install packages first and review with rust-rag plugins inspect NAME.\n\
                     # Uncomment only the desired keys. Choose one credential source per named slot.\n\
                     # [plugins.project-wiki]\n# plugin = \"github-wiki\"\n# enabled = true\n\
                     # repository = \"owner/repository\"\n# credentials.pat.keyring = \"project-wiki\"\n\n"
                ),
                "confluence" => out.push_str("# Legacy single Confluence source. Prefer named plugin instances above for new setups.\n"),
                _ => {}
            }
            let name = section
                .replace("<id>", "local")
                .replace("<name>", "company-wiki")
                .replace("<slot>", "pat");
            writeln!(out, "{}[{name}]", if disabled { "# " } else { "" }).unwrap();
            previous = section;
        }
        let optional = field.default.is_empty();
        let value = example(&field);
        let default = if optional {
            "unset"
        } else if field.default == value && !disabled {
            "as shown"
        } else {
            &field.default
        };
        writeln!(out, "# {} Default is {default}.", field.help).unwrap();
        writeln!(
            out,
            "{}{key} = {value}",
            if optional || disabled { "# " } else { "" }
        )
        .unwrap();
    }
    out
}
