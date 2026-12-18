//! A rebuild may stop before the embedding client has invalidated its cache.
use std::{fs, process::Command, thread, time::Duration};

use anyhow::Result;
use serde_json::{Value, json};
use tempfile::tempdir;
use tiny_http::{Response, Server};

#[test]
fn resumed_rebuild_discards_old_document_and_query_vectors_after_early_failure() -> Result<()> {
    let dir = tempdir()?;
    let docs = dir.path().join("docs");
    fs::create_dir(&docs)?;
    fs::write(docs.join("z.md"), "cached document")?;
    let server = Server::http("127.0.0.1:0").unwrap();
    fs::write(
        dir.path().join("rag.toml"),
        format!(
            r#"
timeout_seconds = 5
[paths]
roots = ["docs"]
[cache]
enabled = true
[network]
proxy = "direct"
[retrieval]
mode = "vector"
[providers.vectors]
base_url = "http://{}/v1"
[embeddings]
provider = "vectors"
model = "unchanged-id"
"#,
            server.server_addr()
        ),
    )?;

    // Each CLI invocation uses a fresh process. Keep the model identity and
    // dimension fixed while replacing the provider's embeddings.
    let run = |args: &[&str], vector: [i32; 2], inputs: &[&str]| -> Result<Value> {
        thread::scope(|scope| {
            let client = scope.spawn(|| {
                Command::new(env!("CARGO_BIN_EXE_rust-rag"))
                    .current_dir(dir.path())
                    .env("RUST_RAG_MERGE_CONFIG", "0")
                    .env_remove("RUST_RAG_DB")
                    .env_remove("RUST_RAG_TOKENIZER")
                    .args(["--config", "rag.toml", "--json"])
                    .args(args)
                    .output()
            });
            let mut observed = vec![];
            while !client.is_finished() {
                let Some(mut req) = server.recv_timeout(Duration::from_millis(20))? else {
                    continue;
                };
                assert_eq!(req.url(), "/v1/embeddings");
                let request: Value = serde_json::from_reader(req.as_reader())?;
                assert_eq!(request["model"], "unchanged-id");
                observed.push(request["input"].clone());
                let response = json!({"data":[{"index":0, "embedding":vector}]});
                req.respond(Response::from_string(response.to_string()))?;
            }
            let out = client.join().unwrap()?;
            let stderr = String::from_utf8_lossy(&out.stderr);
            let expected: Vec<_> = inputs.iter().map(|text| json!([text])).collect();
            assert_eq!(observed, expected, "{args:?}: {stderr}");
            if args.contains(&"--rebuild") {
                assert!(!out.status.success());
                assert!(
                    stderr.contains("a.docx") && stderr.contains("--resume"),
                    "{stderr}"
                );
                return Ok(Value::Null);
            }
            assert!(out.status.success(), "{args:?}: {stderr}");
            Ok(serde_json::from_slice(&out.stdout)?)
        })
    };

    let old = [1, 0];
    let new = [0, 1];
    let query = ["search", "cached query"];
    run(&["index"], old, &["cached document"])?;
    run(&query, old, &["cached query"])?;
    run(&query, old, &[])?;
    assert_eq!(run(&["cache", "stats"], old, &[])?["embeddings"], 2);

    // Ordered discovery encounters the broken file before the cached text.
    let broken = docs.join("a.docx");
    fs::write(&broken, b"broken")?;
    run(&["index", "--rebuild"], new, &[])?;
    let status = run(&["status"], new, &[])?;
    assert_eq!(status["checkpoint"]["rebuild"], true);
    assert_eq!(status["checkpoint"]["batches"], 0);
    fs::remove_file(broken)?;

    let resumed = run(&["index", "--resume"], new, &["cached document"])?;
    assert_eq!(resumed["resumed"], true);
    assert_eq!(resumed["updated"], 1);
    let search = run(&query, new, &["cached query"])?;
    assert_eq!(search["hits"][0]["score"], 1.0);
    run(&query, new, &[])?;
    Ok(())
}
