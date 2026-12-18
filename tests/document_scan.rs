use std::{fs, path::Path, process::Command};

use anyhow::Result;
use rust_rag::Rag;
use serde_json::{Value, json};
use tempfile::tempdir;

#[test]
fn nested_documents_can_be_found_despite_project_and_ancestor_ignores() -> Result<()> {
    let dir = tempdir()?;
    let base = dir.path().canonicalize()?;
    let docs = base.join("docs");
    let nested = docs.join("nested");
    fs::create_dir_all(&nested)?;
    fs::create_dir_all(docs.join(".git/info"))?;
    fs::write(base.join(".gitignore"), "*.PDF\n")?;
    fs::write(docs.join(".ignore"), "*.DOCX\n")?;
    fs::write(nested.join(".gitignore"), "*.XLSX\n")?;
    fs::write(docs.join(".git/info/exclude"), "manual.md\n")?;
    fs::write(docs.join("manual.md"), "Instructions")?;
    fs::write(docs.join("visible.md"), "Overview")?;
    for (name, fixture) in [
        ("Guide.PDF", "handbook.pdf"),
        ("Team.DOCX", "team.docx"),
        ("Plan.XLSX", "plans.xlsx"),
    ] {
        fs::copy(format!("tests/fixtures/{fixture}"), nested.join(name))?;
    }

    let config = base.join("rag.toml");
    let roots = "[paths]\nroots = ['docs']\n";
    fs::write(&config, roots)?;
    let normal = Rag::open(&config)?;
    assert_eq!(normal.plan()?.files, [docs.join("visible.md")]);

    fs::write(
        &config,
        format!("{roots}[files]\nrespect_ignore_files = false"),
    )?;
    let expanded = Rag::open(&config)?;
    let plan = expanded.plan()?;
    assert_eq!(plan.files.len(), 5, "{plan:?}");
    assert!(plan.files.contains(&docs.join("manual.md")));
    assert_eq!(expanded.index(Default::default())?.updated, 5);
    for (query, name) in [
        ("rollback", "Guide.PDF"),
        ("Final", "Team.DOCX"),
        ("Berne", "Plan.XLSX"),
    ] {
        let hits = expanded.search(query, Some(1))?;
        assert_eq!(hits.len(), 1);
        assert!(hits[0].path.ends_with(name));
    }
    Ok(())
}

#[test]
fn disabling_ignore_rules_preserves_other_filters_and_reserved_paths() -> Result<()> {
    let dir = tempdir()?;
    let base = dir.path().canonicalize()?;
    for folder in ["private", "target", ".hidden", "nested"] {
        fs::create_dir(base.join(folder))?;
    }
    for file in [
        "private/secret.PDF",
        "target/generated.PDF",
        ".hidden/hidden.PDF",
        ".secret.PDF",
        "nested/unwanted.DOCX",
        "explicitly-excluded.PDF",
        "nested/allowed.PDF",
        "index.pdf",
        "cache.pdf",
        "tokenizer.json",
    ] {
        fs::write(base.join(file), "sample")?;
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(base.join("nested/allowed.PDF"), base.join("alias.PDF"))?;
        std::os::unix::fs::symlink(base.join("private"), base.join("alias"))?;
    }
    fs::write(base.join("too-big.PDF"), "x".repeat(33))?;
    fs::write(base.join(".ignore"), "*\n")?;
    let config = base.join("rag.toml");
    fs::write(
        &config,
        r#"
[paths]
roots = [".", "explicitly-excluded.PDF", "nested/unwanted.DOCX", "tokenizer.json"]
database = "index.pdf"
tokenizer = "tokenizer.json"
[cache]
path = "cache.pdf"
[files]
respect_ignore_files = false
extensions = [".pdf", "json", "toml"]
exclude = ["**/private/**", "explicitly-excluded.PDF"]
max_bytes = 32
"#,
    )?;
    let plan = Rag::open(&config)?.plan()?;
    assert_eq!(plan.files, [base.join("nested/allowed.PDF")]);
    assert_eq!(plan.oversized, [base.join("too-big.PDF")]);
    Ok(())
}

