# Providers and model requests

Use a provider to share an endpoint, credential source and tokenizer defaults. Choose a provider and a model ID independently for each role. A project that only uses lexical search needs no model configuration.

| Role | When it runs | Supported APIs |
| --- | --- | --- |
| `[embeddings]` | Indexing and querying with `retrieval.mode = "vector"` or `"hybrid"` | OpenAI-compatible `embeddings` |
| `[reranker]` | Scoring candidates when `enabled = true`, including lexical search | Custom `rerank` by default, or a chat model with `api = "chat"` |
| `[chat]` | `rust-rag ask`, including verification, and the OpenCode `rag_ask` tool | OpenAI-compatible `chat/completions` or native Anthropic `messages` |

OpenCode selects its own generation provider. Automatic injection uses the Rust retriever and fits the OpenCode conversation locally using `[injection]`. Changing `[chat]` leaves that conversation and its tokenizer settings alone.

## Use built-in providers

The built-in provider names and destinations are fixed. Choose model IDs available on your account. Set each context window to the value supported by that model.

| Provider | API base | Default key variable | Authentication |
| --- | --- | --- | --- |
| `openai` | `https://api.openai.com/v1` | `OPENAI_API_KEY` | Bearer |
| `claude` | `https://api.anthropic.com/v1` | `ANTHROPIC_API_KEY` | `x-api-key` and `anthropic-version: 2023-06-01` |

For example, use OpenAI embeddings and one Claude credential for ranking, answering and verification. Replace the example model IDs and limits as needed. The Claude tokenizer setting applies to both Claude roles.

```toml
[retrieval]
mode = "hybrid"

[embeddings]
provider = "openai"
model = "text-embedding-3-small"
context_limit = 8192

[providers.claude]
tokenizer_source = "remote"
context_limit = 32768

[chat]
provider = "claude"
model = "claude-sonnet-4-6"

[reranker]
enabled = true
api = "chat"
provider = "claude"
model = "claude-sonnet-4-6"
candidates = 12
top_k = 4

[ask]
verify = true
```

For OpenAI chat, select `provider = "openai"` and your chat model in `[chat]`. Choose local counts or leave the counter unset. The built-in OpenAI provider has no compatible remote tokenizer or native reranking route. Claude supports chat roles only. Both built-ins support chat reranking.

## Migrate a custom endpoint

Run `rust-rag --json config-path` to see every active file in merge order. Update **each** user and project file, including keys shadowed by later layers. Legacy inline connection fields cause validation to fail.

1. Move `base_url` and the credential reference from each model section into a named `[providers.NAME]` table. Reuse a provider for roles sharing the same endpoint and credential. Use separate names for different credentials at the same endpoint.
2. Keep `model` under each role and set `provider = "NAME"`. Leave retrieval, reranking and answer settings in their existing sections.
3. Move shared counting settings to the provider if useful. Keep per-model settings where windows, tokenizers or request formats differ.
4. Check the merged settings and review the destinations before granting trust. Changing just the provider name or request counter does not require reindexing. Run `rust-rag index` after changing the embedding service, embedding model or shared chunk tokenizer.

For example, this vLLM configuration shares one key and tokenizer route. It sends raw embedding inputs in `prompt` and structured chat inputs in `messages`. Replace the URL and model IDs with those served by your gateway.

```toml
context_limit = 32768
timeout_seconds = 90

[providers.work]
type = "openai-compatible"
base_url = "https://models.example.org/gateway/v1"
api_key_env = "WORK_MODEL_KEY"
tokenizer_source = "remote"
tokenize_endpoint = "/gateway/tokenize"

[retrieval]
mode = "hybrid"

[embeddings]
provider = "work"
model = "embedding-model"
context_limit = 8192
tokenize_field = "prompt"

[chat]
provider = "work"
model = "answer-model"
tokenize_field = "messages"
```

Custom names accept 1–96 ASCII letters, digits, hyphens and underscores. The default `type` is `"openai-compatible"`. Set `type = "anthropic"` for a native Messages gateway. Include any gateway prefix and API version in `base_url`. Omit credentials, query strings and fragments from the URL. Model routes append to this base. Requests use the system trust store and `[network].proxy`, with redirects disabled.

### Credentials and inheritance

Choose one credential reference per provider. `api_key_env` names an environment variable. `api_key_keyring` names an account in the operating system password store. A custom provider may omit both for an unauthenticated service. Never put the key itself in TOML.

For example, replace `api_key_env` in the previous example with `api_key_keyring = "work-models"`, then run these commands.

```sh
rust-rag credential list
rust-rag credential set provider.work
rust-rag credential check provider.work
```

