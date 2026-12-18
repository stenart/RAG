//! Portable file identity, snapshot isolation and recipient-side query behavior.
use std::{fs, path::Path, thread, time::Duration};

use anyhow::{Context, Result};
use rusqlite::Connection;
use rust_rag::{Config, Mode, Rag};
use tempfile::tempdir;
use tiny_http::{Response, Server};

const PROJECT: &str = r#"
[paths]
roots = ["docs"]
relative_root = "."
database = "live.sqlite3"
"#;

fn setup(dir: &Path) -> Result<Rag> {
    fs::create_dir_all(dir.join("docs"))?;
    fs::write(dir.join("docs/guide.md"), "Mistletoe field guide")?;
    fs::write(dir.join("rag.toml"), PROJECT)?;
    let rag = Rag::open(dir.join("rag.toml"))?;
    rag.index(Default::default())?;
    Ok(rag)
}

#[test]
fn live_index_relocates_and_preserves_relative_source_identity() -> Result<()> {
    let dir = tempdir()?;
    let first = dir.path().join("first");
    let second = dir.path().join("second");
    let source = setup(&first)?;
    let db = Connection::open(source.status()?.database)?;
    let key: String = db.query_row("SELECT path FROM files", [], |r| r.get(0))?;
    assert_eq!(key, "docs/guide.md");
    drop(db);
    fs::rename(first, &second)?;
    let reader = Rag::open(second.join("rag.toml"))?;
    let status = reader.status_with_files(true)?;
    assert!(status.settings_match);
    let path = second.join("docs/guide.md").canonicalize()?;
    assert_eq!(status.sources.unwrap()[0].path, path.to_string_lossy());
    assert_eq!(
        reader.search("mistletoe", None)?[0].path,
        path.to_string_lossy()
    );
    let injected = reader.context("mistletoe")?.context;
    assert!(!injected.contains("second"));
    assert!(injected.replace("\\\\", "/").contains("docs/guide.md"));
    let report = reader.index(Default::default())?;
    assert_eq!(
        (report.unchanged, report.updated, report.removed),
        (1, 0, 0)
    );
    // Changing the actual corpus still requires a refresh.
    let mut cfg = Config::load(second.join("rag.toml"))?;
    cfg.paths.roots = vec![second.canonicalize()?.join("docs/guide.md")];
    assert!(!Rag::new(cfg)?.status()?.settings_match);
    Ok(())
}

#[test]
fn snapshot_only_publishes_committed_query_data_and_expands_without_source_files() -> Result<()> {
    let dir = tempdir()?;
    let base = dir.path().canonicalize()?;
    let root = base.join("private-checkout");
    let source = setup(&root)?;
    let db = Connection::open(source.status()?.database)?;
    let url = "https://wiki.example.org/pages/viewpage.action?pageId=123";
    db.execute(
        "INSERT INTO files(path,digest) VALUES(?1,'private-version')",
        [url],
    )?;
    db.execute_batch(
        "INSERT INTO chunks(file_id,location,start_line,end_line,text)
          VALUES(last_insert_rowid(),'wiki',1,1,'ampersand');
         CREATE TABLE local_only(secret TEXT);
         INSERT INTO local_only VALUES('private-work-data');
         BEGIN IMMEDIATE;
         INSERT INTO files(path,digest) VALUES('pending.md','pending');",
    )?;
    let export = base.join("share/wiki.sqlite3");
    source.snapshot(&export)?;
    db.execute_batch("ROLLBACK")?;
    drop(db);
    assert!(source.snapshot(&export).is_err());
    let original = fs::read(&export)?;
    for private in [
        "private-checkout",
        "private-work-data",
        "private-version",
        "pending.md",
        "file_stamps",
    ] {
        assert!(
            !original
                .windows(private.len())
                .any(|s| s == private.as_bytes()),
            "{private}"
        );
    }

    fs::remove_dir_all(&root)?;
    let config = base.join("reader.toml");
    fs::write(&config, "[paths]\ndatabase='share/wiki.sqlite3'")?;
    let plain = Rag::open(&config)?;
    assert_eq!(plain.search("mistletoe", None)?[0].path, "docs/guide.md");
    fs::write(
        &config,
        "[paths]\ndatabase='share/wiki.sqlite3'\nrelative_root='other'",
    )?;
    let reader = Rag::open(&config)?;
    let status = reader.status_with_files(true)?;
    assert!(status.settings_match);
    assert_eq!(status.files, 2);
    let local = base.join("other").join("docs").join("guide.md");
    let sources = status.sources.unwrap();
    assert!(sources.iter().any(|s| s.path == local.to_string_lossy()));
    assert!(sources.iter().any(|s| s.path == url));
    assert_eq!(reader.search("ampersand", None)?[0].path, url);
    assert_eq!(
        reader.search("mistletoe", None)?[0].path,
        local.to_string_lossy()
    );
    assert!(reader.context("ampersand")?.context.contains(url));
    assert!(!reader.context("mistletoe")?.context.contains("other"));
    let error = reader.index(Default::default()).unwrap_err();
    assert!(format!("{error:#}").contains("read-only snapshot"));
    assert_eq!(original, fs::read(&export)?);
    // No WAL, work or lock files were created alongside the export.
    assert_eq!(fs::read_dir(export.parent().unwrap())?.count(), 1);
    Ok(())
}

