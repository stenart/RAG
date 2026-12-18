# Source plugins and permissions

Build the CLI from the repository root with `cargo install --locked --path . --features plugins --force`. The older `--features confluence` flag is an alias. The build includes the Confluence Data Center and GitHub Wiki components. The same runtime can load an external source plugin from a local directory.

## Review and approve access

Review each enabled instance in its project directory. When using an automatically discovered project file, first review the active configuration layers and run `rust-rag trust grant`.

```sh
rust-rag plugins list
rust-rag plugins inspect company-wiki
rust-rag plugins approve company-wiki
rust-rag credential set company-wiki.pat
rust-rag credential check company-wiki.pat
rust-rag index
```

On first interactive indexing, Rust RAG can also ask for permission and prompt for missing OS credentials. The review shows the plugin name, version and checksum, allowed origin and routes, space or repository scope, attachment limits and credential bindings. Inspect any plugin-specific settings in the active TOML files. The prompt defaults to denial. Accept only trusted code and destinations.

**Project trust and plugin approval are independent.** Even an explicit `--config` requires plugin approval. Approvals live in a per-user `plugin-grants` directory alongside the user configuration. Each approval binds the selected project file and its resolved target, instance name, component bytes, manifest, credential names and scope. Changing the code, scope or permissions requires approval again. Changing only retry delays or polling intervals preserves plugin approval. Existing project trust rules still apply after TOML changes.

`watch`, OpenCode and noninteractive indexing require prior approval. The explicit `plugins approve` command displays the review on stderr and accepts a single affirmative response. Never automate approval of an unreviewed package. To withdraw access, run

```sh
rust-rag plugins revoke company-wiki
```

Revocation blocks further plugin requests. It does not erase existing index contents, saved work or snapshots. Keep copies private and refresh or remove them if access changes. Limit access to the configured model providers as well, since embedding, reranking and chat requests may include indexed content.

## Configure instances

Each key beneath `[plugins]` names an independent instance. Use letters, digits, hyphens and underscores. The name `local` is reserved. The default is disabled. Choose a different name for each organization or repository.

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
max_attachments = 10000

[plugins.company-wiki.retry]
max_retries = 3
initial_delay_seconds = 2
max_delay_seconds = 30

[plugins.project-wiki]
plugin = "github-wiki"
enabled = true
repository = "owner/repository"
interval_seconds = 3600

# Omit this table for a public GitHub.com wiki.
[plugins.project-wiki.credentials.pat]
env = "RUST_RAG_GITHUB_PAT"
```

Use a personal access token with read permission limited to the intended source. Configure either `keyring` or `env` per slot. The former names an OS password store account. The latter names an environment variable the indexing process can read. Keep secret values out of the config, command arguments, plugin package and `settings` table. For a required slot without a binding, the host selects the OS account `rust-rag.<instance>.<slot>`. Omitted optional slots stay anonymous.

The host binds OS credentials to the normalized site URL and account. A GitHub Wiki token is scoped to the specific wiki URL. Use different labels when credentials need to remain separate. Rotate with `credential set` and remove an entry with `credential delete`. The existing `[confluence]` section and `credential set confluence` alias remain supported. An older custom WASM component must be rebuilt against the [source interface](../plugins/wit/world.wit).

## Install an external plugin

Place the reviewed manifest and WASM component together in a local directory. Make the manifest path absolute or relative to the file defining it. For the [bundled offline example](../plugins/example), this configuration assumes `rag.toml` is at the repository root.

```toml
[paths]
roots = []
database = ".rust-rag/example.sqlite3"

[plugins.notes]
plugin = "example"
manifest = "plugins/example/manifest.toml"
base_url = "https://example.invalid"
enabled = true

[plugins.notes.settings]
message = "The project codename is Juniper."
```

The example needs an origin for its citation URL. It has no network or credential permissions. After reviewing and approving `notes`, run `rust-rag index` and `rust-rag search Juniper`. No CLI rebuild is necessary.

### Manifest contract

See the [plugin development guide](../plugins/README.md) for the WIT interface, guest code and WAC build. A package author can declare a bounded HTTP route and a required named credential as follows.

```toml
id = "internal-docs"
version = "1.0.0"
interface = "rust-rag:source@1.0.0"
component = "internal-docs.wasm"
component_sha256 = "<64 hexadecimal digits from a trusted build>"

[credentials.reader]
required = true
scheme = "bearer"

[permissions]
http = [
  { method = "GET", path = "api/pages", credential = "reader" },
  { method = "GET", path = "api/pages/{id}", credential = "reader" }
]
```

The host checks the component checksum before approval and instantiation. The checksum binds a reviewed binary to its manifest. Verify the publisher separately.

* The manifest ID must match the configured plugin. Components are sibling `.wasm` files. Unknown permission types fail validation.
* HTTP destinations are limited to the instance's `base_url` and its context path. Only HTTPS is supported outside direct loopback tests. Requests use the system trust store, configured proxy and timeout. Redirects fail.
* Routes match the method, relative path and named credential. Supported methods are GET, HEAD and POST. `{id}` matches a positive decimal ID, `*` one segment and a final `**` a suffix. For a specific fetch, `{item_id}`, `{parent_id}` and `{filename}` bind a path segment to the selected document. `attachment = true` requires enabled attachment permissions. HTTP metadata responses are capped at 8 MiB. Binary downloads from an attachment route with a `{filename}` segment use `attachments.max_bytes`. The host also enforces that limit on attachment content returned by the component.
* Set a route's `query` to an inline table of permitted query fields. Exact matches are required, with `{space}` for a configured space key, `{offset}` for pagination, `{limit}` for the configured page size and `{revision}` for a document revision. An empty table disallows query parameters. Omitting `query` grants unrestricted query parameters for that route. See the [Confluence manifest](../plugins/confluence/manifest.toml) for examples.
* The host applies bearer or basic authentication to permitted routes. For basic authentication the username is `x-access-token`. Guests cannot request raw credentials, direct sockets, processes, filesystem or environment access.
* `git = true` grants read access to the configured GitHub.com wiki over HTTPS. The [GitHub Wiki manifest](../plugins/github-wiki/manifest.toml) illustrates the optional PAT slot.
