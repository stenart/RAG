"""Build a native PGO-trained rust-rag and optimized standalone WASM plugins."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile


ROOT = Path(__file__).resolve().parents[1]
SUFFIX = ".exe" if os.name == "nt" else ""
CLI = f"rust-rag{SUFFIX}"
PLUGINS = ("confluence", "github-wiki", "example")


def sha256(path: Path) -> str:
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def digest(*values) -> str:
    return hashlib.sha256(json.dumps(values, sort_keys=True).encode()).hexdigest()


def sources(*patterns: str) -> dict[str, str]:
    return {
        file.relative_to(ROOT).as_posix(): sha256(file)
        for pattern in patterns for file in ROOT.glob(pattern) if file.is_file()
    }


def capture(*args) -> str:
    return subprocess.check_output(args, cwd=ROOT, text=True).strip()


def cache_keys() -> dict[str, str]:
    # Hash source paths as well as bytes. Never include installed plugins, build
    # directories, generated manifests, checkout paths, credentials or timestamps.
    tools = digest(
        capture("rustc", "-Vv"), capture("cargo", "-V"),
        os.environ.get("RAG_NATIVE_TOOLS"),
        {k: v for k, v in os.environ.items() if k.startswith("CARGO_PROFILE_")},
        sources("scripts/build-optimized.py", ".cargo/config*", "rust-toolchain*"),
    )
    shared = sources("plugins/wit/**/*", "plugins/source-sdk/Cargo.toml",
                     "plugins/source-sdk/src/**/*")
    instrument = digest(tools, shared, sources(
        "Cargo.toml", "Cargo.lock", "build.rs", "src/**/*",
        "rag.example.toml", "opencode/rust-rag.js",
    ))
    native = digest(instrument, sources(
        "scripts/train_pgo.py", "examples/tokenizer.json", "tests/fixtures/**/*",
    ))
    common = digest(tools, shared, sources(
        "plugins/Cargo.toml", "plugins/Cargo.lock", "plugins/compose.rs",
    ))
    guests = {name: digest(common, sources(
        f"plugins/{name}/**/Cargo.toml", f"plugins/{name}/**/*.rs",
        f"plugins/{name}/manifest.toml.in",
    )) for name in PLUGINS}
    return dict(tools=tools, vendor=digest(sources("Cargo.lock", "plugins/Cargo.lock")),
                instrument=instrument, native=native, plugins=digest(guests),
                dist=digest(native, guests), **guests)


def matches(directory: Path, key: str, names: tuple[str, ...]) -> bool:
    try:
        record = json.loads((directory / "build.json").read_bytes())
        return (all((directory / name).is_file() and not (directory / name).is_symlink()
                    for name in names)
                and record == {"key": key, "files": {n: sha256(directory / n) for n in names}})
    except (OSError, ValueError):
        return False


def record(directory: Path, key: str, names: tuple[str, ...]) -> None:
    data = {"key": key, "files": {n: sha256(directory / n) for n in names}}
    (directory / "build.json").write_text(json.dumps(data), encoding="utf-8")


def copy_files(source: Path, dest: Path, names: tuple[str, ...]) -> None:
    dest.mkdir(parents=True, exist_ok=True)
    for name in names:
        shutil.copy2(source / name, dest / name)


def vendor(work: Path) -> dict[str, str]:
    print("Vendoring locked dependencies for the host and plugins", flush=True)
    home = work / "cargo"
    home.mkdir(exist_ok=True)
    config = subprocess.check_output(
        ["cargo", "vendor", "--locked", "--versioned-dirs", "--sync",
         "plugins/Cargo.toml", home / "vendor"],
        cwd=ROOT,
    )
    (home / "config.toml").write_bytes(config)
    env = dict(os.environ, CARGO_HOME=str(home), CARGO_NET_OFFLINE="true")
    for key in ("RUSTFLAGS", "CARGO_ENCODED_RUSTFLAGS", "CARGO_BUILD_TARGET", "LLVM_PROFILE_FILE"):
        env.pop(key, None)
    return env


def build_cli(work: Path, env: dict, keys: dict) -> Path:
    host = capture("rustc", "--print", "host-tuple")
    generated = work / "generate" / host / "optimized"
    final = work / "use" / host / "optimized"
    if matches(final, keys["native"], (CLI,)):
        return final

    libdir = capture("rustc", "--print", "target-libdir", "--target", host)
    profdata = Path(libdir).parent / "bin" / f"llvm-profdata{SUFFIX}"
    if not profdata.is_file():
        raise SystemExit("Install the matching tools with rustup component add llvm-tools-preview")

    def compile_host(target: Path, option: str) -> None:
        # Keep host build scripts and proc macros out of PGO. Encoded flags
        # support spaces in the Windows runner's directories.
        flags = [f"--remap-path-prefix={work / 'cargo'}=/cargo",
                 f"--remap-path-prefix={ROOT}=/rust-rag", option]
        subprocess.run(
            ["cargo", "build", "--frozen", "--bin", "rust-rag", "--features",
             "plugins", "--profile", "optimized", "--target", host],
            cwd=ROOT, check=True, env=dict(env, CARGO_TARGET_DIR=str(target),
                                          CARGO_ENCODED_RUSTFLAGS="\x1f".join(flags)),
        )

    if not matches(generated, keys["instrument"], (CLI,)):
        print(f"Building the instrumented CLI for {host}", flush=True)
        compile_host(work / "generate", f"-Cprofile-generate={work}")
        record(generated, keys["instrument"], (CLI,))

    # Keep compiler flags stable while always training into an empty directory.
    print("Training on the local fixtures", flush=True)
    with tempfile.TemporaryDirectory(dir=work) as directory:
        raw = Path(directory)
        subprocess.run(
            [sys.executable, ROOT / "scripts/train_pgo.py", generated / CLI],
            cwd=ROOT, check=True,
            env=dict(env, LLVM_PROFILE_FILE=str(raw / "train-%m.profraw")),
        )
        if not any(path.stat().st_size for path in raw.glob("*.profraw")):
            raise RuntimeError("Training produced no LLVM profile data")
        merged = work / "merged.profdata"
        subprocess.run([profdata, "merge", "-o", merged, raw], check=True)
        subprocess.run([profdata, "show", merged], check=True)
        # Cargo fingerprints the path in rustflags, not the contents of the
        # profile. A changed workload must invalidate stale second-pass crates.
        profile = merged.replace(work / f"{sha256(merged)}.profdata")
        try:
            print("Rebuilding with the merged profile and fat LTO", flush=True)
            compile_host(work / "use", f"-Cprofile-use={profile}")
        finally:
            profile.unlink()
    record(final, keys["native"], (CLI,))
    return final


def build(output: Path, work: Path) -> None:
    work.mkdir(parents=True, exist_ok=True)
    keys = cache_keys()
    dist = work / "dist"
    cached_cli = matches(dist, keys["native"], (CLI,))
    names = {name: ("manifest.toml", f"{name}.wasm") for name in PLUGINS}
    missing = [name for name in PLUGINS if not matches(dist / name, keys[name], names[name])]
    if not cached_cli or missing:
        env = vendor(work)
        if not cached_cli:
            copy_files(build_cli(work, env, keys), dist, (CLI,))
            record(dist, keys["native"], (CLI,))
        if missing:
            print(f"Building plugins: {', '.join(missing)}", flush=True)
            subprocess.run(
                ["cargo", "run", "--frozen", "--manifest-path", "plugins/Cargo.toml",
                 "--", "--optimized", "--output-dir", output / "plugins",
                 *[arg for name in missing for arg in ("--plugin", name)]],
                cwd=ROOT, check=True, env=dict(env, CARGO_TARGET_DIR=str(work / "wasm")),
            )
            for name in missing:
                copy_files(output / "plugins" / name, dist / name, names[name])
                record(dist / name, keys[name], names[name])

    if cached_cli:
        print("Reusing the verified PGO-trained CLI", flush=True)
    copy_files(dist, output, (CLI,))
    subprocess.run([output / CLI, "--version"], check=True)
    for name in PLUGINS:
        if name not in missing:
            print(f"Reusing verified plugin: {name}", flush=True)
            copy_files(dist / name, output / "plugins" / name, names[name])
    print(f"Optimized build staged in {output}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output-dir", type=Path, default=ROOT / "target/optimized/dist")
    parser.add_argument("--cache-dir", type=Path, help="Dedicated trusted build cache directory")
    parser.add_argument("--cache-keys", action="store_true", help="Print Actions input digests")
    args = parser.parse_args()
    if args.cache_keys:
        for name, value in cache_keys().items():
            print(f"{name}={value}")
        sys.exit(0)
    output = args.output_dir.resolve()
    if output.exists() and (not output.is_dir() or any(output.iterdir())):
        parser.error("Choose an empty output directory to avoid mixing builds")
    if args.cache_dir:
        work = args.cache_dir.resolve()
        if output.is_relative_to(work) or work.is_relative_to(output):
            parser.error("Choose separate output and cache directories")
        build(output, work)
    else:
        with tempfile.TemporaryDirectory(prefix="rag-") as directory:
            build(output, Path(directory).resolve())
