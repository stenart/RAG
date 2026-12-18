//! Build source plugins, link components with WAC and install packages on disk.
use std::{
    env,
    ffi::OsString,
    fs,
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
const PLUGINS: [&str; 3] = ["confluence", "github-wiki", "example"];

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

fn build_guests(root: &Path, profile: &str, plugins: &[&str]) -> Result<Vec<Value>> {
    // Let Cargo resolve the actual output paths, including a custom target directory.
    let mut cargo = Command::new(env::var_os("CARGO").unwrap_or_else(|| "cargo".into()));
    cargo
        .env("CARGO_ENCODED_RUSTFLAGS", guest_flags(root))
        .args(["build", "--locked", "--profile", profile, "--manifest-path"])
        .arg(root.join("Cargo.toml"))
        .args([
            "--target",
            "wasm32-unknown-unknown",
            "--message-format=json-render-diagnostics",
        ]);
    for &name in plugins {
        if name == "confluence" {
            cargo.args(["-p", "connector", "-p", "renderer"]);
        } else {
            cargo.args(["-p", name]);
        }
    }
    let output = cargo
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

fn build_options(
    mut args: impl Iterator<Item = OsString>,
) -> Result<(PathBuf, &'static str, Vec<&'static str>)> {
    const USAGE: &str = "Usage: source-build [--optimized] [--output-dir PATH] [--plugin ID]...";
    let mut profile = "release";
    let mut output = None;
    let mut plugins = Vec::new();
    while let Some(flag) = args.next() {
        match flag.to_str() {
            Some("--optimized") if profile == "release" => profile = "optimized",
            Some("--plugin") => {
                let id = args.next().context(USAGE)?;
                let name = PLUGINS
                    .into_iter()
                    .find(|&name| id == name)
                    .with_context(|| format!("Expected one of {}", PLUGINS.join(", ")))?;
                ensure!(!plugins.contains(&name), "Duplicate plugin {name}");
                plugins.push(name);
            }
            Some("--output-dir") if output.is_none() => {
                let path = args.next().context(USAGE)?;
                ensure!(
                    !path.is_empty() && !path.as_encoded_bytes().starts_with(b"--"),
                    USAGE
                );
                output = Some(PathBuf::from(path));
            }
            Some("--help" | "-h") => {
                println!(
                    "{USAGE}\nDefault output directory: ./plugins\nDefault plugins: {}\nUse --optimized for speed and fat LTO. The default release profile favors size.",
                    PLUGINS.join(", ")
                );
                std::process::exit(0);
            }
            _ => anyhow::bail!(USAGE),
        }
    }
    if plugins.is_empty() {
        plugins.extend(PLUGINS);
    }
    Ok((
        output.unwrap_or_else(|| PathBuf::from("plugins")),
        profile,
        plugins,
    ))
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
    let digest = hex::encode(Sha256::digest(bytes));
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
    let (output, profile, plugins) = build_options(env::args_os().skip(1))?;
    ensure_directory(&output)?;
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let artifacts = build_guests(root, profile, &plugins)?;
    for name in plugins {
        let bytes = if name == "confluence" {
            compose_confluence(&artifacts)?
        } else {
            encode(&artifacts, &name.replace('-', "_"))?
        };
        save(&output, name, bytes)?;
    }
    Ok(())
}

#[test]
fn optimized_guest_profile_is_opt_in_and_independent_of_destination() -> Result<()> {
    let parse = |args: &[&str]| build_options(args.iter().map(OsString::from));
    assert_eq!(
        parse(&[])?,
        (PathBuf::from("plugins"), "release", PLUGINS.to_vec())
    );
    for args in [
        ["--optimized", "--output-dir", "custom path"],
        ["--output-dir", "custom path", "--optimized"],
    ] {
        assert_eq!(
            parse(&args)?,
            (PathBuf::from("custom path"), "optimized", PLUGINS.to_vec())
        );
    }
    assert!(parse(&["--output-dir", "--optimized"]).is_err());
    assert!(parse(&["--optimized", "--optimized"]).is_err());
    assert!(parse(&["--plugin", "missing"]).is_err());
    assert!(parse(&["--plugin", "example", "--plugin", "example"]).is_err());
    assert_eq!(
        parse(&["--plugin", "example", "--plugin", "confluence"])?.2,
        ["example", "confluence"]
    );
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
        let expected = format!(
            "component_sha256 = \"{}\"",
            hex::encode(Sha256::digest(bytes))
        );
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
