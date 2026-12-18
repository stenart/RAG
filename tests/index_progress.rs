use std::{fs, path::Path, process::Command};

use anyhow::Result;
use serde_json::Value;
use tempfile::tempdir;

fn index(dir: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rust-rag"));
    cmd.current_dir(dir)
        .env("RUST_RAG_MERGE_CONFIG", "0")
        .env_remove("RUST_RAG_CONFIG")
        .env_remove("RUST_RAG_DB")
        .env_remove("RUST_RAG_TOKENIZER")
        .env_remove("RUST_RAG_PROGRESS")
        .env_remove("RUST_RAG_TRACE")
        .args(["--config", "rag.toml", "index"]);
    cmd
}

#[test]
fn human_progress_and_trace_stay_separate_from_results() -> Result<()> {
    let temp = tempdir()?;
    let dir = temp.path();
    fs::write(dir.join("rag.toml"), "")?;
    fs::write(dir.join("a.md"), "PRIVATE_CORPUS_TEXT")?;
    fs::write(dir.join("b.md"), "second file")?;
    let out = index(dir).output()?;
    assert!(out.status.success(), "{out:?}");
    let progress = String::from_utf8(out.stderr)?;
    assert!(progress.to_uppercase().contains("ETA"), "{progress}");
    assert!(String::from_utf8(out.stdout)?.contains("2 updated"));

    let quiet = index(dir).args(["--json", "--rebuild"]).output()?;
    assert!(
        quiet.status.success() && quiet.stderr.is_empty(),
        "{quiet:?}"
    );
    let expected: Value = serde_json::from_slice(&quiet.stdout)?;
    assert_eq!(expected["updated"], 2);
    for cmd in [
        index(dir).arg("--trace"),
        index(dir).env("RUST_RAG_TRACE", "1"),
    ] {
        let out = cmd
            .args(["--json", "--rebuild", "--progress", "never"])
            .output()?;
        assert!(out.status.success(), "{out:?}");
        assert_eq!(serde_json::from_slice::<Value>(&out.stdout)?, expected);
        let trace = String::from_utf8(out.stderr)?;
        assert!(trace.to_lowercase().contains("index"), "{trace}");
        assert!(!trace.contains("PRIVATE_CORPUS_TEXT"));
    }
    Ok(())
}

#[test]
fn progress_tracks_skipped_and_oversized_files_separately() -> Result<()> {
    let temp = tempdir()?;
    let dir = temp.path();
    fs::write(dir.join("rag.toml"), "[files]\nmax_bytes=32")?;
    fs::write(dir.join("a.md"), "first file")?;
    assert!(index(dir).output()?.status.success());
    fs::write(dir.join("b.md"), "second file")?;
    fs::write(dir.join("bad.md"), [0xff])?;
    fs::write(dir.join("large.md"), [b'A'; 33])?;

    let out = index(dir)
        .env("RUST_RAG_PROGRESS", "json")
        .args(["--json", "--skip-errors"])
        .output()?;
    assert!(out.status.success(), "{out:?}");
    let report: Value = serde_json::from_slice(&out.stdout)?;
    assert_eq!(report["unchanged"], 1);
    assert_eq!(report["updated"], 1);
    assert_eq!(report["skipped"].as_array().unwrap().len(), 1);
    assert_eq!(report["oversized"].as_array().unwrap().len(), 1);
    let events = String::from_utf8(out.stderr)?
        .lines()
        .map(serde_json::from_str::<Value>)
        .collect::<Result<Vec<_>, _>>()?;
    assert!(events.len() > 1, "{events:?}");
    let mut completed = 0;
    for event in &events {
        assert_eq!(event["event"], "index_progress");
        let count = event["completed"].as_u64().unwrap();
        assert!(count >= completed && count <= event["total"].as_u64().unwrap());
        completed = count;
        assert_eq!(event["percent"] == 100, event["stage"] == "done");
        assert!(event["elapsed_seconds"].is_number());
        assert!(
            event
                .get("eta_seconds")
                .is_some_and(|eta| eta.is_null() || eta.is_number())
        );
    }
    let done = events.last().unwrap();
    assert_eq!(done["stage"], "done");
    assert_eq!(done["total"], 3);
    assert_eq!(done["completed"], 3);
    assert_eq!(done["errors"], 1);
    assert_eq!(done["oversized"], 1);

    // Silencing progress must not hide an extraction error.
    let out = index(dir)
        .args(["--skip-errors", "--progress", "never"])
        .output()?;
    assert!(out.status.success());
    let errors = String::from_utf8(out.stderr)?;
    assert!(
        errors.contains("bad.md") && errors.contains("large.md"),
        "{errors}"
    );
    assert!(!errors.contains("ETA"));
    Ok(())
}

