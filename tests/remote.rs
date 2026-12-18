//! Exercise the real CLI and HTTP client without sending any data off-machine.
use serde_json::{Value, json};
use std::{
    fs,
    io::Write,
    process::{Command, Stdio},
    thread,
};
use tempfile::{TempDir, tempdir};
use tiny_http::{Method, Response, Server};

const QUESTION: &str = "Which world is the morning star?";
const ANSWER: &str = "Venus [1].";

struct Project {
    dir: TempDir,
    server: Server,
}

impl Project {
    fn new(mode: &str) -> Self {
        let dir = tempdir().unwrap();
        let server = Server::http("127.0.0.1:0").unwrap();
        let addr = server.server_addr();
        fs::create_dir(dir.path().join("docs")).unwrap();
        let config = format!(
            r#"
[paths]
roots = ["docs"]
database = "data/index.sqlite3"
[chunking]
size = 64
overlap = 0
[retrieval]
mode = "{mode}"
top_k = 2
[providers.vectors]
base_url = "http://{addr}/embed/v1/"
api_key_env = "TEST_EMBED_KEY"
[embeddings]
provider = "vectors"
model = "test-embed"
[providers.answer]
base_url = "http://{addr}/answer/v1"
api_key_env = "TEST_CHAT_KEY"
[chat]
provider = "answer"
model = "test-chat"
"#
        );
        fs::write(dir.path().join("rag.toml"), config).unwrap();
        Self { dir, server }
    }

    fn write(&self, name: &str, text: &str) {
        fs::write(self.dir.path().join("docs").join(name), text).unwrap();
    }

    fn serve(&self) -> Vec<Value> {
        let mut requests = Vec::new();
        for mut req in self.server.incoming_requests() {
            assert_eq!(req.method(), &Method::Post);
            let body: Value = serde_json::from_reader(req.as_reader()).unwrap();
            let (key, status, response) = match req.url() {
                "/embed/v1/embeddings" => {
                    assert_eq!(body["model"], "test-embed");
                    let (status, data) = embeddings(&body["input"]);
                    ("Bearer embed-secret", status, data)
                }
                "/answer/v1/chat/completions" => {
                    assert_eq!(body["model"], "test-chat");
                    let data =
                        json!({"choices":[{"message":{"role":"assistant","content":ANSWER}}]});
                    ("Bearer chat-secret", 200, data)
                }
                path => panic!("unexpected endpoint {path}"),
            };
            assert!(
                req.headers()
                    .iter()
                    .any(|h| { h.field.equiv("Authorization") && h.value.as_str() == key })
            );
            requests.push(body);
            req.respond(
                Response::from_string(response.to_string())
                    .with_status_code(status)
                    .with_header(
                        "Content-Type: application/json"
                            .parse::<tiny_http::Header>()
                            .unwrap(),
                    ),
            )
            .unwrap();
        }
        requests
    }

    fn run(&self, args: &[&str]) -> Result<(Value, Vec<Value>), String> {
        self.run_with_input(args, "")
    }

    fn run_with_input(&self, args: &[&str], input: &str) -> Result<(Value, Vec<Value>), String> {
        thread::scope(|scope| {
            let mock = scope.spawn(|| self.serve());
            let mut child = Command::new(env!("CARGO_BIN_EXE_rust-rag"))
                .env("RUST_RAG_MERGE_CONFIG", "0")
                .env_remove("RUST_RAG_DB")
                .env_remove("RUST_RAG_TOKENIZER")
                .env("TEST_EMBED_KEY", "embed-secret")
                .env("TEST_CHAT_KEY", "chat-secret")
                .arg("--config")
                .arg(self.dir.path().join("rag.toml"))
                .arg("--json")
                .args(args)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            child
                .stdin
                .take()
                .unwrap()
                .write_all(input.as_bytes())
                .unwrap();
            let output = child.wait_with_output();
            self.server.unblock();
            let requests = mock.join().unwrap();
            let output = output.unwrap();
            if !output.status.success() {
                return Err(String::from_utf8_lossy(&output.stderr).into_owned());
            }
            Ok((serde_json::from_slice(&output.stdout).unwrap(), requests))
        })
    }
}

