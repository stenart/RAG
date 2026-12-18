//! Build source plugins, link components with WAC and update sibling manifests.
use std::{
    env, fs,
    path::Path,
    process::{Command, Stdio},
};

use anyhow::{Context, Result, ensure};
use serde_json::Value;
use sha2::{Digest, Sha256};
use wac_graph::{
    CompositionGraph, EncodeOptions, PackageId,
    types::{ItemKind, Package},
};
use wit_component::ComponentEncoder;

const SOURCE: &str = "rust-rag:source/source@1.0.0";
const HOST: &str = "rust-rag:source/host@1.0.0";

// Panic locations in dependencies can otherwise embed a developer's home path
// even when debuginfo is stripped. Cargo's encoded form also handles spaces.
fn guest_flags(root: &Path) -> String {
    let mut flags = env::var("CARGO_ENCODED_RUSTFLAGS").unwrap_or_else(|_| {
        env::var("RUSTFLAGS")
            .unwrap_or_default()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join("\x1f")
    });
    let cargo_home = env::var("CARGO_HOME").unwrap_or_else(|_| env!("CARGO_HOME").into());
    for (from, to) in [
        (root.display().to_string(), "/plugin"),
        (cargo_home, "/cargo"),
    ] {
        if !flags.is_empty() {
            flags.push('\x1f');
        }
        flags.push_str(&format!("--remap-path-prefix={from}={to}"));
    }
    flags
}

fn build_guests(root: &Path) -> Result<Vec<Value>> {
    // Let Cargo resolve the actual output paths, including a custom target directory.
    let output = Command::new(env::var_os("CARGO").unwrap_or_else(|| "cargo".into()))
        .env("CARGO_ENCODED_RUSTFLAGS", guest_flags(root))
        .args(["build", "--locked", "--release", "--manifest-path"])
        .arg(root.join("Cargo.toml"))
        .args([
            "--target",
            "wasm32-unknown-unknown",
            "-p",
            "connector",
            "-p",
            "renderer",
            "-p",
            "github-wiki",
            "-p",
            "example",
            "--message-format=json-render-diagnostics",
        ])
        .stderr(Stdio::inherit())
        .output()
        .context("could not start Cargo to compile Confluence guests")?;
    ensure!(
        output.status.success(),
        "guest build failed. See the Cargo diagnostics above."
    );
    serde_json::Deserializer::from_slice(&output.stdout)
        .into_iter::<Value>()
        .collect::<Result<_, _>>()
        .context("reading Cargo artifact records")
}

fn encode(artifacts: &[Value], name: &str) -> Result<Vec<u8>> {
    let path = artifacts
        .iter()
        .find(|a| a["reason"] == "compiler-artifact" && a["target"]["name"] == name)
        .and_then(|a| a["filenames"].as_array())
        .and_then(|files| {
            files
                .iter()
                .filter_map(Value::as_str)
                .find(|p| p.ends_with(".wasm"))
        })
        .with_context(|| format!("Cargo did not produce {name}.wasm"))?;
    let module = fs::read(path).with_context(|| format!("cannot read {path}"))?;
    ComponentEncoder::default()
        .module(&module)?
        .validate(true)
        .encode()
}

fn component(graph: &mut CompositionGraph, artifacts: &[Value], name: &str) -> Result<PackageId> {
    let bytes = encode(artifacts, name)?;
    let package = Package::from_bytes(&format!("rust-rag:{name}"), None, bytes, graph.types_mut())?;
    Ok(graph.register_package(package)?)
}

fn compose_confluence(artifacts: &[Value]) -> Result<Vec<u8>> {
    let mut graph = CompositionGraph::new();
    let connector = component(&mut graph, artifacts, "connector").context("encoding connector")?;
    let renderer = component(&mut graph, artifacts, "renderer").context("encoding renderer")?;
    wac_graph::plug(&mut graph, vec![renderer], connector)
        .context("linking renderer to connector")?;
    Ok(graph.encode(EncodeOptions::default())?)
}

fn save(root: &Path, name: &str, bytes: Vec<u8>) -> Result<()> {
    // WAC forwards unmatched imports. Only the common host API can be used.
    let mut graph = CompositionGraph::new();
    let plugin = Package::from_bytes(&format!("rust-rag:{name}"), None, bytes, graph.types_mut())?;
    let world = &graph.types()[plugin.ty()];
    ensure!(
        world.imports.keys().all(|n| n.as_str() == HOST),
        "unexpected component imports: {:?}",
        world.imports.keys()
    );
    ensure!(
        world.exports.len() == 1
            && matches!(world.exports.get(SOURCE), Some(ItemKind::Instance(_))),
        "expected only {SOURCE}, got {:?}",
        world.exports.keys()
    );
    let path = root.join(name).join(format!("{name}.wasm"));
    let manifest = path.with_file_name("manifest.toml");
    let digest = format!("{:x}", Sha256::digest(plugin.bytes()));
    if manifest.try_exists()? {
        let text = fs::read_to_string(&manifest)?;
        let mut lines = text
            .lines()
            .filter(|l| l.starts_with("component_sha256 = "));
        let line = lines
            .next()
            .context("missing component_sha256 in manifest")?;
        ensure!(
            lines.next().is_none(),
            "multiple component hashes in manifest"
        );
        let updated = text.replacen(line, &format!("component_sha256 = \"{digest}\""), 1);
        if updated != text {
            fs::write(manifest, updated)?;
        }
    }
    fs::write(&path, plugin.bytes()).with_context(|| format!("writing {}", path.display()))?;
    println!(
        "Built {} ({} bytes) {digest}",
        path.display(),
        plugin.bytes().len()
    );
    Ok(())
}

fn main() -> Result<()> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let artifacts = build_guests(root)?;
    save(root, "confluence", compose_confluence(&artifacts)?)?;
    save(root, "github-wiki", encode(&artifacts, "github_wiki")?)?;
    save(root, "example", encode(&artifacts, "example")?)?;
    Ok(())
}
