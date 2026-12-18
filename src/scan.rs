use std::{
    collections::BTreeSet,
    fs::{self, File},
    io::Read,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use globset::{GlobBuilder, GlobSetBuilder};
use ignore::WalkBuilder;
use serde::Serialize;

use crate::config::Config;

const EXTENSIONS: &str = "
    pdf docx xlsx md markdown mdx txt rst org adoc
    rs py pyi pyw js mjs cjs jsx ts mts cts tsx vue svelte java kt kts scala go
    c cc cpp cxx h hh hpp hxx m mm swift cs fs fsx vb r rb php lua pl pm ex exs erl
    hs clj cljs dart jl zig nim sol sql graphql proto tf sh bash zsh fish ps1 bat cmd
    html htm css scss sass less xml yaml yml toml json jsonc ini conf cfg cmake gradle
";

#[derive(Debug, Serialize, Default)]
pub struct Plan {
    pub files: Vec<PathBuf>,
    pub oversized: Vec<PathBuf>,
    /// Discover remote pages only on a real refresh, never during a dry run.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub confluence_spaces: Option<usize>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub plugins: Vec<String>,
}

pub(crate) fn supported(cfg: &Config, path: &Path) -> bool {
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or_default();
    if let Some(list) = &cfg.files.extensions {
        return list
            .iter()
            .any(|e| e.trim_start_matches('.').eq_ignore_ascii_case(ext));
    }
    EXTENSIONS
        .split_whitespace()
        .any(|e| e.eq_ignore_ascii_case(ext))
        || matches!(
            path.file_name().and_then(|s| s.to_str()),
            Some("Makefile" | "Dockerfile" | "Containerfile" | "Rakefile" | "Gemfile")
        )
}

pub(crate) fn exclusions(cfg: &Config) -> Result<globset::GlobSet> {
    let mut builder = GlobSetBuilder::new();
    for pattern in &cfg.files.exclude {
        builder.add(GlobBuilder::new(pattern).literal_separator(true).build()?);
    }
    Ok(builder.build()?)
}

pub(crate) fn discover(cfg: &Config, mut scanned: impl FnMut(usize, usize)) -> Result<Plan> {
    tracing::debug!(roots = cfg.paths.roots.len(), "scanning index roots");
    let excludes = exclusions(cfg)?;
    let mut files = BTreeSet::new();
    let mut oversized = BTreeSet::new();
    let mut reserved = cfg.sources.clone();
    let plugin_dir = cfg.paths.plugins.canonicalize().ok();
    reserved.extend(
        crate::plugins::reserved(cfg)
            .iter()
            .filter_map(|p| p.canonicalize().ok()),
    );
    let cache = crate::cache::path(cfg);
    for path in [&cfg.paths.database, &cache]
        .into_iter()
        .chain(cfg.paths.tokenizer.iter())
        .chain(cfg.injection.tokenizer.iter())
        .chain(cfg.embeddings.tokenizer.iter())
        .chain(cfg.chat.tokenizer.iter())
        .chain(cfg.reranker.endpoint.tokenizer.iter())
        .chain(cfg.confluence.component.iter())
    {
        if let Ok(p) = path.canonicalize() {
            reserved.push(p);
        }
    }
    for root in &cfg.paths.roots {
        let root = root
            .canonicalize()
            .with_context(|| format!("cannot open root {}", root.display()))?;
        ensure!(
            root.is_dir() || root.is_file(),
            "not a regular file or directory: {}",
            root.display()
        );
        // WalkBuilder deliberately skips filter_entry for the starting path.
        // Honor explicit exclusions even for a directly named file.
        if root.is_file() && excludes.is_match(root.file_name().context("missing filename")?) {
            continue;
        }
        let base = root.clone();
        let patterns = excludes.clone();
        let walker = WalkBuilder::new(&root)
            // Control .ignore, .gitignore, .git/info/exclude and ancestor rules
            // together. Disabling standard filters also turns hidden entries
            // back on, so always restore the separate hidden-file safeguard.
            .standard_filters(cfg.files.respect_ignore_files)
            .hidden(true)
            .require_git(false)
            .git_global(false)
            .follow_links(false)
            .filter_entry(move |entry| {
                let p = entry.path();
                let rel = p.strip_prefix(&base).unwrap_or(p);
                if rel.as_os_str().is_empty() {
                    return true;
                }
                let generated = entry.file_type().is_some_and(|ty| ty.is_dir())
                    && matches!(
                        entry.file_name().to_str(),
                        Some(
                            "node_modules" | "target" | "dist" | "build" | "__pycache__" | "vendor"
                        )
                    );
                !generated && !patterns.is_match(rel)
            })
            .build();

        for item in walker {
            if crate::watch::cancelled() {
                crate::watch::check_cancelled()?;
            }
            let item = item.with_context(|| format!("cannot scan {}", root.display()))?;
            if let Some(err) = item.error() {
                anyhow::bail!("error reading ignore rules: {err}");
            }
            let p = item.path();
            if !item.file_type().is_some_and(|ty| ty.is_file())
                || p.ancestors().any(|a| {
                    a.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|s| s.starts_with(".rust-rag-work-"))
                })
                || !supported(cfg, p)
                // Skip installed packages even when no instance uses them.
                // Other source files under a project's plugins/ remain eligible.
                || (plugin_dir.as_deref().is_some_and(|dir| p.parent().and_then(Path::parent) == Some(dir))
                    && (p.file_name().is_some_and(|f| f.eq_ignore_ascii_case("manifest.toml"))
                        || p.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("wasm"))))
                || reserved.iter().any(|r| r == p)
            {
                continue;
            }
            ensure!(p.to_str().is_some(), "path is not UTF-8: {}", p.display());
            if item.metadata()?.len() > cfg.files.max_bytes {
                oversized.insert(p.to_owned());
            } else {
                files.insert(p.to_owned());
            }
            if (files.len() + oversized.len()).is_multiple_of(256) {
                scanned(files.len(), oversized.len());
            }
        }
    }
    tracing::debug!(
        eligible = files.len(),
        oversized = oversized.len(),
        "scan complete"
    );
    Ok(Plan {
        plugins: crate::plugins::instances(cfg)?.into_keys().collect(),
        files: files.into_iter().collect(),
        oversized: oversized.into_iter().collect(),
        confluence_spaces: cfg
            .confluence
            .enabled
            .then_some(cfg.confluence.spaces.len()),
    })
}

pub(crate) fn read_limited(path: &Path, max_bytes: u64) -> Result<Vec<u8>> {
    ensure!(
        fs::symlink_metadata(path)?.is_file(),
        "source is no longer a regular file"
    );
    let mut bytes = vec![];
    File::open(path)?
        .take(max_bytes + 1)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= max_bytes,
        "file grew beyond files.max_bytes while reading"
    );
    Ok(bytes)
}
