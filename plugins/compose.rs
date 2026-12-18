//! Build source plugins, link components with WAC and install packages on disk.
use std::{
    env, fs,
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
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
        .context("could not start Cargo to compile source plugins")?;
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

fn output_dir() -> Result<PathBuf> {
    let mut args = env::args_os().skip(1);
    let Some(flag) = args.next() else {
        return Ok(PathBuf::from("plugins"));
    };
    const USAGE: &str = "Usage: source-build [--output-dir PATH]";
    if flag == "--help" || flag == "-h" {
        println!("{USAGE}\nDefault output directory: ./plugins");
        std::process::exit(0);
    }
    let path = args.next().filter(|v| !v.is_empty()).context(USAGE)?;
    ensure!(flag == "--output-dir" && args.next().is_none(), USAGE);
    Ok(path.into())
}

fn ensure_directory(path: &Path) -> Result<()> {
    fs::create_dir_all(path).with_context(|| format!("creating {}", path.display()))?;
    ensure!(
        path.symlink_metadata()?.is_dir(),
        "expected a directory, refusing symlink at {}",
        path.display()
    );
    Ok(())
}

fn existing_file(path: &Path) -> Result<bool> {
    match path.symlink_metadata() {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
        Ok(meta) => {
            ensure!(
                meta.is_file(),
                "expected a regular file at {}",
                path.display()
            );
            Ok(true)
        }
    }
}

// Publish complete files so a running host can never read a partial component.
// The host checks the digest if it opens a package between the two renames.
fn publish(path: &Path, data: &[u8]) -> Result<()> {
    let temp = path.with_extension(format!("{}.tmp", std::process::id()));
    let mut file = fs::File::create_new(&temp)?;
    let result = file.write_all(data);
    drop(file);
    if let Err(e) = result.and_then(|_| fs::rename(&temp, path)) {
        let _ = fs::remove_file(temp);
        return Err(e).with_context(|| format!("writing {}", path.display()));
    }
    Ok(())
}

fn install(output: &Path, name: &str, bytes: &[u8]) -> Result<()> {
    let dir = output.join(name);
    ensure_directory(&dir)?;
    let path = dir.join(format!("{name}.wasm"));
    let manifest = dir.join("manifest.toml");
    let header = format!("# Generated by source-build for {name}.\n");
    let installed = existing_file(&manifest)?;
    ensure!(
        !installed || fs::read_to_string(&manifest)?.starts_with(&header),
        "refusing to overwrite an unmanaged manifest at {}",
        manifest.display()
    );
    ensure!(
        !existing_file(&path)? || installed || fs::read(&path)? == bytes,
        "refusing to overwrite an unmanaged component at {}",
        path.display()
    );

    let template = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(name)
        .join("manifest.toml.in");
    let text =
        fs::read_to_string(&template).with_context(|| format!("reading {}", template.display()))?;
    const HASH: &str = "@COMPONENT_SHA256@";
    ensure!(
        text.matches(HASH).count() == 1,
        "expected exactly one {HASH} in {}",
        template.display()
    );
    let digest = format!("{:x}", Sha256::digest(bytes));
    let rendered = header + &text.replace(HASH, &digest);
    publish(&path, bytes)?;
    publish(&manifest, rendered.as_bytes())?;
    println!("Built {} ({} bytes) {digest}", path.display(), bytes.len());
    Ok(())
}

fn save(output: &Path, name: &str, bytes: Vec<u8>) -> Result<()> {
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
    install(output, name, plugin.bytes())
}

fn main() -> Result<()> {
    let output = output_dir()?;
    ensure_directory(&output)?;
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let artifacts = build_guests(root)?;
    save(&output, "confluence", compose_confluence(&artifacts)?)?;
    save(&output, "github-wiki", encode(&artifacts, "github_wiki")?)?;
    save(&output, "example", encode(&artifacts, "example")?)?;
    Ok(())
}

#[test]
fn rebuild_refreshes_digest_and_protects_unmanaged_files() -> Result<()> {
    let output = env::temp_dir().join(format!("source-build test {}", std::process::id()));
    fs::create_dir(&output)?;
    let component = output.join("example/example.wasm");
    let manifest = output.join("example/manifest.toml");
    for bytes in [b"first".as_slice(), b"second"] {
        install(&output, "example", bytes)?;
        assert_eq!(fs::read(&component)?, bytes);
        let expected = format!("component_sha256 = \"{:x}\"", Sha256::digest(bytes));
        assert!(fs::read_to_string(&manifest)?.contains(&expected));
    }

    fs::write(&manifest, "unmanaged")?;
    assert!(install(&output, "example", b"third").is_err());
    assert_eq!(fs::read(&manifest)?, b"unmanaged");
    fs::remove_file(&manifest)?;
    assert!(install(&output, "example", b"third").is_err());
    assert_eq!(fs::read(&component)?, b"second");

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&component, &manifest)?;
        assert!(install(&output, "example", b"second").is_err());
        assert!(manifest.is_symlink());
    }
    fs::remove_dir_all(&output)?;
    Ok(())
}