#[test]
fn explicitly_named_document_bypasses_ignore_rules_but_not_project_filters() -> Result<()> {
    let dir = tempdir()?;
    let base = dir.path().canonicalize()?;
    fs::write(base.join(".gitignore"), "*.xlsx\n")?;
    for name in ["allowed.xlsx", "blocked.xlsx", "filtered.pdf"] {
        fs::write(base.join(name), "sample")?;
    }
    let config = base.join("rag.toml");
    fs::write(
        &config,
        r#"
[paths]
roots = [".", "allowed.xlsx", "blocked.xlsx", "filtered.pdf"]
[files]
extensions = ["XLSX"]
exclude = ["blocked.xlsx"]
"#,
    )?;
    let plan = Rag::open(config)?.plan()?;
    assert_eq!(plan.files, [base.join("allowed.xlsx")]);
    Ok(())
}

fn status(dir: &Path, args: &[&str]) -> Result<String> {
    let output = Command::new(env!("CARGO_BIN_EXE_rust-rag"))
        .current_dir(dir)
        .env("RUST_RAG_MERGE_CONFIG", "0")
        .env_remove("RUST_RAG_CONFIG")
        .env_remove("RUST_RAG_DB")
        .env_remove("RUST_RAG_TOKENIZER")
        .args(["--config", "rag.toml", "status", "--trace"])
        .args(args)
        .output()?;
    assert!(output.status.success(), "{output:?}");
    let trace = String::from_utf8(output.stderr)?;
    assert!(!trace.contains("private-") && !trace.contains("wiki.example"));
    Ok(String::from_utf8(output.stdout)?)
}

#[test]
fn status_files_is_opt_in_and_counts_empty_and_remote_sources() -> Result<()> {
    let dir = tempdir()?;
    let base = dir.path().canonicalize()?;
    let config = base.join("rag.toml");
    fs::write(&config, "[paths]\nroots = ['docs']")?;
    let empty: Value = serde_json::from_str(&status(&base, &["--json", "--files"])?)?;
    assert_eq!(empty["sources"], json!([]));
    assert_eq!(empty["indexed"], false);
    assert!(!base.join(".rust-rag").exists());

    let docs = base.join("docs");
    fs::create_dir(&docs)?;
    let empty_path = docs.join("private-empty.md");
    let file_path = docs.join("private-note.md");
    fs::write(&empty_path, "")?;
    fs::write(&file_path, "private source text")?;
    let rag = Rag::open(&config)?;
    rag.index(Default::default())?;
    // The database stores both local paths and remote URLs as opaque strings.
    let url = "https://wiki.example/spaces/Docs/pages/42";
    let db = rusqlite::Connection::open(rag.status()?.database)?;
    db.execute(
        "INSERT INTO files(path, digest) VALUES (?1, 'private-digest')",
        [url],
    )?;
    drop(db);
    fs::remove_file(&file_path)?; // status lists the snapshot, not the live tree.

    let summary: Value = serde_json::from_str(&status(&base, &["--json"])?)?;
    assert!(summary.get("sources").is_none());
    assert_eq!(summary["files"], 3);
    assert_eq!(summary["chunks"], 1);
    let plain = status(&base, &[])?;
    assert!(!plain.contains("private-") && !plain.contains("wiki.example"));

    let mut full: Value = serde_json::from_str(&status(&base, &["--files", "--json"])?)?;
    let sources = full.as_object_mut().unwrap().remove("sources").unwrap();
    let mut expected = [
        json!({"path": empty_path, "chunks": 0}),
        json!({"path": file_path, "chunks": 1}),
        json!({"path": url, "chunks": 0}),
    ];
    expected.sort_by(|a, b| a["path"].as_str().cmp(&b["path"].as_str()));
    assert_eq!(sources, json!(expected));
    assert_eq!(full, summary);
    let listed = status(&base, &["--files"])?;
    assert!(listed.contains("private-empty.md · 0 chunks"));
    assert!(listed.contains("private-note.md · 1 chunk"));
    assert!(listed.contains(url));
    assert!(!listed.contains("private source text") && !listed.contains("private-digest"));
    Ok(())
}
