# Rust RAG roadmap

The roadmap covers the Rust library, CLI, and OpenCode plugin. Each planned item links to its GitHub issue with implementation scope and acceptance criteria.

| Version | Focus | Status |
| --- | --- | --- |
| v0.6.0 | Diagnostics, project trust, caching, adaptive retrieval and deduplication | Complete |
| v0.6.1 | Interactive terminal, shared providers, chat token counting, incremental sources and Windows packages | [Release notes](docs/release-notes-v0.6.1.md) |
| v0.6.2 | Retrieval explanations, filtering, context expansion and ranking controls | Planned |
| v0.6.3 | Local CPU embeddings and strict offline mode | Planned |
| v0.7.0 | Persistent memory and conversation-aware query rewriting | Planned |
| v0.7.1 | Memory management, collections and privacy policies | Planned |
| v0.8.0 | Background service, filesystem monitoring and HNSW indexing | Scheduled refresh available |
| v0.9.0 | Structure-aware document extraction and Tree-sitter source indexing | Planned |
| v0.9.1 | OCR, multilingual retrieval and citation verification | Planned |
| v1.0.0 | Enterprise authentication, encryption, evaluation and production hardening | Planned |

## Available on trunk

- [x] [Terminal interface and editor](docs/tui.md) with command forms, permission review and a [generated TOML reference](rag.example.toml).
- [x] [Named model providers](docs/providers.md) with shared credentials, native Claude, per-model remote counting and optional answer verification.
- [x] [Windows release packaging](docs/releases.md) with independently cached CLI and Wasm components.

