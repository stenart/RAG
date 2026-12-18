//! Check the input windows against the actual requests seen by an HTTP server.
use std::{
    fmt::Debug,
    fs, panic,
    process::{Command, Output},
    thread,
};

use anyhow::Result;
use rust_rag::Rag;
use serde_json::{Value, json};
use tempfile::{TempDir, tempdir};
use tiny_http::{Method, Request, Response, Server};

struct Project {
    dir: TempDir,
    server: Server,
}

fn assert_rejected<T: Debug>((result, calls): (Result<T>, Vec<Value>)) {
    assert!(calls.is_empty(), "sent oversized input to the server");
    let message = format!("{:#}", result.unwrap_err());
    assert!(message.contains("context limit"), "{message}");
}

fn tokenize(req: &Request, body: &Value) -> (u16, Value) {
    assert!(
        req.headers()
            .iter()
            .any(|header| header.field.equiv("Authorization")
                && header.value.as_str() == "Bearer model-secret")
    );
    let field = if req.url() == "/v1/tokenize" {
        "text"
    } else {
        "prompt"
    };
    match body[field].as_str().unwrap() {
        "東1" => (200, json!({"tokens": [17, 91]})),
        "東2" => (200, json!({"count": 3})),
        "東3" => (200, json!({"token_count": 4})),
        "x" => (200, json!({"count": 8, "max_model_len": 1024})),
        "y" => (200, json!({"count": 6, "max_model_len": 5})),
        "bad" => (200, json!({"count": "invalid"})),
        "err" => (503, json!({"error":"model-secret"})),
        unexpected => panic!("unexpected text {unexpected}"),
    }
}

impl Project {
    fn new() -> Result<Self> {
        let dir = tempdir()?;
        fs::create_dir(dir.path().join("docs"))?;
        fs::write(
            dir.path().join("words.json"),
            include_bytes!("../examples/tokenizer.json"),
        )?;
        Ok(Self {
            dir,
            server: Server::http("127.0.0.1:0").unwrap(),
        })
    }

    fn write(&self, name: &str, text: &str) -> Result<()> {
        Ok(fs::write(self.dir.path().join("docs").join(name), text)?)
    }

    fn cli(&self, args: &[&str]) -> (Output, Vec<Value>) {
        self.record(|| {
            Command::new(env!("CARGO_BIN_EXE_rust-rag"))
                .current_dir(self.dir.path())
                .env("RUST_RAG_CONFIG", "rag.toml")
                .env_remove("RUST_RAG_TOKENIZER")
                .env("RUST_RAG_MERGE_CONFIG", "0")
                .env_remove("RUST_RAG_DB")
                .env("TEST_EMBED_KEY", "model-secret")
                .arg("--json")
                .args(args)
                .output()
                .unwrap()
        })
    }

    fn open(&self, model: &str, settings: &str, overrides: &str) -> Result<Rag> {
        let mode = if model == "embeddings" {
            "vector"
        } else {
            "lexical"
        };
        let auth = if overrides.starts_with(REMOTE) {
            "api_key_env = 'TEST_EMBED_KEY'"
        } else {
            ""
        };
        let addr = self.server.server_addr();
        let file = self.dir.path().join("rag.toml");
        fs::write(
            &file,
            format!(
                r#"
{settings}
[paths]
roots = ["docs"]
[retrieval]
mode = "{mode}"
[providers.mock]
base_url = "http://{addr}/v1"
{auth}
[{model}]
provider = "mock"
model = "test"
{overrides}
"#
            ),
        )?;
        Rag::open(file)
    }

