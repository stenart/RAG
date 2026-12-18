//! Build the real source plugins once per test binary. Give every project
//! private copies so permission tests can safely corrupt their own packages.
use std::{
    collections::BTreeMap,
    env, fs,
    path::{Path, PathBuf},
    process::Command,
    sync::LazyLock,
};

use anyhow::{Context, Result, ensure};

struct Package {
    manifest: Vec<u8>,
    component: Vec<u8>,
}

fn packages() -> Result<BTreeMap<&'static str, Package>> {
    let temp = tempfile::tempdir()?;
    let source = if let Some(prebuilt) = env::var_os("RUST_RAG_TEST_PLUGINS") {
        PathBuf::from(prebuilt)
    } else {
        let status = Command::new(env!("CARGO"))
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .args(["run", "--locked", "--manifest-path", "plugins/Cargo.toml"])
            .args(["--", "--output-dir"])
            .arg(temp.path())
            .status()?;
        ensure!(
            status.success(),
            "could not build plugin fixtures. Install the wasm32-unknown-unknown target or set RUST_RAG_TEST_PLUGINS to a prebuilt plugin directory"
        );
        temp.path().to_owned()
    };
    let mut result = BTreeMap::new();
    for id in ["confluence", "github-wiki", "example"] {
        let dir = source.join(id);
        let read = |file: &str| {
            let path = dir.join(file);
            fs::read(&path).with_context(|| format!("reading test plugin {}", path.display()))
        };
        result.insert(
            id,
            Package {
                manifest: read("manifest.toml")?,
                component: read(&format!("{id}.wasm"))?,
            },
        );
    }
    Ok(result)
}

pub fn install_plugin(project: &Path, id: &str) -> Result<PathBuf> {
    static PACKAGES: LazyLock<BTreeMap<&str, Package>> =
        LazyLock::new(|| packages().expect("preparing source plugin fixtures"));
    let package = &PACKAGES[id];
    let dir = project.join("plugins").join(id);
    fs::create_dir_all(&dir)?;
    fs::write(dir.join("manifest.toml"), &package.manifest)?;
    fs::write(dir.join(format!("{id}.wasm")), &package.component)?;
    Ok(dir)
}
