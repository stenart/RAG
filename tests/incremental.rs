//! A repeat refresh can avoid all file contents without changing search results.
use std::{
    fs,
    time::{Duration, SystemTime},
};

use anyhow::Result;
use rusqlite::Connection;
use rust_rag::{Config, IndexOptions, Rag};
use tempfile::tempdir;

#[test]
fn metadata_shortcut_changed_content_touch_delete_and_rebuild() -> Result<()> {
    let dir = tempdir()?;
    let config = dir.path().join("rag.toml");
    let file = dir.path().join("notes.md");
    let other = dir.path().join("plan.xlsx");
    fs::write(&config, "")?;
    fs::write(&file, "cobalt")?;
    fs::copy("tests/fixtures/plans.xlsx", &other)?;
    let rag = Rag::open(&config)?;
    let first = rag.index(Default::default())?;
    assert_eq!((first.updated, first.metadata_reused), (2, 0));
    let second = rag.index(Default::default())?;
    assert_eq!(
        (second.updated, second.unchanged, second.metadata_reused),
        (0, 2, 2)
    );

    // Same size, new content. Force separate timestamps on coarse filesystems.
    fs::write(&file, "indigo")?;
    let touch = |path| -> Result<()> {
        fs::File::options()
            .write(true)
            .open(path)?
            .set_modified(SystemTime::now() - Duration::from_secs(60))?;
        Ok(())
    };
    touch(&file)?;
    touch(&other)?;
    let third = rag.index(Default::default())?;
    assert_eq!(
        (third.updated, third.unchanged, third.metadata_reused),
        (1, 1, 0)
    );
    assert_eq!(rag.index(Default::default())?.metadata_reused, 2);
    assert!(rag.search("cobalt", None)?.is_empty());
    assert_eq!(rag.search("indigo", None)?.len(), 1);
    fs::remove_file(&other)?;
    assert_eq!(rag.index(Default::default())?.removed, 1);
    assert!(rag.search("Berne", None)?.is_empty());
    let rebuilt = rag.index(IndexOptions {
        rebuild: true,
        skip_errors: false,
    })?;
    assert_eq!((rebuilt.updated, rebuilt.metadata_reused), (1, 0));

    fs::write(&config, "[files]\nfast_incremental=false")?;
    let strict = Rag::open(&config)?;
    assert!(strict.status()?.settings_match);
    let full = strict.index(Default::default())?;
    assert_eq!((full.unchanged, full.metadata_reused), (1, 0));
    let db = Connection::open(strict.status()?.database)?;
    let count: usize = db.query_row("SELECT COUNT(*) FROM file_stamps", [], |r| r.get(0))?;
    assert_eq!(count, 1);
    Ok(())
}

#[test]
fn existing_index_is_seeded_without_reprocessing_unchanged_text_or_pdfs() -> Result<()> {
    let dir = tempdir()?;
    let mut cfg = Config::load("examples/demo.toml")?;
    cfg.paths.database = dir.path().join("legacy.sqlite3");
    let rag = Rag::new(cfg)?;
    rag.index(Default::default())?;
    let db = Connection::open(rag.status()?.database)?;
    db.execute_batch(
        "DROP TABLE file_stamps;
        UPDATE files SET digest = substr(digest, 9) WHERE digest LIKE 'office2:%';",
    )?;
    assert!(rag.status()?.settings_match);
    let refreshed = rag.index(Default::default())?;
    assert_eq!(
        (
            refreshed.updated,
            refreshed.unchanged,
            refreshed.metadata_reused
        ),
        (2, 3, 0)
    );
    assert_eq!(rag.index(Default::default())?.metadata_reused, 5);
    Ok(())
}

#[test]
fn failed_refresh_does_not_cache_uncommitted_stamps() -> Result<()> {
    let dir = tempdir()?;
    let cfg = dir.path().join("rag.toml");
    let good = dir.path().join("a.md");
    let failure = dir.path().join("b.docx");
    fs::write(&cfg, "")?;
    fs::write(&good, "old")?;
    let rag = Rag::open(cfg)?;
    rag.index(Default::default())?;
    fs::write(&good, "replacement")?;
    fs::write(&failure, "broken")?;
    assert!(rag.index(Default::default()).is_err());
    assert!(rag.search("replacement", None)?.is_empty());
    fs::remove_file(&failure)?;
    assert_eq!(rag.index(Default::default())?.updated, 1);
    assert_eq!(rag.search("replacement", None)?.len(), 1);
    Ok(())
}