- [x] [Resume interrupted indexing](README.md#resume-an-interrupted-index) with durable document and embedding checkpoints.
- [x] [Portable snapshots](docs/snapshots.md) with relative local citations for offline readers.
- [x] [Source plugins](docs/plugins.md) with reviewed capabilities, OS credentials and third-party WASM loading.
- [x] [Confluence attachments](plugins/confluence/README.md) and incremental [GitHub Wiki](docs/github-wiki.md) retrieval.
- [x] [Scheduled indexing](docs/watch.md) with separate local and remote intervals, retries and recovery.

## Remaining work from the original v0.6.1 targets

The items below retain their original issue numbers. Some have partial implementations. They remain open until all acceptance criteria have been verified.

- [ ] [Literal and path search (#12)](https://github.com/stenart/RAG/issues/12) — Distinguish `C++` from `C#`, boost `retry_delay` as a unit, and find `backoff.rs` even when its name never appears in the file.
- [ ] [Code-aware deduplication (#13)](https://github.com/stenart/RAG/issues/13) — Keep snippets with different behavior distinct, including Python blocks with different indentation.
- [ ] [Evidence-preserving truncation (#14)](https://github.com/stenart/RAG/issues/14) — Keep the answer-bearing sentences and adjust citation ranges when a long passage has to shrink.
- [ ] [Index freshness (#15)](https://github.com/stenart/RAG/issues/15) — Detect added, modified, and deleted sources independently of settings changes. Allow users to suppress stale results.
- [ ] [Dependency remediation (#16)](https://github.com/stenart/RAG/issues/16) — Review current advisories, update affected dependencies, and verify locked builds and integration tests.

**Start evaluation early.** [The first phase of #10](https://github.com/stenart/RAG/issues/10) uses a small offline corpus of questions and expected citations. Track recall@k, first relevant rank, and correct abstentions across releases. Expand to grounded answers in v1.0.0.

## v0.6.2

- [ ] [Retrieval explanations (#17)](https://github.com/stenart/RAG/issues/17) — Show how `rust-rag explain` selected passages, used caches, and spent the available context budget.
- [ ] [Metadata filters (#18)](https://github.com/stenart/RAG/issues/18) — Filter by directory, extension, document type, language, or modification date before ranking or sending candidates to a provider.
- [ ] [Neighboring context (#19)](https://github.com/stenart/RAG/issues/19) — Include nearby paragraphs or code when a match depends on surrounding context.
- [ ] [Hybrid weighting (#20)](https://github.com/stenart/RAG/issues/20) — Tune the balance between exact terminology and semantic similarity without rebuilding the index.
- [ ] [Reranker fallback (#21)](https://github.com/stenart/RAG/issues/21) — Allow opt-in use of the original ranking during temporary scoring outages. Keep authentication, privacy, and budget checks strict.

For `rust-rag explain`, report keyword and vector candidates, duplicates removed, reranked and selected chunks, cache hits, and stage timings. When the assembled prompt is available, show its size, the model window, the remaining budget, and the final injection cost. Label estimates clearly. Redact sensitive values from diagnostic logs and let users configure retention.

## v0.6.3

- [ ] [On-device embeddings (#22)](https://github.com/stenart/RAG/issues/22) — Index documents and embed queries in-process from local model weights and `tokenizer.json`. Keep OpenAI-compatible endpoints available in connected mode.
- [ ] [Strict offline mode (#23)](https://github.com/stenart/RAG/issues/23) — Block Rust RAG network requests and prevent automatic context or tool results from reaching an unverified or remote generation provider.

**What works offline.** v0.6.0 already supports local keyword search. The target adds local vector and hybrid search using preinstalled weights and local token counting. Respect model-specific token limits and require reindexing when the embedding space changes.

**How to verify it.** Start with empty caches and networking blocked. Confirm that indexing and search succeed without remote tokenization, model requests, downloads, or online probes. Missing model files must produce a clear error without a remote fallback. Apply the same rules to future background jobs, rewriting, and memory. Fully offline answers also require a local generation model and separate control of OpenCode’s network access.

**CPU feasibility.** A standalone Python test of [all-MiniLM-L6-v2](https://huggingface.co/sentence-transformers/all-MiniLM-L6-v2) used its [23 MB quantized ONNX model](https://huggingface.co/sentence-transformers/all-MiniLM-L6-v2/blob/1110a243fdf4706b3f48f1d95db1a4f5529b4d41/onnx/model_quint8_avx2.onnx) with ONNX Runtime 1.23.2 and two threads on a cloud AMD EPYC 9V74. Across 120 warm runs of three short queries, median embedding latency was 1.3 ms per query. Peak process memory reached 132 MiB in batches of eight 128-token inputs. At 384 float32 values each, 100,000 raw vectors need about 147 MiB before text, SQLite, and index overhead. Before release, measure cold starts, indexing, and end-to-end retrieval on a consumer laptop without a dedicated GPU.

## v0.7.0

- [ ] [Persistent memory (#1)](https://github.com/stenart/RAG/issues/1) — Recall approved facts and decisions across sessions, with controls to inspect and forget them.
- [ ] [Conversation-aware query rewriting (#2)](https://github.com/stenart/RAG/issues/2) — Resolve references in follow-up questions while preserving the original user message.

## v0.7.1

- [ ] [Memory controls (#24)](https://github.com/stenart/RAG/issues/24) — Separate session, project, and personal memory. Let users approve suggestions, resolve conflicts, and control retention and relevance.
- [ ] [Collections and privacy (#25)](https://github.com/stenart/RAG/issues/25) — Select project, company, or personal indexes and enforce local-only rules for each collection.
- [ ] [Sensitive data and endpoint controls (#26)](https://github.com/stenart/RAG/issues/26) — Check for sensitive data before transmission and restrict remote requests to an endpoint allowlist.
- [ ] [Prompt injection defenses (#27)](https://github.com/stenart/RAG/issues/27) — Flag or omit risky passages while keeping documents and memories separate from trusted instructions.

Support explicit save, list, edit, and forget operations. Isolate projects by default. Allow time-limited entries, rank by importance and relevance, and flag superseded facts. Give memories and documents separate token budgets within the same model context window.

## v0.8.0

- [ ] [Background service (#3)](https://github.com/stenart/RAG/issues/3) — Reuse loaded tokenizers and model clients across repeated lookups and prompt checks.
- [ ] [Filesystem monitoring (#4)](https://github.com/stenart/RAG/issues/4) — Scheduled polling covers edits, renames and deletions. Native filesystem events remain a future improvement.
- [ ] [HNSW indexing (#5)](https://github.com/stenart/RAG/issues/5) — Use a graph index for faster similarity search and retain exact cosine search as a fallback.

## v0.9.0

- [ ] [Structure-aware document extraction (#6)](https://github.com/stenart/RAG/issues/6) — Keep headings, paragraphs, tables, page numbers, and sheet locations attached to searchable passages.
- [ ] [Tree-sitter source indexing (#7)](https://github.com/stenart/RAG/issues/7) — Retrieve source symbols with their documentation, enclosing scope, and original line ranges.

## v0.9.1

- [ ] [Local OCR for scanned PDFs (#28)](https://github.com/stenart/RAG/issues/28) — Make image-only pages searchable and retain the original page numbers alongside native text.
- [ ] [Multilingual retrieval (#29)](https://github.com/stenart/RAG/issues/29) — Adapt stop words and query processing to each language while preserving source identifiers.
- [ ] [Citation verification (#30)](https://github.com/stenart/RAG/issues/30) — Flag references to missing, removed, or out-of-range sources after the final context fit.

## v1.0.0

- [ ] [Enterprise authentication (#8)](https://github.com/stenart/RAG/issues/8) — Use short-lived credentials from an enterprise identity provider with scoped access and safe renewal.
- [ ] [Encryption at rest (#9)](https://github.com/stenart/RAG/issues/9) — Protect stored passages, paths, embeddings, and memory with managed encryption keys.
- [ ] [Evaluation (#10)](https://github.com/stenart/RAG/issues/10) — Extend the v0.6.1 baseline to measure answer support, citation accuracy, and latency on a versioned test set.
- [ ] [Production hardening (#11)](https://github.com/stenart/RAG/issues/11) — Validate reliability, recovery, resource limits, and release readiness on supported platforms.
- [ ] [Mutual TLS and rotation (#31)](https://github.com/stenart/RAG/issues/31) — Authenticate with client certificates and rotate credentials automatically in long-running services.

## v0.6.0 · Complete

[Implementation](https://github.com/stenart/RAG/commit/c170146ef71910133b33b0b2e0c362cad686e98721577f86bcbf7224fd4a4c07) · [Configuration example](rag.example.toml)

- [x] [Diagnostics](README.md#diagnostics) — validate settings and inspect local resources, with optional synthetic provider probes.
- [x] [Project trust](README.md#project-trust) — require approval for automatically discovered project configurations and check the approved revision before use.
- [x] [Persistent caching](README.md#persistent-model-cache) — optionally reuse embeddings and remote token counts with expiry and capacity limits.
- [x] [Adaptive retrieval](README.md#adaptive-retrieval-and-deduplication) — skip conversational turns and filter weak matches before injecting context.
- [x] [Deduplication](README.md#adaptive-retrieval-and-deduplication) — collapse repeated passages and keep the best-ranked citation.