#[test]
fn failed_refresh_has_no_success_event_or_partial_result() -> Result<()> {
    let temp = tempdir()?;
    let dir = temp.path();
    fs::write(dir.join("rag.toml"), "")?;
    fs::write(dir.join("a.md"), "original")?;
    assert!(index(dir).output()?.status.success());
    fs::write(dir.join("a.md"), "replacement")?;
    fs::write(dir.join("bad.md"), [0xff])?;
    let out = index(dir).args(["--json", "--progress", "json"]).output()?;
    assert!(!out.status.success() && out.stdout.is_empty(), "{out:?}");
    let stderr = String::from_utf8(out.stderr)?;
    assert!(!stderr.contains("bad.md"));
    let failure: Value = serde_json::from_str(stderr.lines().last().unwrap())?;
    assert_eq!(failure["event"], "index_error");
    assert!(failure["message"].as_str().unwrap().contains("UTF-8"));
    let events: Vec<Value> = stderr
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|e| e["event"] == "index_progress")
        .collect();
    assert!(events.iter().all(|e| e["stage"] != "done"));
    assert_eq!(events.last().unwrap()["stage"], "failed");
    let rag = rust_rag::Rag::open(dir.join("rag.toml"))?;
    assert_eq!(rag.search("original", None)?.len(), 1);
    assert!(rag.search("replacement", None)?.is_empty());
    Ok(())
}

