//! Exercise cache behavior across separate CLI processes with a loopback provider.
use std::{fs, process::Command, thread};

use rusqlite::Connection;
use rust_rag::{Config, cache};
use serde_json::{Value, json};
use tempfile::{TempDir, tempdir};
use tiny_http::{Response, Server};

const SECRET: &str = "private-key-123456";
const DOCUMENT: &str = "private document from the corpus";
const QUESTION: &str = "confidential query";
const ENABLED: &str = "[cache]\nenabled=true\npath='data/cache.sqlite3'";

struct Project {
    dir: TempDir,
    server: Server,
}

impl Project {
    fn new() -> Self {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("doc.md"), DOCUMENT).unwrap();
        Self {
            dir,
            server: Server::http("127.0.0.1:0").unwrap(),
        }
    }

    fn configure(&self, cache: &str, extra: &str) -> Config {
        let addr = self.server.server_addr();
        let file = self.dir.path().join("rag.toml");
        fs::write(
            &file,
            format!(
                r#"
{cache}
[paths]
roots = ["doc.md"]
database = "data/index.sqlite3"
[network]
proxy = "direct"
[retrieval]
mode = "vector"
[providers.vectors]
base_url = "http://{addr}/embed/v1"
api_key_env = "TEST_EMBED_KEY"
[embeddings]
provider = "vectors"
model = "test-embed"
tokenizer_source = "remote"
{extra}
"#
            ),
        )
        .unwrap();
        Config::load(file).unwrap()
    }

    fn run(&self, args: &[&str], key: &str) -> (Result<Value, String>, Vec<String>) {
        thread::scope(|scope| {
            let mock = scope.spawn(|| {
                let mut routes = vec![];
                for mut req in self.server.incoming_requests() {
                    let body: Value = serde_json::from_reader(req.as_reader()).unwrap();
                    routes.push(req.url().to_owned());
                    let reply = match req.url() {
                        "/embed/v1/tokenize" | "/other/tokenize" => {
                            let count = match body["text"].as_str() {
                                Some("too long") => 10,
                                Some("invalid count") => 0,
                                _ => 4,
                            };
                            json!({"count": count, "max_model_len":8})
                        }
                        "/embed/v1/embeddings" => {
                            let rows: Vec<_> = body["input"]
                                .as_array()
                                .unwrap()
                                .iter()
                                .enumerate()
                                .map(|(i, text)| {
                                    let vector = match text.as_str() {
                                        Some("invalid vector") => [0, 0],
                                        Some("XYZ") => [0, 1],
                                        Some("ABC") => [1, 0],
                                        _ => [3, 4],
                                    };
                                    json!({"index":i, "embedding":vector})
                                })
                                .collect();
                            json!({"data":rows})
                        }
                        "/rank/v1/tokenize" => json!({"count":2,"max_model_len":12}),
                        "/rank/v1/rerank" => json!({"results":[{"index":0,"relevance_score":0.9}]}),
                        path => panic!("unexpected path {path}"),
                    };
                    req.respond(Response::from_string(reply.to_string()))
                        .unwrap();
                }
                routes
            });
            let out = Command::new(env!("CARGO_BIN_EXE_rust-rag"))
                .env("RUST_RAG_MERGE_CONFIG", "0")
                .env_remove("RUST_RAG_DB")
                .env_remove("RUST_RAG_TOKENIZER")
                .env("TEST_EMBED_KEY", key)
                .arg("--config")
                .arg(self.dir.path().join("rag.toml"))
                .arg("--json")
                .args(args)
                .output()
                .unwrap();
            self.server.unblock();
            let result = if out.status.success() {
                Ok(serde_json::from_slice(&out.stdout).unwrap())
            } else {
                Err(String::from_utf8_lossy(&out.stderr).into_owned())
            };
            (result, mock.join().unwrap())
        })
    }

    fn ok(&self, args: &[&str]) -> (Value, Vec<String>) {
        let (result, calls) = self.run(args, SECRET);
        (result.unwrap(), calls)
    }
}

