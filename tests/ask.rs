//! Exercise the real CLI against a local provider, including what the model saw.
use std::{
    fs,
    process::{Command, Stdio},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use rust_rag::Rag;
use serde_json::{Value, json};
use tempfile::{TempDir, tempdir};
use tiny_http::{Response, Server};

struct Project {
    dir: TempDir,
    server: Server,
}

impl Project {
    fn new(files: &[(&str, &str)], settings: &str) -> Result<Self> {
        let dir = tempdir()?;
        let server = Server::http("127.0.0.1:0").unwrap();
        let host = server.server_addr();
        let cfg = dir.path().join("rag.toml");
        fs::write(
            &cfg,
            format!(
                r#"
timeout_seconds = 4
[network]
proxy = "direct"
[chunking]
size = 8192
overlap = 0
[chat]
model = "reader"
base_url = "http://{host}/v1"
{settings}
"#
            ),
        )?;
        for (name, text) in files {
            fs::write(dir.path().join(name), text)?;
        }
        Rag::open(cfg)?.index(Default::default())?;
        Ok(Self { dir, server })
    }

    fn ask(&self, flags: &[&str], question: &str, reply: &str) -> Result<(String, Value)> {
        let child = Command::new(env!("CARGO_BIN_EXE_rust-rag"))
            .current_dir(self.dir.path())
            .env("RUST_RAG_MERGE_CONFIG", "0")
            .env_remove("RUST_RAG_CONFIG")
            .env_remove("RUST_RAG_DB")
            .env_remove("RUST_RAG_TOKENIZER")
            .args(["--config", "rag.toml", "ask"])
            .args(flags)
            .args(["--", question])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let request = self.server.recv_timeout(Duration::from_secs(5))?;
        let mut messages = Value::Null;
        if let Some(mut req) = request {
            assert_eq!(req.url(), "/v1/chat/completions");
            let body: Value = serde_json::from_reader(req.as_reader())?;
            messages = body["messages"].clone();
            let response = json!({"choices":[{"message":{"content":reply}}]});
            req.respond(Response::from_string(response.to_string()))?;
        }
        let out = child.wait_with_output()?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let content = messages[1]["content"]
            .as_str()
            .context("missing chat request")?;
        assert!(content.ends_with(&format!("Question: {question}\nAnswer:")));
        Ok((String::from_utf8(out.stdout)?, messages))
    }
}

const FILES: &[(&str, &str)] = &[
    ("private-a.md", "Vela is a data relay."),
    ("private-b.md", "Vela accepts batches of 200 records."),
];

#[test]
fn simple_answers_omit_the_footer_and_json_retains_the_evidence() -> Result<()> {
    let p = Project::new(FILES, "")?;
    let question = "What is \"Vela\"?\nReply briefly.";
    let reply = "A data relay.";
    let (plain, messages) = p.ask(&[], question, reply)?;
    assert_eq!(plain.trim(), reply);
    let policy = messages[0]["content"].as_str().unwrap();
    assert!(policy.contains("Omit citations for straightforward answers"));
    assert!(policy.contains("Preserve conditions and exceptions"));
    let (output, _) = p.ask(&["--json"], question, reply)?;
    let result: Value = serde_json::from_str(&output)?;
    assert_eq!(result["answer"], reply);
    assert_eq!(result["citations"], json!([]));
    assert_eq!(result["sources"].as_array().unwrap().len(), 2);
    Ok(())
}

#[test]
fn only_used_sources_are_listed_and_file_references_resolve_locally() -> Result<()> {
    let p = Project::new(FILES, "")?;
    let question = "Which file describes Vela?";
    let reply = "See {{file:1}} [1].";
    let (output, messages) = p.ask(&["--json"], question, reply)?;
    assert!(!messages.to_string().contains("private-"));
    let user = messages[1]["content"].as_str().unwrap();
    assert!(user.contains("[1] file {{file:1}}, lines 1-1"));
    assert!(user.contains("[2] file {{file:2}}, lines 1-1"));
    let result: Value = serde_json::from_str(&output)?;
    assert_eq!(result["citations"], json!([1]));
    let sources = result["sources"].as_array().unwrap();
    let used = sources[0]["path"].as_str().unwrap();
    let (plain, _) = p.ask(&[], question, reply)?;
    assert!(plain.lines().next().unwrap().contains(used));
    assert_eq!(plain.matches(used).count(), 2);
    assert!(!plain.contains(sources[1]["path"].as_str().unwrap()));
    let (output, _) = p.ask(&["--json"], question, "One [2]. Again [2]. Unknown [99].")?;
    let result: Value = serde_json::from_str(&output)?;
    assert_eq!(result["citations"], json!([2]));
    Ok(())
}

#[test]
fn citation_policy_can_be_overridden_for_one_call() -> Result<()> {
    let p = Project::new(FILES, "[ask]\ncitations='always'")?;
    let (output, messages) = p.ask(&["--json"], "Vela", "A data relay.")?;
    assert!(
        messages[0]["content"]
            .as_str()
            .unwrap()
            .contains("Cite the supporting source numbers")
    );
    let result: Value = serde_json::from_str(&output)?;
    assert_eq!(result["citations"], json!([1, 2]));
    let (plain, messages) = p.ask(&["--citations", "never"], "Vela", "A data relay. [1]")?;
    assert!(
        messages[0]["content"]
            .as_str()
            .unwrap()
            .contains("Omit citations, source numbers")
    );
    assert_eq!(plain.trim(), "A data relay.");
    Ok(())
}

#[test]
fn a_tight_window_preserves_late_evidence_and_updates_its_line_range() -> Result<()> {
    let text = format!(
        "{}quota_override = 84\n{}",
        "Earlier text.\n".repeat(90),
        "Later text.\n".repeat(20)
    );
    let p = Project::new(&[("settings.md", &text)], "context_limit = 650")?;
    let (output, messages) = p.ask(&["--json"], "What is quota_override?", "84 [1]")?;
    assert!(messages.to_string().len() + 8 <= 650);
    let user = messages[1]["content"].as_str().unwrap();
    let result: Value = serde_json::from_str(&output)?;
    let source = &result["sources"][0];
    let sent = source["text"].as_str().unwrap();
    assert!(user.contains(&format!("> {}\n\nQuestion:", sent.replace('\n', "\n> "))));
    assert!(sent.contains("quota_override = 84"));
    let start = text.find(sent).unwrap();
    let first = 1 + text[..start].matches('\n').count();
    assert!(first > 1);
    assert_eq!(source["start_line"], first);
    assert_eq!(source["end_line"], first + sent.matches('\n').count());
    Ok(())
}

#[test]
fn unsupported_questions_dont_turn_filler_words_into_evidence() -> Result<()> {
    let dir = tempdir()?;
    fs::write(dir.path().join("rag.toml"), "")?;
    fs::write(
        dir.path().join("handbook.md"),
        "This is the deployment guide.",
    )?;
    let rag = Rag::open(dir.path().join("rag.toml"))?;
    rag.index(Default::default())?;
    // Even without a chat endpoint, absence of evidence is handled locally.
    for question in ["What is the postal code?", "Which of those?"] {
        let result = rag.ask(question, None)?;
        assert!(result.sources.is_empty() && result.citations.is_empty());
        assert!(result.answer.contains("No matching passages"));
    }
    Ok(())
}
