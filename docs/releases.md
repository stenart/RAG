# Building and publishing Windows releases

Publishing a release or prerelease on GitHub starts [Release published](../.github/workflows/release-published.yml). This records the release ID and commit. Once it succeeds, the [Windows release workflow](../.github/workflows/windows-release.yml) runs from the default branch. Ordinary commits, tag pushes, drafts and manual dispatches trigger no builds.

The workflow checks the event type, repository, marker workflow, published release and current tag commit before checking out the exact release SHA on Windows x64. It extracts the ZIP, validates the executable architecture and each component's SHA-256, runs `config generate --check` against the shipped example and verifies that the packaged CLI discovers all three plugins.

Only the separate Linux upload job has write access. It rechecks the release and tag, attaches `rust-rag-windows-x86_64.zip`, downloads the asset and verifies byte equality. To recover from a transient failure, rerun the failed jobs in Actions. An existing asset with identical bytes passes verification. A mismatch fails without replacing the existing asset.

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

## Cache behavior

GitHub isolates caches created on different tags. Running the build workflow from the default branch allows releases to reuse caches across tags. Every build still checks out the verified release commit. GitHub may evict inactive entries, in which case the corresponding steps run again.

GitHub makes `workflow_run` caches read-only by default. Only the Windows build job requests [cache write access](https://docs.github.com/en/actions/reference/workflows-and-actions/dependency-caching#cache-access-for-low-trust-workflow-triggers), after the preceding job confirms a published release from this repository and matches its tag to the triggering SHA. The build never consumes code or artifacts from pull requests. Its repository token has read-only access.

To repopulate evicted caches, rerun the original **Release published** job for that release. The current workflow checks the existing asset against GitHub's SHA-256 digest and skips the upload job if the ZIP is already attached. It still exercises the build cache and package checks. Check **Actions → Caches** for the `rag-` entries on the default branch. For identical inputs the build log should show reuse of the CLI and all plugins.

- Cargo downloads and versioned vendored sources use both lockfiles. The native instrumentation pass, profile-use pass and WASM builds use separate Cargo target directories. Keys include the Rust and Cargo versions, MSVC and Windows SDK versions, profile overrides and build script.
- Checksummed outputs are reused independently for the CLI and each plugin. Native sources, embedded resources and training inputs invalidate the CLI. A change to one plugin's Rust code or manifest rebuilds that plugin. Shared SDK or interface changes invalidate all consumers.
- A training-only change can reuse the instrumented binary. Every training run starts with an empty profile directory. The merged profile digest goes in the compiler flags to prevent reusing code optimized with a different profile.
- A complete hit skips vendoring, compilation and training. Packaging and verification run every time, so a README edit reaches the ZIP without a rebuild. Cache paths exclude credentials, local configuration and profiling data.

For local reuse, pass `--cache-dir target/release-cache` to the build script. Use a dedicated trusted directory outside the output directory, with one builder at a time. Set `RAG_NATIVE_TOOLS` to a new identifier after changing the local native compiler or SDK. Without `--cache-dir`, the build uses a fresh temporary directory. Run `python -B -m unittest discover -s scripts` to check cache invalidation and ZIP integrity.

## How optimization works

1. Cargo vendors the dependencies pinned by both lockfiles into the build directory. If the crates are already cached, set `CARGO_NET_OFFLINE=true` to work entirely offline. Subsequent builds use only these sources with network access disabled in Cargo.
2. The script compiles the CLI and target dependencies with `--profile optimized` and LLVM instrumentation. The profile uses optimization level 3, fat LTO, one codegen unit and no incremental compilation.
3. [Training](../scripts/train_pgo.py) runs the instrumented executable against local fixtures and generated documents. It exercises document extraction, tokenization, incremental indexing, snapshots, lexical search and context fitting without credentials or network requests.
4. The toolchain's own `llvm-profdata` merges the measurements. The script rebuilds the CLI using that profile. Missing training data or a failed build stops packaging.
5. The plugin builder compiles and composes the WASM guests with their own optimized profile and generates matching manifests. Host PGO data applies only to native code. Each plugin remains an independent package.

Running `cargo build --profile optimized --features plugins --locked` directly performs a single fat-LTO build. Use the script for vendoring and both PGO passes. To rebuild only the optimized plugins, run `cargo run --locked --manifest-path plugins/Cargo.toml -- --optimized --output-dir target/dist/plugins`. Append `--plugin confluence` to select one package, or repeat `--plugin` to select several.
