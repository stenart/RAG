//! Schema negotiation is restricted to the configured tokenizer endpoint.
use std::{fs, thread};

use anyhow::Result;
use rust_rag::{Config, Mode, Rag, config::TokenizerSource};
use serde_json::{Value, json};
use tempfile::tempdir;
use tiny_http::{Response, Server};

fn missing_prompt() -> Value {
    // vLLM accepts either a raw completion prompt or a list of chat messages.
    json!({"detail":[
        {"loc":["body","TokenizeChatRequest","messages"],"type":"missing","msg":"Field required"},
        {"loc":["body","TokenizeCompletionRequest","prompt"],"type":"missing","msg":"Field required",
         "input":{"text":"private-doc","model":"private-server-model"}},
        {"loc":["body","TokenizeCompletionRequest","text"],"type":"extra_forbidden","input":"private-doc"}
    ]})
}

fn run(
    rerank: bool,
    route: Option<&str>,
    field: Option<&str>,
    mut tokenizer: impl FnMut(&Value) -> (u16, Value) + Send,
) -> (Result<()>, Vec<(String, Value)>) {
    let dir = tempdir().unwrap();
    let server = Server::http("127.0.0.1:0").unwrap();
    let mut cfg = Config::default();
    cfg.paths.database = dir.path().join("store.sqlite3");
    cfg.paths.roots = vec![dir.path().to_owned()];
    cfg.network.proxy = "direct".into();
    cfg.timeout_seconds = 3;
    fs::write(dir.path().join("a.md"), "beacon private-doc-one").unwrap();
    fs::write(dir.path().join("b.md"), "beacon private-doc-two").unwrap();
    let model = if rerank {
        cfg.reranker.enabled = true;
        &mut cfg.reranker.endpoint
    } else {
        cfg.retrieval.mode = Mode::Vector;
        &mut cfg.embeddings
    };
    model.base_url = format!("http://{}/v1", server.server_addr());
    model.model = "test".into();
    model.tokenizer_source = Some(TokenizerSource::Remote);
    model.tokenize_endpoint = route.map(String::from);
    model.tokenize_field = field.map(String::from);
    let rag = Rag::new(cfg).unwrap();
    thread::scope(|s| {
        let handle = s.spawn(|| {
            let mut calls = vec![];
            for mut req in server.incoming_requests() {
                let body: Value = serde_json::from_reader(req.as_reader()).unwrap();
                assert_eq!(body["model"], "test");
                let (code, response) = match req.url() {
                    "/v1/embeddings" => (200, json!({"data":[{"index":0,"embedding":[1,0]}]})),
                    "/v1/rerank" => (
                        200,
                        json!({"results":[
                            {"index":0,"relevance_score":0.95},{"index":1,"relevance_score":0.6}
                        ]}),
                    ),
                    path if path == route.unwrap_or("/v1/tokenize") => tokenizer(&body),
                    other => panic!("unexpected route: {other}"),
                };
                calls.push((req.url().to_owned(), body));
                req.respond(Response::from_string(response.to_string()).with_status_code(code))
                    .unwrap();
            }
            calls
        });
        let result = rag.index(Default::default()).and_then(|_| {
            if rerank {
                rag.search("beacon", None)?;
            }
            Ok(())
        });
        server.unblock();
        (result, handle.join().unwrap())
    })
}

#[test]
fn vllm_union_error_negotiates_prompt_once_for_each_model() {
    for rerank in [false, true] {
        let (result, calls) = run(rerank, None, None, |body| {
            assert_eq!(body.as_object().unwrap().len(), 2);
            if body.get("text").is_some() {
                (422, missing_prompt())
            } else {
                assert!(body["prompt"].is_string());
                (200, json!({"tokens":[20,49],"count":2,"max_model_len":512}))
            }
        });
        result.unwrap();
        let requests: Vec<_> = calls
            .iter()
            .filter(|(route, _)| route == "/v1/tokenize")
            .collect();
        assert_eq!(requests.len(), if rerank { 4 } else { 3 });
        assert_eq!(requests[0].1["text"], requests[1].1["prompt"]);
        assert!(
            requests[1..]
                .iter()
                .all(|(_, body)| body["prompt"].is_string())
        );
    }
}

#[test]
fn native_vllm_uses_prompt_unless_explicitly_overridden() {
    for field in [None, Some("text")] {
        let (result, _) = run(false, Some("/tokenize"), field, |body| {
            assert!(body[field.unwrap_or("prompt")].is_string());
            (200, json!({"count":1}))
        });
        result.unwrap();
    }
}

#[test]
fn retried_tokenization_still_enforces_limits_and_rejects_truncation() {
    for rerank in [false, true] {
        for truncated in [false, true] {
            let (result, calls) = run(rerank, None, None, |body| {
                if body.get("text").is_some() {
                    (422, missing_prompt())
                } else {
                    (
                        200,
                        json!({"count":3,"max_model_len":2,"truncated":truncated}),
                    )
                }
            });
            let message = format!("{:#}", result.unwrap_err());
            assert!(
                message.contains(if truncated {
                    "truncated"
                } else {
                    "context limit"
                }),
                "{message}"
            );
            assert!(calls.iter().all(|(route, _)| route == "/v1/tokenize"));
        }
    }
}

#[test]
fn explicit_settings_unknown_schemas_and_other_statuses_never_retry() {
    for (field, status, response) in [
        (Some("text"), 422, missing_prompt()),
        (None, 422, json!({"detail":"private-doc"})),
        (
            None,
            422,
            json!({"detail":[{"loc":["body","private-doc"],"type":"missing"}]}),
        ),
        (
            None,
            422,
            json!({"detail":[{"loc":["body","prompt"],"type":"missing"},
                                   {"loc":["body","input"],"type":"missing"}]}),
        ),
        (None, 404, missing_prompt()),
        (None, 401, missing_prompt()),
    ] {
        let (result, calls) = run(false, None, field, |_| (status, response.clone()));
        let message = format!("{:#}", result.unwrap_err());
        assert_eq!(calls.len(), 1);
        assert!(message.contains(&format!("HTTP {status}")), "{message}");
        assert!(!message.contains("private-"));
        if matches!(status, 404 | 422) {
            assert!(
                message.contains("tokenize_field = \"prompt\"") && message.contains("[embeddings]"),
                "{message}"
            );
        }
    }
}

#[test]
fn second_validation_error_does_not_trigger_a_third_attempt() {
    let (result, calls) = run(true, None, None, |body| {
        if body.get("text").is_some() {
            (
                422,
                json!({"detail":[{"loc":["body","input"],"type":"value_error.missing"}]}),
            )
        } else {
            assert!(body["input"].is_string());
            (422, missing_prompt())
        }
    });
    let message = format!("{:#}", result.unwrap_err());
    assert_eq!(calls.len(), 2);
    assert!(message.contains("[reranker]") && !message.contains("private-"));
}
