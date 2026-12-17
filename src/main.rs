use std::{
    fs,
    io::{self, IsTerminal, Read, Write},
    path::PathBuf,
};

use anyhow::{Context, Result};
use clap::{Args, Parser, Subcommand, ValueEnum};
use rust_rag::credentials::StoredKey;
use rust_rag::{Config, Hit, IndexOptions, Rag, config::EXAMPLE, discovery};
use serde::Serialize;
use zeroize::Zeroizing;

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    /// Use this TOML file instead of discovering project or per-user rag.toml.
    #[arg(short, long, global = true, env = "RUST_RAG_CONFIG")]
    config: Option<PathBuf>,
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
    #[command(subcommand)]
    command: Operation,
}

#[derive(Subcommand)]
enum Operation {
    /// Create a sample config without overwriting an existing file.
    Init {
        /// Create the preferred per-user configuration instead of ./rag.toml.
        #[arg(long, conflicts_with = "config")]
        user: bool,
    },
    /// Print the selected configuration path without loading any models or secrets.
    ConfigPath,
    /// Manage API keys in the operating system password store.
    #[command(subcommand)]
    Credential(CredentialCommand),
    /// Synchronize the database with all configured roots.
    Index {
        /// List eligible and oversized paths without writing or calling models.
        #[arg(long)]
        dry_run: bool,
        /// Reprocess unchanged files too.
        #[arg(long)]
        rebuild: bool,
        /// Skip document extraction errors and remove any stale copies.
        #[arg(long)]
        skip_errors: bool,
    },
    /// Retrieve relevant passages with source locations.
    Search(Query),
    /// Read a question from stdin and render OpenCode's automatic context.
    Context,
    /// Check an assembled OpenCode prompt from stdin and fit only its RAG part.
    Fit,
    /// Generate a cited answer from retrieved passages.
    Ask(Query),
    /// Show database statistics and check index settings.
    Status,
}

#[derive(Subcommand)]
enum CredentialCommand {
    /// Save or replace a key, prompting without terminal echo by default.
    Set {
        model: ModelName,
        /// Read the key from a pipe instead of prompting.
        #[arg(long)]
        stdin: bool,
    },
    /// Verify that the entry is readable without printing it or contacting the model.
    Check { model: ModelName },
    /// Remove the selected account's key from the OS password store.
    Delete { model: ModelName },
}

#[derive(Clone, Copy, ValueEnum)]
enum ModelName {
    Embeddings,
    Reranker,
    Chat,
}

fn manage_credential(cfg: &Config, command: CredentialCommand, json: bool) -> Result<()> {
    use CredentialCommand::{Check, Delete, Set};
    let model = match command {
        Set { model, .. } | Check { model } | Delete { model } => model,
    };
    let (name, settings) = match model {
        ModelName::Embeddings => ("embeddings", &cfg.embeddings),
        ModelName::Reranker => ("reranker", &cfg.reranker.endpoint),
        ModelName::Chat => ("chat", &cfg.chat),
    };
    let entry = StoredKey::for_model(settings, name)?;
    let result = match command {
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

fn main() -> Result<()> {
    let cli = Cli::parse();
    if let Operation::Init { user } = cli.command {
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
        file.write_all(EXAMPLE.as_bytes())?;
        if cli.json {
            print_json(&serde_json::json!({"config":path}))?;
        } else {
            println!(
                "Created {}. Review paths, then run rust-rag index --dry-run.",
                path.display()
            );
        }
        return Ok(());
    }

    if matches!(cli.command, Operation::ConfigPath) {
        let path = discovery::discover(cli.config.as_deref())?;
        if cli.json {
            return print_json(&serde_json::json!({"config":path}));
        }
        if let Some(path) = path {
            println!("{}", path.display());
        } else {
            println!("No rag.toml found. Run rust-rag init or specify --config.");
        }
        return Ok(());
    }

    let mut cfg = Config::discover(cli.config.as_deref())?;
    if let Operation::Credential(command) = cli.command {
        return manage_credential(&cfg, command, cli.json);
    }
    let cwd = std::env::current_dir()?;
    if !cli.roots.is_empty() {
        cfg.paths.roots = cli.roots.iter().map(|p| cwd.join(p)).collect();
    }
    if let Some(path) = cli.database {
        cfg.paths.database = cwd.join(path);
    }
    if let Some(path) = cli.tokenizer {
        cfg.paths.tokenizer = Some(cwd.join(path));
    }
    let rag = Rag::new(cfg)?;

    match cli.command {
        Operation::Init { .. } | Operation::ConfigPath | Operation::Credential(_) => unreachable!(),
        Operation::Index { dry_run: true, .. } => {
            let plan = rag.plan()?;
            if cli.json {
                return print_json(&plan);
            }
            for path in &plan.files {
                println!("{}", path.display());
            }
            for path in &plan.oversized {
                eprintln!("Too large: {}", path.display());
            }
            println!(
                "{} eligible, {} oversized",
                plan.files.len(),
                plan.oversized.len()
            );
        }
        Operation::Index {
            rebuild,
            skip_errors,
            ..
        } => {
            let report = rag.index(IndexOptions {
                rebuild,
                skip_errors,
            })?;
            if cli.json {
                return print_json(&report);
            }
            for item in &report.skipped {
                eprintln!("Skipped {}: {}", item.path.display(), item.error);
            }
            for path in &report.oversized {
                eprintln!("Too large: {}", path.display());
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
        Operation::Status => {
            let status = rag.status()?;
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
        Operation::Ask(args) => {
            let result = rag.ask(&args.query, args.top_k)?;
            if cli.json {
                return print_json(&result);
            }
            println!("{}\n", result.answer);
            for hit in result.sources {
                print_source(&hit);
            }
        }
    }
    Ok(())
}
