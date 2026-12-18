//! Exercise the real CLI scheduler. A separate profile keeps project trust
//! isolated. Unix provides SIGTERM and allows redirecting the profile safely.
#![cfg(unix)]

#[cfg(feature = "plugins")]
mod common;

use std::{
    fs,
    path::Path,
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use rust_rag::{Config, Rag, watch};
use tempfile::{TempDir, tempdir};
use tiny_http::{Response, Server};

struct Fixture(TempDir);

impl Fixture {
    fn new(config: &str) -> Result<Self> {
        let temp = tempdir()?;
        let root = temp.path();
        fs::create_dir(root.join("project"))?;
        fs::write(
            root.join("project/rag.toml"),
            format!("{config}\n[watch]\nlocal_interval_seconds=1"),
        )?;
        let f = Self(temp);
        f.trust("grant")?;
        Ok(f)
    }

    fn root(&self) -> &Path {
        self.0.path()
    }

    fn config(&self) -> Result<Config> {
        Config::load(self.root().join("project/rag.toml"))
    }

    fn cli(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_rust-rag"));
        cmd.current_dir(self.root().join("project"))
            .env_clear()
            .env("HOME", self.root().join("profile"))
            .env("XDG_CONFIG_HOME", self.root().join("profile/config"))
            .env("RUST_RAG_MERGE_CONFIG", "0")
            .arg("--json");
        cmd
    }

    fn trust(&self, action: &str) -> Result<()> {
        let output = self.cli().args(["trust", action]).output()?;
        ensure!(output.status.success(), "{output:?}");
        Ok(())
    }

    fn start(&self) -> Result<Watcher> {
        let mut cmd = self.cli();
        cmd.arg("watch")
            .stdin(Stdio::null())
            .stdout(fs::File::create(self.root().join("events"))?);
        Ok(Watcher(cmd.spawn()?))
    }

    fn events(&self) -> Result<String> {
        Ok(fs::read_to_string(self.root().join("events"))?)
    }
}

struct Watcher(Child);
impl Drop for Watcher {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn until(mut ready: impl FnMut() -> Result<bool>) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(12);
    while !ready()? {
        ensure!(Instant::now() < deadline, "timed out waiting for watch");
        thread::sleep(Duration::from_millis(50));
    }
    Ok(())
}

impl Watcher {
    fn stop(mut self) -> Result<()> {
        ensure!(
            Command::new("kill")
                .args(["-TERM", &self.0.id().to_string()])
                .status()?
                .success()
        );
        until(|| Ok(self.0.try_wait()?.is_some()))?;
        ensure!(self.0.wait()?.success());
        Ok(())
    }
}

#[test]
fn watch_tracks_edits_renames_and_deletions_and_pauses_when_trust_is_revoked() -> Result<()> {
    let f = Fixture::new("")?;
    let cfg = f.config()?;
    let root = f.root().join("project");
    let file = root.join("private.md");
    let rag = Rag::new(f.config()?)?;
    fs::write(&file, "bluebell")?;
    fs::write(root.join(".gitignore"), "ignored.md\n")?;
    fs::write(root.join("ignored.md"), "ignored")?;
    let watcher = f.start()?;
    until(|| {
        Ok(watch::status(&cfg)?
            .is_some_and(|s| s.running && s.sources.get("local").is_some_and(|l| l.documents == 1)))
    })?;
    assert_eq!(rag.search("bluebell", None)?.len(), 1);
    let mut second = Watcher(
        f.cli()
            .arg("watch")
            .stderr(Stdio::null())
            .stdout(Stdio::null())
            .spawn()?,
    );
    until(|| Ok(second.0.try_wait()?.is_some()))?;
    assert!(!second.0.wait()?.success());
    // Atomic save then rename before the next poll.
    fs::write(root.join("temp"), "cinnamon")?;
    fs::rename(root.join("temp"), &file)?;
    let renamed = root.join("new.md");
    fs::rename(&file, &renamed)?;
    until(|| {
        Ok(rag
            .search("cinnamon", None)?
            .first()
            .is_some_and(|h| h.path.ends_with("new.md")))
    })?;
    assert!(rag.search("bluebell", None)?.is_empty());
    f.trust("revoke")?;
    until(|| Ok(watch::status(&cfg)?.is_some_and(|s| s.paused)))?;
    fs::remove_file(&renamed)?;
    thread::sleep(Duration::from_millis(1100));
    assert_eq!(rag.status()?.files, 1);
    f.trust("grant")?;
    until(|| Ok(rag.status()?.files == 0))?;
    watcher.stop()?;
    assert!(!watch::status(&cfg)?.unwrap().running);
    let events = f.events()?;
    assert!(events.contains("watch_paused") && events.contains("watch_stopped"));
    assert!(!events.contains("private.md") && !events.contains("bluebell"));
    for line in events.lines() {
        let event: serde_json::Value = serde_json::from_str(line)?;
        assert!(event["event"].as_str().unwrap().starts_with("watch_"));
    }
    Ok(())
}

fn embedding_project(server: &Server) -> Result<Fixture> {
    let f = Fixture::new(&format!(
        r#"
embedding_batch_size=1
timeout_seconds=5
[network]
proxy="direct"
[retrieval]
mode="vector"
[providers.vectors]
base_url="http://{}/v1"
[embeddings]
provider="vectors"
model="mock"
"#,
        server.server_addr()
    ))?;
    fs::write(f.root().join("project/first.md"), "first")?;
    fs::write(f.root().join("project/second.md"), "second")?;
    Ok(f)
}

#[test]
fn revoking_trust_during_a_request_stops_subsequent_requests_and_publication() -> Result<()> {
    let server = Server::http("127.0.0.1:0").unwrap();
    let f = embedding_project(&server)?;
    let cfg = f.config()?;
    let watcher = f.start()?;
    let first = server
        .recv_timeout(Duration::from_secs(10))?
        .context("no embedding request")?;
    f.trust("revoke")?;
    first.respond(Response::from_string(
        r#"{"data":[{"index":0,"embedding":[1,0]}]}"#,
    ))?;
    until(|| Ok(watch::status(&cfg)?.is_some_and(|s| s.paused)))?;
    assert!(server.try_recv()?.is_none());
    assert!(!Rag::new(cfg)?.status()?.indexed);
    watcher.stop()?;
    Ok(())
}

#[cfg(feature = "plugins")]
#[test]
fn local_ticks_do_not_recontact_or_prune_an_idle_wiki() -> Result<()> {
    use serde_json::json;
    use std::io::Write;
    let server = Server::http("127.0.0.1:0").unwrap();
    let f = Fixture::new(&format!(
        r#"
timeout_seconds=5
[network]
proxy="direct"
[plugins.team]
plugin="confluence"
enabled=true
base_url="http://{}/wiki"
spaces=["OPS"]
interval_seconds=3600
[plugins.team.credentials.pat]
env="TEST_WIKI_PAT"
"#,
        server.server_addr()
    ))?;
    common::install_plugin(&f.root().join("project"), "confluence")?;
    let mut approve = f
        .cli()
        .args(["plugins", "approve", "team"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    approve.stdin.take().unwrap().write_all(b"yes\n")?;
    let out = approve.wait_with_output()?;
    ensure!(out.status.success(), "{out:?}");
    let cfg = f.config()?;
    let mut cmd = f.cli();
    cmd.arg("watch")
        .env("TEST_WIKI_PAT", "synthetic-pat")
        .stdin(Stdio::null())
        .stdout(fs::File::create(f.root().join("events"))?);
    let watcher = Watcher(cmd.spawn()?);
    let mut page = json!({"id":"42","type":"page","status":"current","title":"Runbook",
      "space":{"key":"OPS"},"version":{"number":1}});
    let list = json!({"start":0,"limit":50,"size":1,"results":[page.clone()],"_links":{}});
    page["body"] = json!({"storage":{"value":"<p>helicopter</p>"}});
    for response in [list, page] {
        let req = server
            .recv_timeout(Duration::from_secs(30))?
            .context("no wiki request")?;
        req.respond(Response::from_string(response.to_string()))?;
    }
    until(|| {
        Ok(watch::status(&cfg)?
            .is_some_and(|s| s.sources.get("team").is_some_and(|v| v.documents == 1)))
    })?;
    fs::write(f.root().join("project/local.md"), "saxophone")?;
    until(|| Ok(watch::status(&cfg)?.is_some_and(|s| s.sources["local"].documents == 1)))?;
    let state = watch::status(&cfg)?.unwrap();
    let wiki = &state.sources["team"];
    assert_eq!(wiki.next_refresh, wiki.last_success.unwrap() + 3600);
    let rag = Rag::new(cfg)?;
    assert_eq!(rag.search("helicopter", None)?.len(), 1);
    assert_eq!(rag.search("saxophone", None)?.len(), 1);
    watcher.stop()?;
    assert!(server.try_recv()?.is_none());
    let events = f.events()?;
    assert!(!events.contains("synthetic-pat") && !events.contains("helicopter"));
    Ok(())
}

#[test]
fn provider_failure_honors_retry_after_and_resumes_only_the_failed_embedding() -> Result<()> {
    let server = Server::http("127.0.0.1:0").unwrap();
    let f = embedding_project(&server)?;
    let cfg = f.config()?;
    let watcher = f.start()?;
    let mut received = vec![];
    let mut failed_at = Instant::now();
    for attempt in 0..3 {
        let mut req = server
            .recv_timeout(Duration::from_secs(12))?
            .context("expected embedding request")?;
        let body: serde_json::Value = serde_json::from_reader(req.as_reader())?;
        received.push(body["input"][0].as_str().unwrap().to_owned());
        if attempt == 1 {
            failed_at = Instant::now();
            req.respond(
                Response::from_string("sensitive upstream message")
                    .with_header(tiny_http::Header::from_bytes("Retry-After", "2").unwrap())
                    .with_status_code(429),
            )?;
            until(|| {
                Ok(watch::status(&cfg)?
                    .is_some_and(|s| s.sources.get("local").is_some_and(|l| l.failures == 1)))
            })?;
            assert!(!Rag::new(f.config()?)?.status()?.indexed);
            assert!(rust_rag::checkpoint::status(&cfg)?.is_none());
        } else {
            if attempt == 2 {
                assert!(failed_at.elapsed() >= Duration::from_secs(2));
            }
            req.respond(Response::from_string(
                r#"{"data":[{"index":0,"embedding":[1,0]}]}"#,
            ))?;
        }
    }
    assert_eq!(received, ["first", "second", "second"]);
    until(|| Ok(watch::status(&cfg)?.is_some_and(|s| s.sources["local"].documents == 2)))?;
    watcher.stop()?;
    let events = f.events()?;
    assert!(!events.contains("sensitive upstream"));
    assert!(
        events.contains("watch_error")
            && events.contains("\"resumed\":true")
            && events.contains("\"recovered_vectors\":1")
    );
    Ok(())
}
