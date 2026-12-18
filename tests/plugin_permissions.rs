//! Exercise the real CLI with private project and per-user approval directories.
#![cfg(feature = "plugins")]

mod common;

use std::{
    fs,
    io::Write,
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
fn directory_listing_is_independent_of_enablement_and_reports_bad_packages() -> Result<()> {
    let p = Project::new()?;
    let root = p.config.parent().unwrap();
    let packages = root.join("custom path");
    fs::write(
        &p.config,
        r#"
[paths]
plugins = "custom path/plugins"
[plugins.docs]
enabled = true
plugin = "confluence"
base_url = "https://docs.invalid"
spaces = ["ENG"]
[plugins.support]
enabled = true
plugin = "confluence"
base_url = "https://docs.invalid"
spaces = ["SUP"]
[plugins.support.credentials.pat]
env = "EXAMPLE_TOKEN"
[plugins.wiki]
enabled = true
plugin = "github-wiki"
repository = "example/wiki"
[plugins.inactive]
plugin = "example"
"#,
    )?;
    // Installing to the default path cannot override a configured directory.
    common::install_plugin(root, "confluence")?;
    let inspect = ["plugins", "inspect", "docs"];
    let absent = p.cli(&inspect, None)?;
    assert!(!absent.status.success());
    assert!(String::from_utf8_lossy(&absent.stderr).contains("paths.plugins"));
    let empty = p.ok(&["plugins"], None)?;
    assert_eq!(empty["available"], serde_json::json!([]));
    assert_eq!(empty["errors"].as_array().unwrap().len(), 3);
    // Move the unneeded package outside the document root.
    fs::rename(root.join("plugins"), p.home.join("unused"))?;
    for id in ["example", "github-wiki", "confluence"] {
        common::install_plugin(&packages, id)?;
    }
    let catalog = p.ok(&["plugins", "list"], None)?;
    assert_eq!(catalog, p.ok(&["plugins"], None)?);
    assert_eq!(catalog["errors"], serde_json::json!([]));
    assert_eq!(catalog["available"][0]["id"], "confluence");
    assert_eq!(
        catalog["available"][0]["credentials"]["pat"]["required"],
        true
    );
    assert_eq!(catalog["available"][1]["id"], "example");
    assert_eq!(catalog["available"][2]["id"], "github-wiki");
    assert_eq!(catalog["plugins"][0]["name"], "docs");
    assert_eq!(catalog["plugins"][0]["approved"], false);
    assert_eq!(catalog["plugins"][1]["name"], "support");
    assert_eq!(catalog["plugins"][3]["enabled"], false);
    let list = p.ok(&["credential"], None)?;
    assert_eq!(list, p.ok(&["credential", "list"], None)?);
    let slots = list["credentials"].as_array().unwrap();
    let slot = |name| slots.iter().find(|t| t["target"] == name).unwrap();
    assert_eq!(slot("docs.pat")["settable"], true);
    assert_eq!(slot("support.pat")["source"], "env");
    assert_eq!(slot("support.pat")["settable"], false);
    assert_eq!(slot("wiki.pat")["required"], false);
    assert_eq!(slot("wiki.pat")["source"], "unbound");
    assert_eq!(
        p.ok(&["index", "--dry-run"], None)?["files"],
        serde_json::json!([])
    );
    // Invalid packages never shadow healthy instances or trigger a fallback.
    fs::write(
        packages.join("plugins/confluence/confluence.wasm"),
        b"broken",
    )?;
    let catalog = p.ok(&["plugins"], None)?;
    assert_eq!(catalog["available"].as_array().unwrap().len(), 2);
    assert!(catalog["errors"].to_string().contains("component_sha256"));
    assert!(!p.cli(&inspect, None)?.status.success());
    assert!(
        p.ok(&["credential"], None)?["credentials"]
            .to_string()
            .contains("wiki.pat")
    );
    Ok(())
}

#[test]
fn two_instances_can_share_a_component_document_id_and_citation_url() -> Result<()> {
    let p = Project::new()?;
    common::install_plugin(p.config.parent().unwrap(), "example")?;
    let config = r#"
[paths]
roots = []
[plugins.alpha]
enabled = true
plugin = "example"
base_url = "https://example.invalid"
settings.message = "Juniper"
[plugins.beta]
enabled = true
plugin = "example"
base_url = "https://example.invalid"
settings.message = "Hawthorn"
"#;
    fs::write(&p.config, config)?;
    p.ok(&["plugins", "approve", "alpha"], Some("yes\n"))?;
    assert_eq!(
        p.ok(&["plugins", "inspect", "beta"], None)?["approved"],
        false
    );
    let beta = ["plugins", "approve", "beta"];
    p.ok(&beta, Some("yes\n"))?;
    assert_eq!(p.ok(&["index"], None)?["updated"], 2);
    assert_eq!(p.ok(&["index"], None)?["unchanged"], 2);
    for word in ["Juniper", "Hawthorn"] {
        assert_eq!(
            p.ok(&["search", word], None)?["hits"][0]["path"],
            "https://example.invalid/note"
        );
    }
    p.ok(&["snapshot", "shared.sqlite3"], None)?;
    fs::write(&p.config, config.replace("Hawthorn", "Chestnut"))?;
    assert_eq!(
        p.ok(&["plugins", "inspect", "alpha"], None)?["approved"],
        true
    );
    assert_eq!(
        p.ok(&["plugins", "inspect", "beta"], None)?["approved"],
        false
    );
    p.ok(&beta, Some("yes\n"))?;
    let report = p.ok(&["index"], None)?;
    assert_eq!(report["unchanged"], 1);
    assert_eq!(report["updated"], 1);
    assert_eq!(
        p.ok(&["search", "Hawthorn"], None)?["hits"],
        serde_json::json!([])
    );
    assert_eq!(
        p.ok(&["search", "Juniper"], None)?["hits"][0]["path"],
        "https://example.invalid/note"
    );
    assert_eq!(
        p.ok(&["search", "Chestnut"], None)?["hits"][0]["path"],
        "https://example.invalid/note"
    );
    Ok(())
}

#[test]
fn explicit_config_still_needs_host_approval_and_scope_is_bound_to_instance() -> Result<()> {
    let p = Project::new()?;
    common::install_plugin(p.config.parent().unwrap(), "confluence")?;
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
    let stale = p.cli(
        &[
            "plugins",
            "approve",
            "docs",
            "--review-digest",
            summary["digest"].as_str().unwrap(),
        ],
        Some("yes\n"),
    )?;
    assert!(!stale.status.success());
    assert!(String::from_utf8_lossy(&stale.stderr).contains("changed since inspection"));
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
    let pkg = common::install_plugin(&root.join("manual"), "example")?;
    let file = pkg.join("example.wasm");
    let manifest = pkg.join("manifest.toml");
    let toml = fs::read_to_string(&manifest)?;
    fs::write(
        &p.config,
        r#"
[paths]
roots=[]
[plugins.notes]
enabled=true
plugin='example'
manifest='manual/plugins/example/manifest.toml'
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
    let replacement = hex::encode(Sha256::digest(b"tampered"));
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
    common::install_plugin(p.config.parent().unwrap(), "github-wiki")?;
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
