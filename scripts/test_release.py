"""Release checks with a simulated compiler and a real ZIP round trip."""

import importlib.util
import os
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch
from zipfile import ZipFile


def script(name):
    spec = importlib.util.spec_from_file_location(name, Path(__file__).with_name(f"{name}.py"))
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


builder = script("build-optimized")
packager = script("package-windows")


class ReleaseTests(unittest.TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.cache = self.root / "cache"
        self.enterContext(patch.object(builder, "ROOT", self.root))
        self.enterContext(patch.object(packager, "ROOT", self.root))
        self.enterContext(patch.object(builder, "capture", side_effect=self.capture))
        self.write(f"tools/bin/llvm-profdata{builder.SUFFIX}")
        self.write("README.md")
        self.write("rag.example.toml")
        self.profiles = []

    def write(self, name, data=b"fixture"):
        path = self.root / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(data)

    def capture(self, *args):
        return str(self.root / "tools/lib") if "target-libdir" in args else "test-host"

    def test_keys(self):
        original = builder.cache_keys()
        for name in ("README.md", "plugins/target/generated.rs", "plugins/example/example.wasm",
                     "plugins/example/manifest.toml"):
            self.write(name, b"ignored")
        self.assertEqual(original, builder.cache_keys())

        for name, changes in (
            ("Cargo.lock", {"vendor", "instrument", "native", "dist"}),
            ("opencode/rust-rag.js", {"instrument", "native", "dist"}),
            ("src/main.rs", {"instrument", "native", "dist"}),
            ("tests/fixtures/team.docx", {"native", "dist"}),
            ("plugins/example/src/lib.rs", {"example", "plugins", "dist"}),
            ("plugins/confluence/manifest.toml.in", {"confluence", "plugins", "dist"}),
            ("plugins/wit/world.wit", original.keys() - {"vendor", "tools"}),
            ("scripts/build-optimized.py", original.keys() - {"vendor"}),
        ):
            with self.subTest(name=name):
                self.write(name)
                updated = builder.cache_keys()
                self.assertEqual({k for k in original if updated[k] != original[k]}, changes)
                (self.root / name).unlink()

    def simulate(self, args, **kwargs):
        env = kwargs.get("env", {})
        if args[:2] == ["cargo", "build"]:
            target = Path(env["CARGO_TARGET_DIR"])
            self.calls.append(target.name)
            flags = env["CARGO_ENCODED_RUSTFLAGS"]
            if target.name == "use":
                profile = Path(flags.split("-Cprofile-use=")[1])
                self.profiles.append((profile.name, profile.read_bytes()))
            self.write(target / "test-host/optimized" / builder.CLI, target.name.encode())
        elif args[:2] == ["cargo", "run"]:
            plugins = Path(args[args.index("--output-dir") + 1])
            for i, flag in enumerate(args):
                if flag == "--plugin":
                    name = args[i + 1]
                    self.calls.append(name)
                    self.write(plugins / name / f"{name}.wasm")
                    self.write(plugins / name / "manifest.toml")
        elif args[1] == self.root / "scripts/train_pgo.py":
            self.calls.append("train")
            raw = Path(env["LLVM_PROFILE_FILE"]).parent
            self.assertFalse(any(raw.iterdir()))
            self.write(raw / "train.profraw", (self.root / "scripts/train_pgo.py").read_bytes())
        elif args[1] == "merge":
            self.write(args[3], (args[4] / "train.profraw").read_bytes())
        elif args[1] == "--version":
            self.assertEqual(args[0].read_bytes(), b"use")
        else:
            self.assertEqual(args[1], "show")

    def build(self, expected):
        self.calls = []
        output = Path(tempfile.mkdtemp(dir=self.root))
        with patch.object(builder.subprocess, "run", side_effect=self.simulate), \
             patch.object(builder.subprocess, "check_output", return_value=b"") as vendor:
            builder.build(output, self.cache)
            self.assertEqual(vendor.call_count, int(bool(expected)))
        self.assertEqual(self.calls, expected)
        self.assertEqual(len([p for p in output.rglob("*") if p.is_file()]), 7)

    def test_cold_warm_and_partial_restore(self):
        self.write("scripts/train_pgo.py", b"first")
        self.build(["generate", "train", "use", *builder.PLUGINS])
        self.build([])
        self.write("plugins/github-wiki/src/lib.rs")
        self.build(["github-wiki"])
        self.write(self.cache / "dist/example/example.wasm", b"corrupt")
        self.build(["example"])
        self.write("scripts/train_pgo.py", b"second")
        self.build(["train", "use"])
        self.assertNotEqual(self.profiles[0][0], self.profiles[1][0])
        self.assertEqual([data for _, data in self.profiles], [b"first", b"second"])
        self.write("src/main.rs")
        self.build(["generate", "train", "use"])

    def test_repeatable_zip_and_tamper_detection(self):
        stage = self.root / "stage"
        exe = stage / "rust-rag.exe"
        self.write(exe, b"MZ" + bytes(58) + (64).to_bytes(4, "little") + b"PE\0\0\x64\x86")
        for name in packager.PLUGINS:
            directory = stage / "plugins" / name
            wasm = directory / f"{name}.wasm"
            self.write(wasm, b"\0asm\x0d\0\x01\0")
            self.write(directory / "manifest.toml", (
                f'id = "{name}"\ncomponent = "{name}.wasm"\n'
                f'component_sha256 = "{builder.sha256(wasm)}"\n'
            ).encode())
        archive = self.root / "test.zip"
        packager.package(stage, archive, False)
        original = archive.read_bytes()
        os.utime(exe, (946684800, 946684800))
        packager.package(stage, archive, False)
        self.assertEqual(original, archive.read_bytes())
        with ZipFile(archive) as bundle:
            self.assertEqual(len(bundle.namelist()), 9)
        self.write(wasm, b"tampered")
        with self.assertRaises(ValueError):
            packager.package(stage, archive, False)
        self.assertEqual(original, archive.read_bytes())
