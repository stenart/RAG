# Developing a source plugin

A source plugin is a WebAssembly Component Model package containing a component and its sibling `manifest.toml`. A named instance in the user's configuration supplies its scope and settings. The Rust host loads the package with Wasmtime, enforces approved capabilities and indexes the returned documents. See [installation and permissions](../docs/plugins.md) for user setup and a full manifest example.

## Try the external example

The [example](example/src/lib.rs) emits one document and needs no credentials, Git client or web access. Build the CLI and packages from the repository root.

```sh
cargo install --locked --path . --features plugins --force
rustup target add wasm32-unknown-unknown
cargo run --locked --manifest-path plugins/Cargo.toml
```

Add the following to a test `rag.toml` at the repository root. Use a separate database to avoid replacing an existing index.

```toml
[paths]
roots = []
database = ".rust-rag/example.sqlite3"
plugins = "plugins"

[plugins.notes]
plugin = "example"
base_url = "https://example.invalid"
enabled = true

[plugins.notes.settings]
message = "The project codename is Juniper."
```

Check the active configuration layers before granting trust. Review the component and the permissions shown by the CLI before approving them.

```sh
rust-rag --json config-path
rust-rag trust grant
rust-rag plugins list
rust-rag plugins inspect notes
rust-rag plugins approve notes
rust-rag index
rust-rag search Juniper
rust-rag index
```

The second refresh should report the note as unchanged. The example uses a SHA-256 hash of the message as the revision and the reserved `example.invalid` domain for citations. Changing the message changes the instance settings. Review and approve the new configuration on the next run.

## Implement a source

Target the `plugin` world in [wit/world.wit](wit/world.wit), package `rust-rag:source@1.0.0`. Any language with Component Model support can implement it. Rust authors can use the [shared JSON types](source-sdk/src/lib.rs) and the example's `wit_bindgen` glue. The host gives each approved instance its own store. A guest can maintain temporary state for that inventory. Never rely on guest memory surviving between refreshes.

1. Export `enumerate(settings, cursor)`. The first cursor is empty. The settings string is a JSON object with the custom settings flattened alongside host fields such as `base_url`, `spaces`, `repository`, `page_size`, `max_pages` and `attachments`. Use a separate manifest credential slot for secrets.
2. Return a JSON string containing an array of descriptors under `items` and a string `cursor`. A nonempty cursor must be unique and advance the listing. An empty cursor ends a **complete** inventory and lets the host prune missing items. Report a failed listing as a WIT error. A successful empty list can remove all documents from that instance.
3. Export `fetch(settings, item)` for a single descriptor serialized as JSON. Return a WIT `document` with that descriptor in `item`, the raw bytes in `body` and `stale = false`. When the revision has changed, return the updated descriptor, an empty body and `stale = true`. The host can retry that item with a bounded delay. Require the same stable identity and revalidate the scope on each attempt. Return an error if either check fails.

For example, one `enumerate` result for a text plugin could contain

```json
{
  "items": [{
    "id": "article:42",
    "revision": "17",
    "title": "Release notes",
    "url": "https://docs.example.org/articles/42",
    "location": "Engineering · Release notes",
    "format": "text",
    "data": {}
  }],
  "cursor": ""
}
```

Choose a durable unique ID and a unique citation URL under the instance's approved origin and context path. Use a new revision whenever content changes. Optional `size` is the byte count. Optional `data` can carry non-secret metadata for the next fetch. The host can reuse chunks when identity, revision, source plugin, settings and display metadata match. Changes to `data` alone do not invalidate chunks.

For `text`, send UTF-8 bytes. For `pdf`, `docx` or `xlsx`, use the original filename with its matching extension as the title and send the raw file bytes. The host requires enabled attachment permissions and applies its size and format limits, document extractors, chunker, embedding settings and storage policy. Plugins never write to the index.

## Request a capability

The host interface provides the following functions. The package manifest must request the permissions in advance, as in the [Confluence template](confluence/manifest.toml.in). The user must approve the instance. The Wasmtime linker does not provide WASI, filesystem, socket, environment or process access.

* `http(method, path, credential, body)` accepts a method, a relative request target including any query, a named credential slot or the empty string, and bytes. Use an empty body for GET and HEAD and a JSON payload for POST. For example, the Confluence guest uses `host::http("GET", "rest/api/content/42?expand=version,space,body.storage", "pat", &[])`. The host applies the credential, checks route and origin, enforces response limits and returns status and bytes. It rejects redirects. Treat any request failure as a failed operation. Avoid echoing provider responses in diagnostics.
* `git-list()` returns the approved GitHub.com wiki's regular-file inventory as a JSON array of objects with `path`, `revision` (Git blob ID) and `size`. `git-read(path, revision)` reads a listed blob from the same snapshot. The [GitHub Wiki source](github-wiki/src/lib.rs) filters the entries, builds wiki citation URLs and requests changed content. See [GitHub Wiki setup and Git requirements](../docs/github-wiki.md).

The host supplies bearer or basic authentication for a declared slot. Register the slot under `[credentials.<name>]` in the manifest and reference its name in each authorized HTTP route. Users can bind the slot to an OS password store entry or an environment variable. Only public plugin configuration belongs in `settings`. The guest can read the response body and send data to approved destinations. Review code and permissions together.

## Build and test

This workspace has its own lockfile. With a current stable Rust toolchain, run these commands from the repository root.

```sh
rustup target add wasm32-unknown-unknown
cargo test --locked --workspace --manifest-path plugins/Cargo.toml
cargo run --locked --manifest-path plugins/Cargo.toml
cargo test --locked --features plugins
```

The [builder](compose.rs) compiles the Rust guests, embeds their WIT contracts with `wit-component` and uses WAC's `wac_graph::plug` to connect the [Confluence renderer](confluence/renderer/src/lib.rs) to its [REST connector](confluence/connector/src/lib.rs). It checks the resulting components' imports and exports.

Each package uses a tracked `manifest.toml.in` template. The builder writes `<id>/<id>.wasm` and `<id>/manifest.toml` with the computed `component_sha256` under `./plugins` by default. Commit only source and template changes. The CLI reads these generated packages from disk, so updating a guest requires no host rebuild.

To install directly into another project's `paths.plugins` directory, append `-- --output-dir "/path/to/project/plugins"` to the `cargo run` command. The output path is relative to the builder's working directory unless absolute. The host resolves `paths.plugins` relative to the TOML file defining it, defaulting to `plugins` beside the primary configuration.

The host integration tests build packages as needed. To test a specific build, set `RUST_RAG_TEST_PLUGINS` to the absolute directory containing the three generated packages. This variable affects tests only.

For a new standalone plugin, build a component against the same WIT world and package it with the matching SHA-256 in its manifest. The component may use the host interface and must export `rust-rag:source/source@1.0.0`. A separate external package requires no change to the CLI or this workspace. Changing a package's code or permissions requires renewed user approval.
