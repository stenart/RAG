//! Install a self-contained server plugin in an OpenCode discovery directory.
//! Installation must also work before there is a trusted rag.toml or an index.
use std::{
    env, fs,
    io::{self, Write},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use clap::Subcommand;
use tempfile::NamedTempFile;

const BUNDLE: &[u8] = include_bytes!("../opencode/rust-rag.js");

#[derive(Subcommand)]
pub enum Command {
    /// Install in this project's .opencode/plugins directory and print the path.
    Install {
        /// Install in the user's OpenCode configuration directory instead.
        #[arg(long)]
        user: bool,
        /// Back up and replace an existing adapter, including the old .ts copy.
        #[arg(long)]
        replace: bool,
    },
    /// Compare the installed file with this CLI's bundle without running OpenCode.
    Status {
        /// Check the user's OpenCode configuration directory instead.
        #[arg(long)]
        user: bool,
    },
}

fn config_dir(user: bool) -> Result<PathBuf> {
    if !user {
        return Ok(env::current_dir()?.join(".opencode"));
    }
    // OpenCode uses xdg-basedir on all platforms, including Windows.
    let xdg = env::var_os("XDG_CONFIG_HOME").map(PathBuf::from);
    let base = match xdg.filter(|p| p.is_absolute()) {
        Some(dir) => dir,
        None => dirs::home_dir()
            .context("missing user home directory")?
            .join(".config"),
    };
    Ok(base.join("opencode"))
}

fn metadata(path: &Path) -> Result<Option<fs::Metadata>> {
    match path.symlink_metadata() {
        Ok(info) => Ok(Some(info)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err).with_context(|| format!("cannot inspect {}", path.display())),
    }
}

// Save a separate copy outside the loader's plugin directory. Never replace
// an earlier backup or let a user-supplied path redirect the backup write.
fn backup(path: &Path, config: &Path) -> Result<PathBuf> {
    let mut file = tempfile::Builder::new()
        .prefix(&format!("{}-", path.file_name().unwrap().to_string_lossy()))
        .suffix(".bak")
        .tempfile_in(config)?;
    io::copy(&mut fs::File::open(path)?, &mut file)?;
    file.as_file().sync_all()?;
    Ok(file.keep()?.1)
}

impl Command {
    pub fn run(self, json: bool) -> Result<()> {
        let (user, install, replace) = match self {
            Self::Install { user, replace } => (user, true, replace),
            Self::Status { user } => (user, false, false),
        };
        let config = config_dir(user)?;
        let dir = config.join("plugins");
        for folder in [&config, &dir] {
            if let Some(info) = metadata(folder)? {
                ensure!(
                    info.is_dir(),
                    "expected a real directory at {}",
                    folder.display()
                );
            } else if install {
                fs::create_dir_all(folder)?;
            }
        }
        // The host also loads files in the singular "plugin" directory.
        // Leaving either copy active would run the injection hook twice.
        let singular = config.join("plugin");
        if let Some(info) = metadata(&singular)? {
            ensure!(
                info.is_dir(),
                "expected a real directory at {}",
                singular.display()
            );
        }
        let target = dir.join("rust-rag.js");
        let existing = metadata(&target)?;
        ensure!(
            existing.as_ref().is_none_or(fs::Metadata::is_file),
            "expected a regular file at {}",
            target.display()
        );
        let mut legacy = Vec::new();
        for path in [
            dir.join("rust-rag.ts"),
            singular.join("rust-rag.ts"),
            singular.join("rust-rag.js"),
        ] {
            if let Some(info) = metadata(&path)? {
                ensure!(
                    info.is_file(),
                    "expected a regular file at {}",
                    path.display()
                );
                legacy.push(path);
            }
        }
        let current = existing
            .as_ref()
            .is_some_and(|m| m.len() == BUNDLE.len() as u64)
            && fs::read(&target)? == BUNDLE;
        let mut backups = Vec::new();
        let change = !current || !legacy.is_empty();
        if install && change {
            ensure!(
                replace || (legacy.is_empty() && existing.is_none()),
                "existing OpenCode plugin under {}. Review it and use --replace to back it up and install the new bundle",
                config.display()
            );
            for path in &legacy {
                backups.push(backup(path, &config)?);
            }
            if !current {
                let mut file = NamedTempFile::new_in(&dir)?;
                file.write_all(BUNDLE)?;
                file.as_file().sync_all()?;
                if existing.is_some() {
                    backups.push(backup(&target, &config)?);
                    file.persist(&target)?;
                } else {
                    file.persist_noclobber(&target)?;
                }
            }
            for path in &legacy {
                fs::remove_file(path).with_context(|| format!(
                    "bundle installed but could not retire {}. Move it out of the plugins directory before restarting OpenCode", path.display()
                ))?;
            }
        }
        let state = if install || !change {
            "current"
        } else if !legacy.is_empty() {
            "legacy"
        } else if existing.is_some() {
            "different"
        } else {
            "missing"
        };
        if json {
            return super::print_json(&serde_json::json!({
                "path": target, "state": state, "changed": install && change, "backups": backups
            }));
        }
        for path in backups {
            println!("Backup saved to {}", path.display());
        }
        println!("OpenCode plugin file · {state} · {}", target.display());
        if state == "current" {
            println!("Restart OpenCode and check the server log for 'Rust RAG loaded'.");
        } else {
            let scope = if user { " --user" } else { "" };
            let flag = if state == "missing" { "" } else { " --replace" };
            println!(
                "Run rust-rag opencode install{scope}{flag} after reviewing any existing files."
            );
        }
        Ok(())
    }
}
