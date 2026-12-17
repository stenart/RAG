# Rust RAG for OpenCode

Search documents and code from a Rust library, a command line, or OpenCode. The index lives in a SQLite file. You can search offline, use an OpenAI-compatible embedding model, or combine keyword and vector results. The `ask` command sends retrieved excerpts to a chat model and returns the answer with numbered sources.

## Try it locally

The full 0.5.0 release bundle includes Linux x86-64 and Windows x64 executables. The source archive includes the same project and tests without the binaries. On macOS, follow the build instructions below.

**Windows PowerShell** — run from the extracted `rust-rag` directory. The Windows executable is unsigned and was cross-compiled for x64. You can also build from the included source.

```powershell
.\bin\rust-rag.exe --config examples\demo.toml index
.\bin\rust-rag.exe --config examples\demo.toml search "rollback"
$env:RUST_RAG_BIN = (Resolve-Path .\bin\rust-rag.exe).Path
```

**Linux** — the bundled executable requires glibc 2.38 or newer. On older distributions, build from source. Run the demo from the extracted directory.

```sh
./bin/rust-rag --config examples/demo.toml index
./bin/rust-rag --config examples/demo.toml search "rollback"
```

Set `RUST_RAG_BIN` to the absolute path of this executable for OpenCode, or install the CLI from source as described below.

### Build from source

Build with stable Rust 1.91 or later, Cargo, and a C/C++ toolchain. On Linux the build includes the D-Bus client library. A running Secret Service is only needed to use OS-stored keys. SQLite and the document readers build with the crate. Run the following in the source directory.

```sh
cargo install --path . --locked
rust-rag --config examples/demo.toml index
rust-rag --config examples/demo.toml search "rollback"
rust-rag --config examples/demo.toml search "Berne"
```

The offline demo needs no credentials. It uses a small tokenizer JSON and indexes a PDF, DOCX, XLSX, Markdown file and Python source file. The first query finds the rollback procedure on page 3 of `handbook.pdf`. The second finds cell B7 on sheet Q2 of `plans.xlsx`. If Cargo's bin directory is off PATH, use `cargo run --locked --` in place of `rust-rag`.

## Index a project

From the project directory, create and review [the starter configuration](rag.example.toml). The first command will leave an existing configuration untouched.

```sh
rust-rag init
# Edit rag.toml to choose the files and destinations.
rust-rag index --dry-run
rust-rag index
rust-rag status
rust-rag search -k 3 "retry_delay"
```

The starter uses local keyword search. Run `index` after edits. It hashes files, skips unchanged inputs, and removes deleted or excluded files. Indexing uses one SQLite transaction. Errors roll back the refresh, so existing readers can continue using the last completed index. Requests already sent to a provider cannot be recalled.

* `index --dry-run` lists candidate paths and oversized files without parsing or sending content.
* `index --skip-errors` omits malformed documents and removes any earlier indexed versions of those documents. Filesystem and model failures still abort the refresh.
* `index --rebuild` processes the entire corpus. Use it if a provider replaces a model behind an unchanged model ID.
* `status` checks the stored settings and counts. It does not rescan the source files.

### Configuration discovery

Run `rust-rag config-path` to see which configuration will be used. The command checks the path without opening an index, reading an API key or contacting a model. The CLI selects **one file** in this order.

1. `--config PATH` or `-c PATH`
2. `RUST_RAG_CONFIG`
3. `rag.toml` in the current directory, or the project root for OpenCode
4. The per-user locations for the current platform

| Platform | User configuration, in priority order |
| --- | --- |
| Windows | `%LOCALAPPDATA%\rust-rag\rag.toml`, then `%APPDATA%\rust-rag\rag.toml` (Roaming). Windows Known Folders respect redirected locations. |
| macOS | `~/Library/Application Support/rust-rag/rag.toml` |
| Linux and other XDG systems | `$XDG_CONFIG_HOME/rust-rag/rag.toml` when the variable is an absolute path, otherwise `~/.config/rust-rag/rag.toml` |

An explicit path must exist. Unreadable files, invalid TOML and broken symlinks stop the operation. Rust RAG never merges files or silently switches to another configuration after an error. `--json config-path` returns `{"config":null}` when no file is discovered.

```sh
rust-rag init --user
rust-rag config-path
rust-rag --config /path/to/another.toml status
```

With no overrides, `init` creates a project file and `init --user` creates the preferred per-user file. Both preserve existing files. To create a Roaming config on Windows, use PowerShell with `rust-rag --config "$env:APPDATA\rust-rag\rag.toml" init`.

