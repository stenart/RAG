//! Configuration selection shared by the library, CLI and OpenCode plugin.
//! Discovery checks readability. [`Selection::load`] applies trust and merges settings.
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

/// Keep the source of the selection alongside its path. Pinning a project path
/// for later use must preserve its trust requirement.
#[derive(Debug)]
pub struct Selection {
    pub path: PathBuf,
    pub requires_trust: bool,
}

impl Selection {
    /// All active files, from the lowest to the highest priority.
    pub fn paths(&self) -> Result<Vec<PathBuf>> {
        layers(&self.path)
    }

    pub fn load(&self) -> Result<crate::Config> {
        let (sources, _) = crate::trust::read_layers(&self.path, self.requires_trust)?;
        crate::Config::parse(&sources)
    }
}

/// A malformed opt-out must not silently enable inheritance.
pub fn merge_enabled() -> Result<bool> {
    let Some(value) = env::var_os("RUST_RAG_MERGE_CONFIG") else {
        return Ok(true);
    };
    match value.to_string_lossy().trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Ok(true),
        "0" | "false" | "no" | "off" => Ok(false),
        _ => anyhow::bail!("set RUST_RAG_MERGE_CONFIG to 1 or 0"),
    }
}

// Only absent implicit paths may fall through. A dangling symlink is an error.
fn optional(path: &Path) -> Result<Option<PathBuf>> {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => {
            Err(e).with_context(|| format!("cannot inspect configuration {}", path.display()))
        }
        Ok(_) => readable(path).map(Some),
    }
}

/// An explicit selection replaces the project layer, never silently adding
/// an untrusted file from the working directory. User defaults still apply.
pub(crate) fn layers(primary: &Path) -> Result<Vec<PathBuf>> {
    if !merge_enabled()? {
        return Ok(vec![primary.to_owned()]);
    }
    with_defaults(primary, user_paths())
}

// Walk from highest priority down, keeping only the highest occurrence of
// each physical file (e.g. redirected Windows Known Folders).
fn with_defaults(primary: &Path, defaults: impl Iterator<Item = PathBuf>) -> Result<Vec<PathBuf>> {
    let mut paths = vec![primary.to_owned()];
    let mut seen = vec![
        primary
            .canonicalize()
            .with_context(|| format!("cannot open configuration {}", primary.display()))?,
    ];
    for path in defaults {
        if let Some(file) = optional(&path)? {
            let target = file.canonicalize()?;
            if !seen.contains(&target) {
                seen.push(target);
                paths.push(file);
            }
        }
    }
    paths.reverse();
    Ok(paths)
}

/// Prefer an explicit path, then `RUST_RAG_CONFIG`, then ./rag.toml and finally
/// the platform's user configuration. Only absent implicit paths may fall through.
pub fn select(explicit: Option<&Path>) -> Result<Option<Selection>> {
    let selected = |path: &Path, requires_trust| -> Result<_> {
        Ok(Some(Selection {
            path: readable(path)?,
            requires_trust,
        }))
    };
    if let Some(path) = explicit {
        return selected(path, false);
    }
    if let Some(path) = env::var_os("RUST_RAG_CONFIG") {
        ensure!(!path.is_empty(), "RUST_RAG_CONFIG cannot be empty");
        return selected(Path::new(&path), false);
    }

    let project = (PathBuf::from("rag.toml"), true);
    for (path, requires_trust) in std::iter::once(project).chain(user_paths().map(|p| (p, false))) {
        if let Some(path) = optional(&path)? {
            return Ok(Some(Selection {
                path,
                requires_trust,
            }));
        }
    }
    Ok(None)
}

/// Inspect just the selected path. Use [select] and [Selection::load] to open it.
pub fn discover(explicit: Option<&Path>) -> Result<Option<PathBuf>> {
    Ok(select(explicit)?.map(|s| s.path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roaming_local_and_project_apply_before_validation() -> Result<()> {
        // Simulate the Windows user folders without touching real user files.
        let temp = tempfile::tempdir()?;
        let dir = temp.path().canonicalize()?;
        let write = |folder: &str, body: &str| -> Result<PathBuf> {
            let folder = dir.join(folder);
            fs::create_dir(&folder)?;
            let path = folder.join("rag.toml");
            fs::write(&path, body)?;
            Ok(path)
        };
        let roaming = write(
            "roaming",
            r#"
[providers.lan]
base_url = "https://service.invalid/v1"
[embeddings]
provider = "lan"
model = "shared"
tokenizer = "embedding.json"
[reranker]
provider = "lan"
model = "rank"
tokenizer_source = "remote"
tokenize_endpoint = "/tokenize"
[chat]
provider = "lan"
model = "roaming"
"#,
        )?;
        let local = write(
            "local",
            r#"
[chat]
model = "local"
[cache]
path = "counts.db"
[reranker]
tokenize_field = "prompt"
"#,
        )?;
        let project = write(
            "project",
            r#"
[chat]
context_limit = 1024
[reranker]
enabled = true
[embeddings]
model = "project"
"#,
        )?;
        let paths = with_defaults(&project, [local, roaming].into_iter())?;
        let sources = paths
            .iter()
            .map(|p| crate::trust::Source::read(p))
            .collect::<Result<Vec<_>>>()?;
        let cfg = crate::Config::parse(&sources)?;
        assert_eq!(cfg.sources(), paths);
        assert_eq!(cfg.chat.model, "local");
        assert_eq!(cfg.chat.context_limit, Some(1024));
        assert_eq!(cfg.embeddings.model, "project");
        assert_eq!(
            cfg.embeddings.tokenizer,
            Some(dir.join("roaming/embedding.json"))
        );
        assert_eq!(cfg.cache.path, Some(dir.join("local/counts.db")));
        assert_eq!(cfg.paths.roots, [dir.join("project").join(".")]);
        assert!(cfg.reranker.enabled);
        assert_eq!(cfg.reranker.endpoint.model, "rank");
        assert_eq!(
            cfg.reranker.endpoint.tokenize_field.as_deref(),
            Some("prompt")
        );
        assert_eq!(
            cfg.reranker.endpoint.tokenize_endpoint.as_deref(),
            Some("/tokenize")
        );
        Ok(())
    }

    #[test]
    fn redirected_user_folders_and_explicit_paths_are_applied_once() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let dir = temp.path().canonicalize()?;
        let roaming = dir.join("roaming.toml");
        let local = dir.join("local.toml");
        let project = dir.join("project.toml");
        for file in [&roaming, &local, &project] {
            fs::write(file, "")?;
        }
        let defaults = || [local.clone(), roaming.clone()].into_iter();
        assert_eq!(
            with_defaults(&project, defaults())?,
            [roaming.clone(), local.clone(), project.clone()]
        );
        assert_eq!(
            with_defaults(&local, defaults())?,
            [roaming.clone(), local.clone()]
        );
        assert_eq!(
            with_defaults(&roaming, defaults())?,
            [local.clone(), roaming.clone()]
        );
        assert_eq!(
            with_defaults(&project, [local.clone(), local.clone()].into_iter())?,
            [local, project]
        );
        Ok(())
    }
}
