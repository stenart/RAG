//! Metadata is a shortcut for the same file. A changed stamp still falls back
//! to the content digest so touching a large document never forces extraction.
use std::{fs, path::Path, time::UNIX_EPOCH};

use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, params};

use crate::scan;

pub(crate) struct Previous {
    pub id: i64,
    pub digest: String,
    pub stamp: Option<String>,
}

pub(crate) struct Changed {
    pub bytes: Vec<u8>,
    pub digest: String,
    pub stamp: Option<String>,
}

fn stamp(path: &Path) -> Result<Option<String>> {
    let info = fs::symlink_metadata(path)?;
    ensure!(info.is_file(), "source is no longer a regular file");
    let Some(modified) = info
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
    else {
        return Ok(None);
    };
    #[cfg(unix)]
    let identity = {
        use std::os::unix::fs::MetadataExt;
        format!(
            "{}:{}:{}:{}",
            info.dev(),
            info.ino(),
            info.ctime(),
            info.ctime_nsec()
        )
    };
    #[cfg(not(unix))]
    let identity = {
        let Some(created) = info
            .created()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        else {
            return Ok(None);
        };
        created.as_nanos().to_string()
    };
    Ok(Some(format!(
        "{}:{}:{identity}",
        info.len(),
        modified.as_nanos()
    )))
}

pub(crate) fn save(db: &Connection, id: i64, stamp: Option<&str>) -> Result<()> {
    if let Some(value) = stamp {
        db.execute(
            "INSERT OR REPLACE INTO file_stamps(file_id, stamp) VALUES (?1, ?2)",
            params![id, value],
        )?;
    } else {
        db.execute("DELETE FROM file_stamps WHERE file_id=?1", [id])?;
    }
    Ok(())
}

pub(crate) fn inspect(
    db: &Connection,
    path: &Path,
    previous: Option<&Previous>,
    max_bytes: u64,
    fast: bool,
    metadata_reused: &mut usize,
) -> Result<Option<Changed>> {
    // Revisit old Office documents once to pick up the expanded readers.
    let prefix = match path.extension().and_then(|e| e.to_str()) {
        Some(e) if e.eq_ignore_ascii_case("docx") || e.eq_ignore_ascii_case("xlsx") => "office2:",
        _ => "",
    };
    let before = stamp(path)?;
    if fast
        && before.is_some()
        && previous.is_some_and(|p| p.stamp == before && p.digest.starts_with(prefix))
    {
        *metadata_reused += 1;
        tracing::debug!("unchanged file metadata");
        return Ok(None);
    }
    tracing::debug!("reading file");
    let bytes = scan::read_limited(path, max_bytes)?;
    ensure!(
        before == stamp(path).context("cannot recheck source after reading")?,
        "file changed while reading. Retry the refresh"
    );
    let digest = format!("{prefix}{}", blake3::hash(&bytes).to_hex());
    if let Some(p) = previous
        && p.digest == digest
    {
        if p.stamp != before {
            save(db, p.id, before.as_deref())?;
        }
        tracing::debug!("unchanged file content");
        return Ok(None);
    }
    Ok(Some(Changed {
        bytes,
        digest,
        stamp: before,
    }))
}
