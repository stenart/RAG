# Rust RAG roadmap

The roadmap covers the Rust library, CLI, and OpenCode plugin. Each planned item links to its GitHub issue with implementation scope and acceptance criteria.

| Version | Focus | Status |
| --- | --- | --- |
| v0.6.0 | Diagnostics, project trust, caching, adaptive retrieval and deduplication | Complete |
| v0.7.0 | Persistent memory and conversation-aware query rewriting | Planned |
| v0.8.0 | Background service, filesystem monitoring and HNSW indexing | Planned |
| v0.9.0 | Structure-aware document extraction and Tree-sitter source indexing | Planned |
| v1.0.0 | Enterprise authentication, encryption, evaluation and production hardening | Planned |

## v0.7.0

- [ ] [Persistent memory (#1)](https://github.com/stenart/RAG/issues/1) — Recall approved facts and decisions across sessions, with controls to inspect and forget them.
- [ ] [Conversation-aware query rewriting (#2)](https://github.com/stenart/RAG/issues/2) — Resolve references in follow-up questions while preserving the original user message.

## v0.8.0

- [ ] [Background service (#3)](https://github.com/stenart/RAG/issues/3) — Reuse loaded tokenizers and model clients across repeated lookups and prompt checks.
- [ ] [Filesystem monitoring (#4)](https://github.com/stenart/RAG/issues/4) — Keep the index current after edits, renames, and deletions without repeated manual indexing.
- [ ] [HNSW indexing (#5)](https://github.com/stenart/RAG/issues/5) — Use a graph index for faster similarity search and retain exact cosine search as a fallback.

## v0.9.0

- [ ] [Structure-aware document extraction (#6)](https://github.com/stenart/RAG/issues/6) — Keep headings, paragraphs, tables, page numbers, and sheet locations attached to searchable passages.
- [ ] [Tree-sitter source indexing (#7)](https://github.com/stenart/RAG/issues/7) — Retrieve source symbols with their documentation, enclosing scope, and original line ranges.

## v1.0.0

- [ ] [Enterprise authentication (#8)](https://github.com/stenart/RAG/issues/8) — Use short-lived credentials from an enterprise identity provider with scoped access and safe renewal.
- [ ] [Encryption at rest (#9)](https://github.com/stenart/RAG/issues/9) — Protect stored passages, paths, embeddings, and memory with managed encryption keys.
- [ ] [Evaluation (#10)](https://github.com/stenart/RAG/issues/10) — Measure retrieval quality, answer support, citation accuracy, and latency on a versioned test set.
- [ ] [Production hardening (#11)](https://github.com/stenart/RAG/issues/11) — Validate reliability, recovery, resource limits, and release readiness on supported platforms.

## v0.6.0 · Complete

[Implementation](https://github.com/stenart/RAG/commit/c170146ef71910133b33b0b2e0c362cad686e98721577f86bcbf7224fd4a4c07) · [Configuration example](rag.example.toml)

- [x] [Diagnostics](README.md#diagnostics) — validate settings and inspect local resources, with optional synthetic provider probes.
- [x] [Project trust](README.md#project-trust) — require approval for automatically discovered project configurations and check the approved revision before use.
- [x] [Persistent caching](README.md#persistent-model-cache) — optionally reuse embeddings and remote token counts with expiry and capacity limits.
- [x] [Adaptive retrieval](README.md#adaptive-retrieval-and-deduplication) — skip conversational turns and filter weak matches before injecting context.
- [x] [Deduplication](README.md#adaptive-retrieval-and-deduplication) — collapse repeated passages and keep the best-ranked citation.
