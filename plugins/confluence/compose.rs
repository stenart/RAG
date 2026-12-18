//! Build the two core modules, componentize their embedded WIT and link them with WAC.
use std::{
    env, fs,
    path::Path,
    process::{Command, Stdio},
};

use anyhow::{Context, Result, ensure};
use serde_json::Value;
use wac_graph::{
    CompositionGraph, EncodeOptions, PackageId,
    types::{ItemKind, Package},
};
use wit_component::ComponentEncoder;

const CONNECTOR: &str = "rust-rag:confluence/connector@1.0.0";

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

fn component(graph: &mut CompositionGraph, artifacts: &[Value], name: &str) -> Result<PackageId> {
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
    let bytes = ComponentEncoder::default()
        .module(&module)?
        .validate(true)
        .encode()?;
    let package = Package::from_bytes(&format!("rust-rag:{name}"), None, bytes, graph.types_mut())?;
    Ok(graph.register_package(package)?)
}

fn main() -> Result<()> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let artifacts = build_guests(root)?;
    let mut graph = CompositionGraph::new();
    let connector = component(&mut graph, &artifacts, "connector").context("encoding connector")?;
    let renderer = component(&mut graph, &artifacts, "renderer").context("encoding renderer")?;
    wac_graph::plug(&mut graph, vec![renderer], connector)
        .context("linking renderer to connector")?;
    let bytes = graph.encode(EncodeOptions::default())?;

    // WAC can forward unmatched imports. This plugin must be fully self-contained.
    let plugin = Package::from_bytes("rust-rag:confluence", None, bytes, graph.types_mut())?;
    let world = &graph.types()[plugin.ty()];
    ensure!(
        world.imports.is_empty(),
        "unexpected component imports: {:?}",
        world.imports.keys()
    );
    ensure!(
        world.exports.len() == 1
            && matches!(world.exports.get(CONNECTOR), Some(ItemKind::Instance(_))),
        "expected only {CONNECTOR}, got {:?}",
        world.exports.keys()
    );
    let path = root.join("confluence.wasm");
    fs::write(&path, plugin.bytes()).with_context(|| format!("writing {}", path.display()))?;
    println!("Built {} ({} bytes)", path.display(), plugin.bytes().len());
    Ok(())
}
