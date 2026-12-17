//! Exercise the offline OpenCode request boundary independently from any provider.
use anyhow::Result;
use rust_rag::{Config, FitRequest, Rag};
use serde_json::{Value, json};
use std::fs;
use tempfile::tempdir;

fn prompt(block: &str, result: &str) -> Value {
    json!({
        "tools": [{"name": "lookup", "description": "project policies", "parameters": {"x": "string"}}],
        "messages": [
            {"role": "system", "content": "Answer based on the documents."},
            {"role": "user", "content": "A prior question with <rust-rag> tags"},
            {"role": "assistant", "content": "Prior answer"},
            {"role": "user", "content": [
                {"type": "text", "text":block},
                {"type": "text", "text":"What is our retry policy? 🦀"}
            ]},
            {"role":"tool", "content":result, "tool_call_id":"call_1"}
        ]
    })
}

#[test]
fn the_same_cached_block_shrinks_or_drops_only_as_needed() -> Result<()> {
    let dir = tempdir()?;
    let path = dir.path().join("rag.toml");
    fs::write(&path, "context_limit=4096\n[injection]\ncontext_limit=3000")?;
    fs::write(
        dir.path().join("guide.md"),
        format!("retry policy {}", "東🦀 ".repeat(120)),
    )?;
    fs::write(
        dir.path().join("other.md"),
        format!("retry always {}", "🦀東 ".repeat(120)),
    )?;
    let rag = Rag::open(&path)?;
    rag.index(Default::default())?;
    let block = rag.context("retry policy")?;
    assert_eq!(block.chunks, 2);
    let fit = |prompt: Value, limit| {
        rag.fit(FitRequest {
            prompt,
            context_limit: Some(limit),
            reference: Some(block.context.clone()),
        })
    };
    let original = prompt(&block.context, "small result");
    let full = fit(original.clone(), 8192)?;
    assert_eq!((full.limit, full.chunks), (3000, 2));
    assert_eq!(full.messages, original["messages"]);
    assert_eq!(full.tokens, original.to_string().len() + 8);

    let longer = prompt(&block.context, &"result ".repeat(35));
    let partial = fit(longer.clone(), 1200)?;
    assert_eq!(partial.limit, 1200);
    assert!(partial.tokens <= 1200);
    assert_eq!(partial.chunks, 1);
    let excerpt = partial.messages[3]["content"][0]["text"].as_str().unwrap();
    assert!(excerpt.contains("retry") && excerpt.contains('…'));
    assert!(excerpt.trim_end().ends_with("</rust-rag>"));
    let mut expected = longer.clone();
    expected["messages"][3]["content"][0]["text"] = json!(excerpt);
    assert_eq!(partial.messages, expected["messages"]);
    assert_eq!(partial.tokens, expected.to_string().len() + 8);

    let mut bare = longer.clone();
    bare["messages"][3]["content"]
        .as_array_mut()
        .unwrap()
        .remove(0);
    let minimum = bare.to_string().len() + 8;
    let empty = fit(longer.clone(), minimum)?;
    assert_eq!(empty.chunks, 0);
    assert_eq!(empty.messages, bare["messages"]);
    assert!(
        fit(longer, minimum - 1)
            .unwrap_err()
            .to_string()
            .contains("context limit exceeded")
    );
    Ok(())
}

#[test]
fn no_reference_is_removed_by_matching_tags_or_wrong_session_text() -> Result<()> {
    let rag = Rag::new(Config::default())?;
    let original = prompt("<rust-rag>my own content</rust-rag>", "done");
    for reference in [None, Some("unrelated reference".into())] {
        let fit = rag.fit(FitRequest {
            prompt: original.clone(),
            context_limit: None,
            reference: reference.clone(),
        })?;
        assert_eq!(fit.messages, original["messages"]);
        assert_eq!(fit.chunks, 0);
        assert!(
            rag.fit(FitRequest {
                prompt: original.clone(),
                context_limit: Some(fit.tokens - 1),
                reference
            })
            .is_err()
        );
    }
    Ok(())
}

#[test]
fn per_model_tokenizer_can_be_used_without_index_or_network() -> Result<()> {
    let dir = tempdir()?;
    let path = dir.path().join("rag.toml");
    fs::write(
        &path,
        "context_limit=80\n[injection]\nenabled=false\ntokenizer='words.json'",
    )?;
    fs::write(
        dir.path().join("words.json"),
        include_bytes!("../examples/tokenizer.json"),
    )?;
    let rag = Rag::open(path)?;
    let template = prompt("human text", &"東".repeat(900));
    let fit = rag.fit(FitRequest {
        prompt: template.clone(),
        context_limit: Some(999),
        reference: None,
    })?;
    assert_eq!(fit.limit, 80);
    assert_eq!(
        fit.tokens,
        template.to_string().split_whitespace().count() + 8
    );
    assert_eq!(fit.messages, template["messages"]);
    Ok(())
}
