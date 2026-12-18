//! Observe both sides of chat accounting across the actual CLI and transport.
use std::{
    collections::HashSet,
    fs,
    process::{Command, Output},
    thread,
};

use serde_json::{Value, json};
use tempfile::tempdir;
use tiny_http::{Response, Server};

const NOTE: &str = "Beacon launches Tuesday.";
const KEY: &str = "PRIVATE_CREDENTIAL";

fn request(
    native: bool,
    settings: &str,
    text: &str,
    runs: usize,
    mut respond: impl FnMut(&str, &Value) -> Value + Send,
) -> Vec<Output> {
    let dir = tempdir().unwrap();
    let server = Server::http("127.0.0.1:0").unwrap();
    let addr = server.server_addr();
    let kind = if native {
        "anthropic"
    } else {
        "openai-compatible"
    };
    fs::write(dir.path().join("note.md"), text).unwrap();
    fs::write(
        dir.path().join("words.json"),
        include_bytes!("../examples/tokenizer.json"),
    )
    .unwrap();
    fs::write(
        dir.path().join("rag.toml"),
        format!(
            r#"
timeout_seconds = 4
[network]
proxy = "direct"
[files]
extensions = ["md"]
[providers.mock]
type = "{kind}"
base_url = "http://{addr}/gateway/v1"
api_key_env = "TEST_CHAT_KEY"
tokenizer_source = "remote"
[chat]
provider = "mock"
model = "reader"
{settings}
"#
        ),
    )
    .unwrap();
    let cli = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_rust-rag"))
            .current_dir(dir.path())
            .env("RUST_RAG_MERGE_CONFIG", "0")
            .env_remove("RUST_RAG_CONFIG")
            .env_remove("RUST_RAG_DB")
            .env_remove("RUST_RAG_TOKENIZER")
            .env("TEST_CHAT_KEY", KEY)
            .args(["--config", "rag.toml", "--json"])
            .args(args)
            .output()
            .unwrap()
    };
    let index = cli(&["index"]);
    assert!(index.status.success(), "{index:?}");
    thread::scope(|scope| {
        let mock = scope.spawn(|| {
            for mut req in server.incoming_requests() {
                let body: Value = serde_json::from_reader(req.as_reader()).unwrap();
                assert!(!body.to_string().contains(KEY));
                let header = |name| {
                    req.headers()
                        .iter()
                        .find(|h| h.field.equiv(name))
                        .map(|h| h.value.as_str())
                };
                if native {
                    assert_eq!(header("x-api-key"), Some(KEY));
                    assert_eq!(header("anthropic-version"), Some("2023-06-01"));
                    assert!(header("Authorization").is_none());
                } else {
                    assert_eq!(header("Authorization"), Some("Bearer PRIVATE_CREDENTIAL"));
                    assert!(header("x-api-key").is_none());
                }
                let reply = respond(req.url(), &body);
                req.respond(Response::from_string(reply.to_string()))
                    .unwrap();
            }
        });
        let result = (0..runs).map(|_| cli(&["ask", "Beacon"])).collect();
        server.unblock();
        mock.join().unwrap();
        result
    })
}

fn success(out: &Output) -> Value {
    assert!(out.status.success(), "{out:?}");
    serde_json::from_slice(&out.stdout).unwrap()
}

fn failed(out: &Output) {
    assert!(!out.status.success() && out.stdout.is_empty(), "{out:?}");
    assert!(!String::from_utf8_lossy(&out.stderr).contains("PRIVATE_"));
}

#[test]
fn claude_counts_the_exact_ranking_draft_and_review_inputs() {
    let settings = r#"
[ask]
verify = true
[reranker]
enabled = true
provider = "mock"
model = "judge"
api = "chat"
"#;
    let mut counted = HashSet::new();
    let mut sent = Vec::new();
    let out = request(true, settings, NOTE, 1, |path, body| {
        assert!(body["system"].is_string());
        assert_eq!(body["messages"].as_array().unwrap().len(), 1);
        assert_eq!(body["messages"][0]["role"], "user");
        let text = body["messages"][0]["content"].as_str().unwrap();
        let count = text.len();
        if path == "/gateway/v1/messages/count_tokens" {
            assert!(body.get("max_tokens").is_none());
            assert!(counted.insert(body.to_string()));
            return json!({"input_tokens": count, "max_model_len": 2048});
        }
        assert_eq!(path, "/gateway/v1/messages");
        assert_eq!(body["max_tokens"], 2048 - count);
        let mut input = body.clone();
        input.as_object_mut().unwrap().remove("max_tokens");
        assert!(counted.contains(&input.to_string()));
        assert!(text.contains(NOTE));
        let content = if body["model"] == "judge" {
            sent.push("rank");
            json!({"results":[{"index":0,"relevance_score":1}]}).to_string()
        } else if text.contains("Draft:") {
            assert!(text.contains("Monday."));
            sent.push("verify");
            json!({"verdict":"corrected","answer":"Tuesday.","evidence":[{"id":1,"quote": NOTE}]})
                .to_string()
        } else {
            sent.push("draft");
            "Monday.".into()
        };
        json!({"stop_reason":"end_turn","content":[
            {"type":"thinking","thinking":"PRIVATE_REASONING"},
            {"type":"text","text":content}
        ]})
    });
    let answer = success(&out[0]);
    assert_eq!(sent, ["rank", "draft", "verify"]);
    assert_eq!(answer["answer"], "Tuesday.");
    assert_eq!(answer["verification"], "corrected");
}

