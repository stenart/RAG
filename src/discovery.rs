//! Configuration selection shared by the library, CLI and OpenCode plugin.
//! Discovery checks readability. [`crate::Config::load`] parses the selected TOML.
use std::{
    env, fs,
    io::ErrorKind,
    path::{Path, PathBuf, absolute},
};

use anyhow::{Context, Result, ensure};

fn user_paths() -> impl Iterator<Item = PathBuf> {
    #[cfg(windows)]
    let roots = [dirs::config_local_dir(), dirs::config_dir()];
    #[cfg(not(windows))]
    let roots = [dirs::config_dir()];

    roots
        .into_iter()
        .flatten()
        .map(|dir| dir.join("rust-rag").join("rag.toml"))
}

/// Preferred destination for `init --user`, even before its parent directory exists.
pub fn user_path() -> Result<PathBuf> {
    let path = user_paths()
        .next()
        .context("cannot determine user configuration directory")?;
    absolute(path).context("cannot resolve user configuration path")
}

fn readable(path: &Path) -> Result<PathBuf> {
    let metadata = fs::metadata(path)
        .with_context(|| format!("cannot open configuration {}", path.display()))?;
    ensure!(
        metadata.is_file(),
        "configuration {} is not a regular file",
        path.display()
    );
    fs::File::open(path)
        .with_context(|| format!("cannot read configuration {}", path.display()))?;
    absolute(path).with_context(|| format!("cannot resolve configuration {}", path.display()))
}

/// Prefer an explicit path, then `RUST_RAG_CONFIG`, then ./rag.toml and finally
/// the platform's user configuration. Only absent implicit paths may fall through.
pub fn discover(explicit: Option<&Path>) -> Result<Option<PathBuf>> {
    if let Some(path) = explicit {
        return readable(path).map(Some);
    }
    if let Some(path) = env::var_os("RUST_RAG_CONFIG") {
        ensure!(!path.is_empty(), "RUST_RAG_CONFIG cannot be empty");
        return readable(Path::new(&path)).map(Some);
    }

    for path in std::iter::once(PathBuf::from("rag.toml")).chain(user_paths()) {
        // Check the link itself so a dangling symlink triggers a visible error.
        match fs::symlink_metadata(&path) {
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(e) => {
                return Err(e)
                    .with_context(|| format!("cannot inspect configuration {}", path.display()));
            }
            Ok(_) => return readable(&path).map(Some),
        }
    }
    Ok(None)
}
