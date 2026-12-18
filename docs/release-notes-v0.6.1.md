Rust RAG v0.6.1 is the first GitHub release. These notes cover changes since the [v0.6.0 code baseline](https://github.com/stenart/RAG/commit/c170146ef71910133b33b0b2e0c362cad686e98721577f86bcbf7224fd4a4c07).

## Get started on Windows

Download `rust-rag-windows-x86_64.zip` from the assets below and extract the whole archive. Run `rust-rag.exe` in a terminal to open the interactive interface, or run `rust-rag.exe --help` for CLI commands. The ZIP includes the executable, an annotated example, the README and separate Confluence, GitHub Wiki and example Wasm packages under `plugins/`. Private GitHub Wiki access requires Git and a personal access token.

## Upgrade notes

- **Model configuration has changed.** Move `base_url` and credential settings out of each model section and into a shared `[providers.NAME]` table. Set `provider = "NAME"` on each configured model. Update every active layer, including user files. There is no automatic conversion. The [migration guide](https://github.com/stenart/RAG/blob/v0.6.1/docs/providers.md) includes complete examples.
- Check files with `rust-rag --json config-path` and run `rust-rag config validate`. Review destinations, permissions and exclusions before granting project trust. Plugins load relative to the primary TOML by default. Override `paths.plugins` if you keep packages elsewhere.
- Upgrade all clients before writing to a shared project index. The first write upgrades a live database to format 2. Run `rust-rag index` once for tokenizer-based indexes to refresh chunk boundaries.
- Install the OpenCode adapter with `rust-rag opencode install` or use `--replace` to back up and replace an older copy. Restart OpenCode and check `rust-rag opencode status`.

## What's new since v0.6.0

- **Interactive terminal.** Run commands, monitor indexing, edit TOML or use forms, review changes, and approve scoped plugin permissions. Generate a clean annotated config with `rust-rag config generate`.
- **Model connections.** Share credentials, URLs and token settings across model roles. Built-ins support OpenAI and native Claude. Custom providers support OpenAI-compatible and Anthropic APIs. User and project configs merge by default. Set `RUST_RAG_MERGE_CONFIG=0` for single-file selection.
- **Token budgets and answers.** Chat now supports provider-side counting alongside embeddings and ranking, including vLLM request formats. Retrieval adapts to the remaining window. OpenCode prompt fitting stays local. `ask` focuses on matching passages, uses selective citations and can check or correct the draft with `--verify`.
- **Index recovery.** Incremental indexing skips compatible unchanged files. Monitor progress, errors and estimated time remaining, enable tracing, or use `index --resume` after interruptions. Windows writer locks support project-relative and renamed databases.
- **Remote sources and sharing.** Sync Confluence Data Center pages and PDF, DOCX and XLSX attachments or GitHub.com wikis. Rust handles credentials for approved plugin requests. Set independent polling intervals with `watch`. Export portable SQLite snapshots for local readers.
- **Builds and maintenance.** Updated document readers, SQLite and OpenCode dependencies. The adapter can be installed without npm. Published releases and prereleases trigger cached, optimized Windows builds with fat LTO, profile-guided optimization and a verified ZIP upload.

[User guide](https://github.com/stenart/RAG/blob/v0.6.1/README.md) · [Terminal interface](https://github.com/stenart/RAG/blob/v0.6.1/docs/tui.md) · [Build and verification](https://github.com/stenart/RAG/blob/v0.6.1/docs/releases.md) · [Roadmap](https://github.com/stenart/RAG/blob/v0.6.1/roadmap.md)
