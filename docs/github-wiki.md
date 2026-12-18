# GitHub Wiki

The `github-wiki` source indexes an initialized GitHub.com project wiki. GitHub stores wiki pages in a separate `.wiki.git` repository. The plugin indexes the current pages, excluding the main repository, issues, pull requests and revision history.

## Setup

Install **Git 2.31 or newer** on the indexing user's `PATH`. [Install the host and source packages](plugins.md#install-source-plugins), then confirm that `rust-rag plugins list` shows `github-wiki`. Add one named instance per repository to your configuration. All instances can use the same installed package.

```toml
[plugins.handbook]
enabled = true
plugin = "github-wiki"
repository = "example/Handbook"
interval_seconds = 1800
# For private access, uncomment one binding.
# credentials.pat.keyring = "handbook-wiki"
# credentials.pat.env = "RUST_RAG_WIKI_PAT"
```

Replace `example/Handbook` with the owner and repository name. Omit the URL, `.wiki.git` suffix and branch name. Keep existing filesystem roots for combined search or set `roots = []` under `[paths]` for remote sources only.

Review the project configuration and grant trust if it was discovered automatically. Then review and approve the plugin for that repository.

```sh
rust-rag plugins inspect handbook
rust-rag plugins approve handbook
```

Public wikis can use anonymous access. For private access, choose a PAT with read access to that wiki. With the keyring binding, run `rust-rag credential set handbook.pat` and enter the token at the prompt. With the environment binding, provide the token to the indexing process through the selected variable. Keep tokens out of TOML, Git URLs and command arguments.

```sh
rust-rag index
rust-rag status --files
rust-rag search "release process"
```

Run `rust-rag watch` for repeated refreshes. The example interval is 30 minutes. Approve access and configure credentials before starting a background job. Use `rust-rag plugins revoke handbook` to revoke plugin permission.

## What refreshes do

* The host uses Git over HTTPS against the approved GitHub.com wiki only. It fetches the default branch's current tip using a shallow, bare repository. It skips checkouts, hooks, submodules, symlinks and credential helpers. The WebAssembly guest can request only listed regular blobs from that snapshot. The host supplies any PAT to Git for that repository through process-local configuration.
* Git uses its TLS backend and verifies certificates. Windows uses Schannel. System proxy mode uses Git's HTTPS proxy environment variables. A fixed `network.proxy` or `"direct"` also applies. Git user and system configuration files are disabled. Update the configured repository after a rename, since redirects are disabled.
* A matching wiki path and Git blob ID allow unchanged pages to reuse their indexed chunks. A successful refresh prunes missing pages. Fetch failure, including a wiki with no initial commit, preserves the last completed index. To initialize a wiki, publish its first page on GitHub.
* The guest accepts Markdown and other text wiki formats including AsciiDoc, reStructuredText and Org. Wiki markup is indexed as UTF-8 text. Citations link to GitHub wiki pages. Binary assets are excluded from indexing. Limits include 10,000 tree entries, 8 MiB of tree output, 256 MiB of pack growth per fetch and the smaller of `files.max_bytes` and 16 MiB per indexed file.

**Keep the database and Git object cache private.** Shallow Git fetches can transfer other files in the wiki, including assets the plugin skips. The host reuses Git objects under `rust-rag/wiki` in the user's platform cache directory, separately for each repository and credential. Old objects can remain there after deletion, token rotation or permission revocation. Stop active refreshes before clearing that directory. Clearing it forces a fresh Git transfer on the next sync. Search and OpenCode use the offline index, so a failed refresh or revoked permission does not erase previously indexed pages. Protect or remove that copy separately.
