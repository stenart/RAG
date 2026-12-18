# Confluence Data Center 10

The Confluence source indexes current pages in selected spaces and can also index PDF, DOCX and XLSX attachments. [Install the host and source packages](../../docs/plugins.md#install-source-plugins), then confirm that `rust-rag plugins list` shows `confluence`. Use a [separate instance](../../docs/plugins.md#configure-instances) for each site.

## Configure the source

Use the final site URL with its context path, omitting `/rest/api`. Enter space keys. Keep local roots to search both sources, or set `roots = []` under `[paths]` for remote sources only.

```toml
[plugins.company-wiki]
enabled = true
plugin = "confluence"
base_url = "https://wiki.example.org/confluence"
spaces = ["ENG", "OPS"]
page_size = 50
max_pages = 10000
interval_seconds = 1800
credentials.pat.keyring = "company-wiki"

[plugins.company-wiki.attachments]
enabled = true
extensions = ["pdf", "docx", "xlsx"]
max_bytes = 16777216
max_attachments = 10000

[plugins.company-wiki.retry]
max_retries = 3
initial_delay_seconds = 2
max_delay_seconds = 30
```

Attachments default to disabled. The other attachment and retry values shown are the defaults. For environment-based authentication replace `credentials.pat.keyring` with `credentials.pat.env = "RUST_RAG_CONFLUENCE_PAT"` and supply the variable to the indexing process. Keep the PAT out of TOML, logs and command arguments.

For an automatically discovered project, review the active files and run `rust-rag trust grant` first. For the keyring example, review and approve the instance, then enter the personal access token at the hidden prompt.

```sh
rust-rag plugins inspect company-wiki
rust-rag plugins approve company-wiki
rust-rag credential set company-wiki.pat
rust-rag index
rust-rag status --files
```

Use a token for an account with read access to the intended pages and files. Only an actual refresh contacts the wiki. Repeat `rust-rag index` for incremental synchronization or run [scheduled indexing](../../docs/watch.md). The example polls this source every 30 minutes. Keep the index, checkpoints and exported snapshots private. Querying the offline copy does not check live page permissions. Review where excerpts can be sent by configured model providers and OpenCode.

The existing `[confluence]` configuration maps to an instance named `confluence`. It also needs the installed `confluence/manifest.toml`, even when `component` and `component_sha256` override the component. Use `[confluence.attachments]` and `[confluence.retry]` in that configuration. Approve with `rust-rag plugins approve confluence`. A custom component built for the former Confluence-specific interface must be rebuilt against the [shared source interface](../wit/world.wit).

## How a refresh works

* **Pages.** The guest lists current pages with `GET rest/api/content`, using the space key, pagination and expanded version and space fields. It treats next links as continuation signals only. For new or changed pages, it fetches `rest/api/content/{id}?expand=version,space,body.storage`. The WAC-linked renderer converts storage XHTML, including code blocks, lists, tables and entities, to text without executing macros.
* **Attachments.** When enabled, the guest independently pages through `rest/api/content/search` with a Confluence Query Language filter for attachments in each configured space. It joins them to the permitted parent pages already listed. A new attachment can be found even if the page version stayed the same. Files on blog posts and pages outside the inventory are excluded. The extension filter is case-insensitive.
* **Incremental reads.** Each attachment has its own content ID and version. Unchanged descriptors reuse indexed chunks. A changed attachment gets a metadata check by ID before download. The guest verifies its identity and parent, then requests `download/attachments/{parent-id}/{filename}?version={version}` using an encoded filename. It constructs this path locally, ignoring arbitrary links in API responses. Citations link to the parent attachments view and carry the parent title, filename, version and document location.
* **Extraction.** The host passes raw attachment bytes to the existing document readers. Scanned PDFs require OCR beforehand. Password-protected documents requiring a password are unsupported. Excel formulas require cached results. Oversized files and failed extractions are reported and skipped. A previously skipped revision can be retried with `rust-rag index --rebuild`.
* **Retries.** A version or title change between listing and retrieval triggers a bounded retry for that item. The plugin requires confirmation of the newer descriptor before returning content. A lagging replica cannot lower the expected version. A mismatched attachment byte count also prompts a retry. Unexpected IDs or parent changes abort the refresh. If a listing fails or retries run out, the last published index remains available. A successful refresh prunes missing items.

## Limits and network policy

`page_size` accepts 1–200 entries. `max_pages` and `max_attachments` each accept 1–1,000,000 across all selected spaces. Exceeding an inventory cap aborts the refresh. `attachments.max_bytes` is per file and can be set up to 64 MiB. The ordinary HTTP response limit is 8 MiB. Reduce the page size if listings exceed that limit.

The [manifest template](manifest.toml.in) declares the REST routes and bearer token slot. The [host](../../src/runtime.rs) enforces the approved site URL and context path, applies TLS trust and proxy settings and supplies the token. Redirects fail. The component receives the responses without access to the token, filesystem or raw network sockets. See [building and testing source plugins](../README.md#build-and-test) for the WAC build and integration tests.