**Set explicit roots when using a user config.** The starter's `roots = ["."]` refers to the directory containing the configuration, even when discovered from another project. A user-level configuration can share the same documents and database across many projects. To isolate a project, give it its own reviewed configuration and database. In untrusted project directories, pin a trusted file with `--config` or `RUST_RAG_CONFIG`.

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

[chunking]
size = 384
overlap = 48
```

Every root must exist. A root may name a file or a directory. Overlapping roots are deduplicated by canonical path. Globs match paths relative to **each root**, or the basename for an explicitly named file. Put `**/` before a pattern to match at any depth. Check the dry run carefully when adding nested roots.

Directory walks respect `.gitignore` and `.ignore`. They skip hidden entries, nested symlinks, and common generated directories such as `target`, `node_modules`, `dist`, `build`, `vendor` and `__pycache__`. Explicit roots are resolved directly. The active TOML, tokenizer and database are excluded. The default file limit is 16 MiB. Oversized files are reported and omitted.

Omit `files.extensions` to use the [built-in list](src/scan.rs), which includes Markdown, text, many programming languages and common configuration formats. A custom list replaces the defaults. Extensions are case-insensitive. Extra extensions are read as UTF-8 text.

| Setting | CLI override | Environment override |
| --- | --- | --- |
| Configuration file | `--config` or `-c` | `RUST_RAG_CONFIG` |
| Input paths | Repeat `--root` to replace the roots | Use the TOML array |
| SQLite file | `--database` | `RUST_RAG_DB` |
| Hugging Face tokenizer | `--tokenizer` | `RUST_RAG_TOKENIZER` |

CLI paths override environment paths, which override the TOML. CLI and environment paths resolve from the working directory. Reuse the same overrides for indexing and queries. Changing roots, filters, chunk settings, the chunk tokenizer, or the embedding endpoint or model ID requires a refresh. Search checks the index signature to prevent accidental reuse. Adjusting the chat model or top-k does not require reindexing.

### Tokenizer JSON

Set `paths.tokenizer` to a complete Hugging Face Tokenizers `tokenizer.json`, including the model and vocabulary. Use the tokenizer associated with your embedding model. A vocabulary-only JSON, `tokenizer_config.json` or a tiktoken ranks file has a different format. The [demo tokenizer](examples/tokenizer.json) splits on whitespace for testing.

Windows use tokenizer offsets into the original text. The loader disables padding, truncation and inserted special tokens. Chunk size targets the configured token count. Unicode boundaries, indentation and very sparse tokenizers can affect exact counts. Without a tokenizer, units are Unicode characters. Defaults are 1,200 units with 150 units of overlap. Set overlap below size. Keep enough room for the remote model's own special tokens.

## Configure remote models

Edit these sections of `rag.toml` with the actual base URLs and model IDs your servers provide. Each base URL includes the version prefix, if required. The two endpoints and credentials may be different.

```toml
[retrieval]
mode = "hybrid"
top_k = 5

[embeddings]
base_url = "https://models.example.org/v1"
model = "text-embedding-3-small"
api_key_env = "RUST_RAG_EMBED_KEY"

[chat]
base_url = "https://models.example.org/v1"
model = "gpt-4o-mini"
api_key_env = "RUST_RAG_CHAT_KEY"
```

Supply the named environment variables to the CLI and OpenCode through your shell or secret manager. The HTTP client uses bearer authentication. For a desktop login, you can also use the [OS password store](#os-password-store). Use HTTPS for remote services. The client does not follow redirects. Set the top-level `timeout_seconds` (default 90) and `embedding_batch_size` (default 16) before the first TOML section.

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

In any mode, `ask` posts the question and selected excerpts to `/chat/completions` using non-streaming messages. It keeps file paths in the local citation map. With no matches it returns a local message and skips chat. Use `top_k` from 1 to 50 and choose a chunk size and count that fit the chat context. Always check model citations against the retrieved excerpts.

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

Choose independently in `[embeddings]`, `[reranker]` and `[chat]`. Keep `api_key_env` for existing environment-based credentials, use `api_key_keyring` for OS storage, or omit both for an unauthenticated service. Specifying both in one section is an error.

```toml
[embeddings]
base_url = "https://models.example.org/v1"
model = "embedding-model"
api_key_keyring = "work-embeddings"  # account label only
tokenizer_source = "remote"
```

First confirm the active configuration and endpoint. Then save the key at the hidden terminal prompt.

```sh
rust-rag config-path
rust-rag credential set embeddings
rust-rag credential check embeddings
```

Replace `embeddings` with `reranker` or `chat` for the other sections. Run `set` again to rotate a key. For automation, pipe a secret manager's output into `rust-rag credential set embeddings --stdin`. The CLI accepts no key argument. `check` verifies local readability without showing the key or testing it against the server. To remove an entry, use `rust-rag credential delete embeddings`.

| Platform | Provider |
| --- | --- |
| Windows | Credential Manager, generic credential |
| macOS | Keychain |
| Linux | Secret Service over the user's D-Bus session, such as GNOME Keyring or a compatible KWallet setup |

Entries are scoped to the account label and normalized API base URL, including its path. Two models using the same label and base URL share a key. Deleting or rotating that key affects both. Use different labels for separate credentials. When migrating endpoints, delete the old entry while the old URL is still selected if you no longer need it.

The Rust client reads keys only for the selected model and reuses its bearer credentials for that model's tokenizer. Stored keys require HTTPS except on loopback, where plaintext requests using stored keys bypass proxies. A locked, missing or unsupported store stops that model call. Rust RAG never saves the API key to TOML, SQLite or a fallback password file. For headless environments without an unlocked store, select `api_key_env` explicitly. OS protection depends on your login session and the provider's access policies. Only use trusted configurations and executables.

## Tokenization for embeddings and reranking

Choose a counter independently in `[embeddings]` and `[reranker]`. This example sends embedding inputs to the embedding model's tokenizer and measures reranking inputs locally. Edit the existing sections in `rag.toml`.

```toml
[retrieval]
mode = "hybrid"