#[test]
fn opt_in_hits_are_persistent_private_and_isolated_from_the_index() {
    let p = Project::new();
    let cfg = p.configure("", "");
    assert!(!cache::stats(&cfg).unwrap().enabled);
    assert_eq!(cache::clear(&cfg).unwrap(), 0);
    assert_eq!(p.ok(&["index"]).1.len(), 2);
    assert!(!cache::path(&cfg).exists());

    let cfg = p.configure(ENABLED, "");
    let file = cache::path(&cfg);
    assert_eq!(
        file,
        cfg.paths.database.parent().unwrap().join("cache.sqlite3")
    );
    assert_eq!(p.ok(&["index", "--rebuild"]).1.len(), 2);
    let search = &["search", QUESTION];
    let (hits, calls) = p.ok(search);
    assert_eq!(calls, ["/embed/v1/tokenize", "/embed/v1/embeddings"]);
    let (cached, calls) = p.ok(search);
    assert!(calls.is_empty());
    assert_eq!(cached, hits);
    let stats = p.ok(&["cache", "stats"]).0;
    assert_eq!(stats["embeddings"], 2);
    assert_eq!(stats["token_counts"], 2);
    let bytes = fs::read(&file).unwrap();
    for secret in [SECRET, DOCUMENT, QUESTION] {
        assert!(!bytes.windows(secret.len()).any(|w| w == secret.as_bytes()));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(file.metadata().unwrap().permissions().mode() & 0o077, 0);
    }
    assert_eq!(p.ok(&["index", "--rebuild"]).1.len(), 2);
    assert_eq!(p.ok(search).1.len(), 2, "stale query survived rebuild");
    assert_eq!(p.ok(&["cache", "clear"]).0["cleared"], 4);
    assert_eq!(cache::stats(&cfg).unwrap().embeddings, 0);
    assert_eq!(p.ok(search).0, hits);
}

#[test]
fn mixed_hits_misses_and_repeats_keep_each_vectors_original_position() {
    let p = Project::new();
    p.configure(ENABLED, "[chunking]\nsize=3\noverlap=0");
    let file = p.dir.path().join("doc.md");
    fs::write(&file, "XYZ").unwrap();
    p.ok(&["index"]);
    fs::write(&file, "ABCXYZDEFABC").unwrap();
    let (report, calls) = p.ok(&["index"]);
    assert_eq!(report["chunks"], 4);
    // Two new unique texts fit one eight-token embedding request.
    assert_eq!(
        calls,
        [
            "/embed/v1/tokenize",
            "/embed/v1/tokenize",
            "/embed/v1/embeddings"
        ]
    );
    let (results, calls) = p.ok(&["search", "XYZ"]);
    assert!(calls.is_empty());
    assert_eq!(results["hits"][0]["text"], "XYZ");
    assert_eq!(results["hits"][1]["text"], "DEF");
    assert_eq!(p.ok(&["search", "ABC"]).0["hits"][0]["text"], "ABC");
}

#[test]
fn cached_remote_limits_and_lower_configured_limits_are_enforced() {
    let p = Project::new();
    p.configure(ENABLED, "");
    p.ok(&["index"]);
    p.ok(&["search", QUESTION]);
    for expected in [1, 0] {
        let (err, calls) = p.run(&["search", "too long"], SECRET);
        assert!(err.unwrap_err().contains("10 > 8"));
        assert_eq!(calls.len(), expected);
    }
    p.configure(ENABLED, "context_limit=3");
    let (err, calls) = p.run(&["search", QUESTION], SECRET);
    assert!(err.unwrap_err().contains("4 > 3"));
    assert!(calls.is_empty());
}

#[test]
fn changing_identity_or_tokenizer_and_corrupt_entries_force_fresh_calls() {
    let p = Project::new();
    let cfg = p.configure(ENABLED, "");
    p.ok(&["index"]);
    let query = &["search", QUESTION];
    p.ok(query);
    let (result, calls) = p.run(query, "another-account");
    result.unwrap();
    assert_eq!(calls.len(), 2);
    p.configure(ENABLED, "tokenize_endpoint='/other/tokenize'");
    assert_eq!(p.ok(query).1, ["/other/tokenize", "/embed/v1/embeddings"]);
    let db = Connection::open(cache::path(&cfg)).unwrap();
    db.execute("UPDATE entries SET value=zeroblob(length(value))", [])
        .unwrap();
    assert_eq!(p.ok(query).1.len(), 2);
    assert!(p.ok(query).1.is_empty());
}

