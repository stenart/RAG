//! Exercise the real CLI with private project and per-user approval directories.
#![cfg(feature = "plugins")]

use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Output, Stdio},
};

use anyhow::Result;
use rust_rag::{Config, plugins};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tempfile::tempdir;

struct Project {
    _temp: tempfile::TempDir,
    config: std::path::PathBuf,
    home: std::path::PathBuf,
}

impl Project {
    fn new() -> Result<Self> {
        let temp = tempdir()?;
        let root = temp.path().canonicalize()?;
        let project = root.join("project");
        fs::create_dir(&project)?;
        let config = project.join("rag.toml");
        let home = root.join("home");
        fs::create_dir(&home)?;
        Ok(Self {
            _temp: temp,
            config,
            home,
        })
    }

    fn cli(&self, args: &[&str], input: Option<&str>) -> Result<Output> {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_rust-rag"));
        cmd.current_dir(self.config.parent().unwrap())
            .env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", &self.home)
            .env("RUST_RAG_MERGE_CONFIG", "0")
            .env_remove("RUST_RAG_DB")
            .env_remove("RUST_RAG_CONFIG")
            .env_remove("RUST_RAG_TOKENIZER")
            .env("EXAMPLE_TOKEN", "test-token-never-print")
            .args(["--json", "--config", "rag.toml"])
            .args(args);
        let mut child = cmd
            .stdin(if input.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        if let Some(reply) = input {
            child.stdin.take().unwrap().write_all(reply.as_bytes())?;
        }
        let out = child.wait_with_output()?;
        for bytes in [&out.stdout, &out.stderr] {
            assert!(!String::from_utf8_lossy(bytes).contains("test-token-never-print"));
        }
        Ok(out)
    }

    fn ok(&self, args: &[&str], input: Option<&str>) -> Result<Value> {
        let out = self.cli(args, input)?;
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        Ok(serde_json::from_slice(&out.stdout)?)
    }
}

#[test]
fn explicit_config_still_needs_host_approval_and_scope_is_bound_to_instance() -> Result<()> {
    let p = Project::new()?;
    let make = |space: &str, interval: u32| {
        format!(
            r#"
[paths]
roots=[]
[plugins.docs]
enabled=true
plugin='confluence'
base_url='https://wiki.example.org/site'
spaces=['{space}']
interval_seconds={interval}
[plugins.docs.credentials.pat]
env='EXAMPLE_TOKEN'
"#
        )
    };
    fs::write(&p.config, make("ENG", 600))?;
    let inspect = ["plugins", "inspect", "docs"];
    let approve = ["plugins", "approve", "docs"];
    let summary = p.ok(&inspect, None)?;
    assert_eq!(summary["approved"], false);
    assert_eq!(summary["base_url"], "https://wiki.example.org/site");
    assert_eq!(summary["bindings"]["pat"]["env"], "EXAMPLE_TOKEN");
    assert!(
        !summary["permissions"]["http"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    p.ok(&["index", "--dry-run"], None)?;
    let blocked = p.cli(&["index"], None)?;
    assert!(!blocked.status.success());
    assert!(String::from_utf8_lossy(&blocked.stderr).contains("plugins approve docs"));
    assert!(!p.cli(&approve, Some("no\n"))?.status.success());
    assert_eq!(p.ok(&inspect, None)?["approved"], false);
    assert_eq!(p.ok(&approve, Some("yes\n"))?["approved"], true);

    fs::write(&p.config, make("ENG", 1200))?;
    assert_eq!(p.ok(&inspect, None)?["approved"], true);
    fs::write(&p.config, make("OTHER", 1200))?;
    assert_eq!(p.ok(&inspect, None)?["approved"], false);
    fs::write(&p.config, make("ENG", 1200))?;
    assert_eq!(
        p.ok(&["plugins", "revoke", "docs"], None)?["approved"],
        false
    );
    assert_eq!(p.ok(&inspect, None)?["approved"], false);
    Ok(())
}

#[test]
fn external_offline_component_needs_fresh_approval_after_a_manifest_change() -> Result<()> {
    let p = Project::new()?;
    let root = p.config.parent().unwrap();
    let pkg = Path::new(env!("CARGO_MANIFEST_DIR")).join("plugins/example");
    let file = root.join("example.wasm");
    fs::copy(pkg.join("example.wasm"), &file)?;
    let manifest = root.join("manifest.toml");
    let toml = fs::read_to_string(pkg.join("manifest.toml"))?;
    fs::write(&manifest, &toml)?;
    fs::write(
        &p.config,
        r#"
[paths]
roots=[]
[plugins.notes]
enabled=true
plugin='example'
manifest='manifest.toml'
base_url='https://example.invalid'
[plugins.notes.settings]
message='The project codename is Juniper.'
"#,
    )?;
    let inspect = ["plugins", "inspect", "notes"];
    p.ok(&["plugins", "approve", "notes"], Some("yes\n"))?;
    assert_eq!(p.ok(&["index"], None)?["updated"], 1);
    assert_eq!(
        p.ok(&["search", "Juniper"], None)?["hits"][0]["path"],
        "https://example.invalid/note"
    );
    fs::write(
        &manifest,
        format!("{toml}\nhttp = [{{ method='GET', path='documents/*' }}]"),
    )?;
    assert_eq!(p.ok(&inspect, None)?["approved"], false);
    assert!(!p.cli(&["index"], None)?.status.success());
    fs::write(&manifest, format!("{toml}\nfilesystem=true"))?;
    assert!(!p.cli(&inspect, None)?.status.success());
    fs::write(&manifest, &toml)?;
    fs::write(&file, b"tampered")?;
    let invalid = p.cli(&inspect, None)?;
    assert!(!invalid.status.success());
    assert!(String::from_utf8_lossy(&invalid.stderr).contains("component_sha256"));
    // A replacement with a valid new checksum still needs a fresh grant.
    let mut updated = toml.parse::<toml::Table>()?;
    let replacement = format!("{:x}", Sha256::digest(b"tampered"));
    updated["component_sha256"] = replacement.into();
    fs::write(&manifest, toml::to_string(&updated)?)?;
    assert_eq!(p.ok(&inspect, None)?["approved"], false);
    fs::remove_file(manifest)?;
    p.ok(&["plugins", "revoke", "notes"], None)?;
    Ok(())
}

#[test]
fn github_pat_is_repository_scoped_and_hidden_from_guest_settings() -> Result<()> {
    let p = Project::new()?;
    let settings = r#"
[plugins.articles]
plugin='github-wiki'
repository='example/manual'
enabled=true
[plugins.articles.credentials.pat]
keyring='company-git'
"#;
    fs::write(&p.config, settings)?;
    let cfg = Config::load(&p.config)?;
    let model = plugins::credential(&cfg, "articles.pat")?;
    assert_eq!(model.base_url, "https://github.com/example/manual.wiki.git");
    assert_eq!(model.api_key_keyring.as_deref(), Some("company-git"));
    let guest = plugins::instances(&cfg)?["articles"].guest_settings();
    assert_eq!(guest["repository"], "example/manual");
    assert!(!guest.to_string().contains("company-git"));
    assert!(plugins::credential(&cfg, "articles.undeclared").is_err());
    fs::write(
        &p.config,
        settings.replace("example/manual", "malformed/../path"),
    )?;
    assert!(Config::load(&p.config).is_err());
    Ok(())
}
