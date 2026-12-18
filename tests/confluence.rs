//! Exercise the composed plugin, host HTTP boundary and SQLite sync through the CLI.
#![cfg(feature = "plugins")]

use std::{
    fs,
    path::Path,
    process::{Command, Output, Stdio},
    thread,
    time::Duration,
};

use anyhow::{Context, Result};
use reqwest::Url;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tempfile::{TempDir, tempdir};
use tiny_http::{Header, Method, Response, Server};

const PAT: &str = "private-test-pat";
const PRIVATE: &str = "private-gateway-details";

// Compare the decoded query pairs, including duplicates, independently of order.
fn route(path: &str) -> Url {
    let mut url = Url::parse(&format!("http://localhost{path}")).unwrap();
    let mut query = url.query_pairs().into_owned().collect::<Vec<_>>();
    query.sort();
    url.query_pairs_mut().clear().extend_pairs(query);
    url
}

struct Exchange {
    route: Url,
    status: u16,
    body: Value,
}

impl Exchange {
    fn fail(mut self, status: u16) -> Self {
        self.status = status;
        self.body = json!({"message": PRIVATE});
        self
    }
}

fn page(id: u32, version: u32) -> Value {
    json!({
        "id": id.to_string(), "type": "page", "status": "current",
        "title": format!("Planning {id}"), "space": {"key": "ENG"},
        "version": {"number": version}
    })
}

fn list(start: usize, id: u32, version: u32, more: bool) -> Exchange {
    let mut body = json!({
        "start": start, "limit": 1, "size": 1, "results": [page(id, version)], "_links": {}
    });
    if more {
        // The link signals more results. Only the host's configured REST route is trusted.
        body["_links"]["next"] = json!("/wiki/other?start=1");
    }
    Exchange {
        route: route(&format!(
            "/wiki/rest/api/content?type=page&spaceKey=ENG&status=current&expand=version,space&start={start}&limit=1"
        )),
        status: 200,
        body,
    }
}

fn detail(id: u32, version: u32, word: &str) -> Exchange {
    let mut body = page(id, version);
    body["body"] = json!({"storage": {
        "representation": "storage",
        "value": format!("<p>Deploy <strong>{word}</strong> &amp; monitor.</p>")
    }});
    Exchange {
        route: route(&format!(
            "/wiki/rest/api/content/{id}?expand=version,space,body.storage"
        )),
        status: 200,
        body,
    }
}

struct Wiki {
    dir: TempDir,
    profile: TempDir,
    server: Server,
    base: String,
}

impl Wiki {
    fn new(enabled: bool) -> Result<Self> {
        let dir = tempdir()?;
        let server = Server::http("127.0.0.1:0").unwrap();
        let base = format!("http://{}/wiki", server.server_addr());
        let component =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("plugins/confluence/confluence.wasm");
        let roots = if enabled { "[]" } else { "['docs']" };
        let opt_in = if enabled { "enabled = true" } else { "" };
        fs::write(
            dir.path().join("rag.toml"),
            format!(
                r#"
timeout_seconds = 5
[paths]
roots = {roots}
[network]
proxy = "direct"
[confluence]
{opt_in}
base_url = "{base}"
spaces = ["ENG"]
api_key_env = "TEST_CONFLUENCE_PAT"
component = {}
component_sha256 = "{:x}"
page_size = 1
max_pages = 2
[confluence.retry]
max_retries = 0
"#,
                toml::Value::String(component.display().to_string()),
                Sha256::digest(fs::read(&component)?)
            ),
        )?;
        let wiki = Self {
            dir,
            server,
            base,
            profile: tempdir()?,
        };
        if enabled {
            wiki.approve()?;
        }
        Ok(wiki)
    }

    fn approve(&self) -> Result<()> {
        let yes = self.profile.path().join("yes");
        fs::write(&yes, "yes\n")?;
        let out = self.run_with_input(
            &["plugins", "approve", "confluence"],
            vec![],
            fs::File::open(yes)?.into(),
        )?;
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        Ok(())
    }

    fn run(&self, args: &[&str], expected: Vec<Exchange>) -> Result<Output> {
        self.run_with_input(args, expected, Stdio::null())
    }

