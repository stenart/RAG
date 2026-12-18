# Rust RAG for OpenCode

Search documents and code from a Rust library, a command line, or OpenCode. The index lives in a SQLite file. You can search offline, use an OpenAI-compatible embedding model, or combine keyword and vector results. The `ask` command sends selected excerpts to a chat model and shows numbered sources when the answer cites them.

Use [resumable indexing](#resume-an-interrupted-index), [scheduled refreshes](docs/watch.md), [portable snapshots](docs/snapshots.md) and [source plugins](docs/plugins.md) for larger collections.

See the [project roadmap](roadmap.md) for planned work, linked issues, and completed features.

## Try it locally

**Version 0.6.1** adds an [interactive terminal interface](docs/tui.md), [shared model providers](docs/providers.md) and remote chat token counting. Upgrade the CLI and OpenCode adapter together. **Existing model configs require a manual change.** Move URLs and credentials into named providers in every config layer, set each model's `provider`, then validate and review project trust again.

Run `rust-rag` with no arguments in a terminal to start the TUI. Use `rust-rag --config path/to/rag.toml tui` to choose a file. You can edit settings in forms or TOML, inspect the merged settings and review a diff before saving. Commands and piped input still work in scripts.

The editor and [annotated reference](rag.example.toml) share one settings catalog. Print a clean template with `rust-rag config generate`, create a new file with `rust-rag config generate --output sample.toml`, or check the repository copy with `rust-rag config generate --check`. The generator ignores your configuration and never reads credentials.

### Windows releases

Download `rust-rag-windows-x86_64.zip` from [Releases](https://github.com/stenart/RAG/releases) and extract the entire archive. It contains `rust-rag.exe`, `rag.example.toml`, this README and three ready-to-use packages under `plugins/`. In PowerShell, check the installed packages from the extracted directory.

```powershell
.\rust-rag.exe --config .\rag.example.toml plugins list
```

By default the CLI looks for `plugins` beside the primary TOML file. If your project configuration lives elsewhere, copy the `plugins` directory there or set `[paths]` → `plugins` to the extracted directory's absolute plugin path. Review and approve each enabled instance. See [source plugins](docs/plugins.md) for examples.

### Build from source

Build with stable Rust 1.97 or later, Cargo, and a C/C++ toolchain. On Linux the build includes the D-Bus client library. A running Secret Service is only needed to use OS-stored keys. SQLite and the document readers build with the crate. Run the following in the source directory.

```sh
cargo install --path . --locked
rust-rag --config examples/demo.toml index
rust-rag --config examples/demo.toml search "rollback"
rust-rag --config examples/demo.toml search "Berne"
```

The offline demo needs no credentials. To run it in isolation from your user settings, set `RUST_RAG_MERGE_CONFIG=0` for the demo commands. It uses a small tokenizer JSON and indexes a PDF, DOCX, XLSX, Markdown file and Python source file. The first query finds the rollback procedure on page 3 of `handbook.pdf`. The second finds cell B7 on sheet Q2 of `plans.xlsx`. If Cargo's bin directory is off PATH, use `cargo run --locked --` in place of `rust-rag`.

### Optimized builds

Use the [release build instructions](docs/releases.md) to build the native CLI with profile-guided optimization (PGO) and fat link-time optimization (LTO). Both the CLI and the separately built WASM plugins use the `optimized` profile.

## Index a project

Run these commands from the project directory. With user defaults, `init` creates a short project file containing just roots and a database. Otherwise it creates the [full starter configuration](rag.example.toml). It preserves existing files.

```sh
rust-rag init
rust-rag --json config-path
# Edit rag.toml and review files, destinations and credential sources.
rust-rag config validate
rust-rag trust grant
rust-rag doctor
rust-rag index --dry-run
rust-rag index
rust-rag status --files
rust-rag search -k 3 "retry_delay"
```

The full starter uses local keyword search. A project that inherits user settings can use remote services. Review all listed files before granting trust.

### Incremental indexing

**Index format upgrade.** The first write to an older live database upgrades it to format 2 so different plugin instances can index the same citation URL independently. Existing chunks and incremental metadata are preserved. Upgrade every CLI that opens the live database, including any running watcher, because older versions cannot open format 2. Read-only snapshots retain format 1.

Run **`rust-rag index` again** after changes. Each run scans the roots and removes deleted or excluded sources. With unchanged indexing settings, matching file sizes, timestamps and platform file metadata let Rust RAG skip reading, parsing and embedding unchanged files. When metadata changes it checks the content hash, so touching a file alone does not force re-embedding. Start [`rust-rag watch`](docs/watch.md) to keep it current automatically.

The first refresh of an older index populates the metadata table and re-reads DOCX and XLSX files once for the improved extractors. For filesystems or sync tools that can preserve metadata across same-size edits, set `fast_incremental = false` under `[files]` to hash every file on each pass. Unchanged content still reuses its chunks. In `rust-rag --json index`, `metadata_reused` counts local files whose metadata allowed Rust RAG to skip reading their bytes. These files can still receive new vectors if the embedding model changes.

The index refresh uses one SQLite transaction. A fatal error rolls back the refresh, so readers can continue using the last completed index with its original settings. Requests already sent to a provider cannot be recalled.

* `index --dry-run` lists candidate paths and oversized files without parsing or sending content.
* `index --skip-errors` omits unreadable local documents and removes any earlier indexed versions of them. Filesystem, plugin synchronization and model failures still interrupt the refresh.
* `index --rebuild` processes the entire corpus. Use it if a provider replaces a model behind an unchanged model ID.
* `status` checks stored settings and counts without rescanning. **`status --files`** lists each indexed path or wiki URL with its chunk count. The JSON form adds `sources` with `path` and `chunks` for each entry.

### Resume an interrupted index

After a failed file, page, or provider request, inspect the saved progress and continue from the failed work.

```sh
rust-rag status
rust-rag index --resume
```

| Command | Effect |
| --- | --- |
| `index --resume` | Resume the unfinished manual run, including a previous rebuild. |
| `index --resume --skip-errors` | Continue past an unreadable local document and remove any earlier indexed copy. |
| `index` | Discard unfinished manual work and run a fresh incremental scan against the last committed index. |
| `index --rebuild` | Discard unfinished work and force full extraction and embedding. |
| `index --dry-run` | Preview local candidates and enabled plugin names without contacting source servers or changing the checkpoint. |

Each changed document's chunks and each validated embedding response are saved separately from the searchable index. This works even with the model cache off, including requests split to fit a context window. A retry inventories the sources again, so edits or deletions made during downtime take effect. Matching saved chunks and vectors are reused. Only a successful refresh publishes changes. Searches and exports continue to see the last committed version.

`rust-rag --json status` includes `checkpoint` when manual work is pending. It reports the stage, processed and total counts when available, completed staged documents, saved embedding batches and whether the current configuration is compatible. The final JSON report includes `resumed`, `recovered` and `recovered_vectors`. Missing or incompatible checkpoints cause `--resume` to fail. Check the configuration before running a fresh `index`.

Changing roots or filters reconciles membership and preserves compatible documents. Changing the embedding model regenerates vectors from existing chunks when compatible. Changing chunk size, overlap or the shared chunk tokenizer requires splitting the documents again. Poll intervals, retry settings and answer preferences do not force re-embedding.

**Keep the private work directory next to the index on a protected local disk.** Its name starts with `.rust-rag-work-`. Unfinished work includes unencrypted text and vectors. Completed checkpoints are removed after publication. Allow extra disk space for work in progress. Distribute only an authorized snapshot.

### Writer locks and renamed databases

Only one refresh can write to a database at a time. If a refresh is already running, wait for it to finish or stop the active watcher with Ctrl+C before retrying. An idle watcher allows manual indexing. The operating system releases the lock when the process exits. **Leave `writer.lock` in place.** Its presence alone does not mean another process holds the lock.

On Windows, older builds opened the writer lock for append only, which could fail even with no other writer. Update the CLI and restart any watcher. If the error persists, check the reported OS error, write access to the database directory and whether the filesystem supports file locking. Keep the live index on a local disk.

Before renaming a live database, close all readers and writers. If SQLite files such as `-wal`, `-shm` or `-journal` remain, preserve them with the database and back up the complete set before proceeding. A WAL can contain committed changes. Avoid moving the main file alone.

After a clean rename, update `paths.database` relative to the TOML file that defines it. Check `rust-rag --json config-path` and any `RUST_RAG_DB` override. Review and regrant project trust if needed. Run `rust-rag status` to confirm the new path and counts, then `rust-rag index`. A new path has its own lock and checkpoint directory. The committed index is reusable, but `--resume` only sees unfinished work under the original path.

### Scheduled updates and sharing

Run `rust-rag watch` under the publishing user's account. By default it scans local roots every minute and checks each remote instance every 15 minutes. Set `[watch]` intervals or a plugin's `interval_seconds` to change those times. The watcher resumes its own checkpoints, backs off after failures, and never grants permissions. Manual runs share its writer lock and use a separate checkpoint. See [running at login on Windows, Linux and macOS](docs/watch.md).

To publish a searchable copy, set `relative_root = "."` under `[paths]` on the publisher, with all local roots under that directory. Use a new destination for each export.

```sh
rust-rag index
rust-rag snapshot ./shared/knowledge.sqlite3
```

Recipients point `paths.database` at a local copy. Set `paths.relative_root` to the recipient's checkout to expand citations, or omit it to display relative keys. They can search the snapshot without the original files, source plugins or wiki credentials. Model services still need their own configuration. **Anyone with the snapshot can read its indexed content.** See [sharing a searchable index](docs/snapshots.md) for the publisher and recipient configurations.

### Troubleshooting missing documents

1. Run `rust-rag doctor` and `rust-rag index --dry-run`. If a file is absent, check the [roots, ignore rules and extension list](#paths-and-filters). A custom `files.extensions` replaces the defaults. Files larger than `files.max_bytes` (16 MiB by default) appear separately as oversized.
2. If the file is eligible, check `rust-rag status`. Use `rust-rag index --resume --trace` for compatible saved work or `rust-rag index --trace` to start fresh. Inspect any extraction errors. A PDF needs a text layer. Run OCR on scans first. Save Excel workbooks with calculated formula results. Documents with no usable text or cell values produce an explicit error.
3. Check `rust-rag status --files`, then use `rust-rag search` with a distinctive phrase. A file with indexed chunks may still fall below the ranking or automatic context thresholds for a particular question.

### Indexing progress and tracing

`rust-rag index` shows live progress on stderr and writes the final report to stdout. The terminal shows the current filename, percentage, completed and eligible files, new chunks, errors, elapsed time and estimated time remaining. For example, a vector refresh might show

```text
Embedding · 25% · 30/120 files · 284 chunks written · 1 error · elapsed 40s · ETA 2m 00s · handbook.pdf
```

The ETA starts after the first file or partial batch. It uses average processing time per file, with partial credit for finished sections and batches within a file. Scanning and setup time are excluded. Mixed file sizes, unchanged files, cache hits and provider latency can change the estimate. Updates follow work events, so the display pauses during a single slow extraction or network call. The CLI limits routine updates to about once per second and reports significant transitions immediately.

* The completed count includes unchanged files and skipped extraction errors. Oversized files are counted separately. The live chunk count covers writes in this run. The final report counts all chunks in the index.
* Skipped files and reasons appear immediately in the terminal. With `--skip-errors`, indexing continues past extraction errors. A fatal failure exits nonzero and preserves the previous committed index. Only a successful commit reaches 100%.
* Use `--trace` or `RUST_RAG_TRACE=1` for detailed timings, file numbers, extraction and chunk counts, embedding cache activity, token budgets and HTTP status codes. Trace events omit document text, keys, filenames, model IDs and URLs. Normal terminal progress and error messages can include local paths and provider details. Review logs before sharing them.

```sh
rust-rag index --trace
rust-rag index --progress never
rust-rag --json index --progress always
rust-rag --json index --progress json --trace 2>index-events.jsonl
```

Set `--progress` or `RUST_RAG_PROGRESS` to `auto` (default), `always`, `never` or `json`. The default hides progress when `--json` is active. `always` shows terminal progress with either output format. `never` suppresses progress and preserves error reporting. The dry run lists planned files, oversized files and configured plugin names without contacting the sources.

For scripts, `--json index --progress json` keeps a single final JSON report on stdout. Read stderr line by line and select `event = "index_progress"` for the stage, `completed`, `total`, `percent`, `chunks`, `errors`, `oversized`, `elapsed_seconds` and `eta_seconds` (null when unavailable). During scanning, `total` is the number found so far. A fatal error produces a redacted `index_error` record with `checkpoint_saved` indicating whether progress was saved. When enabled, trace records on this stream are JSON too. Redirect logs outside the indexed roots.

Rust callers can use `rag.index_with_progress(options, |progress| { /* update UI */ })`. The callback runs synchronously. Paths and file warnings are available to the callback but excluded from serialized progress. The library emits `tracing` events and leaves subscriber setup to the caller.

### Configuration discovery

The CLI and OpenCode **merge configuration files by default**. Run `rust-rag --json config-path` to see `configs` in the order they apply, from lowest to highest priority. The result also includes the primary path in `config` (or `null`) and a `requires_trust` flag. Plain `rust-rag config-path` shows just the primary path. Neither command reads API keys, opens an index or calls a model.

First, Rust RAG loads the available user settings for your platform.

| Platform | User files in load order |
| --- | --- |
| Windows | `%APPDATA%\rust-rag\rag.toml` (Roaming), then `%LOCALAPPDATA%\rust-rag\rag.toml` (Local wins). Windows Known Folders respect redirected locations. |
| macOS | `~/Library/Application Support/rust-rag/rag.toml` |
| Linux and other XDG systems | `$XDG_CONFIG_HOME/rust-rag/rag.toml` when the variable is an absolute path, otherwise `~/.config/rust-rag/rag.toml` |

Next, Rust RAG applies one project file. It checks `--config PATH` (or `-c PATH`) first, then `RUST_RAG_CONFIG`, then `./rag.toml` in the working directory or OpenCode project root. An explicit override skips the implicit project file and keeps user defaults. An explicit path must exist. Unreadable files, invalid TOML and broken symlinks stop loading.

* Later files override individual keys. Tables merge recursively. Arrays such as `paths.roots` and `files.exclude` replace the earlier list in full.
* A relative path uses the directory of the file that defines that key. Built-in path defaults use the primary file's directory. CLI and environment path overrides still apply last.
* Changing a provider's `base_url` or protocol clears its inherited credential settings. Set `api_key_env` or `api_key_keyring` alongside the new URL if needed. Selecting one credential source replaces the other.
* To use only the highest-priority file, set `RUST_RAG_MERGE_CONFIG=0` in the environment. The switch also accepts `false`, `off` or `no`. Unset it to restore merging. In PowerShell, use `$env:RUST_RAG_MERGE_CONFIG = "0"` and restart OpenCode from that shell.

**Inheriting a chat model.** Keep `[chat]` with your `model` and `provider`, plus any custom `[providers.NAME]` settings, in the user config. This project file keeps the index local and inherits the user model for `ask` and `rag_ask`.

```toml
[paths]
roots = ["."]
database = ".rust-rag/index.sqlite3"
```

If your project already contains sample values from `rust-rag init`, remove any keys you want to inherit. An explicit `model = ""` overrides the user value too. Use `rust-rag config validate` to check the merged settings before granting trust.

`rust-rag init --user` creates the preferred per-user file (Local on Windows). To create a Roaming config on Windows, use PowerShell with `rust-rag --config "$env:APPDATA\rust-rag\rag.toml" init`. Set explicit user roots and a database if you want to share a corpus. A user file with `roots = ["."]` indexes its own directory.

### Project trust

**Upgrading from 0.5.0** requires the current CLI and plugin together. Review all active files before granting project access. Check the roots, exclusions, database and cache destinations, tokenizers, model URLs, proxy and credential names. Existing indexes remain usable when the indexing settings are unchanged.

```sh
rust-rag --json config-path
rust-rag config validate
rust-rag trust status
# After reviewing all listed files
rust-rag trust grant
rust-rag doctor
```

Automatic discovery of `./rag.toml` requires a matching grant before any configured paths, credentials or providers are used. A blocked project cannot fall through to a user config. Each CLI invocation checks the selected path, resolved target and exact TOML bytes of every active file. Adding, removing or editing a layer, switching checkouts or retargeting a symlink can require a new grant. **When upgrading**, existing single-file grants remain valid if the same file is still the only one loaded. If user settings now apply too, review all the listed files and grant trust again. Regranting replaces the old approval. Run `rust-rag trust revoke` to remove it even when the file has been deleted. A running Rust library instance retains its loaded settings until you reopen it.

The `trust` commands manage `./rag.toml` unless you name a file with `--config` or `RUST_RAG_CONFIG`. They store only fingerprints under `rust-rag/trust` in the preferred platform config directory, outside the project. `--json trust status` includes `trusted` and an opaque `revision` when approved. Inspecting status never approves a project. No TOML option can grant trust.

**Explicit overrides and per-user settings are trusted inputs.** `--config PATH`, `RUST_RAG_CONFIG` and `Rag::open(path)` select a file deliberately without writing a grant. For automation that pins an auto-discovered project path, pass `--require-trust --config PATH`. The OpenCode plugin preserves this distinction. Use absolute paths for trusted overrides and for `RUST_RAG_BIN`, especially when working in unfamiliar checkouts. Trust covers configuration selection. Review the plugin code, documents, symlinks, executable, and OpenCode's own project permissions separately.

### Diagnostics

`rust-rag config validate` checks TOML, glob syntax, and setting ranges without opening paths named inside the file. It works before a grant. For local troubleshooting after approval, run `rust-rag doctor`. It checks root access, tokenizer JSON, index integrity and compatibility, cache status, TLS and proxy settings, configured windows, and active model configuration. Offline checks inspect configured environment credentials locally and skip OS key access and network requests. Warnings such as an absent index or approximate token counts do not fail the command.

```sh
rust-rag --json doctor
rust-rag doctor --online
```

`--online` sends small **synthetic** requests through the configured embedding, reranking and chat clients and any applicable remote tokenizers. This bypasses the cache, can unlock the OS credential store and may incur provider charges. It sends no corpus text or chat history. Reports omit paths, model names, endpoint URLs, credentials and provider response bodies. JSON reports contain `ok`, `online` and `checks`. Each check has a name, status (`pass`, `warn`, `skip`, `error`) and message. Errors produce a nonzero exit code with the report on stdout.

### Persistent model cache

Persistent caching is **off by default**. Enable it for repeated lookups or documents that share unchanged text. The default cache filename appends `.cache.sqlite3` to the effective index path, including any `--database` override. To choose another location, set `cache.path` relative to the TOML file or use an absolute path.

```toml
[cache]
enabled = true
# path = ".rust-rag/model-cache.sqlite3"
max_entries = 10000
ttl_seconds = 86400
```

* The cache stores normalized document and query embeddings plus remote token counts and any reported window. Keys separate endpoints, models, credential identities and remote tokenizer settings. A hit still respects the current context limit and vector dimension. Local counts are recomputed. Reranker scores and generated answers are always fresh.
* Entries expire after the configured lifetime in seconds. The oldest insertions are evicted first when total entries exceed `max_entries` (1–1,000,000). Expired entries may remain on disk until the next cache use or clear. The cache is separate from index transactions, so valid entries may outlive a failed refresh.
* Cache keys use hashes. The cache omits raw prompts, documents and API keys. **Embeddings are sensitive and unencrypted.** Keep the cache in a private location outside version control. Turning caching off preserves existing entries.
* `rust-rag cache stats` shows live embeddings, token counts and expired entries. `rust-rag cache clear` deletes all entries in the selected cache, even when disabled, without touching the document index. If a provider replaces a model behind the same ID, clear the cache and run `rust-rag index --rebuild`. With caching enabled, rebuilding also invalidates the selected embedding model's cached vectors and counts.

### Paths and filters

TOML paths can be absolute or relative to the **configuration file's directory**. Use regular filesystem paths. Shell expansions such as `~` and `$HOME` are literal inside TOML. Choose a separate database for each corpus.

```toml
[paths]
roots = ["docs", "src", "../handbooks/support.pdf"]
database = ".rust-rag/project.sqlite3"
tokenizer = "../models/embedding/tokenizer.json"

[files]
extensions = ["md", "rs", "ts", "pdf", "docx", "xlsx"]
exclude = ["**/private/**", "**/secrets.*", "**/*.generated.ts"]
max_bytes = 16777216
respect_ignore_files = true
fast_incremental = true

[chunking]
size = 384
overlap = 48
```

Every root must exist. A root may name a file or a directory. Overlapping roots are deduplicated by canonical path. Globs match paths relative to **each root**, or the basename for an explicitly named file. Put `**/` before a pattern to match at any depth. Check the dry run carefully when adding nested roots.

Directory walks respect `.gitignore`, `.ignore` and Git exclude rules. Parent ignore files can apply even outside a Git repository. To include one ignored document, add its file path directly to `paths.roots`. To bypass ignore files across all roots, set `files.respect_ignore_files = false` and **review the dry run for private files** before indexing.

Directory walks still skip hidden entries, nested symlinks and common generated directories such as `target`, `node_modules`, `dist`, `build`, `vendor` and `__pycache__`. Explicit roots are resolved directly. Extension, exclusion and size filters still apply. The scanner excludes all active TOML files, tokenizers, the index, the cache and plugin manifests and components.

Omit `files.extensions` to use the [built-in list](src/scan.rs), which includes PDF, DOCX, XLSX, Markdown, text, many programming languages and common configuration formats. A custom list replaces the defaults. Extensions are case-insensitive. Extra extensions are read as UTF-8 text.

| Setting | CLI override | Environment override |
| --- | --- | --- |
| Configuration file | `--config` or `-c` | `RUST_RAG_CONFIG` |
| Input paths | Repeat `--root` to replace the roots | Use the TOML array |
| SQLite file | `--database` | `RUST_RAG_DB` |
| Hugging Face tokenizer | `--tokenizer` | `RUST_RAG_TOKENIZER` |

CLI paths override environment paths, which override the TOML. CLI and environment paths resolve from the working directory. Reuse the same overrides for indexing and queries. Changing roots, filters, chunk settings, the chunk tokenizer, or the embedding endpoint or model ID requires a refresh. Search checks the index signature to prevent accidental reuse. Adjusting the chat model or top-k does not require reindexing.

### Tokenizer JSON

Set `paths.tokenizer` to a complete Hugging Face Tokenizers `tokenizer.json`, including the model and vocabulary. Use the tokenizer associated with your embedding model. A vocabulary-only JSON, `tokenizer_config.json` or a tiktoken ranks file has a different format. The [demo tokenizer](examples/tokenizer.json) splits on whitespace for testing.

Tokenizers 1.0 measures chunks and their overlap directly on UTF-8 slices of the original text. Indexing disables padding, truncation and inserted special tokens. Chunk size targets the configured token count. Unicode boundaries, indentation and very sparse tokenizers can affect exact counts. Without a tokenizer, units are Unicode characters. Defaults are 1,200 units with 150 units of overlap. Set overlap below size. Keep enough room for the remote model's own special tokens.

**Upgrading a tokenizer-based index** requires one `rust-rag index` refresh because token boundaries can change. Character-based indexes keep their existing chunking rules.

## Source plugins

The CLI loads WebAssembly source plugins from disk with Wasmtime. Install the host and build the Confluence Data Center 10, GitHub Wiki and offline example packages separately. **Upgrading from a CLI with embedded plugins?** Install the packages before your next remote refresh.

```sh
# Run from the Rust RAG repository root.
cargo install --locked --path . --features plugins --force
rustup target add wasm32-unknown-unknown
cargo run --locked --manifest-path plugins/Cargo.toml -- --output-dir "/path/to/project/plugins"
```

Replace the output path with the `plugins` directory beside your project's `rag.toml`. The builder defaults to `./plugins` in the current working directory. To use a different installation directory, set `plugins` under `[paths]` in the configuration. See [installation and directory layout](docs/plugins.md#install-source-plugins).

Run `rust-rag plugins` or `rust-rag plugins list` to see installed plugin IDs and configured instances. A single package can serve [several named instances](docs/plugins.md#configure-instances), such as two Confluence sites with separate tokens. Use the instance name for approvals and credentials.

Each instance has its own schedule, scope, credentials and permissions. Review plugin access separately from project trust. The first interactive `index` can prompt for approval and missing OS credentials. OpenCode, JSON mode and the watcher require prior approval. Changes to component bytes, manifest, credential bindings or access scope require review again. Use `rust-rag plugins revoke <instance>` to withdraw approval. See [permissions and external plugin setup](docs/plugins.md).

### Confluence Data Center 10

Add this section to the publisher's configuration. Use the actual site URL including any context path, without `/rest/api`. Keep local roots for a combined index, or set `roots = []` under `[paths]` for remote sources only.

```toml
[plugins.company-wiki]
plugin = "confluence"
enabled = true
base_url = "https://wiki.example.org/confluence"
spaces = ["ENG", "OPS"]
interval_seconds = 1800

[plugins.company-wiki.credentials.pat]
keyring = "company-wiki"

[plugins.company-wiki.attachments]
enabled = true
extensions = ["pdf", "docx", "xlsx"]
max_bytes = 16777216

[plugins.company-wiki.retry]
max_retries = 3
initial_delay_seconds = 2
max_delay_seconds = 30
```

Review all configuration layers before granting project trust. For a project using the OS password store, enter your personal access token at the credential prompt.

```sh
rust-rag config validate
rust-rag trust grant
rust-rag plugins list
rust-rag plugins inspect company-wiki
rust-rag plugins approve company-wiki
rust-rag credential list
rust-rag credential set company-wiki.pat
rust-rag index
rust-rag status --files
```

For environment credentials, replace `keyring` with `env = "RUST_RAG_CONFLUENCE_PAT"` and omit the credential command. Keep the PAT out of TOML and command arguments. The Rust host handles authentication, [system certificates and proxy settings](#system-certificates-and-proxies).

Attachments are opt-in. The [Confluence connector](plugins/confluence/README.md) lists their revisions separately from page edits and uses the existing PDF, DOCX and XLSX readers. Unsupported or unreadable attachments do not block healthy pages. Failed extraction removes any old text on successful publication and the same rejected revision is skipped on future runs. Use `--rebuild` to force a retry. Image-only documents need OCR.

If a page or attachment changes during retrieval, Rust RAG retries that item with refreshed metadata after 2, 4 and 8 seconds by default. It records the final consistent revision. A permission error or exhausted retry budget preserves the previous searchable copy and the checkpoint. Fix the cause and run `rust-rag index --resume`.

**Upgrade from the original connector.** The `confluence` Cargo feature remains an alias. Existing `[confluence]` configuration and `credential set confluence` remain supported. Use `plugins approve confluence` and refresh once. Rebuild any external legacy component against the new source interface. Do not configure the same instance twice.

### GitHub Wiki

Install Git 2.31 or newer on the indexing machine. Name the GitHub.com repository without a URL or `.wiki.git` suffix. Omit the credential binding for public access.

```toml
[plugins.project-wiki]
plugin = "github-wiki"
enabled = true
repository = "owner/repository"
interval_seconds = 3600
credentials.pat.keyring = "project-wiki"
```

Run `rust-rag plugins approve project-wiki` and, for the keyring binding, `rust-rag credential set project-wiki.pat`. The [GitHub Wiki guide](docs/github-wiki.md) covers private access, Git transport, supported text formats and incremental refreshes.

**Protect all offline copies.** Search, `ask` and OpenCode read indexed pages without checking live permissions. Revoking a PAT or losing access does not erase existing data. Use a separate protected database per identity. Embeddings, reranking, chat and OpenCode can send excerpts to your configured providers. OpenCode citations include wiki URLs.

## Configure remote models

Set the server URL and credential source once per provider. The built-in `openai` and `claude` providers use `OPENAI_API_KEY` and `ANTHROPIC_API_KEY` respectively. Claude supports native Messages for chat, verification and chat reranking. Use an embedding provider for vector retrieval. See the [provider and migration guide](docs/providers.md).

```toml
[retrieval]
mode = "hybrid"
top_k = 5

[providers.work]
base_url = "https://models.example.org/v1"
api_key_env = "RUST_RAG_API_KEY"

[embeddings]
provider = "work"
model = "text-embedding-3-small"

[chat]
provider = "work"
model = "gpt-4o-mini"
```

Supply the named environment variable to the CLI and OpenCode through your shell or secret manager. For a desktop login, you can also use the [OS password store](#os-password-store). Use HTTPS for remote services. The client does not follow redirects. Set the top-level `timeout_seconds` (default 90) and `embedding_batch_size` (default 16) before the first TOML section.

```sh
rust-rag index --dry-run
rust-rag index
rust-rag ask -k 4 "How do we roll back a release?"
rust-rag --json search -- "retry_delay"
```

| Mode | Retrieval | What reaches the embedding service |
| --- | --- | --- |
| `lexical` | SQLite FTS5 with BM25 | Nothing |
| `vector` | Exact cosine similarity over normalized embeddings | Indexed chunks during refresh, then each query |
| `hybrid` | Reciprocal rank fusion of both lists | Same as vector |

The client posts arrays of strings to `/embeddings` and validates indexed float vectors. It stores them as little-endian floats. Vector search scans the index, so latency grows with the number and size of vectors. This design suits local projects and document collections.

### Answers and citations

By default, `ask` asks the model to answer simple questions directly, cite substantive claims and include citations when you request them. Change the policy for one question with `--citations` or set the default in your TOML file. No reindexing is required.

```sh
rust-rag ask "Who maintains the catalog?"
rust-rag ask --citations always "How do the two retention policies differ?"
rust-rag ask --citations never "Summarize the deployment procedure."
rust-rag --json ask "What are the exceptions to the policy?"
```

```toml
[ask]
citations = "auto"
min_lexical_ratio = 0.001
verify = false
verify_json_mode = true
```

| `ask.citations` | What you see |
| --- | --- |
| `auto` | The model decides which claims need attribution. The CLI lists only sources referenced by valid markers such as `[2]` or `[1, 3]`. |
| `always` | Requests inline citations. If the model supplies none, the CLI lists the reviewer's supporting passages when verification is enabled, or all passages sent to chat otherwise. |
| `never` | Requests an uncited answer and hides recognized citation markers and the source list. |

Use `--json` to audit any mode. The `sources` array contains all passages sent to chat, including their local paths and adjusted line ranges. The `citations` array holds the source IDs selected for display. A citation links to a passage. Check the passage to verify the model's interpretation.

In lexical and hybrid retrieval, `ask` filters common English question words and favors matches covering all key terms. It preserves uppercase abbreviations and code identifiers. Quote a literal keyword or a filename containing spaces, such as `"Release Guide.md"`. Explicit filenames can match indexed paths locally. Embeddings and reranking still use the original question. Use `-k` to request 1–50 passages.

To reduce unrelated context, `ask.min_lexical_ratio` drops partial keyword matches scoring below a fraction of the best raw BM25 score. The default `0.001` drops matches below 0.1% of the best score. Set it to `0` to retain weak matches or increase it up to `1` for stricter filtering. A configured reranker gets the full candidate pool. This setting leaves vector scores and manual `search` unchanged.

With matches, `ask` makes one non-streaming generation request to `/chat/completions` or Anthropic `/messages` by default. It quotes each passage as untrusted text and places your full question last. When space permits, each passage has a file label, line range and any page or sheet information. The CLI resolves file labels to paths locally. Paths already in your question or document text are still sent. With no matches, `ask` skips chat and reports that it found no evidence.

### Optional answer verification

Use `--verify` to check a draft before displaying it. To enable the check by default, set `verify = true` in the existing `[ask]` section. You can override that setting with `--no-verify`. No reindexing is required.

```sh
rust-rag ask --verify "What approvals are required for an emergency release?"
rust-rag --json ask --verify --citations always "Which exceptions apply?"
rust-rag ask --no-verify "Who owns the catalog?"
```

Verification makes **one extra request to the same chat model and endpoint**. The reviewer sees the full question, the exact numbered passages used for generation and the draft before local paths are expanded. It checks claims, values, conditions and citations, then keeps the draft, replaces it with a corrected answer or reports insufficient evidence. The extra call adds latency and may increase billing. The model can still misinterpret a passage or repeat a mistake.

Rust checks that each supporting quote occurs in the designated passage and that the review covers the final answer's recognized citations and file references. It displays only the final answer using your citation policy. When verification is enabled, `--json` also reports a `verification` field.

| Value | Meaning |
| --- | --- |
| `supported` | The reviewer accepted the draft and supplied matching evidence. |
| `corrected` | The reviewer provided a replacement answer and matching evidence. |
| `insufficient` | The reviewer could not establish the answer. The CLI withholds the draft and returns a short message. |
| `no_matches` | Retrieval found no passages. Both chat requests were skipped. |

The review request uses JSON mode by default on OpenAI-compatible servers. Native Claude uses a prompted JSON verdict. If your server rejects `response_format`, set `verify_json_mode = false` under `[ask]`. The reviewer must still return a valid JSON verdict. Run `rust-rag doctor --online` with `ask.verify = true` to exercise both calls with synthetic data.

If the review fails, returns invalid evidence or exceeds the context window, `ask` exits with an error and withholds the draft. For an oversized review, try fewer excerpts with `-k` or ask for a shorter answer. The OpenCode [`rag_ask` tool](opencode/README.md#manual-tools) accepts a per-call `verify` boolean. Automatic context injection is independent of this setting.

### System certificates and proxies

Rust RAG verifies TLS certificates and hostnames using the native trust roots. This applies to embedding, reranking, chat, remote tokenization and HTTPS proxy connections. Install your organization's CA in the platform trust store. If you set `SSL_CERT_FILE` or `SSL_CERT_DIR`, the native certificate loader takes its roots from those PEM locations instead of the default store. Include all the roots you need. There is no flag to skip certificate verification.

```toml
[network]
proxy = "system"
```

| `network.proxy` | Behavior |
| --- | --- |
| `"system"` (default) | Read `HTTP_PROXY`, `HTTPS_PROXY`, `ALL_PROXY` and `NO_PROXY`, including lowercase forms. The HTTP client also supports static Windows and macOS system proxy settings when environment configuration is absent. |
| `"http://proxy.example.org:3128"` | Use a fixed HTTP or HTTPS proxy for the Rust client. Respect `NO_PROXY` / `no_proxy`. Keep usernames and passwords out of this URL. |
| `"direct"` | Ignore proxy settings and connect directly. |

For a local inference server, you can add `localhost,127.0.0.1,::1` to `NO_PROXY`. For proxy authentication, supply an authenticated proxy URL through the standard environment variables in system mode. If your network uses a PAC script or automatic discovery, configure the actual proxy address explicitly. These settings affect Rust's requests. The OpenCode host manages its own generation provider.

### OS password store

Choose once per provider. Keep `api_key_env` for existing environment-based credentials, use `api_key_keyring` for OS storage, or omit both for an unauthenticated service. Specifying both in one section is an error.

```toml
[providers.work]
base_url = "https://models.example.org/v1"
api_key_keyring = "work-models"  # account label only

[embeddings]
provider = "work"
model = "embedding-model"
tokenizer_source = "remote"
```

Run `rust-rag credential` or `rust-rag credential list` to see model and plugin targets, their credential sources and which accept `credential set`. Listing never reads the password store or reveals secret values. Confirm the active configuration files and endpoint before saving a key at the hidden terminal prompt.

```sh
rust-rag --json config-path
rust-rag credential list
rust-rag credential set provider.work
rust-rag credential check provider.work
```

Model names `embeddings`, `reranker` and `chat` are aliases for the selected provider. You can also use a plugin credential named `<instance>.<slot>`, such as `company-wiki.pat`. The original Confluence instance also accepts `confluence`. Run `set` again to rotate a key. For automation, pipe a secret manager's output into `rust-rag credential set embeddings --stdin`. The CLI accepts no key argument. `check` verifies local readability without showing the key or testing it against the server. To remove an entry, use `rust-rag credential delete embeddings`.

| Platform | Provider |
| --- | --- |
| Windows | Credential Manager, generic credential |
| macOS | Keychain |
| Linux | Secret Service over the user's D-Bus session, such as GNOME Keyring or a compatible KWallet setup |

Entries are scoped to the account label and normalized API base URL, including its path. Two models using the same label and base URL share a key. Deleting or rotating that key affects both. Use different labels for separate credentials. When migrating endpoints, delete the old entry while the old URL is still selected if you no longer need it.

The Rust client reads keys only for the selected model and reuses its provider credentials for that model's tokenizer. Stored keys require HTTPS except on loopback, where plaintext requests using stored keys bypass proxies. A locked, missing or unsupported store stops that model call. Rust RAG never saves the API key to TOML, SQLite or a fallback password file. For headless environments without an unlocked store, select `api_key_env` explicitly. OS protection depends on your login session and the provider's access policies. Only use trusted configurations and executables.

## Tokenization for embeddings, chat and reranking

Choose a counter independently in `[embeddings]`, `[chat]` and `[reranker]`, or share defaults on the provider. This example sends embedding inputs to the embedding model's tokenizer and measures reranking inputs locally. Edit the existing sections in `rag.toml`.

```toml
[retrieval]
mode = "hybrid"

[providers.embed]
base_url = "https://embed.example.org/v1"

[providers.rank]
base_url = "https://rank.example.org/v1"

[embeddings]
provider = "embed"
model = "embedding-model"
tokenizer_source = "remote"
context_limit = 8192

[reranker]
enabled = true
provider = "rank"
model = "ranking-model"
tokenizer_source = "local"
tokenizer = "models/ranking/tokenizer.json"
context_limit = 4096
```

* **Remote** uses the selected provider for tokenization. Compatible servers typically expose `/v1/tokenize`. Native Claude uses `/v1/messages/count_tokens`. Use local counting for the built-in OpenAI provider. See [chat templates and remote counting](docs/providers.md).
* **Local** uses the section's Hugging Face `tokenizer` file or, if omitted, `paths.tokenizer`. Set `tokenizer_source = "local"` to require a file. Paths are relative to the TOML file. The model requests still go to their respective servers.
* **Unset** preserves existing behavior. After applying provider defaults, Rust tries the model-specific JSON, then the shared JSON if no model file was specified. With neither file configured, it estimates using UTF-8 bytes plus framing. An invalid configured file raises an error.

### Tokenizer API

The default body is `{"model":"embedding-model","text":"Which branch ships?"}`. The server should return a JSON object such as `{"tokens":[40,12,65,9]}` or `{"count":4}`. The aliases `token_count` and `num_tokens` are also accepted. If the response includes `max_model_len`, Rust uses the smaller of that value and the configured context window. Counts must cover the whole input, including any embedding special tokens the server adds. Unavailable endpoints, invalid replies, conflicting counts and reported truncation stop the affected request.

Tokenization is a provider extension. With a base of `https://host/proxy/v1`, the default route is `https://host/proxy/v1/tokenize`. A bare host also gets `/v1/tokenize`. An explicit `tokenize_endpoint` is an absolute path on the same host, including any proxy prefix.

**vLLM** expects a raw string in `prompt`. For [native vLLM](https://github.com/vllm-project/vllm/blob/main/vllm/entrypoints/serve/tokenize/api_router.py), put the following settings inside each existing `[embeddings]` or `[reranker]` section that uses it. Keep the model ID and provider reference in that section. For chat templates, set `tokenize_field = "messages"` on a compatible server.

```toml
tokenizer_source = "remote"
tokenize_endpoint = "/tokenize"
tokenize_field = "prompt"
```

If a gateway exposes `/v1/tokenize`, keep its path and set `tokenize_field = "prompt"`. Check with `rust-rag doctor --online` after reviewing any changed project settings. This sends synthetic probes for active models.

When `tokenize_field` is omitted, Rust RAG starts with `prompt` for `/tokenize` and `text` elsewhere. If an HTTP 422 validation response clearly identifies one missing field (`prompt`, `text`, `input` or `content`), it retries once on the same route and remembers the working field for that model during the operation. Explicit fields stay fixed. Ambiguous failures stop the request. Token counts and reported context limits are checked after a retry as usual.

**What leaves your machine.** Remote counting sends each input to the tokenizer before the model call, including text that may turn out to be too long. Native reranking counts queries and candidate documents separately. Chat reranking sends the serialized scoring messages. Fitting a long document may require several tokenizer calls for shorter prefixes. Rust reuses recent counts within the operation. Only the opt-in [persistent cache](#persistent-model-cache) retains counts across operations. Remote chat counting can send the full `ask` prompt, passages and verification draft to the selected provider. OpenCode fitting remains local.

Changing just the request counter requires no reindexing. Document splitting still uses `paths.tokenizer` or Unicode characters. Changing that shared file affects the index. Use `injection.tokenizer` to size the OpenCode conversation locally.

## One context window per model

Set `context_limit` to the window your API advertises, in tokens. Put it **before the first TOML section**. The default is 32,768. A remote tokenizer can lower this value by reporting a smaller window. You can override it for each model that has a different window. Native Claude requires `max_tokens`, which Rust derives from the remaining window. There are no separate user-configured input and output limits.

```toml
context_limit = 32768

[paths]
roots = ["docs", "src"]
tokenizer = "models/embedding/tokenizer.json"

[injection]
enabled = true
tokenizer = "models/opencode/tokenizer.json"
top_k = 5
max_context_chars = 6000

[providers.work]
base_url = "https://models.example.org/v1"

[embeddings]
context_limit = 8192
provider = "work"
model = "embedding-model"

[chat]
provider = "work"
model = "answer-model"
tokenizer = "models/answer/tokenizer.json"
```

With a single shared window, set only the top-level value. The `[embeddings]`, `[reranker]`, `[chat]` and `[injection]` sections accept both `context_limit` and `tokenizer` overrides. The first three govern Rust's HTTP clients. The last governs OpenCode generation, which may use a different model from `rust-rag ask`.

**Use a matching tokenizer for each model.** Byte estimates can leave much less room than expected, especially for OpenCode's system instructions and tool schemas. The demo whitespace tokenizer is only a test fixture. A provider's private chat template, visual inputs or special tokens can change its count. Set a smaller effective window if the server adds substantial overhead.

| Request | How it stays within the window |
| --- | --- |
| Embeddings | Sum the remote counts, local counts with special tokens, or byte counts plus two per input. Split at the window or `embedding_batch_size`, whichever comes first. Reject a single oversized chunk or query before calling `/embeddings`. |
| Native reranking | Sum the query count, document count and four framing tokens for each pair. Split the candidate list as needed. If one pair is too large, shorten only the scoring copy of that document. |
| Chat reranking | Budget the serialized messages including scoring instructions and escaped JSON. Split batches or shorten the scoring copy as above. |
| `ask` | Preserve the question and shorten instructions in small windows. Fit passages in rank order, keeping text around matching terms when possible. An oversized first passage leaves room for a second if both fit. Stop if no evidence fits. |
| `ask --verify` | Account for both prompts when selecting passages. Reserve up to a third of the remaining window (at most 1,024 tokens) for the draft, then measure the complete review request again before sending. This reservation does not impose a generation limit. |
| OpenCode | Recheck the assembled chat request after each tool round. Shrink or remove only the injected reference block. See [provider support](opencode/README.md#dynamic-context-budget). |

Serialized chat counts include an eight-token framing allowance. Remote structured message counts use the provider template. To leave more room for answers, reduce the optional RAG block ceiling or the number of excerpts. If an embedding input cannot fit on its own, reduce `chunking.size` and reindex. If a query cannot fit, shorten it.

## Optional reranking

Reranking is **off by default**. Edit the existing section of `rag.toml` to enable it. It applies to search, ask and automatic OpenCode retrieval, in any retrieval mode. Changing reranking settings or request budgets does not require reindexing.

```toml
[providers.ranking]
base_url = "https://models.example.org/v1"
api_key_env = "RUST_RAG_RERANK_KEY"

[reranker]
enabled = true
api = "rerank"
provider = "ranking"
model = "bge-reranker-v2-m3"
candidates = 30
top_k = 5
# min_score = 0.35
# context_limit = 8192
# tokenizer = "models/reranker/tokenizer.json"
```

* `api = "rerank"` posts `model`, `query`, `documents` and `top_n` to `/rerank`. This is a common provider extension. The response must contain one entry per document in `results`, each with a zero-based `index` and finite `relevance_score`.
* `api = "chat"` uses the selected model's OpenAI-compatible `/chat/completions` endpoint or native Anthropic `/messages`. Use a chat model that can return a JSON object such as `{"results":[{"index":0,"relevance_score":0.95}]}` in its message content. It must score each item independently from 0 to 1. The client never switches protocols or providers on its own.

The retriever collects up to `candidates` hits (1–200). The reranker scores them before the final cutoff. Results are merged across batches, sorted by descending score and given fresh citation numbers. Ties retain their original order. Use scores comparable across batches. `min_score` is optional and applies to the new scores. Native score scales vary, so inspect `rust-rag --json search "example question"` before choosing a cutoff.

The default final count comes from `reranker.top_k` when enabled, otherwise `retrieval.top_k`. Explicit CLI or tool counts take precedence for manual lookups. `injection.top_k` takes precedence for automatic retrieval. The candidate pool always bounds the result count. Invalid or incomplete scores fail a manual query. OpenCode can proceed without automatic references on a lookup error.

**When enabled, reranking** sends the question and candidate text to the reranker even for lexical search. No file paths or citation metadata are added to the scoring payload. A document can itself contain private information.

## Adaptive retrieval and deduplication

The following settings are on by default and take effect without reindexing. For a project config, review and grant the edited file again.

```toml
[adaptive]
enabled = true
skip_greetings = true
min_cosine = 0.15
min_relative_score = 0.25

[deduplication]
enabled = true
similarity = 0.85
overfetch = 4
```

**Automatic context** skips standalone English greetings, acknowledgements and punctuation-only turns before accessing the index or model. Short questions and identifiers remain eligible. The cosine cutoff applies to vector matches before hybrid rank fusion, so keyword matches can still qualify. Set `min_cosine = -1` to disable this filter. After optional reranking, a positive best score sets a relative floor. With the defaults, a best score of 0.8 retains hits scoring at least 0.2. Set `min_relative_score = 0` to disable this step. Absolute `injection.min_score` and `reranker.min_score` still apply. Manual `search` and `ask` bypass the adaptive filters.

**All retrieval modes** collapse whitespace-equivalent passages before reranking, preserving case and punctuation. Near-duplicate filtering keeps the highest-ranked citation after scoring. It compares sets of three-word sequences using Jaccard similarity, sampling up to 512 hashes for large passages and skipping near-match checks below eight distinct sequences. A threshold of 1 enables exact matching only. Set `deduplication.enabled = false` to retain every matching source.

The retriever looks farther down the ranking to fill gaps. `overfetch` multiplies the local candidate count by 1–16, capped at 800 rows. The reranker still receives at most `reranker.candidates` passages. The final result can have fewer than `top_k` hits when too few distinct, relevant passages remain. The existing token and character budgets still apply.

## Connect OpenCode

All CLI builds include the OpenCode adapter. For wiki indexing, [install the plugin runtime and source packages](#source-plugins) on the indexing machine.

In the project directory you open in OpenCode, run

```sh
rust-rag opencode install
rust-rag opencode status
```

**Upgrading from the TypeScript copy?** Run `rust-rag opencode install --replace` instead. It backs up previous copies and installs one self-contained `.opencode/plugins/rust-rag.js` file. No npm setup is needed for this adapter. To install for your user account, add `--user` to both commands. Pick one scope per project. See the [installation and registration checks](opencode/README.md#check-registration).

**Automatic context is on by default.** Restart OpenCode and ask “What is the rollback procedure?” The plugin looks up the current question before the first model request and adds cited references to the outgoing user message. The model can use them immediately. This draws from your persistent document index. The plugin does not add your conversations to that index.

After a CLI upgrade, update the installed adapter too. Restart OpenCode after changing which configuration file to use. Edit or add this section of `rag.toml` to change how much material is attached. These settings do not require reindexing.

```toml
[injection]
enabled = true
top_k = 3
max_context_chars = 4000
# max_context_tokens = 1000  # optional extra ceiling for the added block
```

The plugin starts with up to 6,000 characters including source labels. It adjusts that block to fit the remaining context after the conversation, instructions and tools. With an explicit `@ai-sdk/openai-compatible` provider the plugin checks the final chat request. For other SDKs it estimates the available space. Set `enabled = false` for tool-only retrieval. Preview the initial block before OpenCode adds its history with `printf '%s' 'What is the rollback procedure?' | rust-rag context`.

The plugin also registers `rag_status`, `rag_search` and `rag_ask`. Set `RUST_RAG_ENABLE_INDEX=1` before launch to add `rag_index`. It never indexes on load. Set `RUST_RAG_BIN` to the absolute binary path if needed. The [plugin guide](opencode/README.md) covers relevance filters, timeouts, paths and host verification.

### Data handling and document limits

* Use a trusted configuration, tokenizer and corpus. Configuration selects endpoints, credential variable names and file access. Review the dry run before remote indexing. Ignore rules and extensions alone cannot identify secrets.
* The SQLite database contains readable excerpts and absolute paths. Keep the database and its sidecar files out of source control. OpenCode sends retrieved references to its model provider, including in lexical mode. Vector and hybrid modes also send automatic lookup queries to the embedding endpoint.
* PDFs need an embedded text layer. Use OCR first for scans. Password-protected documents requiring a password are unsupported. DOCX extraction covers body paragraphs, tables, headers, footers, footnotes and endnotes. XLSX extraction includes hidden worksheets, cell addresses, dates and cached values. It does not recalculate formulas.
* Source line numbers are one-based. Document line ranges refer to extracted text inside a page, body or sheet. The parsers cap Office XML at 128 MiB and extracted document text at 64 MiB. These limits are not a sandbox for hostile files.

## Library and tests

The blocking [Rust API](src/lib.rs) uses `Rag::discover()` for automatic layered loading. Use `Config::discover(Some(path))` with `Rag::new` to match CLI `--config` behavior. `Config::sources()` lists the loaded files. `Config::load(path)` and `Rag::open(path)` always use one explicit file in isolation. Operations include `plan`, `index`, `resume_index`, `snapshot`, `status`, `search`, `context`, `fit` and `ask`. For scripts, `--json` returns a single JSON object on stdout except for `watch`, which streams one JSON object per line. Failures exit nonzero. Diagnostics write their report to stdout. Other commands report errors on stderr. Search returns `hits`. Ask returns `answer`, `citations` and `sources`, plus `verification` when requested. Each passage carries an ID, path, location, start and end line, score and text. The `context` command reads the question from stdin and returns the rendered `context` and `chunks` count. An empty result also reports `skip_reason` (`disabled`, `empty_query`, `conversational`, `budget`, `no_matches` or `below_min_score`). The local `fit` command accepts a JSON prompt on stdin and returns adjusted messages and usage without calling any remote service.

```sh
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
rustup target add wasm32-unknown-unknown
cargo test --locked --all-features
cargo test --locked --manifest-path plugins/Cargo.toml --workspace
cd opencode
npm ci
npm run typecheck
npm run check:bundle
npm test
npm run test:opencode  # requires OpenCode and rust-rag on PATH
```

Rust integration tests use temporary databases and loopback HTTP servers. Plugin tests build their packages on demand. Set `RUST_RAG_TEST_PLUGINS` to an absolute [package directory](plugins/README.md#build-and-test) to reuse an existing build. The OpenCode test drives a real OpenCode host through all four tools using local model responses. No paid model calls are required.
