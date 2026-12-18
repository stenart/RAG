//! Exercise independent tokenizer choices across retrieval and reranking.
use std::{
    collections::HashSet,
    fs,
    process::{Command, Output},
    thread,
};

use serde_json::{Value, json};
use tempfile::tempdir;
use tiny_http::{Method, Response, Server};

const EMBED_LOCAL: &str = "tokenizer_source='local'\ntokenizer='words.json'\ncontext_limit=3";
const EMBED_REMOTE: &str =
    "tokenizer_source='remote'\ntokenize_field='prompt'\ntokenize_endpoint='/custom/path'";

fn search(
    mode: &str,
    embedding: &str,
    reranker: &str,
    mut respond: impl FnMut(&str, &Value) -> Value + Send,
) -> Output {
    let dir = tempdir().unwrap();
    let root = dir.path();
    fs::write(
        root.join("words.json"),
        include_bytes!("../examples/tokenizer.json"),
    )
    .unwrap();
    fs::write(root.join("a.md"), "beacon bronze").unwrap();
    fs::write(root.join("b.md"), "beacon gold").unwrap();
    let server = Server::http("127.0.0.1:0").unwrap();
    let addr = server.server_addr();
    let config = format!(
        r#"
timeout_seconds=5
[paths]
tokenizer="words.json"
[files]
extensions=["md"]
[retrieval]
mode="{mode}"
top_k=1
[providers.vectors]
base_url="http://{addr}/embed/v1"
api_key_env="TEST_VECTOR_KEY"
[embeddings]
provider="vectors"
model="vector"
{embedding}
[providers.rank]
base_url="http://{addr}/judge/v1"
api_key_env="TEST_JUDGE_KEY"
[reranker]
provider="rank"
enabled=true
model="judge"
{reranker}
"#
    );
    let path = root.join("rag.toml");
    fs::write(&path, config).unwrap();
    let cli = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_rust-rag"))
            .env("RUST_RAG_MERGE_CONFIG", "0")
            .env_remove("RUST_RAG_DB")
            .env_remove("RUST_RAG_CONFIG")
            .env_remove("RUST_RAG_TOKENIZER")
            .env("TEST_VECTOR_KEY", "vector-key")
            .env("TEST_JUDGE_KEY", "judge-key")
            .arg("--config")
            .arg(&path)
            .arg("--json")
            .args(args)
            .output()
    };

    thread::scope(|s| {
        let mock = s.spawn(|| {
            for mut req in server.incoming_requests() {
                let body: Value = serde_json::from_reader(req.as_reader()).unwrap();
                let model = if req.url().starts_with("/judge/") {
                    "judge"
                } else {
                    "vector"
                };
                assert_eq!(req.method(), &Method::Post);
                assert_eq!(body["model"], model);
                let key = format!("Bearer {model}-key");
                assert!(
                    req.headers()
                        .iter()
                        .any(|h| h.field.equiv("Authorization") && h.value.as_str() == key)
                );
                let reply = match req.url() {
                    "/embed/v1/embeddings" => {
                        assert_eq!(mode, "vector");
                        assert_eq!(body["input"].as_array().unwrap().len(), 1);
                        json!({"data":[{"index":0,"embedding":[1,0]}]})
                    }
                    route => respond(route, &body),
                };
                req.respond(Response::from_string(reply.to_string()))
                    .unwrap();
            }
        });
        let index = cli(&["index"]);
        let result = cli(&["search", "beacon"]);
        server.unblock();
        mock.join().unwrap();
        let index = index.unwrap();
        assert!(
            index.status.success(),
            "{}",
            String::from_utf8_lossy(&index.stderr)
        );
        result.unwrap()
    })
}

fn check_winner(output: Output) {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let found: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(found["hits"][0]["text"], "beacon gold");
}

fn scores(documents: &Value) -> Value {
    let rows: Vec<_> = documents
        .as_array()
        .unwrap()
        .iter()
        .enumerate()
        .map(|(index, doc)| {
            let score = if doc == "beacon gold" { 1 } else { 0 };
            json!({"index":index, "relevance_score":score})
        })
        .collect();
    json!({"results":rows})
}

#[test]
fn native_remote_counts_are_memoized_but_query_cost_repeats_per_document() {
    // Each pair costs 3 query + 5 document + 4 overhead. Two exceed 23.
    let mut counted = HashSet::new();
    let mut batches = 0;
    let config = "tokenizer_source='remote'\ncontext_limit=23";
    let out = search("vector", EMBED_LOCAL, config, |route, body| match route {
        "/judge/v1/tokenize" => {
            let text = body["text"].as_str().unwrap();
            assert!(counted.insert(text.to_owned()), "counted twice: {text}");
            match text {
                "beacon" => json!({"tokens":[8,1,7]}),
                "beacon bronze" => json!({"count":5}),
                "beacon gold" => json!({"token_count":5}),
                _ => panic!("unexpected text {text}"),
            }
        }
        "/judge/v1/rerank" => {
            batches += 1;
            let docs = &body["documents"];
            assert_eq!(docs.as_array().unwrap().len(), 1);
            assert!(counted.contains("beacon") && counted.contains(docs[0].as_str().unwrap()));
            scores(docs)
        }
        _ => panic!("unexpected route {route}"),
    });
    check_winner(out);
    assert_eq!((batches, counted.len()), (2, 3));
}

