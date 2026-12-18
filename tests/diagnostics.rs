use std::{
    fs,
    path::Path,
    process::{Command, Output},
    thread,
};

use serde_json::{Value, json};
use tempfile::tempdir;
use tiny_http::{Response, Server};

fn run(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_rust-rag"))
        .current_dir(dir)
        .env("RUST_RAG_MERGE_CONFIG", "0")
        .env_remove("RUST_RAG_DB")
        .env_remove("RUST_RAG_CONFIG")
        .env_remove("RUST_RAG_TOKENIZER")
        .env_remove("MISSING_DIAGNOSTIC_TEST_KEY")
        .env("DIAGNOSTIC_TEST_KEY", "do-not-print-token")
        .args(["--config", "rag.toml"])
        .args(args)
        .output()
        .unwrap()
}

fn report(output: Output, success: bool) -> Value {
    assert_eq!(output.status.success(), success, "{output:?}");
    for data in [&output.stdout, &output.stderr] {
        let data = String::from_utf8_lossy(data);
        for secret in ["do-not-print", "DIAGNOSTIC_TEST_KEY", "secret-corpus"] {
            assert!(!data.contains(secret), "unexpected disclosure in {data}");
        }
    }
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["ok"], success, "{report}");
    report
}

fn status<'a>(report: &'a Value, name: &str) -> &'a str {
    report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == name)
        .unwrap_or_else(|| panic!("missing check {name} in {report}"))["status"]
        .as_str()
        .unwrap()
}

#[test]
fn offline_checks_avoid_keyring_network_and_database_creation() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    fs::write(
        root.join("rag.toml"),
        r#"
[cache]
enabled = true
[retrieval]
mode = "hybrid"
[providers.vectors]
base_url = "https://do-not-print.invalid/v1"
api_key_keyring = "do-not-print-account"
[embeddings]
provider = "vectors"
model = "do-not-print-model"
tokenizer_source = "remote"
[providers.answer]
base_url = "https://do-not-print.invalid/v1"
api_key_env = "DIAGNOSTIC_TEST_KEY"
[chat]
provider = "answer"
model = "do-not-print-chat"
"#,
    )
    .unwrap();
    let data = report(run(root, &["doctor", "--json"]), true);
    assert_eq!(data["online"], false);
    assert_eq!(status(&data, "index"), "warn");
    assert_eq!(status(&data, "cache"), "pass");
    assert_eq!(status(&data, "embeddings.credential"), "skip");
    assert_eq!(status(&data, "embeddings.probe"), "skip");
    assert_eq!(status(&data, "chat.credential"), "pass");
    assert_eq!(status(&data, "chat.probe"), "skip");
    let plain = run(root, &["doctor"]);
    let plain = String::from_utf8(plain.stdout).unwrap();
    assert!(plain.contains("[WARN] index") && plain.contains("offline"));
    assert!(!plain.contains("do-not-print"));
    assert!(!root.join(".rust-rag").exists());
}

