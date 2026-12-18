use std::{fs, path::Path, thread, time::Duration};

use anyhow::Result;
use rust_rag::Rag;
use serde_json::{Value, json};
use tempfile::tempdir;
use tiny_http::{Response, Server};

fn project(root: &Path, settings: &str) -> Result<Rag> {
    let path = root.join("rag.toml");
    fs::write(&path, settings)?;
    Rag::open(path)
}

#[test]
fn greetings_skip_before_tokenizer_database_or_model_access() -> Result<()> {
    let dir = tempdir()?;
    let settings = "[paths]\ntokenizer='missing.json'\n[retrieval]\nmode='vector'";
    let rag = project(dir.path(), settings)?;
    for greeting in ["Hi!", "THANK   you.", "okay", "  👍 "] {
        let block = rag.context(greeting)?;
        assert_eq!(block.chunks, 0);
        assert_eq!(block.skip_reason, Some("conversational"));
    }
    for query in ["Rust?", "hi_there", "hello, where is the test?", "日本語"] {
        assert!(rag.context(query).is_err());
    }
    assert!(rag.search("hello", None).is_err());
    for switch in ["enabled", "skip_greetings"] {
        let rag = project(
            dir.path(),
            &format!("{settings}\n[adaptive]\n{switch}=false"),
        )?;
        assert!(rag.context("hello").is_err());
    }
    Ok(())
}

#[test]
fn lexical_confidence_gate_only_affects_automatic_context() -> Result<()> {
    let dir = tempdir()?;
    let root = dir.path();
    fs::write(root.join("a.md"), "beacon beacon beacon")?;
    fs::write(
        root.join("b.md"),
        format!("beacon {}", "notes ".repeat(120)),
    )?;
    let rag = project(root, "[adaptive]\nmin_relative_score=0.8")?;
    rag.index(Default::default())?;
    assert_eq!(rag.search("beacon", None)?.len(), 2);
    let block = rag.context("beacon")?;
    assert_eq!(block.chunks, 1);
    assert!(block.context.contains("a.md"));
    assert!(block.skip_reason.is_none());
    let full = project(root, "[adaptive]\nmin_relative_score=0")?;
    assert_eq!(full.context("beacon")?.chunks, 2);
    assert_eq!(full.context("unknown")?.skip_reason, Some("no_matches"));
    let strict = project(root, "[injection]\nmin_score=100")?;
    assert_eq!(
        strict.context("beacon")?.skip_reason,
        Some("below_min_score")
    );
    Ok(())
}

fn write_copies(root: &Path) -> Result<()> {
    let shared = "beacon beacon beacon 每日 launch checklist verify source identifiers and document all changes before moving to production";
    fs::write(root.join("a.md"), shared)?;
    fs::write(root.join("b.md"), shared.replace(' ', "\r\n\t"))?;
    fs::write(root.join("c.md"), format!("{shared} revised"))?;
    fs::write(
        root.join("d.md"),
        format!("beacon backup {}", "notes ".repeat(20)),
    )?;
    Ok(())
}

#[test]
fn duplicate_passages_backfill_without_changing_citations_or_the_index() -> Result<()> {
    let dir = tempdir()?;
    let root = dir.path();
    write_copies(root)?;
    let rag = project(root, "[retrieval]\ntop_k=2")?;
    assert_eq!(rag.index(Default::default())?.chunks, 4);
    let hits = rag.search("beacon", None)?;
    assert_eq!(hits.len(), 2);
    assert_eq!((hits[0].id, hits[1].id), (1, 2));
    assert!(hits[0].path.ends_with("a.md") && hits[1].path.ends_with("d.md"));
    let auto = rag.context("beacon")?;
    assert_eq!(auto.chunks, 2);
    assert!(auto.context.contains("[2] d.md"));
    for (setting, expected) in [("enabled=false", 4), ("similarity=1", 3)] {
        let changed = project(root, &format!("[deduplication]\n{setting}"))?;
        assert_eq!(changed.search("beacon", None)?.len(), expected);
    }
    let limited = project(root, "[deduplication]\noverfetch=1")?;
    assert_eq!(limited.search("beacon", Some(2))?.len(), 1);
    Ok(())
}

#[test]
fn large_passages_are_sampled_and_distinct_short_code_keeps_its_case() -> Result<()> {
    let dir = tempdir()?;
    let root = dir.path();
    let large: String = (0..1000).map(|i| format!("name{i} ")).collect();
    fs::write(root.join("a.md"), format!("beacon {large}"))?;
    fs::write(root.join("b.md"), format!("beacon revised {large}"))?;
    fs::write(root.join("a.rs"), "beacon::Result::Ok")?;
    fs::write(root.join("b.rs"), "beacon::result::Ok")?;
    let rag = project(root, "[chunking]\nsize=10000")?;
    rag.index(Default::default())?;
    let hits = rag.search("beacon", None)?;
    assert_eq!(hits.len(), 3);
    assert_eq!(hits.iter().filter(|h| h.path.ends_with(".rs")).count(), 2);
    Ok(())
}