#[test]
fn live_eta_within_one_file_precedes_a_failed_embedding_batch() -> Result<()> {
    use anyhow::{Context, ensure};
    use std::{
        io::{BufRead, BufReader},
        process::Stdio,
        sync::mpsc,
        thread,
        time::{Duration, Instant},
    };
    use tiny_http::{Response, Server};

    const WAIT: Duration = Duration::from_secs(5);
    let server = Server::http("127.0.0.1:0").unwrap();
    let host = server.server_addr().to_string();
    let temp = tempdir()?;
    let dir = temp.path();
    fs::write(dir.join("notes.md"), "PRIVATE_BATCH_01PRIVATE_BATCH_02")?;
    fs::write(
        dir.join("rag.toml"),
        format!(
            r#"
embedding_batch_size = 1
timeout_seconds = 8
[network]
proxy = "direct"
[chunking]
size = 16
overlap = 0
[retrieval]
mode = "vector"
[providers.vectors]
base_url = "http://{host}/PRIVATE_ENDPOINT"
api_key_env = "TEST_EMBED_KEY"
[embeddings]
provider = "vectors"
model = "PRIVATE_MODEL"
"#
        ),
    )?;
    let mut child = index(dir)
        .env("TEST_EMBED_KEY", "PRIVATE_TOKEN")
        .args(["--trace", "--json", "--progress", "json"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let stderr = BufReader::new(child.stderr.take().unwrap());
    let (tx, rx) = mpsc::channel();
    let reader = thread::spawn(move || -> Result<Vec<Value>> {
        let mut events = Vec::new();
        for line in stderr.lines() {
            let event: Value = serde_json::from_str(&line?)?;
            if event["event"] == "index_progress"
                && event["chunks"] == 1
                && event["eta_seconds"].as_u64().is_some_and(|eta| eta > 0)
            {
                let _ = tx.send(event.clone());
            }
            events.push(event);
        }
        Ok(events)
    });

    // Hold the second request open until we actually receive an ETA. This
    // distinguishes streaming progress from messages buffered until exit.
    let live = (|| -> Result<Value> {
        let first = server.recv_timeout(WAIT)?.context("missing first batch")?;
        ensure!(
            first
                .headers()
                .iter()
                .any(|h| h.field.equiv("Authorization")
                    && h.value.as_str() == "Bearer PRIVATE_TOKEN"),
            "missing test credential"
        );
        thread::sleep(Duration::from_millis(100));
        first.respond(Response::from_string(
            r#"{"data":[{"index":0,"embedding":[1,0]}]}"#,
        ))?;
        let second = server.recv_timeout(WAIT)?.context("missing second batch")?;
        let event = rx.recv_timeout(WAIT)?;
        second.respond(Response::from_string(
            r#"{"data":[],"detail":"PRIVATE_RESPONSE"}"#,
        ))?;
        let deadline = Instant::now() + WAIT;
        while child.try_wait()?.is_none() {
            ensure!(
                Instant::now() < deadline,
                "index did not exit after invalid response"
            );
            thread::sleep(Duration::from_millis(10));
        }
        Ok(event)
    })();
    if live.is_err() {
        let _ = child.kill();
    }
    let out = child.wait_with_output()?;
    let events = reader.join().unwrap()?;
    let live = live?;
    assert_eq!(live["total"], 1);
    assert_eq!(live["completed"], 0);
    assert_eq!(live["percent"], 50);
    assert_eq!(live["errors"], 0);
    assert!(!out.status.success() && out.stdout.is_empty());
    let failed = events
        .iter()
        .rev()
        .find(|e| e["event"] == "index_progress")
        .unwrap();
    assert_eq!(failed["stage"], "failed");
    assert_eq!(failed["errors"], 1);
    assert_eq!(failed["chunks"], 1);
    assert!(
        events
            .iter()
            .any(|e| e["event"] != "index_progress" && e["event"] != "index_error"),
        "missing trace records"
    );
    let logs = serde_json::to_string(&events)?;
    assert!(!logs.contains("PRIVATE_") && !logs.contains(&host));
    assert!(!logs.contains("notes.md"));
    assert!(
        events
            .iter()
            .any(|e| e["stage"] == "embedding" && e["chunks"] == 1)
    );

    // HTTP errors carry private route/model details in the local diagnostic.
    // The structured stream should preserve just the actionable status.
    let output = thread::scope(|scope| -> Result<_> {
        let request = scope.spawn(|| {
            index(dir)
                .env("TEST_EMBED_KEY", "PRIVATE_TOKEN")
                .args(["--trace", "--json", "--progress", "json"])
                .output()
        });
        let req = server.recv_timeout(WAIT)?.context("missing request")?;
        req.respond(Response::from_string("PRIVATE_RESPONSE").with_status_code(503))?;
        Ok(request.join().unwrap()?)
    })?;
    assert!(!output.status.success());
    let stream = String::from_utf8(output.stderr)?;
    assert!(stream.contains("HTTP 503"));
    assert!(
        !stream.contains("PRIVATE_") && !stream.contains(&host) && !stream.contains("notes.md")
    );
    Ok(())
}

#[test]
fn json_progress_dry_run_keeps_the_listing_on_stdout() -> Result<()> {
    let dir = tempdir()?;
    fs::write(dir.path().join("rag.toml"), "[files]\nmax_bytes=2")?;
    fs::write(dir.path().join("large.md"), "oversized")?;
    let out = index(dir.path())
        .args(["--dry-run", "--progress", "json", "--trace"])
        .output()?;
    assert!(out.status.success());
    assert!(String::from_utf8(out.stdout)?.contains("large.md"));
    let stream = String::from_utf8(out.stderr)?;
    assert!(!stream.contains("large.md"));
    for line in stream.lines() {
        let _: Value = serde_json::from_str(line)?;
    }
    assert!(!dir.path().join(".rust-rag").exists());
    Ok(())
}
