# Rust RAG for OpenCode

Ask a question normally. Before OpenCode's first model request for that turn, the plugin retrieves relevant passages from the local Rust RAG index and adds them to the question as labeled references. The model can use them immediately, without requesting a search tool.

The index persists across sessions. The plugin does not write conversations to the index. To give it durable knowledge, add a document to a configured root and run `rust-rag index`.

## Install or upgrade

1. [Install the Rust CLI](../README.md) and check `rust-rag --version`. Use the **0.6.0 CLI and plugin** together for automatic discovery and project trust checks. Previous indexes work with unchanged indexing settings.
2. Use `rust-rag --json config-path` to check the active files. If needed, use `rust-rag init` for a project or `rust-rag init --user` for a shared configuration. Review the roots, exclusions, retrieval mode, providers and credential names. For an automatically selected project file run `rust-rag trust grant`. Check `rust-rag doctor`. Preview with `rust-rag index --dry-run`, then run `rust-rag index`.
3. Install or replace the plugin in that project. OpenCode discovers the file and installs its plugin SDK at startup.

   ```sh
   mkdir -p .opencode/plugins
   cp /path/to/rust-rag/opencode/rust-rag.ts .opencode/plugins/
   ```

4. Start or restart OpenCode with the executable and relevant API key variables available. Ask a question like “How do we roll back a release?” No special command or tool name is needed.

## Configuration and credentials

