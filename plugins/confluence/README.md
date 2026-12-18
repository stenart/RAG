# Confluence Data Center connector

See the [setup guide](../../README.md#confluence-data-center-10) for installation, PAT storage, configuration and the security implications of an offline page index. The CLI embeds the committed `confluence.wasm` when built with `--features confluence`. Ordinary CLI builds need neither the guest toolchain nor a running service.

## What runs where

The [WIT contract](wit/world.wit) separates two Rust components.

* The [connector](connector/src/lib.rs) builds relative REST requests and parses the on-premises Data Center 10 JSON format. It reads current page metadata via `GET rest/api/content` with `spaceKey`, `type=page`, `status=current`, `expand=version,space`, `start` and `limit`. It uses the next link only as a continuation signal. New or changed pages use `GET rest/api/content/{id}?expand=version,space,body.storage`.
* The [renderer](renderer/src/lib.rs) turns storage XHTML into searchable text. It handles namespaced markup, lists, tables, links, code blocks, CDATA and entities. It never follows links or executes macros.

The [build program](compose.rs) componentizes each module with `wit-component` and uses the WAC library's `wac_graph::plug` to connect the renderer to the connector. It checks that the result has no imports and exports only `rust-rag:confluence/connector@1.0.0`.

The [Rust host](../../src/confluence.rs) instantiates the result with Wasmtime and an empty linker. The component has no WASI, filesystem, environment or network access. The host validates routes and query parameters, pins requests to the configured site and context path, supplies the bearer token and rejects redirects. The guest sees the JSON responses. Only use trusted components.

Each refresh lists the configured spaces, checks page IDs, versions, spaces and titles and compares them with the stored snapshot. A change to the plugin bytes also invalidates page digests. A page that changes between the list and body requests aborts the transaction. Retry the refresh to get a consistent version. A successful refresh prunes missing pages. The local index does not enforce live Confluence permissions.

## Limits

| Setting or resource | Default | Range or behavior |
| --- | --- | --- |
| `confluence.page_size` | 50 | 1–200 entries per request |
| `confluence.max_pages` | 10,000 | 1–1,000,000 across all spaces. Exceeding it aborts the sync. |
| HTTP response, rendered text or external component | 8 MiB each | Reduce the page size for large listings. Individual oversized pages fail the refresh. |
| Wasmtime | 128 MiB per linear memory | Guest execution also has fuel, table and instance limits. |

## Rebuild and test

From the repository root with a current stable Rust toolchain, run

```sh
rustup target add wasm32-unknown-unknown
cargo test --locked --manifest-path plugins/confluence/Cargo.toml --workspace
cargo run --locked --manifest-path plugins/confluence/Cargo.toml
cargo test --locked --features confluence --test confluence
```

The third command replaces `plugins/confluence/confluence.wasm`. The workspace has its own lockfile. No separate WAC executable or WASI SDK is required. Commit the rebuilt component with any guest changes. Rebuild the CLI to update the embedded copy. The integration tests exercise the real Wasmtime component against a local HTTP server with synthetic responses and a test PAT.

To try a separately built component, add both fields to the existing `[confluence]` section. The path resolves relative to the TOML file that declares it. Replace the placeholder with the 64 hexadecimal digits from `sha256sum` or PowerShell's `Get-FileHash -Algorithm SHA256` on a trusted build.

```toml
component = "plugins/confluence/confluence.wasm"
component_sha256 = "<SHA-256 of the reviewed component>"
```

After updating a project configuration, review and grant trust again. The host verifies the exact bytes before compiling an external component or reading the PAT. Omit both fields to use the embedded component.
