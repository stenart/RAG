mod index_output;
mod opencode;
mod tui;

use index_output::ProgressMode;
use std::{
    fs,
    io::{self, IsTerminal, Read, Write},
    path::PathBuf,
    process::ExitCode,
};

use anyhow::{Context, Result};
use clap::{Args, Parser, Subcommand};
use rust_rag::credentials::StoredKey;
use rust_rag::{
    Config, Hit, IndexOptions, Rag, cache, config::EXAMPLE, diagnostics, discovery, trust,
};
use serde::Serialize;
use zeroize::Zeroizing;

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    /// Replace the project layer. Set RUST_RAG_MERGE_CONFIG=0 to skip per-user defaults.
    #[arg(short, long, global = true, env = "RUST_RAG_CONFIG")]
    config: Option<PathBuf>,
    /// Require a matching project grant even for an explicitly pinned configuration.
    #[arg(long, global = true)]
    require_trust: bool,
    /// Override paths.roots. Repeat for multiple files or directories.
    #[arg(long = "root", global = true)]
    roots: Vec<PathBuf>,
    /// Override paths.database.
    #[arg(long, global = true, env = "RUST_RAG_DB")]
    database: Option<PathBuf>,
    /// Override paths.tokenizer with a Hugging Face tokenizer.json.
    #[arg(long, global = true, env = "RUST_RAG_TOKENIZER")]
    tokenizer: Option<PathBuf>,
    /// Print machine-readable results on stdout and errors on stderr.
    #[arg(long, global = true)]
    json: bool,
    /// Trace Rust RAG operations and model request timings to stderr.
    #[arg(long, global = true, env = "RUST_RAG_TRACE", value_parser = clap::builder::BoolishValueParser::new())]
    trace: bool,
    #[command(subcommand)]
    command: Operation,
}

#[derive(Subcommand)]
enum Operation {
    /// Open the interactive terminal interface.
    Tui,
    /// Create a sample config without overwriting an existing file.
    Init {
        /// Create the preferred per-user configuration instead of ./rag.toml.
        #[arg(long, conflicts_with = "config")]
        user: bool,
    },
    /// Print the primary configuration path, or inspect all active files with --json.
    ConfigPath,
    /// Validate TOML settings without using the configured paths or providers.
    #[command(subcommand)]
    Config(ConfigCommand),
    /// Check local configuration and index health. Network probes are opt-in.
    Doctor {
        /// Send synthetic test data to active providers, using configured credentials.
        #[arg(long)]
        online: bool,
    },
    /// Review or change the approval for ./rag.toml or an explicitly named file.
    #[command(subcommand)]
    Trust(TrustCommand),
    /// Inspect or empty the persistent model cache.
    #[command(subcommand)]
    Cache(CacheCommand),
    /// List credential targets or manage keys in the operating system password store.
    Credential {
        #[command(subcommand)]
        command: Option<CredentialCommand>,
    },
    /// List installed source plugins or manage permissions for named instances.
    Plugins {
        #[command(subcommand)]
        command: Option<PluginCommand>,
    },
    /// Install or check the OpenCode adapter without loading a RAG configuration.
    #[command(subcommand)]
    Opencode(opencode::Command),
    /// Poll local and remote sources until stopped.
    Watch,
    /// Export the last committed index as a portable read-only SQLite file.
    Snapshot { destination: PathBuf },
    /// Synchronize the database with all configured roots.
    Index {
        /// List eligible and oversized paths without writing or calling models.
        #[arg(long)]
        dry_run: bool,
        /// Continue a previous interrupted index, including any saved embedding batches.
        #[arg(long,conflicts_with_all=["rebuild","dry_run"])]
        resume: bool,
        /// Reprocess unchanged files too.
        #[arg(long)]
        rebuild: bool,
        /// Skip document extraction errors and remove any stale copies.
        #[arg(long)]
        skip_errors: bool,
        /// Send live progress and estimated time remaining to stderr.
        #[arg(long, value_enum, env = "RUST_RAG_PROGRESS", default_value = "auto")]
        progress: ProgressMode,
    },
    /// Retrieve relevant passages with source locations.
    Search(Query),
    /// Read a question from stdin and render OpenCode's automatic context.
    Context,
    /// Check an assembled OpenCode prompt from stdin and fit only its RAG part.
    Fit,
    /// Answer a question from the index. Include relevant sources when useful.
    Ask {
        #[command(flatten)]
        query: Query,
        /// Override ask.citations for this question.
        #[arg(long, value_enum)]
        citations: Option<rust_rag::CitationMode>,
        /// Check and correct the draft in a second call to the chat model.
        #[arg(long, conflicts_with = "no_verify")]
        verify: bool,
        /// Skip verification for this question even if ask.verify is enabled.
        #[arg(long)]
        no_verify: bool,
    },
    /// Show database statistics and check index settings.
    Status {
        /// List indexed source paths and URLs with their chunk counts.
        #[arg(long)]
        files: bool,
    },
}

