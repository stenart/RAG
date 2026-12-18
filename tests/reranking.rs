//! Drive both reranker protocols over loopback through the installed CLI interface.
use std::{
    fs,
    io::Write,
    process::{Command, Output, Stdio},
    thread,
};

use serde_json::{Value, json};
use tempfile::{TempDir, tempdir};
use tiny_http::{Method, Request, Response, Server};

struct Project {
    dir: TempDir,
    server: Server,
}

impl Project {
    fn new() -> Self {
        let project = Self {
            dir: tempdir().unwrap(),
            server: Server::http("127.0.0.1:0").unwrap(),
        };
        // Term frequency gives BM25 the opposite preference to the reranker.
        for (file, prefix) in [
            ("a.md", "beacon beacon beacon bronze"),
            ("b.md", "beacon beacon silver"),
            ("c.md", "beacon gold"),
        ] {
            let text = format!("{prefix} {}", "x".repeat(249 - prefix.len()));
            fs::write(project.dir.path().join(file), text).unwrap();
        }
        project.configure(32768, "enabled = true");
        let (stats, calls) = project.run(&["index"]);
        assert_eq!(stats["chunks"], 3);
        assert!(calls.is_empty());
        project
    }

    fn configure(&self, context_limit: usize, settings: &str) {
        let addr = self.server.server_addr();
        let config = format!(
            r#"
context_limit = {context_limit}
timeout_seconds = 5
[files]
extensions = ["md"]
[retrieval]
top_k = 1
[providers.rank]
base_url = "http://{addr}/v1"
api_key_env = "TEST_RANK_KEY"
[reranker]
provider = "rank"
model = "test-rank"
{settings}
"#
        );
        fs::write(self.dir.path().join("rag.toml"), config).unwrap();
    }

    fn invoke(&self, args: &[&str], malformed: Option<&Value>) -> (Output, Vec<Value>) {
        let mut child = Command::new(env!("CARGO_BIN_EXE_rust-rag"))
            .env("RUST_RAG_MERGE_CONFIG", "0")
            .env_remove("RUST_RAG_DB")
            .env_remove("RUST_RAG_CONFIG")
            .env_remove("RUST_RAG_TOKENIZER")
            .env("TEST_RANK_KEY", "rank-secret")
            .arg("--config")
            .arg(self.dir.path().join("rag.toml"))
            .arg("--json")
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        if args[0] == "context" {
            child.stdin.take().unwrap().write_all(b"beacon").unwrap();
        }
        thread::scope(|scope| {
            let mock = scope.spawn(|| {
                self.server
                    .incoming_requests()
                    .map(|req| respond(req, malformed))
                    .collect()
            });
            let output = child.wait_with_output();
            self.server.unblock();
            (output.unwrap(), mock.join().unwrap())
        })
    }

    fn run(&self, args: &[&str]) -> (Value, Vec<Value>) {
        let (output, calls) = self.invoke(args, None);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        (serde_json::from_slice(&output.stdout).unwrap(), calls)
    }
}

fn respond(mut req: Request, malformed: Option<&Value>) -> Value {
    assert_eq!(req.method(), &Method::Post);
    assert!(
        req.headers()
            .iter()
            .any(|h| h.field.equiv("Authorization") && h.value.as_str() == "Bearer rank-secret")
    );
    let body: Value = serde_json::from_reader(req.as_reader()).unwrap();
    assert_eq!(body["model"], "test-rank");
    assert!(!body.to_string().contains(".md"), "leaked a local path");
    assert!(body.get("max_tokens").is_none());
    assert!(body.get("max_completion_tokens").is_none());
    let payload: Value = match req.url() {
        "/v1/rerank" => body.clone(),
        "/v1/chat/completions" => {
            serde_json::from_str(body["messages"][1]["content"].as_str().unwrap()).unwrap()
        }
        path => panic!("unexpected endpoint {path}"),
    };
    assert_eq!(payload["query"], "beacon");
    let documents = payload["documents"].as_array().unwrap();
    if req.url() == "/v1/rerank" {
        assert_eq!(body["top_n"], documents.len());
    }
    let results: Vec<_> = documents
        .iter()
        .enumerate()
        .rev()
        .map(|(index, doc)| {
            let text = doc.as_str().unwrap();
            let score = if text.contains("gold") {
                0.875
            } else if text.contains("silver") {
                0.5
            } else {
                0.125
            };
            json!({"index":index, "relevance_score":score})
        })
        .collect();
    let mut response = malformed
        .cloned()
        .unwrap_or_else(|| json!({"results":results}));
    if req.url() == "/v1/chat/completions" {
        response =
            json!({"choices":[{"message":{"role":"assistant", "content": response.to_string()}}]});
    }
    req.respond(Response::from_string(response.to_string()))
        .unwrap();
    body
}