#[test]
fn all_independent_errors_are_reported_and_redacted() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    fs::write(
        root.join("rag.toml"),
        r#"
[paths]
roots = ["secret-corpus"]
database = "foreign.sqlite3"
tokenizer = "invalid.json"
[injection]
tokenizer = "missing.json"
[retrieval]
mode = "vector"
[embeddings]
provider = "openai"
tokenizer_source = "local"
tokenizer = "valid.json"
[providers.rank]
base_url = "http://do-not-print.invalid/v1"
api_key_keyring = "do-not-print-account"
[reranker]
provider = "rank"
enabled = true
model = "do-not-print-model"
[providers.answer]
base_url = "https://do-not-print.invalid/v1"
api_key_env = "MISSING_DIAGNOSTIC_TEST_KEY"
[chat]
provider = "answer"
model = "do-not-print-chat"
"#,
    )
    .unwrap();
    fs::write(root.join("invalid.json"), "do-not-print-invalid").unwrap();
    fs::write(
        root.join("valid.json"),
        include_bytes!("../examples/tokenizer.json"),
    )
    .unwrap();
    fs::write(root.join("foreign.sqlite3"), "do-not-print-content").unwrap();
    let data = report(run(root, &["doctor", "--json"]), false);
    for name in [
        "paths.roots[0]",
        "index",
        "paths.tokenizer",
        "injection.tokenizer",
        "embeddings.endpoint",
        "reranker.endpoint",
        "chat.credential",
    ] {
        assert_eq!(status(&data, name), "error", "{name}");
    }
    assert_eq!(status(&data, "embeddings.tokenizer"), "pass");
    assert_eq!(
        fs::read_to_string(root.join("foreign.sqlite3")).unwrap(),
        "do-not-print-content"
    );
    fs::write(
        root.join("rag.toml"),
        "context_limit='do-not-print-config-error'",
    )
    .unwrap();
    report(run(root, &["doctor", "--json"]), false);
}

#[test]
fn detects_stale_index_settings_without_refreshing() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("rag.toml"), "").unwrap();
    fs::write(root.join("a.md"), "secret-corpus").unwrap();
    assert!(run(root, &["index"]).status.success());
    let data = report(run(root, &["doctor", "--json"]), true);
    assert_eq!(status(&data, "index.settings"), "pass");
    fs::write(root.join("rag.toml"), "[chunking]\nsize=256").unwrap();
    let data = report(run(root, &["doctor", "--json"]), false);
    assert_eq!(status(&data, "index.settings"), "error");
    fs::write(root.join("rag.toml"), "").unwrap();
    report(run(root, &["doctor", "--json"]), true);
}

#[test]
fn online_probes_use_live_budgeted_transport_and_synthetic_text_only() {
    for api in ["rerank", "chat"] {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let server = Server::http("127.0.0.1:0").unwrap();
        let host = server.server_addr();
        fs::write(root.join("a.md"), "secret-corpus").unwrap();
        fs::write(
            root.join("rag.toml"),
            format!(
                r#"
timeout_seconds=3
[network]
proxy="direct"
[cache]
enabled=true
[retrieval]
mode="vector"
[providers.vectors]
base_url="http://{host}/embed/v1"
api_key_env="DIAGNOSTIC_TEST_KEY"
[embeddings]
provider="vectors"
model="do-not-print-model"
tokenizer_source="remote"
[providers.rank]
base_url="http://{host}/rank/v1"
[reranker]
provider="rank"
enabled=true
api="{api}"
model="do-not-print-reranker"
tokenizer_source="remote"
[providers.answer]
base_url="http://{host}/v1"
[chat]
provider="answer"
model="do-not-print-chat"
"#
            ),
        )
        .unwrap();
        let mut routes = vec![];
        let output = thread::scope(|s| {
            let handler = s.spawn(|| {
                for mut req in server.incoming_requests() {
                    let body: Value = serde_json::from_reader(req.as_reader()).unwrap();
                    assert!(!body.to_string().contains("secret-corpus"));
                    let score = json!({"results":[{"index":0,"relevance_score":1.0}]});
                    let reply = match req.url() {
                        "/embed/v1/tokenize" | "/rank/v1/tokenize" => json!({"count":2}),
                        "/embed/v1/embeddings" => json!({"data":[{"index":0,"embedding":[0.,1.]}]}),
                        "/rank/v1/rerank" => score,
                        "/rank/v1/chat/completions" => {
                            json!({"choices":[{"message":{"content":score.to_string()}}]})
                        }
                        "/v1/chat/completions" => {
                            json!({"choices":[{"message":{"content":"do-not-print-answer"}}]})
                        }
                        route => panic!("unexpected route {route}"),
                    };
                    routes.push(req.url().to_owned());
                    req.respond(Response::from_string(reply.to_string()))
                        .unwrap();
                }
            });
            let output = run(root, &["doctor", "--online", "--json"]);
            server.unblock();
            handler.join().unwrap();
            output
        });
        let data = report(output, true);
        assert_eq!(data["online"], true);
        for name in [
            "embeddings.probe",
            "embeddings.dimension",
            "reranker.probe",
            "chat.probe",
        ] {
            assert_eq!(status(&data, name), "pass");
        }
        assert_eq!(routes[0], "/embed/v1/tokenize");
        assert_eq!(routes[1], "/embed/v1/embeddings");
        assert_eq!(routes[2], "/rank/v1/tokenize");
        let rerank = if api == "chat" {
            "/rank/v1/chat/completions"
        } else {
            "/rank/v1/rerank"
        };
        assert_eq!(routes[routes.len() - 2], rerank);
        assert_eq!(routes.last().unwrap(), "/v1/chat/completions");
        assert!(!root.join(".rust-rag").exists());
    }
}

