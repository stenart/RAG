"""Exercise an instrumented native CLI with a reproducible offline workload."""

import argparse
import json
import os
import shutil
import subprocess
import tempfile
from pathlib import Path


ROOT = Path(__file__).resolve().parents[1]
FIXTURES = ("backoff.py", "operations.md", "handbook.pdf", "plans.xlsx", "team.docx")
CONFIG = """\
[paths]
roots = ["docs"]
relative_root = "docs"
database = "training.sqlite3"
tokenizer = "tokenizer.json"

[files]
respect_ignore_files = false

[network]
proxy = "direct"

[retrieval]
mode = "lexical"
top_k = 5

[chunking]
size = 96
overlap = 12

[injection]
enabled = true
max_context_tokens = 500
"""


def train(executable: Path, work: Path) -> None:
    # Keep LLVM's output location. Do not inherit model keys, database paths,
    # project defaults, proxy settings or other user configuration.
    inherited = ("LLVM_PROFILE_FILE", "SYSTEMROOT", "WINDIR")
    env = {k: os.environ[k] for k in inherited if k in os.environ}
    profiles = ("HOME", "XDG_CONFIG_HOME", "USERPROFILE", "APPDATA", "LOCALAPPDATA")
    for key in (*profiles, "TEMP", "TMP", "TMPDIR"):
        env[key] = str(work)
    env["RUST_RAG_MERGE_CONFIG"] = "0"

    def run(*args: str, data: str = "") -> dict:
        result = subprocess.run(
            [executable, "--config", "rag.toml", "--json", *args],
            cwd=work,
            env=env,
            input=data.encode("utf-8"),
            stdout=subprocess.PIPE,
            check=True,
        )
        return json.loads(result.stdout)

    (work / "rag.toml").write_text(CONFIG, encoding="utf-8")
    shutil.copyfile(ROOT / "examples/tokenizer.json", work / "tokenizer.json")
    docs = work / "docs"
    docs.mkdir()
    for name in FIXTURES:
        shutil.copyfile(ROOT / "tests/fixtures" / name, docs / name)
    for site in range(32):
        sections = [
            f"## {service} at site {site}\n\n"
            f"Check the {service} audit log before upgrading cluster {site}-{replica}. "
            f"Restore a snapshot if the {service} deployment fails. "
            f"Keep backups for {30 + site + replica} days.\n"
            for replica in range(3)
            for service in ("database", "archive", "gateway")
        ]
        (docs / f"site-{site}.md").write_text("\n".join(sections), encoding="utf-8")

    initial = run("index")
    unchanged = run("index")
    (docs / "site-0.md").unlink()
    (docs / "operations.md").write_text(
        "Rollback requires a fresh snapshot.\n", encoding="utf-8"
    )
    changed = run("index")
    if not (
        initial["updated"] == unchanged["unchanged"] > 0
        and changed["updated"] == 1
        and changed["removed"] == 1
    ):
        raise RuntimeError("The training index did not exercise incremental updates")
    run("status", "--files")
    run("snapshot", "portable.sqlite3")

    for query in ("retry_delay", "gateway audit log", "rollback snapshot"):
        if not run("search", query)["hits"]:
            raise RuntimeError(f"No training results for {query}")
    question = "How long do we keep database backups before upgrading a cluster?"
    reference = run("context", data=question)["context"]
    if not reference:
        raise RuntimeError("The training query returned no context")
    parts = [{"type": "text", "text": text} for text in (reference, question)]
    request = {
        "prompt": {"messages": [{"role": "user", "content": parts}]},
        "context_limit": 160,
        "reference": reference,
    }
    run("fit", data=json.dumps(request))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("executable", type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="rust-rag-pgo-") as directory:
        train(args.executable.resolve(strict=True), Path(directory).resolve())