#[test]
fn local_claude_override_uses_the_native_prompt_without_calling_a_tokenizer() {
    let settings = "tokenizer_source='local'\ntokenizer='words.json'\ncontext_limit=512";
    let out = request(true, settings, NOTE, 1, |path, body| {
        assert_eq!(path, "/gateway/v1/messages");
        let input = json!({"system":body["system"],"messages":body["messages"]});
        let tokens = input.to_string().split_whitespace().count() + 8;
        assert_eq!(body["max_tokens"], 512 - tokens);
        json!({"stop_reason":"end_turn","content":[
            {"type":"text","text":"Tues"},
            {"type":"text","text":"day."}
        ]})
    });
    assert_eq!(success(&out[0])["answer"], "Tuesday.");
}

#[test]
fn vllm_replans_against_late_window_reductions_and_reuses_cached_counts() {
    let settings = r#"
tokenize_endpoint = "/tokenize"
tokenize_field = "messages"
[cache]
enabled = true
"#;
    let text = format!("{NOTE} {}end.", "more text ".repeat(80));
    let mut counted = HashSet::new();
    let mut sent = Vec::new();
    let out = request(false, settings, &text, 2, |path, body| {
        let messages = &body["messages"];
        assert_eq!(messages[0]["role"], "system");
        let content = messages[1]["content"].as_str().unwrap();
        let count = content.len();
        if path == "/tokenize" {
            assert!(sent.is_empty(), "expected persisted tokenizer cache hits");
            assert!(counted.insert(messages.to_string()));
            // The smaller window is discovered only after trying all the evidence.
            return if content.contains(&text) {
                json!({"count": count, "max_model_len": 180})
            } else {
                json!({"count": count})
            };
        }
        assert_eq!(path, "/gateway/v1/chat/completions");
        assert!(body.get("max_tokens").is_none());
        assert!(count <= 180 && content.contains("Tuesday"));
        assert!(counted.contains(&messages.to_string()));
        sent.push(messages.clone());
        json!({"choices":[{"message":{"content":"Tuesday."}}]})
    });
    for result in out {
        assert_eq!(success(&result)["answer"], "Tuesday.");
    }
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0], sent[1]);
}

#[test]
fn serialized_chat_counts_include_framing_and_recheck_the_real_review() {
    let mut sent = 0;
    let mut measured = HashSet::new();
    let settings = "tokenize_field='prompt'\n[ask]\nverify=true";
    let out = request(false, settings, NOTE, 1, |path, body| {
        if path == "/gateway/v1/tokenize" {
            let input = body["prompt"].as_str().unwrap();
            let count = if input.contains("PRIVATE_DRAFT") {
                73
            } else {
                10
            };
            measured.insert(input.to_owned());
            return json!({"count": count, "max_model_len": 80});
        }
        assert_eq!(path, "/gateway/v1/chat/completions");
        assert!(measured.contains(&body["messages"].to_string()));
        sent += 1;
        json!({"choices":[{"message":{"content":"PRIVATE_DRAFT"}}]})
    });
    failed(&out[0]);
    assert_eq!(sent, 1);
    assert!(measured.iter().any(|m| m.contains("PRIVATE_DRAFT")));
    assert!(String::from_utf8_lossy(&out[0].stderr).contains("context limit"));
}

#[test]
fn claude_never_generates_without_valid_counts_and_room_for_output() {
    for reply in [
        json!({"count": 10}),
        json!({"input_tokens": "PRIVATE_MALFORMED"}),
        json!({"input_tokens": 10, "truncated": true}),
        json!({"input_tokens": 80, "max_model_len": 80}),
    ] {
        let out = request(true, "tokenize_endpoint='/count'", NOTE, 1, |path, _| {
            assert_eq!(path, "/count");
            reply.clone()
        });
        failed(&out[0]);
    }
}

#[test]
fn claude_rejects_partial_or_refused_answers_without_exposing_text() {
    for reason in ["refusal", "max_tokens", "tool_use"] {
        let out = request(true, "", NOTE, 1, |path, _| match path {
            "/gateway/v1/messages/count_tokens" => json!({"input_tokens": 100}),
            "/gateway/v1/messages" => json!({
                "stop_reason":reason,
                "content":[{"type":"text","text":"PRIVATE_PARTIAL"}]
            }),
            _ => panic!("unexpected route {path}"),
        });
        failed(&out[0]);
        assert!(String::from_utf8_lossy(&out[0].stderr).contains("stopped early"));
    }
}