#[test]
fn exporting_an_absolute_index_needs_explicit_reindexing() -> Result<()> {
    let dir = tempdir()?;
    let project = dir.path().join("project");
    let _ = setup(&project)?;
    fs::write(
        project.join("rag.toml"),
        PROJECT.replace("relative_root = \".\"", ""),
    )?;
    let absolute = Rag::open(project.join("rag.toml"))?;
    assert!(!absolute.status()?.settings_match);
    absolute.index(Default::default())?;
    let dest = dir.path().join("copy.sqlite3");
    let error = absolute.snapshot(&dest).unwrap_err();
    assert!(format!("{error:#}").contains("paths.relative_root"));
    assert!(!dest.exists());
    fs::write(project.join("rag.toml"), PROJECT)?;
    let portable = Rag::open(project.join("rag.toml"))?;
    assert!(!portable.status()?.settings_match);
    portable.index(Default::default())?;
    let stale = dir.path().join("copy.sqlite3-wal");
    fs::write(&stale, "stale")?;
    assert!(portable.snapshot(&dest).is_err());
    assert!(!dest.exists());
    fs::remove_file(stale)?;
    portable.snapshot(&dest)?;
    assert!(dest.is_file());
    Ok(())
}

#[test]
fn unsafe_keys_or_escaping_roots_are_rejected() -> Result<()> {
    let dir = tempdir()?;
    let project = dir.path().join("project");
    let source = setup(&project)?;
    let dest = dir.path().join("copy.sqlite3");
    source.snapshot(&dest)?;
    let config = dir.path().join("read.toml");
    fs::write(
        &config,
        "[paths]\ndatabase='copy.sqlite3'\nrelative_root='project'",
    )?;
    let reader = Rag::open(&config)?;
    let db = Connection::open(&dest)?;
    for invalid in [
        "../bad",
        "/outside",
        "C:/file",
        r"..\bad",
        r"\\share\file",
        "a//b",
        "a/./b",
        "x:secret",
    ] {
        db.execute("UPDATE files SET path = ?1", [invalid])?;
        assert!(reader.search("mistletoe", None).is_err(), "{invalid}");
        assert!(reader.status_with_files(true).is_err(), "{invalid}");
    }
    let outside = dir.path().join("outside.md");
    fs::write(&outside, "Never index")?;
    let mut cfg = Config::load(project.join("rag.toml"))?;
    cfg.paths.roots = vec![outside.canonicalize()?];
    assert!(Rag::new(cfg)?.index(Default::default()).is_err());
    #[cfg(unix)]
    {
        let link = project.join("external.md");
        std::os::unix::fs::symlink(outside, &link)?;
        let mut cfg = Config::load(project.join("rag.toml"))?;
        cfg.paths.roots = vec![project.canonicalize()?.join("external.md")];
        assert!(Rag::new(cfg)?.index(Default::default()).is_err());
    }
    Ok(())
}

#[test]
fn vector_snapshot_allows_lexical_readers_and_checks_vector_compatibility() -> Result<()> {
    let dir = tempdir()?;
    let base = dir.path();
    fs::create_dir(base.join("docs"))?;
    fs::write(base.join("docs/a.md"), "mistletoe")?;
    fs::write(base.join("rag.toml"), PROJECT)?;
    let server = Server::http("127.0.0.1:0").unwrap();
    let vector = || -> Result<Config> {
        let mut cfg = Config::load(base.join("rag.toml"))?;
        cfg.network.proxy = "direct".to_owned();
        cfg.timeout_seconds = 5;
        cfg.retrieval.mode = Mode::Vector;
        cfg.embeddings.base_url = format!("http://{}/v1", server.server_addr());
        cfg.embeddings.model = "compatible".into();
        Ok(cfg)
    };
    let dest = base.join("vectors.sqlite3");
    let reader = || -> Result<Config> {
        let mut cfg = vector()?;
        cfg.paths.database = dest.clone();
        Ok(cfg)
    };
    thread::scope(|scope| -> Result<()> {
        let responses = scope.spawn(|| -> Result<()> {
            for embedding in ["[1,0]", "[1,0]", "[1,0,0]"] {
                let request = server
                    .recv_timeout(Duration::from_secs(10))?
                    .context("missing embedding request")?;
                assert_eq!(request.url(), "/v1/embeddings");
                request.respond(Response::from_string(format!(
                    r#"{{"data":[{{"index":0,"embedding":{embedding}}}]}}"#
                )))?;
            }
            Ok(())
        });
        let source = Rag::new(vector()?)?;
        source.index(Default::default())?;
        source.snapshot(&dest)?;
        let mut lexical = reader()?;
        lexical.retrieval.mode = Mode::Lexical;
        lexical.embeddings = Default::default();
        assert_eq!(Rag::new(lexical)?.search("mistletoe", None)?.len(), 1);
        let mut incompatible = reader()?;
        incompatible.embeddings.model = "different".into();
        let wrong = Rag::new(incompatible)?;
        assert!(!wrong.status()?.settings_match);
        assert!(wrong.search("test", None).is_err());
        let correct = Rag::new(reader()?)?;
        assert_eq!(correct.search("test", None)?.len(), 1);
        assert!(correct.search("test", None).is_err());
        responses.join().unwrap()
    })
}
