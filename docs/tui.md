# Terminal interface

Run `rust-rag` with no arguments in an interactive terminal at least 70 columns wide and 20 rows tall. To start with session overrides, use the `tui` command.

```sh
rust-rag tui --config ./rag.toml --require-trust
```

The interface needs a terminal on both standard input and standard output. For scripts, continue to use individual commands such as `rust-rag --json status`. The `tui` command rejects `--json`. Press **j** in a result view to inspect its JSON.

## First session

1. If the dashboard reports no `rag.toml`, press **6** for **Configuration**, select **init** and press **Enter**. Leave **user** off for a project file or turn it on for a per-user configuration. Press **Enter** to create the file and **Esc** to return to the menu. To view all settings and defaults, open **config generate** and leave **output** blank.
2. Press **e** at the menu. Check the active file, roots, database, model endpoints and enabled sources. Change a field with **Enter**, then press **Ctrl+S** and review the diff. Press **y** to save. Leave the editor with **Esc**.
3. For an automatically discovered project file, review every layer before choosing **Configuration → trust grant**. If the file changes later, check **trust status** and review it again. A configuration selected explicitly with `--config` or `RUST_RAG_CONFIG` bypasses project trust unless **require-trust** is enabled. Plugin approval is independent.
4. Configure any [source permissions and credentials](#approve-a-source) before indexing. In **Indexing → index**, enable **dry-run** to inspect the plan. To index, reopen the command and submit with **dry-run** off. Choose **resume** to continue an existing checkpoint. A fresh run discards unfinished progress.
5. Open **Questions → search** to retrieve matching passages. **ask** also requires a [chat provider and model](providers.md). Use **Overview → doctor** for diagnostics. Enabling **online** sends test requests to active providers.

## Navigation

| Screen | Keys | Action |
| --- | --- | --- |
| Menu | **1**–**7**, **←**/**→** | Choose a section. |
| Menu | **↑**/**↓**, **Enter** | Choose an action. Commands with no options may run immediately. |
| Menu | **e**, **o**, **r** | Edit configuration, change session options or refresh status. |
| Menu | **q**, **Esc** | Quit. |
| Command form | **Tab**, **↑**/**↓** | Move between fields. Enter values directly, without shell quoting. |
| Command form | **Space**, **←**/**→** | Toggle a flag or cycle choices. Arrow keys can select known plugin names and credential targets. |
| Command form | **Ctrl+U**, **Enter**, **Esc** | Clear a field, submit the form or cancel. |
| Confirmation | **y**, **n** | Accept or decline. **Enter** declines. |
| Running command | **Esc** | Stop the child process. Check **status** before resuming an interrupted job. |
| Result | **↑**/**↓**, **PgUp**/**PgDn**, **Home**/**End** | Scroll or jump to the beginning or end. |
| Result | **j**, **Esc** | Toggle JSON or return to the menu. |

**Session options** apply to commands until you quit. Set the configuration file, database, tokenizer, root overrides, trace output and project trust requirement here. Paste one root per line or press **Ctrl+J** between paths. Clearing a path restores normal discovery, including environment variables. Session overrides leave TOML unchanged. The editor displays the values in the configuration layers.

## Edit configuration

The editor opens the highest-priority active file. **Tab** and **Shift+Tab** switch layers when there are no unsaved changes. A dot marks fields set in the selected file. The details pane shows its value, the effective value and its origin, the default and field help. Higher-priority layers can override your edits. Relative paths resolve from the file defining them.

- Move between sections with **←**/**→** and fields with **↑**/**↓**. Press **Enter** to edit a TOML literal, then **Enter** again to apply it to the draft. Examples include `"claude"`, `4096`, `true` and `['C:\Docs', 'D:\Source']`. **Ctrl+U** clears the current line. **Delete** removes the selected override from this layer.
- Press **p** and enter a provider name, such as `work`. Set **base_url** and a credential reference under `providers.work`. In **chat**, set **provider** to `"work"` and **model** to the model ID. Use the same provider name in any compatible role. The built-in providers are `openai` and `claude`.
- Press **i** to name a source instance. Set its **plugin** and scope. In the source section, press **k** to name a credential slot from the package manifest. Set **env** or **keyring** to a reference. A newly named section stays virtual until you edit a field. **Keep secrets out of TOML.**
- Press **F4** to edit the full TOML, including comments and custom tables. This also works when the file has syntax errors. **Ctrl+Home**/**Ctrl+End** jump to the beginning or end. **F4** or **Esc** returns to the form with the draft intact.

**Ctrl+S** validates the active configuration layers together and opens a diff. Use **↑**/**↓** to scroll, **←**/**→** to see long lines and **Home** to return to the start. Only **y** saves. **Esc** returns to editing. Leaving the form with unsaved edits requires explicit confirmation to discard them.

Saving replaces the selected file atomically after checking the active files for external changes. If a file changed on disk, reopen the editor and reapply the changes. The editor refuses to replace a symlink. Open its target directly if you intend to change it. Saving grants no project trust or plugin approval.

## Approve a source

1. In **Plugins → plugins list**, check the installed package and the configured instance name. Use **plugins inspect** for a read-only review.
2. Choose **plugins approve**, select the instance and press **Enter**. Review the component identity, requested network access, scope and credential bindings. Inspect plugin-specific settings in the editor too.
3. Scroll to the end of the readable review. Press **y** only if you accept the displayed access. **Enter**, **n** or **Esc** declines. If you switched to JSON, press **j** to return to the readable review. Approval checks that the current digest matches the one reviewed. After code, scope or permission changes, review the new request.
4. Open **Credentials → credential list**. For a keyring target, use **credential set**, choose the target and enter the key in the masked field. The interface passes it through a private input pipe. Check the stored entry with **credential check**. For an environment binding, set the variable before starting Rust RAG.
5. Use **plugins revoke** to withdraw access and **credential delete** to remove a stored key. These actions leave indexed documents intact.

See [source plugins](plugins.md) for package installation, multiple instances and permission details, and [watch](watch.md) for running scheduled refreshes outside an interactive session.
