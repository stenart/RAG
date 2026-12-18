//! The wrapper verifies the real CLI's Git invocation, then substitutes a local
//! file transport. No request goes to GitHub. All pages are synthetic.
#![cfg(all(unix, feature = "plugins"))]

mod common;

use std::{
    env, fs,
    io::Write,
    os::unix::fs::{PermissionsExt, symlink},
    path::Path,
    process::{Command, Stdio},
};

use anyhow::Result;
use serde_json::Value;
use tempfile::tempdir;

const PAT: &str = "wiki-test-pat";
const HEADER: &str = "eC1hY2Nlc3MtdG9rZW46d2lraS10ZXN0LXBhdA==";

fn fixture_git(repo: &Path, args: &[&str]) -> Result<()> {
    let result = Command::new("git")
        .current_dir(repo)
        .env_clear()
        .env("PATH", env::var_os("PATH").unwrap())
        .env("HOME", repo)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args([
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.org",
        ])
        .args(args)
        .output()?;
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    Ok(())
}

#[test]
fn github_wiki_is_scoped_incremental_and_preserves_a_failed_snapshot() -> Result<()> {
    let temp = tempdir()?;
    let root = temp.path().canonicalize()?;
    let project = root.join("project");
    let upstream = root.join("upstream");
    let bin = root.join("bin");
    for path in [&project, &upstream, &bin] {
        fs::create_dir(path)?;
    }
    common::install_plugin(&project, "github-wiki")?;
    fixture_git(
        &upstream,
        &["init", "--template=", "--object-format=sha1", "-b", "docs"],
    )?;
    fs::write(upstream.join("Home.md"), "bluebell")?;
    fs::write(upstream.join("Team-Guide.md"), "tamarind")?;
    fs::write(upstream.join("ignore.png"), [0, 0xff])?;
    symlink("Home.md", upstream.join("link.md"))?;
    fixture_git(&upstream, &["add", "."])?;
    fixture_git(&upstream, &["commit", "-m", "first"])?;
    let script = bin.join("git");
    fs::write(
        &script,
        r#"#!/bin/sh
set -eu
root=${0%/bin/git}
PATH=${PATH#*:}
export PATH
test "$GIT_ALLOW_PROTOCOL" = https
test "$GIT_CONFIG_NOSYSTEM" = 1
test "$GIT_TERMINAL_PROMPT" = 0
test -z "${GIT_TRACE_CURL-}${GIT_SSL_NO_VERIFY-}${WIKI_TOKEN-}"
case "$*" in *wiki-test-pat*|*eC1hY2Nl*|*github.com*) exit 12;; esac
case " $* " in
    *" fetch "*)
        test "$GIT_CONFIG_VALUE_0" = https://github.com/example/Handbook.wiki.git
        header=$(git config --get-urlmatch http.extraHeader "$GIT_CONFIG_VALUE_0")
        test "$header" = 'Authorization: Basic eC1hY2Nlc3MtdG9rZW46d2lraS10ZXN0LXBhdA=='
        if git config --get-urlmatch http.extraHeader https://github.com/example/Else.wiki.git; then exit 13; fi
        echo fetch >> "$root/log"
        if test -f "$root/deny"; then echo "$header wiki-test-pat" >&2; exit 1; fi
        export GIT_ALLOW_PROTOCOL=file GIT_CONFIG_VALUE_0="file://$root/upstream"
        ;;
    *" cat-file blob "*) echo read >> "$root/log";;
    *) test -z "${GIT_CONFIG_COUNT-}";;
esac
exec git "$@"
"#,
    )?;
    fs::set_permissions(&script, fs::Permissions::from_mode(0o700))?;
    let path = env::join_paths(
        std::iter::once(bin).chain(env::split_paths(&env::var_os("PATH").unwrap())),
    )?;
    fs::write(
        project.join("rag.toml"),
        r#"
[paths]
roots = []
[network]
proxy = "direct"
[plugins.handbook]
enabled = true
plugin = "github-wiki"
repository = "example/Handbook"
credentials.pat.env = "WIKI_TOKEN"
"#,
    )?;
    let cli = |args: &[&str], success: bool| -> Result<Value> {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_rust-rag"));
        cmd.current_dir(&project)
            .env_clear()
            .env("PATH", &path)
            .env("HOME", &root)
            .env("XDG_CONFIG_HOME", root.join("user"))
            .env("XDG_CACHE_HOME", root.join("cache"))
            .env("RUST_RAG_MERGE_CONFIG", "0")
            .env("GIT_TRACE_CURL", "1")
            .env("GIT_SSL_NO_VERIFY", "1")
            .args(["--config", "rag.toml", "--json", "--trace"])
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if args[0] == "index" {
            cmd.env("WIKI_TOKEN", PAT);
        }
        let approve = args.starts_with(&["plugins", "approve"]);
        if approve {
            cmd.stdin(Stdio::piped());
        }
        let mut child = cmd.spawn()?;
        if approve {
            child.stdin.take().unwrap().write_all(b"yes\n")?;
        }
        let output = child.wait_with_output()?;
        for bytes in [&output.stdout, &output.stderr] {
            let text = String::from_utf8_lossy(bytes);
            assert!(
                !text.contains(PAT) && !text.contains(HEADER),
                "Git credential leaked"
            );
        }
        assert_eq!(
            output.status.success(),
            success,
            "{args:?} {}",
            String::from_utf8_lossy(&output.stderr)
        );
        if success {
            Ok(serde_json::from_slice(&output.stdout)?)
        } else {
            Ok(Value::Null)
        }
    };

    cli(&["index"], false)?;
    assert!(!root.join("log").exists());
    cli(&["plugins", "approve", "handbook"], true)?;
    let first = cli(&["index"], true)?;
    assert_eq!(first["updated"], 2);
    assert_eq!(fs::read_to_string(root.join("log"))?, "fetch\nread\nread\n");
    let second = cli(&["index"], true)?;
    assert_eq!(second["unchanged"], 2);
    assert_eq!(
        fs::read_to_string(root.join("log"))?,
        "fetch\nread\nread\nfetch\n"
    );
    let search = |word| cli(&["search", word], true);
    assert_eq!(
        search("tamarind")?["hits"][0]["path"],
        "https://github.com/example/Handbook/wiki/Team-Guide"
    );
    fs::write(upstream.join("Home.md"), "cinnamon")?;
    fs::remove_file(upstream.join("Team-Guide.md"))?;
    fixture_git(&upstream, &["commit", "-am", "second"])?;
    let refresh = cli(&["index"], true)?;
    assert_eq!(refresh["updated"], 1);
    assert_eq!(refresh["removed"], 1);
    assert_eq!(search("bluebell")?["hits"].as_array().unwrap().len(), 0);
    assert_eq!(search("tamarind")?["hits"].as_array().unwrap().len(), 0);
    fs::write(root.join("deny"), "")?;
    cli(&["index"], false)?;
    assert_eq!(search("cinnamon")?["hits"].as_array().unwrap().len(), 1);
    Ok(())
}
