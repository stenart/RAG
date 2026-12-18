//! Exercise failure and recovery in separate processes, with the model cache off.
use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::{
    fs,
    path::Path,
    process::{Command, Output, Stdio},
    time::Duration,
};
use tempfile::tempdir;
use tiny_http::{Response, Server};

fn cli(dir: &Path) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_rust-rag"));
    c.current_dir(dir)
        .env("RUST_RAG_MERGE_CONFIG", "0")
        .env_remove("RUST_RAG_DB")
        .env_remove("RUST_RAG_TOKENIZER")
        .args(["--config", "rag.toml", "--json"]);
    c
}
fn ok(out: Output) -> Result<Value> {
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(serde_json::from_slice(&out.stdout)?)
}

#[test]
fn renamed_relative_database_uses_its_own_lock_and_keeps_indexed_work() -> Result<()> {
    let d = tempdir()?;
    let dir = d.path();
    let config = dir.join("rag.toml");
    let index = || ok(cli(dir).arg("index").output()?);
    fs::write(&config, "[paths]\ndatabase='data/previous.sqlite3'")?;
    fs::write(dir.join("notes.md"), "existing content")?;
    assert_eq!(index()?["updated"], 1);
    let data = dir.join("data");
    let writer = || -> Result<Vec<_>> {
        Ok(fs::read_dir(&data)?
            .collect::<std::io::Result<Vec<_>>>()?
            .into_iter()
            .map(|entry| entry.path().join("writer.lock"))
            .filter(|file| file.is_file())
            .collect::<Vec<_>>())
    };
    let old = writer()?.pop().context("missing original lock")?;
    fs::rename(data.join("previous.sqlite3"), data.join("renamed.sqlite3"))?;
    fs::write(&config, "[paths]\ndatabase='data/renamed.sqlite3'")?;
    let hold = |path: &Path| -> Result<fs::File> {
        let f = fs::File::options().read(true).write(true).open(path)?;
        f.try_lock()?;
        Ok(f)
    };
    let _old_guard = hold(&old)?;
    let report = index()?;
    assert_eq!(report["unchanged"], 1);
    assert_eq!(report["updated"], 0);
    let new = writer()?
        .into_iter()
        .find(|p| p != &old)
        .context("missing new lock")?;
    let guard = hold(&new)?;
    let busy = cli(dir).args(["index", "--progress", "json"]).output()?;
    assert!(!busy.status.success());
    let event: Value = serde_json::from_slice(&busy.stderr)?;
    assert!(
        event["message"]
            .as_str()
            .unwrap()
            .contains("already running"),
        "{event}"
    );
    assert_eq!(event["checkpoint_saved"], false);
    assert!(!event.to_string().contains("renamed.sqlite3"));
    drop(guard);
    assert_eq!(index()?["unchanged"], 1);
    Ok(())
}

