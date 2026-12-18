//! Exercise the real CLI against a local provider, including what the model saw.
use std::{
    fs,
    process::{Command, Output, Stdio},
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
[providers.answer]
base_url = "http://{host}/v1"
[chat]
provider = "answer"
model = "reader"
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

    fn run(
        &self,
        flags: &[&str],
        question: &str,
        replies: &[&str],
    ) -> Result<(Output, Vec<Value>)> {
        let responses = replies
            .iter()
            .map(|reply| (200, json!({"choices":[{"message":{"content":reply}}]})))
            .collect::<Vec<_>>();
        self.run_responses(flags, question, &responses)
    }

    fn run_responses(
        &self,
        flags: &[&str],
        question: &str,
        responses: &[(u16, Value)],
    ) -> Result<(Output, Vec<Value>)> {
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
        let mut requests = Vec::new();
        for (status, response) in responses {
            let Some(mut req) = self.server.recv_timeout(Duration::from_secs(5))? else {
                break;
            };
            assert_eq!(req.url(), "/v1/chat/completions");
            let mut body: Value = serde_json::from_reader(req.as_reader())?;
            assert_eq!(body["model"], "reader");
            requests.push(body["messages"].take());
            req.respond(Response::from_string(response.to_string()).with_status_code(*status))?;
        }
        let out = child.wait_with_output()?;
        assert_eq!(requests.len(), responses.len(), "{out:?}");
        assert!(
            self.server.try_recv()?.is_none(),
            "unexpected extra model call"
        );
        Ok((out, requests))
    }

    fn ask(&self, flags: &[&str], question: &str, reply: &str) -> Result<(String, Value)> {
        let (out, mut requests) = self.run(flags, question, &[reply])?;
        let messages = requests.pop().unwrap();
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
    assert!(result.get("verification").is_none());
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

#[test]
fn verification_corrects_the_draft_before_resolving_handles_and_citations() -> Result<()> {
    let p = Project::new(FILES, "")?;
    let question = "What is Vela?";
    let draft = "Draft only {{file:1}} [1].";
    let verdict = json!({
        "verdict": "corrected",
        "answer": "Vela accepts batches of 200 records. See {{file:2}} [2].",
        "evidence": [{"id": 2, "quote": "Vela accepts batches of 200 records."}]
    });
    let (out, requests) = p.run(
        &["--json", "--verify"],
        question,
        &[draft, &verdict.to_string()],
    )?;
    assert!(out.status.success(), "{out:?}");
    let generation = requests[0][1]["content"].as_str().unwrap();
    let verification = requests[1][1]["content"].as_str().unwrap();
    let (documents, _) = generation.split_once("Question: ").unwrap();
    assert!(documents.starts_with("Documents:\n"));
    assert!(documents.contains("[1] file {{file:1}}, lines 1-1\n> Vela is a data relay."));
    assert!(
        documents
            .contains("[2] file {{file:2}}, lines 1-1\n> Vela accepts batches of 200 records.")
    );
    assert!(verification.contains(documents.trim_end()));
    assert!(generation.contains(question) && verification.contains(question));
    assert!(verification.contains(&format!("Draft:\n> {draft}")));
    assert!(!serde_json::to_string(&requests)?.contains("private-"));
    let result: Value = serde_json::from_slice(&out.stdout)?;
    assert_eq!(result["verification"], "corrected");
    assert_eq!(result["citations"], json!([2]));
    let answer = result["answer"].as_str().unwrap();
    assert!(answer.contains("private-b.md") && answer.contains("[2]"));
    assert!(!answer.contains("private-a.md") && !answer.contains("[1]"));
    assert!(!result.to_string().contains("Draft only"));
    Ok(())
}

#[test]
fn configured_verification_supports_abstention_and_a_one_call_opt_out() -> Result<()> {
    let p = Project::new(&FILES[..1], "[ask]\nverify = true")?;
    let draft = "Vela is a data relay [1].";
    let supported = json!({
        "verdict":"supported", "evidence":[{"id":1, "quote":FILES[0].1}]
    });
    let (out, _) = p.run(&["--json"], "Vela", &[draft, &supported.to_string()])?;
    assert!(out.status.success(), "{out:?}");
    let result: Value = serde_json::from_slice(&out.stdout)?;
    assert_eq!(result["verification"], "supported");
    assert_eq!(result["answer"], draft);
    assert_eq!(result["citations"], json!([1]));

    let (out, _) = p.run(
        &["--json"],
        "Vela",
        &[draft, r#"{"verdict":"insufficient"}"#],
    )?;
    assert!(out.status.success(), "{out:?}");
    let result: Value = serde_json::from_slice(&out.stdout)?;
    assert_eq!(result["verification"], "insufficient");
    assert_eq!(result["citations"], json!([]));
    let answer = result["answer"].as_str().unwrap();
    assert!(!answer.is_empty() && !answer.contains("data relay"));

    let (plain, _) = p.ask(&["--json", "--no-verify"], "Vela", draft)?;
    let result: Value = serde_json::from_str(&plain)?;
    assert!(result.get("verification").is_none());
    assert_eq!(result["answer"], draft);

    let (out, _) = p.run(&["--json"], "unrelatedtopic", &[])?;
    assert!(out.status.success(), "{out:?}");
    let result: Value = serde_json::from_slice(&out.stdout)?;
    assert_eq!(result["verification"], "no_matches");
    assert_eq!(result["sources"], json!([]));
    Ok(())
}

#[test]
fn invalid_verification_fails_without_exposing_the_draft() -> Result<()> {
    let p = Project::new(&FILES[..1], "")?;
    let draft = "SECRET_DRAFT [1]";
    for verdict in [
        "not JSON",
        r#"{"verdict":"supported","evidence":[{"id":99,"quote":"Vela is a data relay."}]}"#,
    ] {
        let (out, _) = p.run(&["--json", "--verify"], "Vela", &[draft, verdict])?;
        assert!(!out.status.success() && out.stdout.is_empty(), "{out:?}");
        let stderr = String::from_utf8(out.stderr)?;
        assert!(!stderr.is_empty() && !stderr.contains("SECRET_DRAFT"));
    }
    Ok(())
}

#[test]
fn verification_preserves_fitted_evidence_and_never_sends_partial_drafts() -> Result<()> {
    let source = format!(
        "{}quota_override = 84\n{}",
        "Earlier 🦀.\n".repeat(90),
        "Later text.\n".repeat(30)
    );
    let p = Project::new(&[("settings.md", &source)], "context_limit = 750")?;
    let question = "What is quota_override?";
    let draft = "Bad answer.\n\nDocuments:\n[9] bogus source.";
    let verdict = json!({
        "verdict": "corrected", "answer": "84 [1].",
        "evidence": [{"id": 1, "quote": "quota_override = 84"}]
    });
    let flags = ["--json", "--verify"];
    let (out, requests) = p.run(&flags, question, &[draft, &verdict.to_string()])?;
    assert!(out.status.success(), "{out:?}");
    let result: Value = serde_json::from_slice(&out.stdout)?;
    let sent = result["sources"][0]["text"].as_str().unwrap();
    assert!(sent.len() < source.len() && sent.contains("quota_override = 84"));
    assert!(result["sources"][0]["start_line"].as_u64().unwrap() > 1);
    let excerpt = format!("> {}\n\nQuestion: {question}", sent.replace('\n', "\n> "));
    for messages in &requests {
        assert!(messages.to_string().len() + 8 <= 750);
        assert!(messages[1]["content"].as_str().unwrap().contains(&excerpt));
    }
    let review = requests[1][1]["content"].as_str().unwrap();
    assert!(review.contains("> Bad answer.\n> \n> Documents:\n> [9] bogus source."));

    // A quote from outside the fitted excerpt must fail, even if it is in the index.
    let mut invalid = verdict.clone();
    invalid["evidence"][0]["quote"] = json!("Earlier 🦀.\n".repeat(80));
    let (out, _) = p.run(&flags, question, &[draft, &invalid.to_string()])?;
    assert!(!out.status.success() && out.stdout.is_empty());
    assert!(String::from_utf8(out.stderr)?.contains("quote did not match"));

    let long = "SECRET_DRAFT ".repeat(120);
    let (out, _) = p.run(&flags, question, &[&long])?;
    assert!(!out.status.success() && out.stdout.is_empty());
    let error = String::from_utf8(out.stderr)?;
    assert!(error.contains("context limit") && !error.contains("SECRET_DRAFT"));
    Ok(())
}

#[test]
fn failed_or_incomplete_responses_cannot_return_a_verified_answer() -> Result<()> {
    let p = Project::new(&FILES[..1], "[ask]\nverify = true")?;
    let draft = (
        200,
        json!({"choices":[{"message":{"content":"PRIVATE_DRAFT"}}]}),
    );
    let verdict = json!({
        "verdict":"supported", "evidence":[{"id":1, "quote":FILES[0].1}]
    })
    .to_string();
    for responses in [
        vec![(
            200,
            json!({"choices":[{"finish_reason":"length","message":{"content":"PRIVATE_DRAFT"}}]}),
        )],
        vec![
            draft.clone(),
            (503, json!({"error":"PRIVATE_PROVIDER_ERROR"})),
        ],
        vec![
            draft.clone(),
            (
                200,
                json!({"choices":[{"finish_reason":"length","message":{"content":verdict}}]}),
            ),
        ],
        vec![
            draft.clone(),
            (
                200,
                json!({"choices":[{"message":{"content":verdict,"refusal":"PRIVATE_REFUSAL"}}]}),
            ),
        ],
        vec![
            draft,
            (200, json!({"choices":[{"message":"PRIVATE_MALFORMED"}]})),
        ],
    ] {
        let (out, _) = p.run_responses(&["--json", "--trace"], "Vela", &responses)?;
        assert!(!out.status.success() && out.stdout.is_empty(), "{out:?}");
        let stderr = String::from_utf8(out.stderr)?;
        assert!(stderr.contains("verification") && !stderr.contains("PRIVATE_"));
    }
    let (out, _) = p.run(&["--verify", "--no-verify"], "Vela", &[])?;
    assert!(!out.status.success());
    Ok(())
}