#[derive(Subcommand)]
enum PluginCommand {
    /// Show installed packages, declared credentials and configured instances.
    List,
    Inspect {
        name: String,
    },
    Approve {
        name: String,
        /// Require an exact match with the permissions shown by the terminal UI.
        #[arg(long, hide = true)]
        review_digest: Option<String>,
    },
    Revoke {
        name: String,
    },
}

#[derive(Subcommand)]
enum ConfigCommand {
    /// Print or save the complete annotated configuration without reading local settings.
    Generate {
        /// Create this file. With --check, compare it against the generated reference.
        #[arg(long)]
        output: Option<PathBuf>,
        /// Verify the output file, defaulting to rag.example.toml.
        #[arg(long)]
        check: bool,
    },
    /// Check the configuration syntax, paths and setting ranges, without I/O to providers.
    Validate,
}

#[derive(Subcommand)]
enum TrustCommand {
    /// Report whether a matching grant exists for the current file.
    Status,
    /// Approve this project configuration after reviewing its contents.
    Grant,
    /// Forget this project's grant, including for previous versions of its file.
    Revoke,
}

#[derive(Subcommand)]
enum CacheCommand {
    /// Count live and expired entries without creating the cache.
    Stats,
    /// Delete cached embeddings and token counts, preserving the document index.
    Clear,
}

#[derive(Subcommand)]
enum CredentialCommand {
    /// Show model and plugin targets without reading any secrets.
    List,
    /// Save or replace a key, prompting without terminal echo by default.
    Set {
        model: String,
        /// Read the key from a pipe instead of prompting.
        #[arg(long)]
        stdin: bool,
    },
    /// Verify that the entry is readable without printing it or contacting the model.
    Check { model: String },
    /// Remove the selected account's key from the OS password store.
    Delete { model: String },
}

fn manage_credential(cfg: &Config, command: CredentialCommand, json: bool) -> Result<()> {
    use CredentialCommand::{Check, Delete, List, Set};
    let name = match &command {
        List => return rust_rag::plugins::list_credentials(cfg, json),
        Set { model, .. } | Check { model } | Delete { model } => model.as_str(),
    };
    let credential;
    let settings = match name {
        "embeddings" => &cfg.embeddings,
        "reranker" => &cfg.reranker.endpoint,
        "chat" => &cfg.chat,
        name if name.starts_with("provider.") => {
            credential = cfg.provider_model(&name["provider.".len()..])?;
            &credential
        }
        _ => {
            credential = rust_rag::plugins::credential(cfg, name)?;
            &credential
        }
    };
    let entry = StoredKey::for_model(settings, name)?;
    let result = match command {
        List => unreachable!("listing is handled before opening the password store"),
        Set { stdin, .. } => {
            if stdin {
                anyhow::ensure!(
                    !io::stdin().is_terminal(),
                    "omit --stdin for a hidden terminal prompt"
                );
                let mut key = Zeroizing::new(String::new());
                io::stdin().take(65537).read_to_string(&mut key)?;
                anyhow::ensure!(key.len() <= 65536, "credential input exceeds 64 KiB");
                entry.set(key.trim_end_matches(['\r', '\n']))?;
            } else {
                let key = Zeroizing::new(
                    rpassword::prompt_password(format!(
                        "API key for {name} at {} (hidden): ",
                        settings.base_url
                    ))
                    .context(
                        "cannot read hidden input from the terminal. Use --stdin with a pipe",
                    )?,
                );
                entry.set(&key)?;
            }
            "saved"
        }
        Check { .. } => {
            entry.check()?;
            "available"
        }
        Delete { .. } => {
            entry.delete()?;
            "deleted"
        }
    };
    if json {
        print_json(&serde_json::json!({"section": name, "credential":result}))?;
    } else {
        println!("{name} credential {result}.");
    }
    Ok(())
}