#[test]
fn tokenizer_limits_and_validation_errors_block_the_online_embedding_probe() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let server = Server::http("127.0.0.1:0").unwrap();
    let host = server.server_addr();
    fs::write(
        root.join("rag.toml"),
        format!(
            r#"
timeout_seconds=3
[network]
proxy="direct"
[retrieval]
mode="vector"
[providers.vectors]
base_url="http://{host}/v1"
[embeddings]
provider="vectors"
model="do-not-print-model"
tokenizer_source="remote"
"#
        ),
    )
    .unwrap();
    for (code, body) in [
        (200, r#"{"count":3,"max_model_len":2}"#),
        (422, r#"{"detail":"do-not-print-error-body"}"#),
    ] {
        let output = thread::scope(|scope| {
            let child = scope.spawn(|| run(root, &["doctor", "--online", "--json"]));
            let req = server
                .recv_timeout(std::time::Duration::from_secs(8))
                .unwrap()
                .unwrap();
            assert_eq!(req.url(), "/v1/tokenize");
            req.respond(Response::from_string(body).with_status_code(code))
                .unwrap();
            child.join().unwrap()
        });
        let data = report(output, false);
        assert_eq!(status(&data, "embeddings.probe"), "error");
        if code == 422 {
            let report = data.to_string();
            assert!(
                report.contains("HTTP 422")
                    && report.contains("vLLM")
                    && report.contains("tokenize_field")
            );
        }
        assert!(server.try_recv().unwrap().is_none());
    }
}

#[test]
fn live_probe_bypasses_cached_embeddings_and_catches_replaced_models() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let server = Server::http("127.0.0.1:0").unwrap();
    let host = server.server_addr();
    // Deliberately prime the cache with the same text used for diagnosis.
    fs::write(root.join("a.md"), "The sky is blue.").unwrap();
    fs::write(
        root.join("rag.toml"),
        format!(
            r#"
timeout_seconds=3
[network]
proxy="direct"
[cache]
enabled=true
[retrieval]
mode="vector"
[providers.vectors]
base_url="http://{host}/v1"
[embeddings]
provider="vectors"
model="do-not-print-model"
"#
        ),
    )
    .unwrap();
    let mut calls = 0;
    let (index, output) = thread::scope(|s| {
        let handler = s.spawn(|| {
            for req in server.incoming_requests() {
                assert_eq!(req.url(), "/v1/embeddings");
                calls += 1;
                let vector = if calls == 1 { vec![1., 0.] } else { vec![1.] };
                let reply = json!({"data":[{"index":0,"embedding":vector}]});
                req.respond(Response::from_string(reply.to_string()))
                    .unwrap();
            }
        });
        let index = run(root, &["index"]);
        let output = run(root, &["doctor", "--online", "--json"]);
        server.unblock();
        handler.join().unwrap();
        (index, output)
    });
    assert!(index.status.success(), "{index:?}");
    assert_eq!(calls, 2);
    let data = report(output, false);
    assert_eq!(status(&data, "embeddings.dimension"), "error");
}
