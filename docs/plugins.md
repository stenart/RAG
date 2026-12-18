# Source plugins and permissions

## Install source plugins

The CLI loads WebAssembly components from a local directory. The `plugins` feature enables the Wasmtime host. The older `--features confluence` flag remains an alias. A host build alone is enough if you already have trusted packages.

To build the host and all three packages from source, run these commands from the Rust RAG repository root. Replace the last argument with the plugin directory for the project you intend to index.

```sh
cargo install --locked --path . --features plugins --force
rustup target add wasm32-unknown-unknown
cargo run --locked --manifest-path plugins/Cargo.toml -- --output-dir "/path/to/project/plugins"
```

Omitting `--output-dir` writes to `./plugins` under the builder's working directory. The CLI looks for `plugins` beside the primary configuration file by default. If `rag.toml` is elsewhere, copy each generated pair of files to the corresponding directory under the project's `plugins` folder, or configure a shared location. For example, on Windows use a TOML literal string to preserve backslashes.

```toml
[paths]
plugins = 'C:\Users\Ada\AppData\Local\rust-rag\plugins'
```

An explicit relative value such as `plugins = ".rust-rag/plugins"` resolves against the TOML file that defines it. The builder writes a manifest and a component together in each package directory.

```text
plugins/
  confluence/manifest.toml
  confluence/confluence.wasm
  github-wiki/manifest.toml
  github-wiki/github-wiki.wasm
  example/manifest.toml
  example/example.wasm
```

When upgrading from a CLI that embedded components, install the packages before indexing. Keep generated files out of source control. To update a plugin, rebuild or replace its package and review any changed permissions or code. The builder refuses to overwrite an unmanaged manifest. Choose a fresh output directory if you have custom packages to preserve.

## Find plugins and credentials

Run these commands in the project directory. When no configuration exists, they use defaults and look for packages under `./plugins`. An automatically discovered project file requires [project trust](../README.md#project-trust).

```sh
rust-rag plugins list
rust-rag credential list
```

The short forms `rust-rag plugins` and `rust-rag credential` show the same lists. The plugin list shows available IDs, declared credential slots and configured instances. A package becomes an indexing source only when you enable an instance and approve its access.

The credential list shows shared [provider targets](providers.md), model aliases and slots for enabled instances, such as `company-wiki.pat`. Choose instance names other than `local` and `provider`, which are reserved. It identifies which targets accept `credential set` without reading secret values or opening the OS password store. For an environment binding, set the named variable in the indexing process. To store an optional token, configure its keyring binding first.

For scripts, `rust-rag --json plugins list` returns the package `directory`, `available` manifests and configured `plugins`. In `rust-rag --json credential list`, filter `credentials` by `settable` to find valid `target` names. Both commands report package problems in `errors`, so check that array before relying on the inventory.

## Review and approve access

The [terminal interface](tui.md#approve-a-source) shows the destination, exact network permissions and credential bindings. Read to the end of the review and press **y** to approve. Any change to the reviewed scope, manifest or component requires a fresh review.

From the CLI, review each enabled instance in its project directory. When using an automatically discovered project file, first review the active configuration layers and run `rust-rag trust grant`.

```sh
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

Each key beneath `[plugins]` names an independent instance. Use letters, digits, hyphens and underscores. The name `local` is reserved. The default is disabled. Use one package for multiple sites or repositories by repeating the plugin ID under distinct names. In this example, `company-wiki` and `partner-wiki` load the same Confluence component with separate scopes, schedules, credentials and approvals.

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

[plugins.partner-wiki]
plugin = "confluence"
enabled = true
base_url = "https://partner.example.org/wiki"
spaces = ["DOCS"]
interval_seconds = 3600
credentials.pat.keyring = "partner-wiki"

[plugins.project-wiki]
plugin = "github-wiki"
enabled = true
repository = "owner/repository"
interval_seconds = 3600

# Omit this table for a public GitHub.com wiki.
[plugins.project-wiki.credentials.pat]
env = "RUST_RAG_GITHUB_PAT"
```

Approve each instance by name. The two Confluence tokens have the targets `company-wiki.pat` and `partner-wiki.pat`. Use a personal access token with read permission limited to the intended source. Configure either `keyring` or `env` per slot. The former names an OS password store account. The latter names an environment variable the indexing process can read. Keep secret values out of the config, command arguments, plugin package and `settings` table. For a required slot without a binding, the host selects the OS account `rust-rag.<instance>.<slot>`. Omitted optional slots stay anonymous.

The host binds OS credentials to the normalized site URL and account. A GitHub Wiki token is scoped to the specific wiki URL. Use different labels when credentials need to remain separate. Rotate with `credential set` and remove an entry with `credential delete`. The existing `[confluence]` section and `credential set confluence` alias remain supported. An older custom WASM component must be rebuilt against the [source interface](../plugins/wit/world.wit).

## Install an external plugin

Place the reviewed `manifest.toml` and its sibling component in `<paths.plugins>/<plugin-id>/`. The [offline example](../plugins/example) built above works with the following configuration.

```toml
[paths]
roots = []
database = ".rust-rag/example.sqlite3"

[plugins.notes]
plugin = "example"
base_url = "https://example.invalid"
enabled = true

[plugins.notes.settings]
message = "The project codename is Juniper."
```

The example needs an origin for its citation URL. It has no network or credential permissions. After reviewing and approving `notes`, run `rust-rag index` and `rust-rag search Juniper`. No CLI rebuild is necessary.

An explicit `manifest` in an instance table overrides directory lookup for that instance. Use an absolute path or a path relative to the TOML file defining it. The manifest must match the configured plugin ID.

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
* Set a route's `query` to an inline table of permitted query fields. Exact matches are required, with `{space}` for a configured space key, `{offset}` for pagination, `{limit}` for the configured page size and `{revision}` for a document revision. An empty table disallows query parameters. Omitting `query` grants unrestricted query parameters for that route. See the [Confluence manifest template](../plugins/confluence/manifest.toml.in) for examples.
* The host applies bearer or basic authentication to permitted routes. For basic authentication the username is `x-access-token`. Guests cannot request raw credentials, direct sockets, processes, filesystem or environment access.
* `git = true` grants read access to the configured GitHub.com wiki over HTTPS. The [GitHub Wiki manifest template](../plugins/github-wiki/manifest.toml.in) illustrates the optional PAT slot.