[embeddings]
base_url = "https://embed.example.org/v1"
model = "embedding-model"
tokenizer_source = "remote"
context_limit = 8192

[reranker]
enabled = true
base_url = "https://rank.example.org/v1"
model = "ranking-model"
tokenizer_source = "local"
tokenizer = "models/ranking/tokenizer.json"
context_limit = 4096
```

* **Remote** sends a POST to `/v1/tokenize` using the section's model ID, host, bearer credentials and request timeout. Use `tokenizer_source = "remote"` in either or both sections. This takes precedence over any local file for that model's request counts.
* **Local** uses the section's Hugging Face `tokenizer` file or, if omitted, `paths.tokenizer`. Set `tokenizer_source = "local"` to require a file. Paths are relative to the TOML file. The embedding and reranking requests still go to their respective servers.
* **Unset** preserves existing behavior. Rust tries the model-specific JSON, then the shared JSON if no model file was specified. With neither file configured, it estimates using UTF-8 bytes plus framing. An invalid configured file raises an error.

### Tokenizer API

The default body is `{"model":"embedding-model","text":"Which branch ships?"}`. The server should return a JSON object such as `{"tokens":[40,12,65,9]}` or `{"count":4}`. The aliases `token_count` and `num_tokens` are also accepted. If the response includes `max_model_len`, Rust uses the smaller of that value and the configured context window. Counts must cover the whole input, including any embedding special tokens the server adds. Unavailable endpoints, invalid replies, conflicting counts and reported truncation stop the affected request.

Tokenization is a provider extension. With a base of `https://host/proxy/v1`, the default route is `https://host/proxy/v1/tokenize`. A bare host also gets `/v1/tokenize`. To customize the request, add either of these optional settings alongside `tokenizer_source = "remote"` in the relevant model section.

```toml
tokenize_endpoint = "/v1/tokenize"  # absolute path on the same host, including any proxy prefix
tokenize_field = "prompt"          # replaces "text" with "prompt", "input" or "content"
```

**What leaves your machine.** Remote counting sends each input to the tokenizer before the model call, including text that may turn out to be too long. Native reranking counts queries and candidate documents separately. Chat reranking sends the serialized scoring messages. Fitting a long document may require several tokenizer calls for shorter prefixes. Rust reuses recent counts within the operation and stores no tokenizer responses on disk. Neither the OpenCode conversation nor the `ask` generation prompt is sent to these tokenizers.

Changing just the request counter requires no reindexing. Document splitting still uses `paths.tokenizer` or Unicode characters. Changing that shared file affects the index. Use `injection.tokenizer` to size the OpenCode conversation locally.

## One context window per model

Set `context_limit` to the window your API advertises, in tokens. Put it **before the first TOML section**. The default is 32,768. A remote tokenizer can lower this value by reporting a smaller window. You can override it for each model that has a different window. There are no separate API input or output quotas, fixed reply reservations, or generated-token caps in Rust RAG's requests.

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

# Add these fields to the corresponding existing model sections.
[embeddings]
context_limit = 8192
base_url = "https://models.example.org/v1"
model = "embedding-model"