#[test]
fn reconcile_checkpoint_with_live_membership_and_content() -> Result<()> {
    let d = tempdir()?;
    let dir = d.path();
    let run = |args: &[&str]| ok(cli(dir).args(args).output()?);
    fs::write(dir.join("rag.toml"), "")?;
    fs::write(dir.join("a.md"), "original")?;
    run(&["index"])?;
    fs::write(dir.join("a.md"), "edited")?;
    fs::write(dir.join("b.md"), "will disappear")?;
    fs::write(dir.join("c.md"), "preserved")?;
    fs::write(dir.join("z.docx"), "invalid")?;
    let out = cli(dir).arg("index").output()?;
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("--resume"));
    run(&["index", "--dry-run"])?;
    let status = run(&["status"])?;
    assert_eq!(status["files"], 1);
    assert_eq!(status["checkpoint"]["completed"], 3);
    assert_eq!(
        run(&["search", "original"])?["hits"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    fs::write(dir.join("a.md"), "second edit")?;
    fs::remove_file(dir.join("b.md"))?;
    let second = cli(dir)
        .args(["index", "--resume", "--progress", "json"])
        .output()?;
    assert!(!second.status.success());
    let error: Value =
        serde_json::from_str(std::str::from_utf8(&second.stderr)?.lines().last().unwrap())?;
    assert_eq!(error["checkpoint_saved"], true);
    let status = run(&["status"])?;
    assert_eq!(status["checkpoint"]["completed"], 2);
    assert_eq!(status["checkpoint"]["total"], 3);
    fs::write(dir.join("d.md"), "added")?;
    let report = run(&["index", "--resume", "--skip-errors"])?;
    assert_eq!(report["recovered"], 2);
    assert_eq!(report["updated"], 3);
    assert_eq!(report["skipped"].as_array().unwrap().len(), 1);
    let status = run(&["status"])?;
    assert_eq!(status["files"], 3);
    assert!(status.get("checkpoint").is_none());
    assert_eq!(
        run(&["search", "second"])?["hits"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert!(
        !cli(dir)
            .args(["index", "--resume"])
            .output()?
            .status
            .success()
    );
    Ok(())
}

#[test]
fn explicit_restart_for_incompatible_work_and_rebuild_policy() -> Result<()> {
    let d = tempdir()?;
    let dir = d.path();
    let config = dir.join("rag.toml");
    fs::write(&config, "")?;
    fs::write(dir.join("a.md"), "alpha")?;
    fs::write(dir.join("b.md"), "bravo")?;
    let run = |args: &[&str]| ok(cli(dir).args(args).output()?);
    run(&["index"])?;
    fs::write(&config, "[files]\nexclude=['b.md']")?;
    let filtered = run(&["index"])?;
    assert_eq!(filtered["unchanged"], 1);
    assert_eq!(filtered["updated"], 0);
    assert_eq!(filtered["removed"], 1);
    fs::write(dir.join("z.xlsx"), "invalid")?;
    let fail = || cli(dir).args(["index", "--rebuild"]).output();
    assert!(!fail()?.status.success());
    assert_eq!(run(&["status"])?["checkpoint"]["rebuild"], true);
    let resumed = run(&["index", "--resume", "--skip-errors"])?;
    assert_eq!(resumed["recovered"], 1);
    assert!(!fail()?.status.success());
    fs::write(&config, "[chunking]\nsize=1000")?;
    assert_eq!(run(&["status"])?["checkpoint"]["resumable"], false);
    assert!(
        !cli(dir)
            .args(["index", "--resume"])
            .output()?
            .status
            .success()
    );
    let fresh = run(&["index", "--skip-errors"])?;
    assert_eq!(fresh["recovered"], 0);
    assert_eq!(fresh["updated"], 2);
    Ok(())
}

#[test]
fn killed_during_token_split_resumes_successful_subrequests_and_excludes_other_writers()
-> Result<()> {
    let d = tempdir()?;
    let dir = d.path();
    let server = Server::http("127.0.0.1:0").unwrap();
    // Two chunks in the same logical batch, but just one fits per POST.
    fs::write(
        dir.join("rag.toml"),
        format!(
            r#"
context_limit=10
embedding_batch_size=16
timeout_seconds=8
[network]
proxy="direct"
[chunking]
size=8
overlap=0
[retrieval]
mode="vector"
[providers.vectors]
base_url="http://{}/v1"
[embeddings]
provider="vectors"
model="test"
"#,
            server.server_addr()
        ),
    )?;
    fs::write(dir.join("file.md"), "aaaaaaaaBBBBBBBB")?;
    let start = |args: &[&str]| {
        cli(dir)
            .arg("index")
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
    };
    let recv = |expected: &str| -> Result<tiny_http::Request> {
        let mut req = server
            .recv_timeout(Duration::from_secs(8))?
            .context("missing request")?;
        let body: Value = serde_json::from_reader(req.as_reader())?;
        assert_eq!(body["input"], json!([expected]));
        Ok(req)
    };
    let reply = || Response::from_string(r#"{"data":[{"index":0,"embedding":[1,2]}]}"#);
    let mut child = start(&[])?;
    recv("aaaaaaaa")?.respond(reply())?;
    let pending = recv("BBBBBBBB")?;
    let busy = cli(dir).arg("index").output()?;
    assert!(!busy.status.success());
    assert!(String::from_utf8_lossy(&busy.stderr).contains("already running"));
    child.kill()?;
    child.wait()?;
    drop(pending);
    let status = ok(cli(dir).arg("status").output()?)?;
    assert_eq!(status["checkpoint"]["batches"], 1);
    assert_eq!(status["indexed"], false);
    let resumed = start(&["--resume"])?;
    recv("BBBBBBBB")?.respond(reply())?;
    let report = ok(resumed.wait_with_output()?)?;
    assert_eq!(report["recovered_vectors"], 1);
    assert_eq!(report["chunks"], 2);
    let healthy = ok(cli(dir).arg("index").output()?)?;
    assert_eq!(healthy["updated"], 0);
    assert_eq!(healthy["unchanged"], 1);
    Ok(())
}