#[test]
fn invalid_responses_are_never_reused() {
    let p = Project::new();
    p.configure(ENABLED, "");
    p.ok(&["index"]);
    for _ in 0..2 {
        let (result, calls) = p.run(&["search", "invalid count"], SECRET);
        assert!(result.unwrap_err().contains("zero tokens"));
        assert_eq!(calls, ["/embed/v1/tokenize"]);
        let (result, calls) = p.run(&["search", "invalid vector"], SECRET);
        assert!(result.unwrap_err().contains("zero-length embedding"));
        assert_eq!(calls.last().unwrap(), "/embed/v1/embeddings");
    }
}

#[test]
fn bounded_capacity_and_expiry_apply_to_vectors_and_token_counts_together() {
    let p = Project::new();
    let cfg = p.configure(&format!("{ENABLED}\nmax_entries=2\nttl_seconds=60"), "");
    p.ok(&["index"]);
    p.ok(&["search", QUESTION]);
    let stats = cache::stats(&cfg).unwrap();
    assert_eq!((stats.embeddings, stats.token_counts), (1, 1));
    assert!(p.ok(&["search", QUESTION]).1.is_empty());
    assert_eq!(p.ok(&["search", DOCUMENT]).1.len(), 2);
    let db = Connection::open(cache::path(&cfg)).unwrap();
    db.execute("UPDATE entries SET created=created-100", [])
        .unwrap();
    assert_eq!(cache::stats(&cfg).unwrap().expired, 2);
    assert_eq!(p.ok(&["search", DOCUMENT]).1.len(), 2);
    assert_eq!(cache::stats(&cfg).unwrap().expired, 0);
}

#[test]
fn reranker_reuses_token_counts_and_always_rescores() {
    let p = Project::new();
    p.configure(
        ENABLED,
        &format!(
            r#"
[providers.rank]
base_url = "http://{}/rank/v1"
[reranker]
provider = "rank"
enabled = true
model = "rank"
tokenizer_source = "remote"
"#,
            p.server.server_addr()
        ),
    );
    p.ok(&["index"]);
    let query = &["search", QUESTION];
    let (_, calls) = p.ok(query);
    assert_eq!(
        calls.iter().filter(|s| *s == "/rank/v1/tokenize").count(),
        2
    );
    assert_eq!(p.ok(query).1, ["/rank/v1/rerank"]);
}

#[test]
fn cache_commands_refuse_other_databases_and_validate_settings() {
    let dir = tempdir().unwrap();
    let file = dir.path().join("rag.toml");
    for invalid in [
        "max_entries=0",
        "ttl_seconds=0",
        "path='.rust-rag/index.sqlite3'",
        "path='.rust-rag/index.sqlite3-wal'",
        "path='cache.sqlite3'\n[paths]\ndatabase='cache.sqlite3-journal'",
    ] {
        fs::write(&file, format!("[cache]\n{invalid}")).unwrap();
        assert!(Config::load(&file).is_err());
    }
    fs::write(&file, ENABLED).unwrap();
    let cfg = Config::load(file).unwrap();
    assert_eq!(cache::stats(&cfg).unwrap().embeddings, 0);
    assert_eq!(cache::clear(&cfg).unwrap(), 0);
    assert!(!cache::path(&cfg).exists());
    fs::create_dir(dir.path().join("data")).unwrap();
    let db = Connection::open(cache::path(&cfg)).unwrap();
    db.execute_batch("CREATE TABLE entries(value); INSERT INTO entries VALUES (42)")
        .unwrap();
    assert!(cache::stats(&cfg).is_err());
    assert!(cache::clear(&cfg).is_err());
    let value: i64 = db
        .query_row("SELECT value FROM entries", [], |r| r.get(0))
        .unwrap();
    assert_eq!(value, 42);
}