#[derive(Args)]
struct Query {
    /// Override retrieval.top_k (1 to 50).
    #[arg(short = 'k', long)]
    top_k: Option<usize>,
    /// Quote multiword queries. Use -- before a leading dash.
    query: String,
}

// A transport bound for the local JSON pipe, independent of model token budgets.
fn read_stdin() -> Result<Vec<u8>> {
    const MAX_BYTES: u64 = 16 * 1024 * 1024;
    let mut input = Vec::new();
    io::stdin().take(MAX_BYTES + 1).read_to_end(&mut input)?;
    anyhow::ensure!(input.len() as u64 <= MAX_BYTES, "stdin exceeds 16 MiB");
    Ok(input)
}

fn print_json(value: &impl Serialize) -> Result<()> {
    println!("{}", serde_json::to_string(value)?);
    Ok(())
}

fn print_source(hit: &Hit) {
    let location = if hit.location.is_empty() {
        String::new()
    } else {
        format!(" · {}", hit.location)
    };
    println!(
        "[{}] {}{} · lines {}–{} · {:.5}",
        hit.id, hit.path, location, hit.start_line, hit.end_line, hit.score
    );
}

fn load(cli: &Cli) -> Result<Config> {
    let selected = discovery::select(cli.config.as_deref())?;
    // Let a new installation discover packages and model targets before init.
    // Explicit, malformed or untrusted configurations must still fail closed.
    if selected.is_none()
        && !cli.require_trust
        && matches!(
            cli.command,
            Operation::Plugins {
                command: None | Some(PluginCommand::List)
            } | Operation::Credential {
                command: None | Some(CredentialCommand::List)
            }
        )
    {
        return apply_overrides(cli, Config::default());
    }
    let mut selected = selected.context(
        "no rag.toml found. Run rust-rag init, rust-rag init --user, or specify --config",
    )?;
    selected.requires_trust |= cli.require_trust;
    // Syntax and setting validation never follows a path from the TOML.
    if matches!(cli.command, Operation::Config(ConfigCommand::Validate)) {
        selected.requires_trust = false;
    }
    apply_overrides(cli, selected.load()?)
}

fn apply_overrides(cli: &Cli, mut cfg: Config) -> Result<Config> {
    if let Operation::Ask {
        citations,
        verify,
        no_verify,
        ..
    } = cli.command
    {
        if let Some(mode) = citations {
            cfg.ask.citations = mode;
        }
        if verify || no_verify {
            cfg.ask.verify = verify;
        }
    }
    let cwd = std::env::current_dir()?;
    if !cli.roots.is_empty() {
        cfg.paths.roots = cli.roots.iter().map(|p| cwd.join(p)).collect();
    }
    if let Some(path) = &cli.database {
        cfg.paths.database = cwd.join(path);
    }
    if let Some(path) = &cli.tokenizer {
        cfg.paths.tokenizer = Some(cwd.join(path));
    }
    cfg.validate()?;
    tracing::debug!(files = cfg.sources().len(), "configuration loaded");
    Ok(cfg)
}

