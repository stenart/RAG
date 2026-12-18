//! Test routing entirely on loopback. The two proxy mocks respond without forwarding.
use std::{fs, process::Command, thread};

use serde_json::{Value, json};
use tempfile::tempdir;
use tiny_http::{Method, Response, Server};

fn serve(server: &Server) -> Vec<String> {
    let mut urls = Vec::new();
    for mut req in server.incoming_requests() {
        assert_eq!(req.method(), &Method::Post);
        let body: Value = serde_json::from_reader(req.as_reader()).unwrap();
        let reply = if req.url().ends_with("/v1/tokenize") {
            assert_eq!(body["text"], "bluebell");
            json!({"count":1})
        } else {
            assert_eq!(body["input"], json!(["bluebell"]));
            json!({"data":[{"index":0,"embedding":[1,0]}]})
        };
        urls.push(req.url().to_owned());
        req.respond(Response::from_string(reply.to_string()))
            .unwrap();
    }
    urls
}

#[test]
fn tokenization_and_embeddings_use_the_same_proxy_policy() {
    let servers = [(); 3].map(|_| Server::http("127.0.0.1:0").unwrap());
    let urls = servers
        .each_ref()
        .map(|s| format!("http://{}", s.server_addr()));
    let [origin, env, explicit] = urls.each_ref().map(String::as_str);
    let credentials = explicit.replace("http://", "http://user:dummy-secret@");
    let dir = tempdir().unwrap();
    fs::write(dir.path().join("input.md"), "bluebell").unwrap();
    let config = dir.path().join("rag.toml");

    for (proxy, variable, bypass, expected) in [
        (None, "HTTP_PROXY", None, env),
        (Some("system"), "ALL_PROXY", None, env),
        (Some(explicit), "HTTP_PROXY", None, explicit),
        (Some("direct"), "HTTP_PROXY", None, origin),
        (Some("system"), "http_proxy", Some("NO_PROXY"), origin),
        (Some(explicit), "HTTP_PROXY", Some("no_proxy"), origin),
        (Some(credentials.as_str()), "HTTP_PROXY", None, "reject"),
    ] {
        let network = proxy
            .map(|p| format!("[network]\nproxy='{p}'"))
            .unwrap_or_default();
        fs::write(
            &config,
            format!(
                r#"
timeout_seconds=5
[paths]
roots=["input.md"]
[retrieval]
mode="vector"
[providers.vectors]
base_url="{origin}/v1"
[embeddings]
provider="vectors"
model="demo"
tokenizer_source="remote"
{network}
"#
            ),
        )
        .unwrap();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_rust-rag"));
        // Keep the parent process and other concurrent tests untouched.
        for key in ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "NO_PROXY"] {
            cmd.env_remove(key).env_remove(key.to_ascii_lowercase());
        }
        cmd.env_remove("REQUEST_METHOD")
            .env("RUST_RAG_MERGE_CONFIG", "0")
            .env_remove("RUST_RAG_DB")
            .env_remove("RUST_RAG_TOKENIZER")
            .env_remove("RUST_RAG_CONFIG")
            .env(variable, env)
            .arg("--config")
            .arg(&config)
            .args(["index", "--rebuild"]);
        if let Some(key) = bypass {
            cmd.env(key, "127.0.0.1");
        }
        thread::scope(|scope| {
            let workers = servers.each_ref().map(|s| scope.spawn(move || serve(s)));
            let result = cmd.output();
            for s in &servers {
                s.unblock();
            }
            let out = result.unwrap();
            let stderr = String::from_utf8_lossy(&out.stderr);
            if expected == "reject" {
                assert!(!out.status.success());
                assert!(stderr.contains("proxy") && !stderr.contains("dummy-secret"));
            } else {
                assert!(out.status.success(), "{stderr}");
            }
            let prefix = if expected == origin { "" } else { origin };
            for (url, worker) in urls.iter().zip(workers) {
                let paths = worker.join().unwrap();
                if url == expected {
                    assert_eq!(
                        paths,
                        [
                            format!("{prefix}/v1/tokenize"),
                            format!("{prefix}/v1/embeddings")
                        ]
                    );
                } else {
                    assert!(paths.is_empty(), "unexpected requests to {url}: {paths:?}");
                }
            }
        });
    }
}