    // Keep requests even on failure, so an error alone cannot hide a leaked input.
    fn record<T>(&self, action: impl FnOnce() -> T) -> (T, Vec<Value>) {
        thread::scope(|scope| {
            let server = scope.spawn(|| {
                let mut calls = vec![];
                for mut req in self.server.incoming_requests() {
                    assert_eq!(req.method(), &Method::Post);
                    let body: Value = serde_json::from_reader(req.as_reader()).unwrap();
                    let (status, response) = match req.url() {
                        "/v1/tokenize" | "/custom/path" => tokenize(&req, &body),
                        "/v1/embeddings" => {
                            let data: Vec<_> = body["input"]
                                .as_array()
                                .unwrap()
                                .iter()
                                .enumerate()
                                .map(|(i, _)| json!({"index": i, "embedding": [1.0]}))
                                .collect();
                            (200, json!({"data": data}))
                        }
                        "/v1/chat/completions" => {
                            let review = body["messages"][1]["content"]
                                .as_str()
                                .unwrap()
                                .contains("\nDraft:\n> ");
                            let content = if review {
                                json!({"verdict":"supported", "evidence":[{"id":1, "quote":"OK"}]})
                                    .to_string()
                            } else {
                                "OK [1]".to_owned()
                            };
                            (200, json!({"choices":[{"message":{"content":content}}]}))
                        }
                        route => panic!("unexpected route {route}"),
                    };
                    calls.push(body);
                    req.respond(
                        Response::from_string(response.to_string()).with_status_code(status),
                    )
                    .unwrap();
                }
                calls
            });
            // A panic while trimming a Unicode boundary must not hang the server.
            let result = panic::catch_unwind(panic::AssertUnwindSafe(action));
            self.server.unblock();
            let calls = server.join().unwrap();
            (
                result.unwrap_or_else(|err| panic::resume_unwind(err)),
                calls,
            )
        })
    }
}

const REMOTE: &str = "context_limit = 7\ntokenizer_source = 'remote'";