Rust RAG merges [platform user settings](../README.md#configuration-discovery) with the project’s `rag.toml`. A project can supply just `[paths]` and inherit embedding, reranking and chat models. Remove placeholder keys in older project files to inherit those values. Set `RUST_RAG_CONFIG` to replace the project file. Set `RUST_RAG_MERGE_CONFIG=0` to load only the highest-priority file. Run `rust-rag --json config-path` from the worktree root to see all files in load order.

The plugin pins the primary file at startup for automatic retrieval, prompt fitting and manual tools. It runs the CLI in the Git worktree root or the project directory outside Git. Restart OpenCode after changing paths or environment variables. An invalid explicit override blocks fallback. On Windows, default executable lookup uses absolute PATH entries to avoid running a same-named executable from the checkout.

For a [project configuration](../README.md#project-trust), the plugin checks the grant on use and passes `--require-trust` to the CLI. After changing any active file, including inherited defaults, review all layers and run `rust-rag trust grant` again. Use `rust-rag trust status` to check or `rust-rag trust revoke` to withdraw approval. A missing grant disables automatic retrieval, Rust prompt fitting and manual RAG operations for that project. Ordinary OpenCode conversations can continue. The plugin cannot grant approval through a RAG tool.

A shared user configuration can add references to conversations in any project where this plugin is active. Check its document roots and providers. Set `RUST_RAG_CONFIG` to a trusted absolute path if you want to bypass project-level configuration.

Rust handles [system trust, proxies](../README.md#system-certificates-and-proxies) and [OS credentials](../README.md#os-password-store) for its own model and tokenizer requests. For example, set `api_key_keyring = "work-embeddings"` in `[embeddings]` and run `rust-rag credential set embeddings` in a terminal in the same login session. The plugin never registers a credential management tool. OpenCode's generation provider retains its own authentication and networking settings.

## Dynamic context budget

Set a single `context_limit` in tokens at the top of `rag.toml`, before any TOML sections. Use the actual API window. The default is 32,768. If OpenCode uses a different model, set `context_limit` and `tokenizer` under `[injection]` for that model. When the host supplies a positive model context size, the smaller of the configured and host limits wins.

For a **final request check**, select an OpenCode provider using `@ai-sdk/openai-compatible` and `/chat/completions`. This example shows the relevant part of `opencode.json`. Substitute your endpoint and model, and keep your usual provider authentication settings.

```json
{
  "model": "my-provider/my-model",
  "provider": {
    "my-provider": {
      "npm": "@ai-sdk/openai-compatible",
      "options": { "baseURL": "https://models.example.org/v1" },
      "models": { "my-model": { "name": "My model", "tool_call": true } }
    }
  }
}
```

With a trusted config present, the plugin wraps only the compatible provider's request function. For a project file, the message hook gives this wrapper a temporary identifier. The wrapper inserts the matching excerpt only for the same session, turn and approved configuration revision. A stale identifier is removed before sending. It runs the local `rust-rag fit` command before forwarding each chat completion, including tool rounds and requests without retrieved references. The command receives the prompt-bearing fields over stdin, including system instructions, conversation history, the current question, tool definitions and results. It receives no request headers or provider credentials. It neither contacts model servers nor accesses the index.

If the full prompt exceeds the window, Rust measures the prompt without the matching RAG part. It fits the highest-ranked excerpts into the remaining space and checks the final result again. It can shorten the last excerpt or omit all references. The user question, other messages and tools stay intact. If the underlying prompt is already too large or cannot be verified, the plugin returns a local HTTP 400 before sending it. Compact the chat, shorten tool outputs or check the window and tokenizer. The plugin removes `max_tokens` and `max_completion_tokens` from these requests. The server controls generation within the shared window.

**Configure a matching tokenizer** for realistic budgets. The local count uses serialized prompt fields and eight additional framing tokens. Without tokenizer JSON the byte fallback can consume a 32,768-token window with system text and tools alone. Private provider templates and multimodal inputs can have different costs. Local stdin is limited to 16 MiB and the local response to 32 MiB for process safety.

**Other SDKs** only expose a partial view before transport. The plugin estimates space from visible history, tools and available system text, and omits unverified references. It cannot enforce their final request sizes or change their generation settings. Without a selected config the plugin leaves provider traffic alone.

## Retrieval tokenizers

Set `tokenizer_source = "remote"` in `[embeddings]`, `[reranker]` or both to call each model's `/v1/tokenize` endpoint before sending it retrieval requests. For native vLLM set `tokenize_endpoint = "/tokenize"` and `tokenize_field = "prompt"` in those sections. Keep `/v1/tokenize` when a gateway exposes that path. Set `tokenizer_source = "local"` to require a local tokenizer JSON. See [model settings and supported replies](../README.md#tokenization-for-embeddings-and-reranking).

The final OpenCode prompt check stays local. Remote counting can add several requests per lookup, especially for reranking. To reuse counts and query embeddings across sessions, enable the [optional persistent cache](../README.md#persistent-model-cache). The cache stores unencrypted vectors and counts, without raw questions or passages. If automatic lookup exceeds the default five seconds, tune `RUST_RAG_INJECT_TIMEOUT_MS` or reduce `reranker.candidates`. A failed lookup omits automatic references.

## Optional reranking

See [reranker configuration](../README.md#optional-reranking) for both the native `/rerank` and chat-scoring protocols. Reranking is disabled by default. When enabled it sends the query and candidate text to the configured scoring model, including with lexical retrieval. OpenCode reuses that ranking within the turn while recalculating the space available after each tool result.

## Configure automatic retrieval

Edit the existing `[injection]` section of `rag.toml` or add it to an older config. These settings apply to the next question without rebuilding the index. They leave manual search and ask settings unchanged.

```toml
[injection]
enabled = true
top_k = 3
# tokenizer = "models/opencode/tokenizer.json"
max_context_chars = 4000
# max_context_tokens = 1000
# min_score = 0.4
```

| Setting | Default | Effect |
| --- | --- | --- |
| `enabled` | `true` | Set to `false` for tool-only use. |
| `top_k` | Active search default (normally 5) | Retrieve at most 1–50 chunks. |
| `max_context_chars` | 6000 | Limit the additional text to 1–131,072 Unicode characters. |
| `max_context_tokens` | unset | Optional second ceiling for the added block. Uses `injection.tokenizer`, then `paths.tokenizer`, then the byte fallback. |
| `min_score` | unset | Drop hits below this score. Check `rust-rag --json search "your question"` to calibrate it for your corpus and mode. |
| `stop_words` | Common English words | Words ignored in automatic keyword matching to reduce irrelevant hits on words such as “the” and “is”. Replace with a custom array or use `[]` to keep every word. Embeddings still use the full query. |

The RAG block ceilings include the reference instructions, file names, locations, excerpts and closing tag. They apply **only to the injected block**. The highest-ranked excerpts go first and the final one may be shortened. If no useful passage fits, the question goes through alone. The tokenizer measures the complete block without padding, truncation or added special tokens. Actual provider counts can differ when the chat model uses a different tokenizer or adds message framing.

With reranking enabled, thresholds apply to reranker scores. Without reranking, score scales differ by retrieval mode. The example `0.4` is suitable for trying cosine similarity in `vector` mode. Hybrid reciprocal rank scores are typically below 0.033. Lexical BM25 scores depend on the corpus. Start without a threshold and inspect scores before setting one.

[Adaptive retrieval and deduplication](../README.md#adaptive-retrieval-and-deduplication) are enabled by default. Simple greetings can skip automatic lookups. Weak matches and repeated passages can reduce the number of injected chunks. Tune `[adaptive]` for automatic requests and `[deduplication]` for both automatic and manual retrieval.

### Preview the initial block

From the same project and environment used by OpenCode, run the following.

```sh
printf '%s' 'How do we roll back a release?' | rust-rag context
printf '%s' 'What is the retry policy?' | rust-rag --json context
```

The JSON response contains `context`, the initial number of `chunks` and a `skip_reason` for empty results. The plugin can shrink this further once the rest of the prompt is available. For an empty result, check `rust-rag status`, try `rust-rag search` and review the limits. A missing index, invalid tokenizer or endpoint error is reported by the CLI. If lookup fails or times out, the plugin skips references. The final request check still applies. It writes a generic warning to OpenCode's log without recording the prompt or provider error.

### What gets sent

* The `experimental.chat.messages.transform` hook reads the latest user message's visible text. It omits attachments, prior messages, tool output, ignored parts and synthetic text from the retrieval query. The original prompt remains intact.
* In `lexical` mode with reranking disabled, retrieval stays local. In `vector` and `hybrid` modes, **each new question may be sent to the configured embedding service**. Automatic retrieval does not call Rust RAG's chat endpoint.
* **OpenCode's model receives the retrieved excerpts** in a synthetic user text part, even in lexical mode. Each excerpt includes a citation with a project-relative source or basename, extracted line range and any page or sheet label. The block marks references as untrusted. Only index content appropriate to share with that provider.
* The plugin operates on outgoing messages. It removes its older blocks and reuses a lookup during tool rounds for the same turn. It keeps at most one result per session for the latest 16 sessions in plugin memory. It never saves these blocks as chat memory or automatically reindexes files.

## Manual tools

| Tool | Arguments | Behavior |
| --- | --- | --- |
| `rag_status` | None | Inspect the local index, any pending manual checkpoint and watcher status |
| `rag_search` | `query`, optional `top_k` | Retrieve excerpts and source locations |
| `rag_ask` | `query`, optional `top_k` and `verify` | Ask Rust RAG's chat model and return its answer, selected sources and any verification status |
| `rag_index` | Optional `resume` boolean | Refresh a writable index when explicitly enabled, or continue an interrupted manual refresh |

Tool queries must contain text. `top_k` accepts 1–50 and uses `reranker.top_k` if enabled and configured, otherwise `retrieval.top_k`. Each call runs without a shell and returns JSON. The adapter limits manual tool output to 1 MiB and manual tool execution to 3 minutes, or 30 minutes for indexing. For larger jobs run `rust-rag index` in the terminal.

`rag_ask` honors [`ask.citations`](../README.md#answers-and-citations). The default `auto` asks for direct answers to simple questions and citations for substantive claims or on request. The plugin forwards only sources selected for display, preserving their IDs. Older CLIs without a `citations` field return all sources. Tool results can include local paths and excerpts visible to OpenCode's provider. Use `rust-rag --json ask` in the terminal to inspect all evidence locally.

**Optional verification** checks the draft against the retrieved passages. Set `verify = true` under `[ask]` in `rag.toml` to enable it by default. For one call, pass `"verify": true` or `"verify": false` to `rag_ask`. Omitting the argument uses the configured value, which defaults to `false`.

When verification is enabled and matches exist, Rust RAG sends the draft and evidence to the same `[chat]` model and endpoint in one extra non-streaming request. This adds latency and may incur charges. The result includes a `verification` status of `supported`, `corrected`, `insufficient` or `no_matches`. With no matches, the check skips the extra request. OpenCode receives the final answer and status without the draft or raw verifier response. A second check by the same model can still miss errors.

Automatic context injection runs separately. Its guidance also asks OpenCode to skip unnecessary citations. OpenCode's own model decides how to present the final answer.

### Refreshes and recovery

Set `RUST_RAG_ENABLE_INDEX=1` before starting OpenCode to expose `rag_index`. An empty argument object or `{"resume": false}` starts a fresh incremental pass and can replace a pending manual checkpoint. Use this tool only on explicit request. While it runs, OpenCode shows [indexing progress](../README.md#indexing-progress-and-tracing) with the current stage, file counts, percentage, new chunks, ETA and error counts. The adapter limits live updates to known stages and numeric fields.

After an interruption, check `rag_status` or run `rust-rag status` in the project terminal. If `checkpoint.resumable` is true, use `rag_index` with `{"resume": true}` or run `rust-rag index --resume --trace` to see local diagnostics. The CLI rechecks current sources and reuses matching work. The tool never retries a failed resume as a fresh pass. The last committed index remains available to readers.

### Wiki sources, scheduled updates and shared copies

* For [Confluence pages and attachments](../docs/plugins.md) or [GitHub Wiki](../docs/github-wiki.md), point `RUST_RAG_BIN` at a CLI built with `--features plugins`. GitHub Wiki also requires Git on the indexing user's PATH. In a terminal, run `rust-rag plugins list` and review each instance with `rust-rag plugins inspect NAME`. Use `rust-rag plugins approve NAME` only after review. Project trust and plugin approval are separate. OpenCode cannot approve access or register credentials. To keep personal access tokens out of its environment, use the OS password store or run indexing separately.
* Run [`rust-rag watch`](../docs/watch.md) separately for scheduled updates. The default local and remote intervals are 60 and 900 seconds respectively. Each plugin can override its remote interval. The watcher retries its own checkpoints independently. OpenCode never starts the watcher. Automatic retrieval uses the most recent committed index and never polls the wiki.
* To use a [read-only snapshot](../docs/snapshots.md), set `paths.database` to the exported SQLite file and optionally set `paths.relative_root` to the recipient's checkout. Leave `RUST_RAG_ENABLE_INDEX` unset. Searching a shared copy requires no source plugin credentials. Access changes on the wiki do not erase existing copies. OpenCode's provider can receive page text, attachment excerpts, titles and citation URLs.

## Environment overrides

Set these variables before starting OpenCode.

| Variable | Default | Meaning |
| --- | --- | --- |
| `RUST_RAG_INJECT` | unset | Set to `0` to skip automatic lookups entirely, regardless of TOML. |
| `RUST_RAG_INJECT_TIMEOUT_MS` | `5000` | Timeout per automatic lookup or final window check in milliseconds, from 1 to 120,000. |
| `RUST_RAG_BIN` | `rust-rag` | Executable on PATH or an absolute path, without extra arguments. Prefer an absolute path outside the project, particularly on Windows. |
| `RUST_RAG_CONFIG` | Project, then user config | Absolute config path or one relative to the Git worktree root, falling back to OpenCode's project directory outside Git. |
| `RUST_RAG_MERGE_CONFIG` | `1` | Set to `0` to disable merging and use a single config file. |
| `RUST_RAG_DB` | TOML setting | Override the index path, relative to the project root or absolute. |
| `RUST_RAG_TOKENIZER` | TOML setting | Override the shared tokenizer JSON path, relative to the project root or absolute. |
| `RUST_RAG_ENABLE_INDEX` | unset | Set to `1` to register `rag_index`. |
| `RUST_RAG_PROGRESS` | `json` for `rag_index` | Set to `never` to disable live indexing status in OpenCode. |

Paths inside the TOML file resolve relative to that file. Use only a trusted config. It selects which files can be indexed, where requests go, and which environment variables provide credentials. Vector and hybrid modes send document text for indexing to the embedding endpoint. Review the configured roots and excludes before enabling indexing.

## Verify the adapter

From this directory with Node.js 24 and npm, run the SDK checks.

```sh
npm ci
npm run typecheck
npm test
```

With `opencode` and `rust-rag` on PATH on Linux, run `npm run test:opencode`. Loopback model servers check user and project discovery, approval, a skipped greeting, the first provider request without tool calls, a smaller reference block after a large tool result, the absence of output caps, and tool-only mode with all four manual tools. OpenCode may need network access to install its SDK. Tested with OpenCode 1.19.6. The message transform API is experimental.