The setter prompts without echo. The check verifies local access. Run `set` again to rotate the key or `rust-rag credential delete provider.work` to remove it. Entries are scoped by normalized base URL and account label. Reusing the same URL and label preserves existing entries when migrating. Changes affect all roles sharing that entry. Stored keys require HTTPS except for a loopback server, where HTTP bypasses proxies.

[Configuration layers](../README.md#configuration-discovery) merge by key. Switching a custom provider's URL or API type clears inherited credentials for it. Selecting one credential source clears the other inherited source. A built-in provider can override its credential reference using the same options. Review any project override before granting trust.

## Select a tokenizer

These settings can live under a provider or a role. Role settings take precedence. A model-specific JSON path can also select local counting over a provider's remote default. Paths resolve from the TOML file that defines them.

| Setting | Behavior |
| --- | --- |
| `tokenizer_source = "local"` | Require a complete Hugging Face `tokenizer.json` in `tokenizer` or the shared `paths.tokenizer`. |
| `tokenizer_source = "remote"` | Count with the model's endpoint, credentials and timeout. A failed or invalid reply stops the affected request. |
| Source omitted at both levels | Use the role's tokenizer, then the provider's, then `paths.tokenizer`. Without a configured file, estimate from UTF-8 bytes and framing. An invalid configured file fails. |
| `tokenize_endpoint` | Optional absolute path on the provider's origin, including the gateway prefix. Requires remote counting. |
| `tokenize_field` | For compatible remote tokenizers, select `messages` for chat or `prompt`, `text`, `input` or `content` for text. Omit for Anthropic. |

**OpenAI-compatible gateways.** The default tokenizer path is `/v1/tokenize` with any gateway prefix preserved. For native vLLM, set `tokenize_endpoint = "/tokenize"` if mounted at the origin root. With no explicit field, the client tries `prompt` for `/tokenize` and `text` elsewhere. A clear HTTP 422 naming a single missing text field permits one retry on that route. Explicit fields stay fixed.

For chat, `messages` sends the full message array so the service can apply its own chat template. A text field sends the serialized messages and Rust adds eight tokens for framing, as with local chat estimates. Tokenizer replies can contain `count`, `token_count`, `num_tokens`, `input_tokens` or a `tokens` array. Multiple counts must agree. Truncated replies, missing counts and zero counts for nonempty input fail.

**Anthropic.** Remote counting sends the model, system instructions and user messages to `messages/count_tokens` under the API base, normally `/v1/messages/count_tokens`. The client requires `input_tokens`. Generation sends the same system and messages to `messages`. Structured counts already include the provider's chat template.

**Data sent for counting.** Remote tokenizers can receive candidate text that later gets cut, including documents, questions and the draft during verification. Fitting long excerpts can require several counts. The optional [persistent cache](../README.md#persistent-model-cache) stores counts and reported windows under hashed keys. Chat responses stay outside the cache. Local counting keeps that step local while model generation still uses the configured service. Chunking uses `paths.tokenizer` or Unicode characters independently.

## Budget and verify answers

Rust uses one positive `context_limit` per model. The role overrides the provider, then the top-level value applies, with a default of 32,768 tokens. Put top-level settings above the first TOML table. A smaller `max_model_len` from a live or cached tokenizer reply reduces the effective window. The client rechecks the final input before sending it.

- Embedding batches split to fit. A single oversized embedding input fails.
- Reranking splits candidates and can shorten the scoring copy of a passage. The original source remains available for retrieval.
- `ask` preserves the question and fits evidence into the space left by the prompt. If the server reports a smaller window while fitting, Rust selects excerpts again. Local and text-only chat counts are estimates. Allow extra room when a server adds its own template.
- OpenAI-compatible chat requests omit output caps. Anthropic requires `max_tokens`, so Rust sets it to the remaining window after counting the request. At least one output token must fit. There are no independent input or output quotas.

Verification is off by default. Enable `ask.verify` or pass `ask --verify`. Use `--no-verify` to skip a configured review. The second call uses the same model and evidence. Rust estimates room for the draft, measures the actual review input, and checks the verdict and evidence quotes before returning an answer. If the draft cannot fit, a response is incomplete, or review fails, the command fails without returning an unverified draft. On compatible chat endpoints, `ask.verify_json_mode = true` requests a JSON object for review by default. Disable this option if the gateway rejects `response_format`. Native Claude uses the review prompt without this OpenAI field. Both paths require valid verdict JSON.

## Check the setup

```sh
rust-rag --json config-path
rust-rag config validate
rust-rag trust status
# Review the active project and user files before approving changes.
rust-rag trust grant
rust-rag doctor
rust-rag doctor --online
```

The online check uses synthetic model inputs and bypasses the cache. It may unlock the password store and incur charges. It exercises both answer calls when verification is enabled. Run `rust-rag config generate` for the full annotated configuration reference.
