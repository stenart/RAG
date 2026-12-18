"""Build a native PGO-trained rust-rag and optimized standalone WASM plugins."""

import argparse
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile


ROOT = Path(__file__).resolve().parents[1]
SUFFIX = ".exe" if os.name == "nt" else ""


def build(output: Path, work: Path) -> None:
    host = subprocess.check_output(
        ["rustc", "--print", "host-tuple"], cwd=ROOT, text=True
    ).strip()
    libdir = subprocess.check_output(
        ["rustc", "--print", "target-libdir", "--target", host], cwd=ROOT, text=True
    ).strip()
    profdata = Path(libdir).parent / "bin" / f"llvm-profdata{SUFFIX}"
    if not profdata.is_file():
        raise SystemExit("Install the matching tools with rustup component add llvm-tools-preview")

    # Cargo emits a source replacement config for both lockfiles. Give even
    # nested Cargo invocations in the plugin builder the same offline sources.
    print("Vendoring locked dependencies for the host and plugins", flush=True)
    home = work / "cargo"
    home.mkdir()
    config = subprocess.check_output(
        ["cargo", "vendor", "--locked", "--versioned-dirs", "--sync",
         "plugins/Cargo.toml", home / "vendor"],
        cwd=ROOT,
    )
    (home / "config.toml").write_bytes(config)
    target = work / "target"
    env = dict(os.environ, CARGO_HOME=str(home), CARGO_TARGET_DIR=str(target),
               CARGO_NET_OFFLINE="true")
    # An explicit host target keeps build scripts and proc macros out of PGO.
    # Use encoded flags to allow paths with spaces on Windows and Unix.
    for key in ("RUSTFLAGS", "CARGO_ENCODED_RUSTFLAGS", "CARGO_BUILD_TARGET", "LLVM_PROFILE_FILE"):
        env.pop(key, None)
    flags = [f"--remap-path-prefix={home}=/cargo", f"--remap-path-prefix={ROOT}=/rust-rag"]
    exe = target / host / "optimized" / f"rust-rag{SUFFIX}"

    def compile_host(option: str) -> None:
        subprocess.run(
            ["cargo", "build", "--frozen", "--bin", "rust-rag", "--features",
             "plugins", "--profile", "optimized", "--target", host],
            cwd=ROOT, check=True,
            env=dict(env, CARGO_ENCODED_RUSTFLAGS="\x1f".join([*flags, option])),
        )

    raw = work / "raw"
    raw.mkdir()
    merged = work / "rust-rag.profdata"
    print(f"Building the instrumented CLI for {host}", flush=True)
    compile_host(f"-Cprofile-generate={raw}")
    print("Training on the local fixtures", flush=True)
    subprocess.run(
        [sys.executable, ROOT / "scripts/train_pgo.py", exe],
        cwd=ROOT, check=True,
        env=dict(env, LLVM_PROFILE_FILE=str(raw / "train-%m.profraw")),
    )
    if not any(path.stat().st_size for path in raw.glob("*.profraw")):
        raise RuntimeError("Training produced no LLVM profile data")
    subprocess.run([profdata, "merge", "-o", merged, raw], check=True)
    subprocess.run([profdata, "show", merged], check=True)

    # Only the second pass can supply a release executable.
    print("Rebuilding with the merged profile and fat LTO", flush=True)
    compile_host(f"-Cprofile-use={merged}")
    subprocess.run([exe, "--version"], env=env, check=True)
    subprocess.run(
        ["cargo", "run", "--frozen", "--manifest-path", "plugins/Cargo.toml",
         "--", "--optimized", "--output-dir", output / "plugins"],
        cwd=ROOT, check=True, env=env,
    )
    shutil.copy2(exe, output / exe.name)
    print(f"Optimized build staged in {output}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output-dir", type=Path, default=ROOT / "target/optimized/dist")
    args = parser.parse_args()
    output = args.output_dir.resolve()
    if output.exists() and (not output.is_dir() or any(output.iterdir())):
        parser.error("Choose an empty output directory to avoid mixing builds")
    with tempfile.TemporaryDirectory(prefix="rag-") as directory:
        build(output, Path(directory).resolve())
