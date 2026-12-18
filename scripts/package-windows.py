"""Package a Windows x64 build and validate the files after extraction."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import subprocess
import tempfile
import tomllib
from zipfile import ZIP_DEFLATED, ZipFile, ZipInfo


ROOT = Path(__file__).resolve().parents[1]
PLUGINS = ("confluence", "github-wiki", "example")


def verify(directory: Path, smoke_test: bool) -> None:
    exe = directory / "rust-rag.exe"
    with exe.open("rb") as stream:
        # IMAGE_DOS_HEADER.e_lfanew points to the PE signature and machine type.
        magic = stream.read(2)
        stream.seek(0x3C)
        stream.seek(int.from_bytes(stream.read(4), "little"))
        if magic != b"MZ" or stream.read(6) != b"PE\0\0\x64\x86":
            raise ValueError(f"{exe} is not a Windows x86-64 executable")

    for name in PLUGINS:
        package = directory / "plugins" / name
        manifest = tomllib.loads((package / "manifest.toml").read_text(encoding="utf-8"))
        component = package / f"{name}.wasm"
        data = component.read_bytes()
        if (
            manifest["id"] != name
            or manifest["component"] != component.name
            or manifest["component_sha256"] != hashlib.sha256(data).hexdigest()
            or not data.startswith(b"\0asm\x0d\0\x01\0")
        ):
            raise ValueError(f"Invalid WebAssembly component or manifest for {name}")

    if smoke_test:
        subprocess.run(
            [exe, "config", "generate", "--check"], cwd=directory, check=True, timeout=60,
        )
        # Resolve the default plugins directory next to the shipped TOML file.
        result = subprocess.run(
            [exe, "--config", "rag.example.toml", "--json", "plugins", "list"],
            cwd=directory,
            env={**os.environ, "RUST_RAG_MERGE_CONFIG": "0"},
            stdout=subprocess.PIPE,
            check=True,
            timeout=60,
        )
        report = json.loads(result.stdout)
        found = sorted(p["id"] for p in report["available"])
        if not report["runtime"] or report["errors"] or found != sorted(PLUGINS):
            raise ValueError(f"Plugin discovery failed for the extracted ZIP: {report}")


def package(stage: Path, output: Path, smoke_test: bool) -> None:
    expected = {"rust-rag.exe"}
    for name in PLUGINS:
        expected.update((f"plugins/{name}/manifest.toml", f"plugins/{name}/{name}.wasm"))
    actual = set()
    for path in stage.rglob("*"):
        if path.is_symlink():
            raise ValueError(f"Unexpected symlink in release directory: {path}")
        if path.is_file():
            actual.add(path.relative_to(stage).as_posix())
    if actual != expected:
        raise ValueError(f"Missing files: {expected - actual}. Unexpected files: {actual - expected}")

    output.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=output.parent) as temp:
        archive = Path(temp) / output.name
        # Fixed ZIP metadata keeps the digest stable across reruns and cache
        # restores even when the new checkout has different timestamps.
        with ZipFile(archive, "w") as bundle:
            for name in [*sorted(expected), "README.md", "rag.example.toml"]:
                path = (stage if name in expected else ROOT) / name
                bundle.writestr(ZipInfo(name), path.read_bytes(),
                                compress_type=ZIP_DEFLATED, compresslevel=9)
        extracted = Path(temp) / "extracted package"
        with ZipFile(archive) as bundle:
            bundle.extractall(extracted)
        verify(extracted.resolve(), smoke_test)
        archive.replace(output)
    print(f"Packaged {output} (SHA-256 {hashlib.sha256(output.read_bytes()).hexdigest()})")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("stage", type=Path, help="Output directory from build-optimized.py")
    parser.add_argument("output", type=Path, help="Destination ZIP file")
    parser.add_argument("--smoke-test", action="store_true", help="Run the extracted CLI on Windows")
    args = parser.parse_args()
    package(args.stage, args.output, args.smoke_test)