#[test]
fn cli_remote_counts_split_batches_and_reject_an_oversized_query() -> Result<()> {
    let p = Project::new()?;
    p.open("embeddings", "[chunking]\nsize = 2\noverlap = 0", REMOTE)?;
    p.write("a.md", "東1東1東2東3")?;
    let (out, calls) = p.cli(&["index"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    // 2 + 2 + 3 exactly fits the first request. Tokenize repeated text once.
    assert_eq!(calls.len(), 5);
    let counts: Vec<_> = calls.iter().filter(|c| c.get("text").is_some()).collect();
    assert_eq!(
        json!(counts),
        json!([
            {"model":"test","text":"東1"},
            {"model":"test","text":"東2"},
            {"model":"test","text":"東3"}
        ])
    );
    let inputs: Vec<_> = calls.iter().filter_map(|c| c.get("input")).collect();
    assert_eq!(json!(inputs), json!([["東1", "東1", "東2"], ["東3"]]));

    // Both configured and provider-advertised limits apply, whichever is smaller.
    for query in ["x", "y"] {
        let (out, calls) = p.cli(&["search", query]);
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("context limit"));
        assert_eq!(calls, [json!({"model":"test","text":query})]);
    }
    Ok(())
}

#[test]
fn cli_bad_remote_counts_never_fall_back_to_local_estimates_or_call_embeddings() -> Result<()> {
    let p = Project::new()?;
    let custom = format!("{REMOTE}\ntokenize_endpoint = '/custom/path'\ntokenize_field = 'prompt'");
    p.open("embeddings", "", &custom)?;
    for text in ["bad", "err"] {
        p.write("a.md", text)?;
        let (out, calls) = p.cli(&["index"]);
        assert!(!out.status.success());
        assert!(!String::from_utf8_lossy(&out.stderr).contains("model-secret"));
        assert_eq!(calls, [json!({"model":"test","prompt":text})]);
    }
    Ok(())
}

#[test]
fn cli_switches_counters_without_reindexing_and_explicit_local_requires_json() -> Result<()> {
    let p = Project::new()?;
    p.write("a.md", "東1")?;
    // A configured but inactive local tokenizer should never be loaded.
    p.open(
        "embeddings",
        "",
        &format!("{REMOTE}\ntokenizer='missing.json'"),
    )?;
    let (out, calls) = p.cli(&["index"]);
    assert!(out.status.success());
    assert_eq!(calls.len(), 2);

    p.open("embeddings", "", "tokenizer_source='local'")?;
    let (out, calls) = p.cli(&["search", "x"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("paths.tokenizer"));
    assert!(calls.is_empty());

    p.open(
        "embeddings",
        "",
        "tokenizer_source='local'\ntokenizer='words.json'\ncontext_limit=1",
    )?;
    let (out, calls) = p.cli(&["search", "x"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(calls, [json!({"model":"test","input":["x"]})]);
    Ok(())
}

#[test]
fn embedding_batches_respect_the_combined_byte_budget() -> Result<()> {
    let p = Project::new()?;
    // Each two-character chunk costs four UTF-8 bytes plus two framing tokens.
    p.write("a.md", "東1東2東3東4東5")?;
    let rag = p.open(
        "embeddings",
        "context_limit = 12\n[chunking]\nsize = 2\noverlap = 0",
        "",
    )?;
    let (report, calls) = p.record(|| rag.index(Default::default()));
    assert_eq!(report?.chunks, 5);
    let batches: Vec<_> = calls.iter().map(|b| &b["input"]).collect();
    assert_eq!(
        json!(batches),
        json!([["東1", "東2"], ["東3", "東4"], ["東5"]])
    );

    assert_rejected(p.record(|| rag.search("🦀🦀abc", None)));
    Ok(())
}

#[test]
fn oversized_passage_is_rejected_before_http_unless_model_tokenizer_fits() -> Result<()> {
    let p = Project::new()?;
    let passage = "東西 南北 🦀🦀 κόσμος mañana また";
    p.write("a.md", passage)?;
    let rag = p.open("embeddings", "context_limit = 8", "")?;
    assert_rejected(p.record(|| rag.index(Default::default())));
    let rag = p.open(
        "embeddings",
        "context_limit = 3",
        "context_limit = 8\ntokenizer = 'words.json'",
    )?;
    let (report, calls) = p.record(|| rag.index(Default::default()));
    assert_eq!(report?.chunks, 1);
    assert_eq!(calls[0]["input"], json!([passage]));
    assert_rejected(p.record(|| rag.search("one two three four five six seven eight nine", None)));
    Ok(())
}

#[test]
fn chat_accounts_for_escaped_json_and_returns_only_sent_sources() -> Result<()> {
    let p = Project::new()?;
    let short = "Guide guide guide";
    let long = format!("guide\n{}", "東京 🦀 \"quoted\"\n".repeat(50));
    p.write("a.md", short)?;
    p.write("b.md", &long)?;
    p.write("c.md", &format!("guide {}", "other ".repeat(190)))?;
    let rag = p.open("chat", "context_limit = 32", "context_limit = 650")?;
    rag.index(Default::default())?;
    let question = "Which \"guide\"?\n🦀";
    let (answer, calls) = p.record(|| rag.ask(question, None));
    let sources = answer?.sources;
    assert_eq!(calls.len(), 1);
    let body = &calls[0];
    assert!(body.get("max_tokens").is_none() && body.get("max_completion_tokens").is_none());
    let messages = &body["messages"];
    assert!(messages.to_string().len() + 8 <= 650);
    let content = messages[1]["content"].as_str().unwrap();
    assert!(content.ends_with(&format!("Question: {question}\nAnswer:")));
    assert_eq!(sources.len(), 2);
    assert_eq!((sources[0].id, sources[1].id), (1, 2));
    assert_eq!(sources[0].text, short);
    let partial = &sources[1].text;
    assert!(partial.contains('🦀') && partial.len() < long.len() && long.starts_with(partial));
    assert_eq!(sources[1].end_line, partial.lines().count());
    // Compact prompts still transmit the question in full, separate from
    // quoted evidence. Check both the text and the citation ordering.
    let quoted = partial.replace('\n', "\n> ");
    assert_eq!(
        content,
        format!("Documents:\n[1]\n> {short}\n\n[2]\n> {quoted}\n\nQuestion: {question}\nAnswer:")
    );

    // Exactly enough space for the question and its envelope, but no evidence.
    let mut empty = messages.clone();
    empty[1]["content"] = json!(format!("Documents:\nQuestion: {question}\nAnswer:"));
    let setting = format!("context_limit = {}", empty.to_string().len() + 8);
    let rag = p.open("chat", &setting, "")?;
    assert_rejected(p.record(|| rag.ask(question, None)));
    Ok(())
}

#[test]
fn chat_never_truncates_question_or_sends_an_empty_prompt() -> Result<()> {
    let p = Project::new()?;
    p.write("launch.md", "launch on Tuesday")?;
    let question = format!("launch {}", "星".repeat(300));
    let rag = p.open("chat", "context_limit = 128", "")?;
    rag.index(Default::default())?;
    assert_rejected(p.record(|| rag.ask(&question, None)));

    // The question is two words with the configured model tokenizer.
    let rag = p.open("chat", "context_limit = 128", "tokenizer = 'words.json'")?;
    let (result, calls) = p.record(|| rag.ask(&question, None));
    assert_eq!(result?.sources.len(), 1);
    assert!(calls[0]["messages"].to_string().contains(&question));
    Ok(())
}

#[test]
fn review_uses_the_chat_tokenizer_and_controls_json_mode_only_for_the_second_pass() -> Result<()> {
    let p = Project::new()?;
    let passage = format!("Status OK {}", "星".repeat(500));
    p.write("status.md", &passage)?;
    for json_mode in [true, false] {
        let settings = format!("[ask]\nverify = true\nverify_json_mode = {json_mode}");
        let rag = p.open(
            "chat",
            &settings,
            "context_limit = 512\ntokenizer = 'words.json'",
        )?;
        rag.index(Default::default())?;
        let (result, calls) = p.record(|| rag.ask("Status?", None));
        assert_eq!(result?.sources[0].text, passage);
        assert_eq!(calls.len(), 2);
        for request in &calls {
            let messages = request["messages"].to_string();
            assert!(messages.contains(&passage));
            assert!(messages.split_whitespace().count() + 8 <= 512);
            assert!(request.get("max_tokens").is_none());
            assert!(request.get("max_completion_tokens").is_none());
        }
        assert!(calls[0].get("response_format").is_none());
        if json_mode {
            assert_eq!(calls[1]["response_format"], json!({"type": "json_object"}));
        } else {
            assert!(calls[1].get("response_format").is_none());
        }
    }
    let rag = p.open("chat", "[ask]\nverify = true", "context_limit = 180")?;
    assert_rejected(p.record(|| rag.ask("Status?", None)));
    Ok(())
}

#[test]
fn shared_tokenizer_budgets_both_models_when_no_override_exists() -> Result<()> {
    let p = Project::new()?;
    let addr = p.server.server_addr();
    let file = p.dir.path().join("rag.toml");
    fs::write(
        &file,
        format!(
            r#"
context_limit = 128
[paths]
roots = ["docs"]
tokenizer = "words.json"
[retrieval]
mode = "vector"
[providers.mock]
base_url = "http://{addr}/v1"
[embeddings]
provider = "mock"
model = "embed"
[chat]
provider = "mock"
model = "chat"
"#
        ),
    )?;
    let rag = Rag::open(file)?;
    let passage = format!("launch {}", "星".repeat(300));
    p.write("a.md", &passage)?;
    let (result, calls) = p.record(|| {
        rag.index(Default::default())?;
        rag.ask("launch", None)
    });
    assert_eq!(result?.sources[0].text, passage);
    assert_eq!(calls.len(), 3);
    assert_eq!(calls[0]["input"], json!([passage]));
    assert_eq!(calls[1]["input"], json!(["launch"]));
    assert!(calls[2]["messages"].to_string().contains(&passage));
    Ok(())
}