fn embeddings(input: &Value) -> (u16, Value) {
    let inputs = input.as_array().unwrap();
    let mut data = Vec::new();
    for (index, text) in inputs.iter().enumerate() {
        let text = text.as_str().unwrap();
        if text.contains("denied") {
            return (401, json!({"error":{"message":"invalid key embed-secret"}}));
        }
        let embedding = if text.contains("wrong dimension") {
            vec![1.0]
        } else if text.contains("Mars is red.") {
            vec![100.0, 100.0] // Larger dot product, lower cosine similarity.
        } else {
            vec![0.0, 1.0]
        };
        data.push(json!({"index":index, "embedding":embedding}));
    }
    data.reverse(); // The response's index field determines the matching chunk.
    (200, json!({"data":data}))
}

#[test]
fn reordered_batch_cosine_ranking_and_grounded_chat() {
    let p = Project::new("vector");
    p.write(
        "worlds.md",
        &format!("{:<63}\nVenus has clouds.", "Mars is red."),
    );
    let (stats, requests) = p.run(&["index"]).unwrap();
    assert_eq!(stats["chunks"], 2);
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0]["input"].as_array().unwrap().len(), 2);

    let (stats, requests) = p.run(&["index"]).unwrap();
    assert_eq!(stats["unchanged"], 1);
    assert!(requests.is_empty(), "re-embedded unchanged file");

    let (results, _) = p.run(&["search", "--", QUESTION]).unwrap();
    let hits = results["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 2);
    assert_eq!(hits[0]["text"], "Venus has clouds.");
    assert_eq!(hits[0]["start_line"], 2);
    assert!(hits[0]["score"].as_f64().unwrap() > hits[1]["score"].as_f64().unwrap());

    let (result, calls) = p.run(&["ask", "--top-k", "1", "--", QUESTION]).unwrap();
    assert_eq!(result["answer"], ANSWER);
    assert_eq!(result["sources"].as_array().unwrap().len(), 1);
    assert_eq!(result["sources"][0]["text"], hits[0]["text"]);
    assert_eq!(result["sources"][0]["id"], 1);
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0]["input"], json!([QUESTION]));
    let prompt = calls[1]["messages"].to_string();
    assert!(prompt.contains(QUESTION));
    assert!(prompt.contains("Venus has clouds."));
    assert!(!prompt.contains("Mars is red."));
    assert!(!prompt.contains("worlds.md"), "leaked a local path to chat");
}

#[test]
fn automatic_context_embeds_only_the_question_and_never_calls_chat() {
    let p = Project::new("vector");
    p.write(
        "worlds.md",
        &format!("{:<63}\nVenus has clouds.", "Mars is red."),
    );
    p.run(&["index"]).unwrap();
    let path = p.dir.path().join("rag.toml");
    let config = fs::read_to_string(&path).unwrap();
    fs::write(&path, format!("{config}\n[injection]\nmin_score = 0.9\n")).unwrap();
    let (result, calls) = p.run_with_input(&["context"], QUESTION).unwrap();
    assert_eq!(calls, [json!({"model": "test-embed", "input": [QUESTION]})]);
    let text = result["context"].as_str().unwrap();
    assert!(text.contains("Venus has clouds.") && !text.contains("Mars is red."));
    assert_eq!(result["chunks"], 1);
    fs::write(path, format!("{config}\n[injection]\nenabled = false\n")).unwrap();
    let (result, calls) = p.run_with_input(&["context"], QUESTION).unwrap();
    assert!(calls.is_empty());
    assert_eq!(result["context"], "");
}

#[test]
fn failed_refresh_preserves_the_previous_index() {
    let p = Project::new("hybrid");
    p.write("a.md", "Mars is red.");
    p.write("b.md", "Venus has clouds.");
    p.run(&["index"]).unwrap();

    // The query vector points at Venus, but only Mars matches the keyword.
    let (found, _) = p.run(&["search", "--", "Mars"]).unwrap();
    assert_eq!(found["hits"][0]["text"], "Mars is red.");

    p.write("a.md", "Replacement");
    for (failure, expected) in [("wrong dimension", "dimension"), ("denied", "401")] {
        p.write("b.md", failure);
        let err = p.run(&["index"]).unwrap_err();
        assert!(err.contains(expected), "{err}");
        assert!(!err.contains("embed-secret"));
        let (found, _) = p.run(&["search", "--", "Venus"]).unwrap();
        let hits = found["hits"].as_array().unwrap();
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0]["text"], "Venus has clouds.");
        assert_eq!(hits[1]["text"], "Mars is red.");
    }
}