#[test]
fn invalid_filters_fail_at_load_time() -> Result<()> {
    let dir = tempdir()?;
    for setting in [
        "[adaptive]\nmin_relative_score=nan",
        "[adaptive]\nmin_cosine=1.1",
        "[adaptive]\nmin_cosine=-1.1",
        "[deduplication]\nsimilarity=0",
        "[deduplication]\nsimilarity=1.1",
        "[deduplication]\noverfetch=0",
        "[deduplication]\noverfetch=17",
    ] {
        assert!(project(dir.path(), setting).is_err(), "{setting}");
    }
    Ok(())
}

fn loopback(
    action: impl FnOnce(String) -> Result<()> + Send,
    mut respond: impl FnMut(&str, Value) -> Value,
) -> Result<()> {
    let server = Server::http("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v1", server.server_addr());
    thread::scope(|scope| {
        let client = scope.spawn(|| action(url));
        while !client.is_finished() {
            if let Some(mut req) = server.recv_timeout(Duration::from_millis(20))? {
                let body = serde_json::from_reader(req.as_reader())?;
                let result = respond(req.url(), body);
                req.respond(Response::from_string(result.to_string()))?;
            }
        }
        client.join().unwrap()
    })
}

#[test]
fn cosine_filter_precedes_hybrid_fusion_and_allows_lexical_matches() -> Result<()> {
    loopback(
        |url| {
            let dir = tempdir()?;
            let root = dir.path();
            fs::write(root.join("a.md"), "beacon guide")?;
            fs::write(root.join("b.md"), "semantic")?;
            fs::write(root.join("c.md"), "unrelated")?;
            let settings = format!(
                r#"
timeout_seconds = 5
[network]
proxy = 'direct'
[providers.mock]
base_url = '{url}'
[embeddings]
provider = 'mock'
model = 'test'
[injection]
stop_words = []
[retrieval]
mode = 'vector'
"#
            );
            let rag = project(root, &settings)?;
            rag.index(Default::default())?;
            assert_eq!(rag.search("beacon", None)?.len(), 3);
            assert_eq!(rag.context("thanks!")?.chunks, 0);
            let block = rag.context("beacon")?;
            assert_eq!(block.chunks, 1);
            assert!(block.context.contains("semantic"));
            let hybrid = project(root, &settings.replace("'vector'", "'hybrid'"))?;
            let block = hybrid.context("beacon")?;
            assert_eq!(block.chunks, 2);
            assert!(block.context.contains("guide") && block.context.contains("semantic"));
            Ok(())
        },
        |path, body| {
            assert_eq!(path, "/v1/embeddings");
            let data: Vec<_> = body["input"]
                .as_array()
                .unwrap()
                .iter()
                .enumerate()
                .map(|(index, text)| {
                    let embedding = match text.as_str().unwrap() {
                        "beacon" | "semantic" => [1, 0],
                        "beacon guide" | "unrelated" => [0, 1],
                        other => panic!("unexpected embedding input {other}"),
                    };
                    json!({"index":index, "embedding":embedding})
                })
                .collect();
            json!({"data":data})
        },
    )
}

#[test]
fn rerank_distinct_candidates_then_prefer_best_near_duplicate_and_filter_tail() -> Result<()> {
    loopback(
        |url| {
            let dir = tempdir()?;
            let root = dir.path();
            write_copies(root)?;
            let settings = format!(
                r#"
timeout_seconds = 5
[network]
proxy = 'direct'
[providers.mock]
base_url = '{url}'
[reranker]
provider = 'mock'
enabled = true
model = 'test'
candidates = 3
top_k = 2
"#
            );
            let rag = project(root, &settings)?;
            rag.index(Default::default())?;
            let hits = rag.search("beacon", None)?;
            assert_eq!(hits.len(), 2);
            assert!(hits[0].path.ends_with("c.md"));
            assert!(hits[1].path.ends_with("d.md"));
            assert_eq!((hits[0].id, hits[1].id), (1, 2));
            assert_eq!(rag.context("beacon")?.chunks, 1);
            assert_eq!(rag.context("beacon negative")?.chunks, 2);
            Ok(())
        },
        |path, body| {
            assert_eq!(path, "/v1/rerank");
            let docs = body["documents"].as_array().unwrap();
            assert_eq!(docs.len(), 3);
            let offset = if body["query"] == "beacon negative" {
                1.0
            } else {
                0.0
            };
            let results: Vec<_> = docs
                .iter()
                .enumerate()
                .map(|(index, doc)| {
                    let text = doc.as_str().unwrap();
                    let score = if text.contains("revised") {
                        0.9
                    } else if text.contains("backup") {
                        0.05
                    } else {
                        0.8
                    };
                    json!({"index":index, "relevance_score":score - offset})
                })
                .collect();
            json!({"results":results})
        },
    )
}