fn main() -> Result<ExitCode> {
    let interactive = io::stdin().is_terminal() && io::stdout().is_terminal();
    let cli = if interactive && std::env::args_os().len() == 1 {
        Cli::parse_from(["rust-rag", "tui"])
    } else {
        Cli::parse()
    };
    if matches!(cli.command, Operation::Tui) {
        anyhow::ensure!(
            interactive && !cli.json,
            "tui requires an interactive terminal without --json"
        );
        return tui::run(&cli).map(|_| ExitCode::SUCCESS);
    }
    let progress_json = matches!(
        cli.command,
        Operation::Index {
            progress: ProgressMode::Json,
            ..
        }
    );
    if cli.trace {
        index_output::enable_trace(progress_json)?;
    }
    if let Operation::Doctor { online } = cli.command {
        let report = match load(&cli) {
            Ok(cfg) => diagnostics::doctor(cfg, online),
            Err(error) if error.is::<trust::Untrusted>() => diagnostics::failure(
                online,
                "trust",
                "Review all files from rust-rag --json config-path, then run rust-rag trust grant.",
            ),
            Err(_) => diagnostics::failure(
                online,
                "config",
                "Cannot load configuration. Check rust-rag --json config-path and rust-rag config validate.",
            ),
        };
        if cli.json {
            print_json(&report)?;
        } else {
            print!("{report}");
        }
        return Ok(if report.is_ok() {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        });
    }
    match run(cli) {
        Err(error) if progress_json => {
            let failure = serde_json::json!({
                "event": "index_error",
                "message": diagnostics::index_error(&error),
                "checkpoint_saved": error.is::<rust_rag::checkpoint::Interrupted>()
            });
            let _ = writeln!(io::stderr(), "{failure}");
            Ok(ExitCode::FAILURE)
        }
        result => result.map(|_| ExitCode::SUCCESS),
    }
}

