//! End-to-end tests through an installed WAC component and a local Data Center API.
//! An unexpected HTTP request (including redundant downloads) fails the test.
#![cfg(feature = "plugins")]

mod common;

use std::{
    fs,
    io::Write,
    process::{Command, Output, Stdio},
    thread,
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use reqwest::Url;
use serde_json::{Value, json};
use tempfile::{TempDir, tempdir};
use tiny_http::{Method, Response, Server};

const PAT: &str = "synthetic-wiki-token";
const PRIVATE: &str = "private-upstream-error";
const PDF: &[u8] = include_bytes!("fixtures/handbook.pdf");
const DOCX: &[u8] = include_bytes!("fixtures/team.docx");
const XLSX: &[u8] = include_bytes!("fixtures/plans.xlsx");

struct Reply {
    route: Url,
    body: Vec<u8>,
    code: u16,
}

fn route(path: &str) -> Url {
    let mut url = Url::parse(&format!("http://localhost{path}")).unwrap();
    let mut fields = url.query_pairs().into_owned().collect::<Vec<_>>();
    fields.sort();
    url.query_pairs_mut().clear().extend_pairs(fields);
    url
}

impl Reply {
    fn json(path: &str, body: Value) -> Self {
        Self {
            route: route(path),
            body: body.to_string().into_bytes(),
            code: 200,
        }
    }

    fn fail(mut self, code: u16) -> Self {
        self.code = code;
        self.body = PRIVATE.as_bytes().to_vec();
        self
    }
}

fn page(version: u32) -> Value {
    json!({
        "id":"42","type":"page","status":"current","title":"Runbook",
        "space":{"key":"OPS"},"version":{"number":version}
    })
}

fn listing(version: u32) -> Reply {
    Reply::json(
        "/team/rest/api/content?type=page&spaceKey=OPS&status=current&expand=version,space&start=0&limit=50",
        json!({"start":0,"limit":50,"size":1,"results":[page(version)],"_links":{}}),
    )
}

fn detail(version: u32) -> Reply {
    let mut body = page(version);
    body["body"] = json!({"storage":{"value":format!("<p>current revision {version}</p>")}});
    Reply::json(
        "/team/rest/api/content/42?expand=version,space,body.storage",
        body,
    )
}

fn attachment(id: u32, version: u32, name: &str, size: usize) -> Value {
    json!({
        "id":id.to_string(),"type":"attachment","status":"current","title":name,
        "container":page(1), "version":{"number":version},
        "extensions":{"fileSize":size},
        "_links":{"download":"https://untrusted.invalid/leak"}
    })
}

fn files(rows: &[Value]) -> Reply {
    Reply::json(
        "/team/rest/api/content/search?cql=type%3Dattachment%20AND%20space%3D%22OPS%22&expand=container,version&start=0&limit=50",
        json!({"start":0,"limit":50,"size":rows.len(),"results":rows,"_links":{}}),
    )
}

fn metadata(row: &Value) -> Reply {
    let id = row["id"].as_str().unwrap();
    Reply::json(
        &format!("/team/rest/api/content/{id}?expand=container,version"),
        row.clone(),
    )
}

fn download(name: &str, version: u32, body: &[u8]) -> Reply {
    Reply {
        route: route(&format!(
            "/team/download/attachments/42/{name}?version={version}"
        )),
        body: body.to_vec(),
        code: 200,
    }
}

struct Site {
    dir: TempDir,
    server: Server,
}

impl Site {
    fn new() -> Result<Self> {
        let dir = tempdir()?;
        let project = dir.path().join("project");
        fs::create_dir(&project)?;
        common::install_plugin(&project, "confluence")?;
        let server = Server::http("127.0.0.1:0").unwrap();
        fs::write(
            project.join("rag.toml"),
            format!(
                r#"
timeout_seconds = 5
[paths]
roots = []
[network]
proxy = "direct"
[plugins.site]
plugin = "confluence"
enabled = true
base_url = "http://{}/team"
spaces = ["OPS"]
[plugins.site.credentials.pat]
env = "TEST_WIKI_PAT"
[plugins.site.attachments]
enabled = true
max_bytes = 8192
[plugins.site.retry]
initial_delay_seconds = 0
max_delay_seconds = 0
max_retries = 2
"#,
                server.server_addr()
            ),
        )?;
        let site = Self { dir, server };
        let mut approval = site
            .cli()
            .args(["plugins", "approve", "site"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        approval.stdin.take().unwrap().write_all(b"yes\n")?;
        let output = approval.wait_with_output()?;
        ensure!(
            output.status.success(),
            "approval failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(site)
    }

    fn cli(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_rust-rag"));
        command
            .current_dir(self.dir.path().join("project"))
            .env("XDG_CONFIG_HOME", self.dir.path().join("config"))
            .env("HOME", self.dir.path())
            .env("RUST_RAG_MERGE_CONFIG", "0")
            .env_remove("RUST_RAG_CONFIG")
            .env_remove("RUST_RAG_DB")
            .env_remove("RUST_RAG_TOKENIZER")
            .env_remove("TEST_WIKI_PAT")
            .args(["--config", "rag.toml", "--json", "--trace"]);
        command
    }

    fn run(&self, args: &[&str], mut expected: Vec<Reply>) -> Result<Output> {
        let mut command = self.cli();
        if !expected.is_empty() {
            command.env("TEST_WIKI_PAT", PAT);
        }
        let output = thread::scope(|scope| -> Result<_> {
            let client = scope.spawn(|| command.args(args).output());
            while !client.is_finished() {
                let Some(request) = self.server.recv_timeout(Duration::from_millis(20))? else {
                    continue;
                };
                assert_eq!(request.method(), &Method::Get);
                assert!(
                    request
                        .headers()
                        .iter()
                        .any(|h| h.field.equiv("Authorization")
                            && h.value.as_str() == format!("Bearer {PAT}"))
                );
                let url = route(request.url());
                let index = expected
                    .iter()
                    .position(|r| r.route == url)
                    .with_context(|| format!("unexpected or duplicate request to {url}"))?;
                let reply = expected.remove(index);
                request.respond(Response::from_data(reply.body).with_status_code(reply.code))?;
            }
            Ok(client.join().unwrap()?)
        })?;
        for bytes in [&output.stdout, &output.stderr] {
            let text = String::from_utf8_lossy(bytes);
            assert!(
                !text.contains(PAT) && !text.contains(PRIVATE),
                "sensitive data in CLI output"
            );
        }
        ensure!(
            expected.is_empty(),
            "{} expected requests missing for {args:?}: {}",
            expected.len(),
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(output)
    }

    fn ok(&self, args: &[&str], expected: Vec<Reply>) -> Result<Value> {
        let out = self.run(args, expected)?;
        ensure!(
            out.status.success(),
            "CLI error: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        Ok(serde_json::from_slice(&out.stdout)?)
    }

    fn search(&self, query: &str) -> Result<Vec<Value>> {
        let out = self.ok(&["search", query], vec![])?;
        Ok(serde_json::from_value(out["hits"].clone())?)
    }
}

impl Drop for Site {
    fn drop(&mut self) {
        let _ = self.cli().args(["plugins", "revoke", "site"]).output();
    }
}

#[test]
fn incremental_downloads_use_final_revisions_and_reuse_all_document_readers() -> Result<()> {
    let site = Site::new()?;
    let pdf = attachment(10, 1, "Review Guide.pdf", PDF.len());
    let doc1 = attachment(11, 1, "Team.DOCX", DOCX.len());
    let doc2 = attachment(11, 2, "Team.DOCX", DOCX.len());
    let book = attachment(12, 1, "Plans.xlsx", XLSX.len());
    let oversized = attachment(13, 1, "Huge.pdf", 8193);
    let initial = [pdf.clone(), doc1, book.clone(), oversized.clone()];
    let report = site.ok(
        &["index"],
        vec![
            listing(1),
            files(&initial),
            detail(1).fail(503),
            // The page changed during the sync. Only this ID is retried.
            detail(2),
            detail(2),
            metadata(&pdf),
            download("Review%20Guide.pdf", 1, PDF),
            // Attachment changed without another parent page edit.
            metadata(&doc2).fail(409),
            metadata(&doc2),
            metadata(&doc2),
            download("Team.DOCX", 2, DOCX),
            metadata(&book),
            download("Plans.xlsx", 1, XLSX),
        ],
    )?;
    assert_eq!(report["updated"], 4);
    for (term, name, location) in [
        ("rollback", "Review Guide.pdf", "page 3"),
        ("Final", "Team.DOCX", "document body"),
        ("Berne", "Plans.xlsx", "sheet Q2"),
    ] {
        let hits = site.search(term)?;
        let hit = hits.first().context("missing attachment text")?;
        assert!(
            hit["path"]
                .as_str()
                .unwrap()
                .contains("viewpageattachments.action?pageId=42#attachment-")
        );
        let label = hit["location"].as_str().unwrap();
        assert!(
            label.contains(name) && label.contains(location) && label.contains("Runbook"),
            "{label}"
        );
    }
    let unchanged = [pdf, doc2, book.clone(), oversized];
    let report = site.ok(&["index"], vec![listing(2), files(&unchanged)])?;
    assert_eq!(report["updated"], 0);

    // Replacing a readable attachment with broken data removes its stale text.
    let broken = attachment(11, 3, "Team.DOCX", 3);
    let remaining = [broken.clone(), book];
    let report = site.ok(
        &["index"],
        vec![
            listing(2),
            files(&remaining),
            metadata(&broken),
            download("Team.DOCX", 3, b"bad"),
        ],
    )?;
    assert!(!report["skipped"].as_array().unwrap().is_empty());
    assert!(site.search("Final")?.is_empty());
    assert!(site.search("rollback")?.is_empty());
    assert!(!site.search("Berne")?.is_empty());
    // The failed revision is remembered until it changes.
    site.ok(&["index"], vec![listing(2), files(&remaining)])?;
    Ok(())
}

#[test]
fn failed_revision_retries_and_auth_failures_preserve_other_work_for_resume() -> Result<()> {
    let site = Site::new()?;
    let row = |v| attachment(10, v, "Manual.pdf", PDF.len());
    let failed = site.run(
        &["index"],
        vec![
            listing(1),
            files(&[row(1)]),
            detail(1),
            metadata(&row(2)),
            metadata(&row(3)),
            metadata(&row(4)),
        ],
    )?;
    assert!(!failed.status.success());
    assert!(String::from_utf8_lossy(&failed.stderr).contains("--resume"));
    // The completed page is in the checkpoint, not published yet.
    assert_ne!(site.ok(&["status"], vec![])?["indexed"], true);
    let inventory = || vec![listing(1), files(&[row(4)])];
    let mut requests = inventory();
    requests.extend([metadata(&row(4)), download("Manual.pdf", 4, PDF)]);
    site.ok(&["index", "--resume"], requests)?;
    assert!(!site.search("rollback")?.is_empty());
    let rejected = site.run(
        &["index"],
        vec![listing(1), files(&[row(5)]), metadata(&row(5)).fail(403)],
    )?;
    assert!(!rejected.status.success());
    assert!(!site.search("rollback")?.is_empty());
    Ok(())
}
