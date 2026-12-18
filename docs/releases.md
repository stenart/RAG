# Building and publishing Windows releases

Publishing a release or prerelease on GitHub starts the [Windows release workflow](../.github/workflows/windows-release.yml). It checks out the released commit and builds on a Windows x64 runner with the stable MSVC toolchain. Only the final upload job has write access to the release. A manual run from the Actions tab creates a downloadable workflow artifact and leaves releases unchanged.

The workflow extracts the finished ZIP, validates the executable architecture and each component's SHA-256 digest, and runs the packaged CLI to verify that it discovers all three plugins. The release asset is named `rust-rag-windows-x86_64.zip`.

```text
rust-rag.exe
README.md
rag.example.toml
plugins/
  confluence/manifest.toml
  confluence/confluence.wasm
  github-wiki/manifest.toml
  github-wiki/github-wiki.wasm
  example/manifest.toml
  example/example.wasm
```

## Reproduce the build

Use Python 3.11 or later, stable Rust 1.97 or later and the native C/C++ build tools. For the Windows ZIP, run these commands from the repository root on x64 Windows with Visual Studio C++ Build Tools and the Windows SDK installed.

```powershell
rustup component add llvm-tools-preview
rustup target add wasm32-unknown-unknown
python scripts/build-optimized.py --output-dir target/dist
python scripts/package-windows.py target/dist target/rust-rag-windows-x86_64.zip --smoke-test
```

Choose a fresh or empty output directory. The build script also works on other native hosts for a local executable and plugins. The packaging step requires a Windows x64 executable. Both the CLI and plugins are compiled locally. Allow space for the vendored sources, compiler outputs and LLVM profile data in the temporary directory.

## How optimization works

1. Cargo vendors the dependencies pinned by both lockfiles into a temporary directory. If the crates are already cached, set `CARGO_NET_OFFLINE=true` to work entirely offline. Subsequent builds use only these sources with network access disabled in Cargo.
2. The script compiles the CLI and target dependencies with `--profile optimized` and LLVM instrumentation. The profile uses optimization level 3, fat LTO, one codegen unit and no incremental compilation.
3. [Training](../scripts/train_pgo.py) runs the instrumented executable against local fixtures and generated documents. It exercises document extraction, tokenization, incremental indexing, snapshots, lexical search and context fitting without credentials or network requests.
4. The toolchain's own `llvm-profdata` merges the measurements. The script rebuilds the CLI using that profile. Missing training data or a failed build stops packaging.
5. The plugin builder compiles and composes the WASM guests with their own optimized profile and generates matching manifests. Host PGO data applies only to native code. Each plugin remains an independent package.

Running `cargo build --profile optimized --features plugins --locked` directly performs a single fat-LTO build. Use the script for vendoring and both PGO passes. To rebuild only the optimized plugins, run `cargo run --locked --manifest-path plugins/Cargo.toml -- --optimized --output-dir target/dist/plugins`.