fn run(cli: Cli) -> Result<()> {
    if let Operation::Config(ConfigCommand::Generate { output, check }) = cli.command {
        let reference = rust_rag::settings::generate();
        if !check && output.is_none() {
            if cli.json {
                return print_json(&serde_json::json!({"toml":reference}));
            }
            return Ok(io::stdout().write_all(reference.as_bytes())?);
        }
        let path = output.unwrap_or_else(|| PathBuf::from("rag.example.toml"));
        if check {
            let actual = fs::read_to_string(&path)
                .with_context(|| format!("cannot read {}", path.display()))?;
            anyhow::ensure!(
                actual.replace("\r\n", "\n") == reference,
                "{} differs from the generated configuration",
                path.display()
            );
        } else {
            let dir = path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| std::path::Path::new("."));
            let mut file = tempfile::NamedTempFile::new_in(dir)?;
            file.write_all(reference.as_bytes())?;
            file.persist_noclobber(&path).with_context(|| {
                format!(
                    "cannot create {} without overwriting an existing file",
                    path.display()
                )
            })?;
        }
        if cli.json {
            return print_json(&serde_json::json!({"config":path, "checked":check}));
        }
        println!(
            "{} {}",
            if check { "Verified" } else { "Created" },
            path.display()
        );
        return Ok(());
    }
    if let Operation::Opencode(command) = cli.command {
        return command.run(cli.json);
    }
    if let Operation::Init { user } = cli.command {
        // Avoid shadowing real user settings with the sample model IDs,
        // endpoints and limits when initializing a new project.
        let inherit = !user
            && cli.config.is_none()
            && discovery::merge_enabled()?
            && discovery::select(None)?.is_some_and(|s| !s.requires_trust);
        let path = if user {
            discovery::user_path()?
        } else {
            cli.config.unwrap_or_else(|| PathBuf::from("rag.toml"))
        };
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let mut file = fs::File::create_new(&path)
            .with_context(|| format!("cannot create {}", path.display()))?;
        let template = if inherit {
            r#"# Inherit user settings, including any remote models. Review all files from
# 'rust-rag --json config-path' before running 'rust-rag trust grant'.
[paths]
roots = ["."]
database = ".rust-rag/index.sqlite3"
"#
        } else {
            EXAMPLE
        };
        file.write_all(template.as_bytes())?;
        if cli.json {
            print_json(&serde_json::json!({"config":path}))?;
        } else {
            println!("Created {}. Review paths and providers.", path.display());
            if inherit {
                println!("This project inherits user settings. Check rust-rag --json config-path.");
            }
            if !user {
                println!("Before automatic project discovery, run rust-rag trust grant.");
            }
            println!("Preview files with rust-rag index --dry-run.");
        }
        return Ok(());
    }

    if matches!(cli.command, Operation::ConfigPath) {
        let selected = discovery::select(cli.config.as_deref())?;
        let requires_trust = selected
            .as_ref()
            .is_some_and(|s| s.requires_trust || cli.require_trust);
        let configs = selected
            .as_ref()
            .map(discovery::Selection::paths)
            .transpose()?
            .unwrap_or_default();
        let path = selected.map(|s| s.path);
        if cli.json {
            return print_json(
                &serde_json::json!({"config":path, "configs":configs, "requires_trust":requires_trust}),
            );
        }
        if let Some(path) = path {
            println!("{}", path.display());
        } else {
            println!("No rag.toml found. Run rust-rag init or specify --config.");
        }
        return Ok(());
    }

    if let Operation::Trust(action) = cli.command {
        let path = std::path::absolute(cli.config.unwrap_or_else(|| PathBuf::from("rag.toml")))?;
        let revision = match action {
            TrustCommand::Status => trust::revision(&path)?,
            TrustCommand::Grant => Some(trust::grant(&path)?),
            TrustCommand::Revoke => {
                trust::revoke(&path)?;
                None
            }
        };
        let trusted = revision.is_some();
        if cli.json {
            return print_json(
                &serde_json::json!({"config":path, "trusted":trusted, "revision":revision}),
            );
        }
        println!(
            "{} · {}",
            path.display(),
            if trusted {
                "trusted"
            } else {
                "no matching grant"
            }
        );
        return Ok(());
    }

    if matches!(cli.command, Operation::Watch) {
        let mut selected =
            discovery::select(cli.config.as_deref())?.context("no configuration for watch")?;
        selected.requires_trust |= cli.require_trust;
        let pinned = discovery::Selection {
            path: selected.path.clone(),
            requires_trust: selected.requires_trust,
        };
        return rust_rag::watch::run(selected, || apply_overrides(&cli, pinned.load()?), cli.json);
    }
    let cfg = load(&cli)?;
    match cli.command {
        Operation::Plugins { command } => {
            let (action, name, digest) = match command.unwrap_or(PluginCommand::List) {
                PluginCommand::List => ("list", None, None),
                PluginCommand::Inspect { name } => ("inspect", Some(name), None),
                PluginCommand::Approve {
                    name,
                    review_digest,
                } => ("approve", Some(name), review_digest),
                PluginCommand::Revoke { name } => ("revoke", Some(name), None),
            };
            return rust_rag::plugins::manage_reviewed(
                &cfg,
                action,
                name.as_deref(),
                cli.json,
                digest.as_deref(),
            );
        }
        Operation::Index { dry_run: false, .. } => {
            rust_rag::plugins::prepare(
                &cfg,
                !cli.json && io::stdin().is_terminal() && io::stderr().is_terminal(),
            )?;
        }
        Operation::Config(ConfigCommand::Validate) => {
            if cli.json {
                return print_json(&serde_json::json!({"valid":true}));
            }
            println!("Configuration is valid. Run rust-rag doctor to check local resources.");
            return Ok(());
        }
        Operation::Credential { command } => {
            return manage_credential(&cfg, command.unwrap_or(CredentialCommand::List), cli.json);
        }
        Operation::Cache(CacheCommand::Stats) => {
            let stats = cache::stats(&cfg)?;
            if cli.json {
                return print_json(&stats);
            }
            println!(
                "{} · {} · {} embeddings · {} token counts · {} expired",
                stats.path.display(),
                if stats.enabled { "enabled" } else { "disabled" },
                stats.embeddings,
                stats.token_counts,
                stats.expired
            );
            return Ok(());
        }
        Operation::Cache(CacheCommand::Clear) => {
            let cleared = cache::clear(&cfg)?;
            if cli.json {
                return print_json(&serde_json::json!({"cleared":cleared}));
            }
            println!("Cleared {cleared} cache entries.");
            return Ok(());
        }
        _ => {}
    }
    let rag = Rag::new(cfg)?;

    match cli.command {
        Operation::Snapshot { destination } => {
            rag.snapshot(&destination)?;
            if cli.json {
                return print_json(&serde_json::json!({"snapshot":destination}));
            }
            println!("Snapshot saved to {}", destination.display());
        }
        Operation::Init { .. }
        | Operation::Tui
        | Operation::Opencode(_)
        | Operation::Plugins { .. }
        | Operation::Watch
        | Operation::ConfigPath
        | Operation::Credential { .. }
        | Operation::Trust(_)
        | Operation::Config(_)
        | Operation::Doctor { .. }
        | Operation::Cache(_) => unreachable!(),
        Operation::Index {
            dry_run: true,
            progress,
            ..
        } => {
            let plan = rag.plan()?;
            if cli.json {
                return print_json(&plan);
            }
            for path in &plan.files {
                println!("{}", path.display());
            }
            for path in &plan.oversized {
                if progress == ProgressMode::Json {
                    // The dry-run listing is local output. Keep stderr machine-readable.
                    println!("Too large: {}", path.display());
                } else {
                    eprintln!("Too large: {}", path.display());
                }
            }
            println!(
                "{} eligible, {} oversized",
                plan.files.len(),
                plan.oversized.len()
            );
            if !plan.plugins.is_empty() {
                println!(
                    "Configured source plugins (no network requests) · {}",
                    plan.plugins.join(", ")
                );
            }
            if let Some(count) = plan.confluence_spaces {
                println!(
                    "Confluence spaces configured: {count}. Pages are fetched only during indexing."
                );
            }
        }
        Operation::Index {
            rebuild,
            resume,
            skip_errors,
            progress,
            ..
        } => {
            let reporter = index_output::reporter(progress, cli.json);
            let report = if resume {
                rag.resume_index(skip_errors, reporter)?
            } else {
                rag.index_with_progress(
                    IndexOptions {
                        rebuild,
                        skip_errors,
                    },
                    reporter,
                )?
            };
            if cli.json {
                return print_json(&report);
            }
            if report.resumed {
                println!(
                    "Recovered {} documents and {} embeddings",
                    report.recovered, report.recovered_vectors
                );
            }
            println!(
                "{} updated, {} unchanged, {} removed, {} skipped, {} chunks",
                report.updated,
                report.unchanged,
                report.removed,
                report.skipped.len() + report.oversized.len(),
                report.chunks
            );
        }
        Operation::Status { files } => {
            let status = rag.status_with_files(files)?;
            if cli.json {
                return print_json(&status);
            }
            println!(
                "{} · {:?} · {} files · {} chunks",
                status.database.display(),
                status.mode,
                status.files,
                status.chunks
            );
            if let Some(d) = status.dimension {
                println!("{d}-dimensional embeddings");
            }
            if let Some(saved) = status.checkpoint {
                println!(
                    "Unfinished index · {} documents · {} saved embedding batches · {}",
                    saved.completed,
                    saved.batches,
                    if saved.resumable {
                        "run rust-rag index --resume"
                    } else {
                        "settings changed, run rust-rag index"
                    }
                );
            }
            if let Some(watch) = status.watch {
                println!("{watch}");
            }
            if let Some(sources) = status.sources {
                for source in sources {
                    let name = source.path.replace(char::is_control, "?");
                    let unit = if source.chunks == 1 {
                        "chunk"
                    } else {
                        "chunks"
                    };
                    println!("{name} · {} {unit}", source.chunks);
                }
            }
            if !status.indexed {
                println!("No completed index. Run rust-rag index.");
            } else if !status.settings_match {
                println!("Settings changed. Run rust-rag index.");
            }
        }
        Operation::Search(args) => {
            let hits = rag.search(&args.query, args.top_k)?;
            if cli.json {
                return print_json(&serde_json::json!({ "hits": hits }));
            }
            if hits.is_empty() {
                println!("No matching passages.");
            }
            for hit in hits {
                print_source(&hit);
                println!("{}\n", hit.text);
            }
        }
        Operation::Fit => {
            let request = serde_json::from_slice(&read_stdin()?).context("invalid fit JSON")?;
            print_json(&rag.fit(request)?)?;
        }
        Operation::Context => {
            let question = String::from_utf8(read_stdin()?).context("question must be UTF-8")?;
            let result = rag.context(question.trim())?;
            if cli.json {
                return print_json(&result);
            }
            print!("{}", result.context);
        }
        Operation::Ask { query: args, .. } => {
            let result = rag.ask(&args.query, args.top_k)?;
            if cli.json {
                return print_json(&result);
            }
            println!("{}", result.answer);
            if !result.citations.is_empty() {
                println!();
                for id in result.citations {
                    print_source(&result.sources[id - 1]);
                }
            }
        }
    }
    Ok(())
}