#[test]
fn reranking_changes_search_and_automatic_context_without_reindexing() {
    let p = Project::new();
    p.configure(32768, "enabled = false");
    let (baseline, calls) = p.run(&["search", "beacon"]);
    assert!(calls.is_empty());
    assert_eq!(baseline["hits"].as_array().unwrap().len(), 1);
    assert!(
        baseline["hits"][0]["text"]
            .as_str()
            .unwrap()
            .contains("bronze")
    );

    p.configure(
        32768,
        "enabled = true\ncandidates = 30\ntop_k = 2\n[injection]\ntop_k = 1",
    );
    let (result, calls) = p.run(&["search", "beacon"]);
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0]["documents"].as_array().unwrap().len(), 3);
    let hits = result["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 2);
    assert_eq!(hits[0]["id"], 1);
    assert_eq!(hits[0]["score"], 0.875);
    assert!(hits[0]["path"].as_str().unwrap().ends_with("c.md"));
    assert_eq!(hits[1]["id"], 2);
    assert_eq!(hits[1]["score"], 0.5);
    let (overridden, _) = p.run(&["search", "--top-k", "3", "beacon"]);
    assert_eq!(overridden["hits"].as_array().unwrap().len(), 3);
    let (auto, _) = p.run(&["context"]);
    assert_eq!(auto["chunks"], 1);
    let context = auto["context"].as_str().unwrap();
    assert!(context.contains("gold") && !context.contains("silver"));
}

#[test]
fn batches_merge_by_score_and_model_context_limit_takes_precedence() {
    let p = Project::new();
    p.configure(420, "enabled = true\ntop_k = 3\nmin_score = 0.3");
    let (result, calls) = p.run(&["search", "beacon"]);
    assert_eq!(calls.len(), 3);
    for request in calls {
        let docs = request["documents"].as_array().unwrap();
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0].as_str().unwrap().len(), 250);
    }
    let hits = result["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 2);
    assert!(hits[0]["path"].as_str().unwrap().ends_with("c.md"));
    assert!(hits[1]["path"].as_str().unwrap().ends_with("b.md"));

    p.configure(420, "enabled = true\napi = 'chat'\ncontext_limit = 32768");
    let (result, calls) = p.run(&["search", "beacon"]);
    assert_eq!(calls.len(), 1);
    assert!(calls[0]["messages"].is_array());
    assert_eq!(result["hits"].as_array().unwrap().len(), 1);
    assert_eq!(result["hits"][0]["score"], 0.875);
}

#[test]
fn limited_candidate_pool_and_excerpt_truncation_are_local_to_scoring() {
    let p = Project::new();
    p.configure(32768, "enabled = true\ncandidates = 2\ncontext_limit = 180");
    let (result, calls) = p.run(&["search", "beacon"]);
    assert_eq!(calls.len(), 2);
    for request in calls {
        let text = request["documents"][0].as_str().unwrap();
        assert!(text.starts_with("beacon") && text.len() < 250);
    }
    let winner = &result["hits"][0];
    assert!(winner["path"].as_str().unwrap().ends_with("b.md"));
    assert_eq!(winner["text"].as_str().unwrap().len(), 250);

    let (out, calls) = p.invoke(&["search", &"beacon ".repeat(100)], None);
    assert!(calls.is_empty());
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("context"));
}

#[test]
fn invalid_result_indices_are_rejected() {
    let p = Project::new();
    for bad_index in [0, 3] {
        let malformed = json!({"results":[
            {"index":0, "relevance_score":0.1},
            {"index":1, "relevance_score":0.2},
            {"index":bad_index, "relevance_score":0.9}
        ]});
        let (out, calls) = p.invoke(&["search", "beacon"], Some(&malformed));
        assert_eq!(calls.len(), 1);
        assert!(!out.status.success());
        let error = String::from_utf8_lossy(&out.stderr);
        assert!(error.contains("rerank"), "{error}");
        assert!(!error.contains("rank-secret"));
    }
}