#[test]
fn native_scoring_only_sends_measured_prefixes_and_returns_the_full_hit() {
    let mut measured = HashSet::new();
    let mut sent = Vec::new();
    let config = "tokenizer_source='remote'\ncontext_limit=18";
    let out = search("lexical", EMBED_LOCAL, config, |route, body| match route {
        "/judge/v1/tokenize" => {
            let text = body["text"].as_str().unwrap();
            measured.insert(text.to_owned());
            json!({"count":text.len()})
        }
        "/judge/v1/rerank" => {
            let docs = body["documents"].as_array().unwrap();
            assert_eq!(docs.len(), 1);
            let text = docs[0].as_str().unwrap();
            assert!(measured.contains(body["query"].as_str().unwrap()) && measured.contains(text));
            sent.push(text.to_owned());
            let score = usize::from(text == "beacon g");
            json!({"results":[{"index":0, "relevance_score":score}]})
        }
        _ => panic!("unexpected route {route}"),
    });
    // Six query tokens plus four framing tokens leave eight for each excerpt.
    sent.sort();
    assert_eq!(sent, ["beacon b", "beacon g"]);
    check_winner(out);
}

#[test]
fn remote_embedding_custom_route_and_local_reranker_fallback() {
    let mut seen = Vec::new();
    let config = "tokenizer_source='local'\ncontext_limit=14";
    let out = search("vector", EMBED_REMOTE, config, |route, body| match route {
        "/custom/path" => {
            seen.push(body["prompt"].as_str().unwrap().to_owned());
            json!({"count":2})
        }
        "/judge/v1/rerank" => {
            // The local whitespace tokenizer fits two complete pairs in 14.
            assert_eq!(body["documents"].as_array().unwrap().len(), 2);
            scores(&body["documents"])
        }
        _ => panic!("unexpected route {route}"),
    });
    check_winner(out);
    seen.sort();
    assert_eq!(seen, ["beacon", "beacon bronze", "beacon gold"]);
}

#[test]
fn chat_reranker_counts_the_serialized_messages_before_each_call() {
    let mut checked = HashSet::new();
    let mut calls = 0;
    let mut embedded = 0;
    let config =
        "api='chat'\ntokenizer_source='remote'\ntokenize_field='content'\ncontext_limit=50";
    let out = search(
        "vector",
        "tokenizer_source='remote'",
        config,
        |route, body| {
            let messages: Value = match route {
                "/embed/v1/tokenize" => {
                    assert!(body["text"].is_string());
                    embedded += 1;
                    return json!({"count":2});
                }
                "/judge/v1/tokenize" => {
                    serde_json::from_str(body["content"].as_str().unwrap()).unwrap()
                }
                "/judge/v1/chat/completions" => body["messages"].clone(),
                _ => panic!("unexpected route {route}"),
            };
            let prompt: Value =
                serde_json::from_str(messages[1]["content"].as_str().unwrap()).unwrap();
            let docs = &prompt["documents"];
            let n = docs.as_array().unwrap().len();
            if route.ends_with("tokenize") {
                assert!(checked.insert(messages.to_string()));
                // The provider's smaller context window fits one document plus framing.
                return json!({"count":11+n,"max_model_len":20});
            }
            assert!(checked.contains(&messages.to_string()));
            assert_eq!(n, 1);
            calls += 1;
            json!({"choices":[{"message":{"content":scores(docs).to_string()}}]})
        },
    );
    check_winner(out);
    assert_eq!((calls, embedded), (2, 3));
}

#[test]
fn malformed_token_counts_never_fall_back_to_an_unchecked_model_call() {
    for api in ["rerank", "chat"] {
        let config = format!("api='{api}'\ntokenizer_source='remote'\ntokenize_field='input'");
        let mut calls = 0;
        let output = search("lexical", EMBED_LOCAL, &config, |route, body| {
            assert_eq!(route, "/judge/v1/tokenize");
            assert!(body["input"].is_string());
            calls += 1;
            if body["input"] == "beacon" {
                json!({"count":1})
            } else {
                json!({"tokens":"invalid"})
            }
        });
        assert!(!output.status.success());
        assert_eq!(calls, if api == "rerank" { 2 } else { 1 });
        assert!(!String::from_utf8_lossy(&output.stderr).contains("judge-key"));
    }
}

#[test]
fn missing_local_override_does_not_silently_use_the_shared_tokenizer() {
    let config = "tokenizer_source='local'\ntokenizer='missing.json'";
    let output = search("lexical", EMBED_LOCAL, config, |route, _| {
        panic!("unexpected model call {route}")
    });
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("missing.json"));
}