    fn run_with_input(
        &self,
        args: &[&str],
        mut expected: Vec<Exchange>,
        stdin: Stdio,
    ) -> Result<Output> {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_rust-rag"));
        cmd.current_dir(self.dir.path())
            .stdin(stdin)
            .env("XDG_CONFIG_HOME", self.profile.path())
            .env("HOME", self.profile.path())
            .env("RUST_RAG_MERGE_CONFIG", "0")
            .env_remove("RUST_RAG_CONFIG")
            .env_remove("RUST_RAG_DB")
            .env_remove("RUST_RAG_TOKENIZER")
            .env_remove("RUST_RAG_PROGRESS")
            .env_remove("TEST_CONFLUENCE_PAT")
            .args(["--config", "rag.toml", "--trace", "--json"])
            .args(args);
        if !expected.is_empty() {
            cmd.env("TEST_CONFLUENCE_PAT", PAT);
        }
        let out = thread::scope(|scope| -> Result<_> {
            let child = scope.spawn(|| cmd.output());
            while !child.is_finished() {
                let Some(req) = self.server.recv_timeout(Duration::from_millis(20))? else {
                    continue;
                };
                assert_eq!(req.method(), &Method::Get);
                let auth = req
                    .headers()
                    .iter()
                    .find(|h| h.field.equiv("Authorization"));
                assert!(auth.is_some_and(|h| h.value.as_str() == format!("Bearer {PAT}")));
                let key = route(req.url());
                let pos = expected
                    .iter()
                    .position(|e| e.route == key)
                    .context("unexpected Confluence request or duplicate fetch")?;
                let step = expected.swap_remove(pos);
                let mut reply = Response::from_string(step.body.to_string())
                    .with_header(Header::from_bytes("Content-Type", "application/json").unwrap())
                    .with_status_code(step.status);
                if step.status == 302 {
                    let location = format!("{}/redirect/{PRIVATE}", self.base);
                    reply.add_header(Header::from_bytes("Location", location).unwrap());
                }
                req.respond(reply)?;
            }
            Ok(child.join().unwrap()?)
        })?;
        for bytes in [&out.stdout, &out.stderr] {
            let text = String::from_utf8_lossy(bytes);
            assert!(
                !text.contains(PAT) && !text.contains(PRIVATE),
                "sensitive gateway data in CLI output"
            );
        }
        assert!(
            expected.is_empty(),
            "missing requests for {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        Ok(out)
    }

    fn ok(&self, args: &[&str], expected: Vec<Exchange>) -> Result<Value> {
        let out = self.run(args, expected)?;
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        Ok(serde_json::from_slice(&out.stdout)?)
    }

    fn search(&self, term: &str) -> Result<Vec<Value>> {
        let result = self.ok(&["search", term], vec![])?;
        Ok(serde_json::from_value(result["hits"].clone())?)
    }

    fn initial_sync(&self) -> Result<()> {
        let report = self.ok(
            &["index"],
            vec![
                list(0, 123, 1, true),
                list(1, 456, 1, false),
                detail(123, 1, "bluebell"),
                detail(456, 1, "tamarind"),
            ],
        )?;
        assert_eq!(report["updated"], 2);
        Ok(())
    }
}

#[test]
fn sync_is_opt_in_and_dry_run_needs_no_token() -> Result<()> {
    let local = Wiki::new(false)?;
    let docs = local.dir.path().join("docs");
    fs::create_dir(&docs)?;
    fs::write(docs.join("local.md"), "offline")?;
    assert_eq!(local.ok(&["index"], vec![])?["updated"], 1);
    let wiki = Wiki::new(true)?;
    assert_eq!(
        wiki.ok(&["index", "--dry-run"], vec![])?["files"],
        json!([])
    );
    Ok(())
}

#[test]
fn component_mismatch_is_rejected_before_credentials_or_network() -> Result<()> {
    let wiki = Wiki::new(true)?;
    let config = wiki.dir.path().join("rag.toml");
    let mut settings: toml::Table = toml::from_str(&fs::read_to_string(&config)?)?;
    settings["confluence"]["component_sha256"] = "0".repeat(64).into();
    fs::write(&config, toml::to_string(&settings)?)?;
    let out = wiki.run(&["index"], vec![])?;
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("does not match confluence.component_sha256")
    );
    Ok(())
}

