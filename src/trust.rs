//! Per-user grants for automatically discovered project configurations.
//! No path, setting or flag from TOML can authorize the file that contains it.
use std::{
    fs,
    io::{ErrorKind, Read, Write},
    path::{Path, PathBuf, absolute},
};

use anyhow::{Context, Result, ensure};

use crate::{Config, discovery};

/// The file and bytes used to authorize a config are also used to parse it.
pub(crate) struct Source {
    selected: PathBuf,
    pub(crate) file: PathBuf,
    pub(crate) raw: String,
}

#[derive(Debug)]
pub struct Untrusted;

impl std::fmt::Display for Untrusted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Untrusted or changed project rag.toml. Review the file, then run rust-rag trust grant in the project directory.")
    }
}

impl std::error::Error for Untrusted {}

// Keep the final name separate from the canonical target. A symlink in a
// different checkout must not inherit the original checkout's grant.
fn selected_path(path: &Path) -> Result<PathBuf> {
    let path = absolute(path)?;
    let dir = path
        .parent()
        .context("missing config directory")?
        .canonicalize()?;
    Ok(dir.join(path.file_name().context("missing config filename")?))
}

fn record(selected: &Path, create: bool) -> Result<Option<PathBuf>> {
    let project = selected.parent().context("missing config directory")?;
    let dir = discovery::user_path()?.with_file_name("trust");
    if create {
        ensure!(
            !dir.starts_with(project),
            "trust records must be outside the project"
        );
        fs::create_dir_all(&dir)?;
    }
    let dir = match dir.canonicalize() {
        Ok(path) => path,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).context("cannot locate the per-user trust directory"),
    };
    // A project cannot ship its own grant even when the user has configured
    // an XDG profile inside that project.
    if dir.starts_with(project) {
        return Ok(None);
    }
    let key = blake3::hash(selected.as_os_str().as_encoded_bytes());
    Ok(Some(dir.join(key.to_hex().as_str())))
}

fn grant_digest(selected: &Path) -> Result<Option<[u8; 32]>> {
    let Some(path) = record(selected, false)? else {
        return Ok(None);
    };
    let metadata = match fs::symlink_metadata(&path) {
        Ok(m) => m,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).context("cannot inspect project trust record"),
    };
    if !metadata.is_file() || metadata.len() != 32 {
        return Ok(None);
    }
    let mut bytes = [0; 32];
    fs::File::open(path)?.read_exact(&mut bytes)?;
    Ok(Some(bytes))
}

impl Source {
    pub(crate) fn read(path: &Path, requires_trust: bool) -> Result<Self> {
        let selected = selected_path(path)?;
        // Do not load even the TOML contents of an unreviewed checkout.
        let expected = if requires_trust {
            Some(grant_digest(&selected)?.context(Untrusted)?)
        } else {
            None
        };
        let file = selected.canonicalize().with_context(|| {
            format!(
                "cannot open {} (create a config with rust-rag init)",
                path.display()
            )
        })?;
        ensure!(file.is_file(), "configuration must be a regular file");
        let raw = fs::read_to_string(&file).context("cannot read configuration as UTF-8")?;
        let source = Self {
            selected,
            file,
            raw,
        };
        if let Some(expected) = expected {
            ensure!(source.digest().as_bytes() == &expected, Untrusted);
        }
        Ok(source)
    }

    fn digest(&self) -> blake3::Hash {
        let mut hash = blake3::Hasher::new_derive_key("rust-rag project grant v1");
        for path in [&self.selected, &self.file] {
            hash.update(path.as_os_str().as_encoded_bytes());
            hash.update(&[0]);
        }
        hash.update(self.raw.as_bytes()).finalize()
    }
}

/// Opaque revision of the approved file. Unreviewed configurations never
/// expose a digest. Consumers must still enforce the grant on each operation.
pub fn revision(path: &Path) -> Result<Option<String>> {
    match Source::read(path, true) {
        Ok(source) => Ok(Some(source.digest().to_hex().to_string())),
        Err(e) if e.is::<Untrusted>() => Ok(None),
        Err(e) => Err(e),
    }
}

/// Store a grant for a reviewed configuration. No config contents are persisted.
pub fn grant(path: &Path) -> Result<String> {
    let source = Source::read(path, false)?;
    Config::parse(source.file.clone(), &source.raw)?;
    let path =
        record(&source.selected, true)?.context("trust records must be outside the project")?;
    let mut tmp =
        tempfile::NamedTempFile::new_in(path.parent().context("missing trust directory")?)?;
    let digest = source.digest();
    tmp.write_all(digest.as_bytes())?;
    tmp.persist(path)
        .context("cannot save project trust record")?;
    Ok(digest.to_hex().to_string())
}

/// Remove the grant even if the config is now malformed or missing.
pub fn revoke(path: &Path) -> Result<()> {
    if let Some(path) = record(&selected_path(path)?, false)? {
        match fs::remove_file(path) {
            Ok(()) => (),
            Err(e) if e.kind() == ErrorKind::NotFound => (),
            Err(e) => return Err(e).context("cannot revoke project trust"),
        }
    }
    Ok(())
}
