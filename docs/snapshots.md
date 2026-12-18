# Share a searchable index

Use a portable index to keep local citations valid after moving a checkout. To send a copy to someone else, export a read-only snapshot. Recipients can search its contents without the original source files, plugin setup, grants or personal access tokens.

## Prepare the index

Set `relative_root` under `[paths]` to the common directory containing all local roots. It resolves relative to the TOML file that declares it. This example indexes files under `docs` and `src` and stores a key such as `docs/guide.md` for each one.

```toml
[paths]
roots = ["docs", "src"]
relative_root = "."
database = ".rust-rag/index.sqlite3"
```

By default the live index keeps absolute paths. After enabling portable paths, review the project configuration and grant trust again if required. Run a complete incremental refresh once to replace legacy keys. An explicit file or symlink target outside the common root cannot be indexed in this mode. Portable local keys use forward slashes and reject traversal, empty segments, control characters, backslashes, colons and trailing spaces or periods. Remote citations keep their original HTTP or HTTPS URLs.

```sh
rust-rag index
rust-rag status --files
rust-rag snapshot ./share/handbook.sqlite3
```

Use a new destination for each export. A snapshot reads one committed SQLite transaction, so an in-progress refresh cannot appear partially in the result. It contains indexed text, searchable terms, citation metadata and any embeddings. It excludes the original machine's file stamps, work checkpoints, plugin grants, source configuration and model cache. The export can also contain content from restricted wikis, private paths mentioned in documents and internal URLs. **Share the snapshot only with people authorized to read everything in it.** It is unencrypted and independent of later permission changes.

Distribute the single exported file. Keep the live index on a local disk. A live WAL-mode database can have uncommitted changes or separate files essential to its latest committed state.

## Read a snapshot

Place a configuration such as `reader.toml` next to the exported file.

```toml
[paths]
database = "handbook.sqlite3"
relative_root = "../my-checkout"

[retrieval]
mode = "lexical"
```

For isolated offline keyword search, set `RUST_RAG_MERGE_CONFIG=0` in your environment before running these commands. This prevents inherited settings from enabling remote retrieval or reranking.

```sh
rust-rag --config reader.toml status --files
rust-rag --config reader.toml search "deployment"
```

With this root, the CLI and Rust API expand file citations under `../my-checkout` without opening the documents. Omit `relative_root` to keep portable keys as written. OpenCode uses relative local citations in injected context. HTTP and HTTPS source links remain unchanged.

A snapshot with vectors also supports vector or hybrid retrieval with the original embedding endpoint, model and matching vector dimension. The reader supplies its own model credentials. As usual, configured model services and OpenCode can receive selected excerpts.

Snapshots reject indexing and background updates. To distribute changes, refresh the live index and export another file. In Rust, use `rag.snapshot(destination)?` with a destination of type `&Path`.