#[test]
fn built_in_connector_combines_local_and_wiki_sources_until_disabled() -> Result<()> {
    let wiki = Wiki::new(false)?;
    let root = wiki.dir.path();
    let local = root.join("docs/local.md");
    fs::create_dir(root.join("docs"))?;
    fs::write(&local, "Use rosemary locally.")?;
    let config = root.join("rag.toml");
    let mut settings: toml::Table = toml::from_str(&fs::read_to_string(&config)?)?;
    let connector = settings["confluence"].as_table_mut().unwrap();
    connector.retain(|key, _| !key.starts_with("component"));
    connector.insert("enabled".into(), true.into());
    fs::write(&config, toml::to_string(&settings)?)?;

    wiki.approve()?;
    let report = wiki.ok(
        &["index"],
        vec![list(0, 123, 1, false), detail(123, 1, "bluebell")],
    )?;
    assert_eq!(report["updated"], 2);

    // All reads run without the PAT or a live connection to the wiki.
    let page = format!("{}/pages/viewpage.action?pageId=123", wiki.base);
    let status = wiki.ok(&["status", "--files"], vec![])?;
    assert_eq!(status["files"], 2);
    let sources = status["sources"].as_array().unwrap();
    assert_eq!(sources.len(), 2);
    let local_source = json!({"path": local.canonicalize()?, "chunks": 1});
    assert!(sources.contains(&local_source));
    assert!(sources.contains(&json!({"path": page, "chunks": 1})));
    assert_eq!(wiki.search("rosemary")?[0]["path"], local_source["path"]);
    assert_eq!(wiki.search("bluebell")?[0]["path"], page);

    let query = root.join("question.txt");
    fs::write(&query, "bluebell")?;
    let context = || wiki.run_with_input(&["context"], vec![], fs::File::open(&query)?.into());
    let out = context()?;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let injected: Value = serde_json::from_slice(&out.stdout)?;
    assert_eq!(injected["chunks"], 1);
    assert!(injected["context"].as_str().unwrap().contains(&page));

    // Disabling the connector invalidates the combined snapshot immediately.
    settings["confluence"]["enabled"] = false.into();
    fs::write(&config, toml::to_string(&settings)?)?;
    assert_eq!(wiki.ok(&["status"], vec![])?["settings_match"], false);
    for rejected in [wiki.run(&["search", "bluebell"], vec![])?, context()?] {
        assert!(!rejected.status.success() && rejected.stdout.is_empty());
        assert!(String::from_utf8_lossy(&rejected.stderr).contains("index settings have changed"));
    }
    assert_eq!(wiki.ok(&["index"], vec![])?["removed"], 1);
    assert_eq!(
        wiki.ok(&["status", "--files"], vec![])?["sources"],
        json!([local_source])
    );
    assert!(wiki.search("bluebell")?.is_empty());
    assert_eq!(wiki.search("rosemary")?.len(), 1);
    Ok(())
}

#[test]
fn paginated_sync_reuses_versions_and_prunes_only_after_a_complete_listing() -> Result<()> {
    let wiki = Wiki::new(true)?;
    wiki.initial_sync()?;
    assert_eq!(wiki.ok(&["status"], vec![])?["files"], 2);
    let hits = wiki.search("bluebell")?;
    assert_eq!(hits.len(), 1);
    let hit = &hits[0];
    assert_eq!(
        hit["path"],
        format!("{}/pages/viewpage.action?pageId=123", wiki.base)
    );
    let location = hit["location"].as_str().unwrap();
    assert!(location.contains("ENG") && location.contains("Planning 123"));
    let text = hit["text"].as_str().unwrap();
    assert!(text.contains("Planning 123") && text.contains("bluebell"));
    assert!(!text.contains("<strong>") && !text.contains("&amp;"));

    let same = wiki.ok(
        &["index"],
        vec![list(0, 123, 1, true), list(1, 456, 1, false)],
    )?;
    assert_eq!(same["unchanged"], 2);
    assert_eq!(same["updated"], 0);

    // The second page is no longer visible to this account.
    let changed = || vec![list(0, 123, 2, false), detail(123, 2, "cinnamon")];
    let report = wiki.ok(&["index"], changed())?;
    assert_eq!(report["updated"], 1);
    assert_eq!(report["removed"], 1);
    assert!(wiki.search("bluebell")?.is_empty());
    assert!(wiki.search("tamarind")?.is_empty());
    let current = wiki.search("cinnamon")?;
    assert_eq!(current.len(), 1);
    assert_eq!(current[0]["path"], hit["path"]);
    assert_ne!(current[0]["location"], hit["location"]);
    assert_eq!(wiki.ok(&["index", "--rebuild"], changed())?["updated"], 1);
    Ok(())
}

#[test]
fn partial_listings_redirects_and_failed_downloads_preserve_the_snapshot() -> Result<()> {
    let wiki = Wiki::new(true)?;
    wiki.initial_sync()?;
    for requests in [
        vec![list(0, 123, 1, true), list(1, 456, 1, false).fail(403)],
        vec![list(0, 123, 1, true), list(1, 456, 1, true)], // more than max_pages
        vec![list(0, 123, 1, false).fail(302)],
        vec![list(0, 123, 2, false), detail(123, 2, "").fail(503)],
    ] {
        let out = wiki.run(&["index", "--skip-errors"], requests)?;
        assert!(!out.status.success() && out.stdout.is_empty());
        assert!(!out.stderr.is_empty());
        assert_eq!(wiki.search("bluebell")?.len(), 1);
        assert_eq!(wiki.search("tamarind")?.len(), 1);
    }
    Ok(())
}