[chat]
base_url = "https://models.example.org/v1"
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
| `ask` | Preserve the question and instructions. Pack the highest-ranked evidence first, shortening the final excerpt if necessary. Return exactly the sources the model saw. Stop if no evidence fits. |
| OpenCode | Recheck the assembled chat request after each tool round. Shrink or remove only the injected reference block. See [provider support](opencode/README.md#dynamic-context-budget). |

Chat accounting includes eight extra tokens for framing. The server decides how many tokens it can generate in the remaining space. To leave more room for answers, reduce the optional RAG block ceiling or the number of excerpts. If an embedding input cannot fit on its own, reduce `chunking.size` and reindex. If a query cannot fit, shorten it.

## Optional reranking

Reranking is **off by default**. Edit the existing section of `rag.toml` to enable it. It applies to search, ask and automatic OpenCode retrieval, in any retrieval mode. Changing reranking settings or request budgets does not require reindexing.

```toml
[reranker]
enabled = true
api = "rerank"
base_url = "https://models.example.org/v1"
model = "bge-reranker-v2-m3"
api_key_env = "RUST_RAG_RERANK_KEY"
candidates = 30
top_k = 5
# min_score = 0.35
# context_limit = 8192
# tokenizer = "models/reranker/tokenizer.json"
```

* `api = "rerank"` posts `model`, `query`, `documents` and `top_n` to `/rerank`. This is a common provider extension. The response must contain one entry per document in `results`, each with a zero-based `index` and finite `relevance_score`.
* `api = "chat"` uses the selected model's OpenAI-compatible `/chat/completions` endpoint. Use a chat model that can return a JSON object such as `{"results":[{"index":0,"relevance_score":0.95}]}` in its message content. It must score each item independently from 0 to 1. The client never switches protocols or providers on its own.

The retriever collects up to `candidates` hits (1–200). The reranker scores them before the final cutoff. Results are merged across batches, sorted by descending score and given fresh citation numbers. Ties retain their original order. Use scores comparable across batches. `min_score` is optional and applies to the new scores. Native score scales vary, so inspect `rust-rag --json search "example question"` before choosing a cutoff.

The default final count comes from `reranker.top_k` when enabled, otherwise `retrieval.top_k`. Explicit CLI or tool counts take precedence for manual lookups. `injection.top_k` takes precedence for automatic retrieval. The candidate pool always bounds the result count. Invalid or incomplete scores fail a manual query. OpenCode can proceed without automatic references on a lookup error.

**When enabled, reranking** sends the question and candidate text to the reranker even for lexical search. No file paths or citation metadata are added to the scoring payload. A document can itself contain private information.

## Connect OpenCode

Install the CLI on PATH. Copy the plugin into the project with your reviewed `rag.toml` and built index.

```sh
mkdir -p .opencode/plugins
cp /path/to/rust-rag/opencode/rust-rag.ts .opencode/plugins/
```

**Automatic context is on by default.** Restart OpenCode and ask “What is the rollback procedure?” The plugin looks up the current question before the first model request and adds cited references to the outgoing user message. The model can use them immediately. This draws from your persistent document index. The plugin does not add your conversations to that index.

Use the 0.5.0 CLI and plugin together for automatic user configuration discovery. Restart OpenCode after changing which configuration file to use. Edit or add this section of `rag.toml` to change how much material is attached. These settings do not require reindexing.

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
* PDFs need an embedded text layer. Use OCR first for scans. Password-protected documents requiring a password are unsupported. DOCX extraction covers body paragraphs and tables. XLSX extraction includes hidden worksheets, cell addresses, dates and cached values. It does not recalculate formulas.
* Source line numbers are one-based. Document line ranges refer to extracted text inside a page, body or sheet. The parsers cap Office XML at 128 MiB and extracted document text at 64 MiB. These limits are not a sandbox for hostile files.

## Library and tests

The blocking [Rust API](src/lib.rs) exposes `Rag::discover()` for automatic configuration selection, `Rag::open(path)` for a manual file, `plan`, `index`, `status`, `search`, `context`, `fit` and `ask`. For scripts, `--json` returns a single JSON object on stdout. Errors go to stderr with a nonzero exit code. Search returns `hits`. Ask returns `answer` and `sources`. Each passage carries an ID, path, location, start and end line, score and text. The `context` command reads the question from stdin and returns the rendered `context` and `chunks` count. The local `fit` command accepts a JSON prompt on stdin and returns adjusted messages and usage without calling any remote service.

```sh
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cd opencode
npm ci
npm run typecheck
npm test
npm run test:opencode  # requires OpenCode and rust-rag on PATH
```

Rust integration tests use temporary databases and loopback HTTP servers. The OpenCode test drives a real OpenCode host through all four tools using local model responses. No paid model calls are required.
