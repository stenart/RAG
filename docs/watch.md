# Scheduled indexing

Start `rust-rag watch` in the same directory where you normally run `rust-rag index`. It stays in the foreground. Keep it running in a separate terminal, or start it at login with one of the examples below. Search and OpenCode still use the SQLite index directly. Starting OpenCode never starts a watcher.

## Set up the publisher

1. Review the active configuration layers with `rust-rag --json config-path`. Set the intervals below in the publishing configuration. An automatically discovered project needs `rust-rag trust grant` after edits.
2. For remote indexing, [install the source packages](plugins.md#install-source-plugins) where the watcher can read them. Review `rust-rag plugins list` and approve each instance in a terminal, for example `rust-rag plugins approve company-wiki`. Use `rust-rag credential list` to find its targets and set up credentials as the user running the watcher. An unattended process cannot approve plugins.
3. Run `rust-rag doctor` and `rust-rag index --dry-run` to check the settings and local file selection. The dry run does not contact remote sources.
4. Start `rust-rag watch`. Its first run polls all sources, even if you just ran a manual refresh. Press Ctrl+C to stop. On Unix a service manager can also send SIGTERM. Shutdown waits for any in-flight blocking operation to return or time out.

```toml
[watch]
local_interval_seconds = 60
remote_interval_seconds = 900
max_backoff_seconds = 3600
```

These are the defaults. All values are positive whole seconds. A plugin can override the remote interval by setting `interval_seconds = 1800` in its existing `[plugins.company-wiki]` section. A local scan can still send changed text to embedding and tokenization providers in hybrid or vector mode. Choose intervals and review the eligible files with that in mind.

## How refreshes work

* A new database or an incompatible set of indexing settings requires a combined refresh. Otherwise the watcher scans local files and each enabled plugin on separate schedules. Local scans use the same inclusion rules, incremental checks and deletion handling as manual indexing.
* Each timer runs from completion. Edits between polls are coalesced, and waking a suspended machine triggers at most one overdue pass per source. Shorter local intervals never cause an otherwise current wiki to be polled early.
* The first retry waits at least one source interval. Subsequent failures double that delay up to `max_backoff_seconds`. A longer source interval or server `Retry-After` takes precedence. A failed combined refresh respects the slowest source interval.
* Failed attempts preserve the last committed index. Each scheduled source resumes its own checkpoint on retry. Manual checkpoints are separate. Use `rust-rag index --resume` for an interrupted manual refresh. A plain `rust-rag index` starts a fresh manual pass.
* Only one watcher can run per database. Manual and scheduled updates share a writer lock. Manual commands can run between scheduled updates. The private work directory next to the index holds the scheduler state and checkpoints. Neither is included in exported snapshots.
* The watcher pins the original configuration selection. A revoked project grant or invalid configuration pauses indexing. Review the changes, grant trust again if appropriate and let the watcher reload. Restart if you change the selected configuration path or database destination. A plugin permission failure requires renewed approval before it can synchronize. Ordinary searches of the existing offline copy do not check live source permissions.
* Run `rust-rag status` for the latest per-source status. In JSON, timestamps are UTC Unix seconds. For continuous monitoring use `rust-rag --json watch`. It writes one JSON event per line to stdout. The events include `watch_progress`, `watch_refresh`, `watch_error`, `watch_paused` and `watch_stopped`. `--trace` writes diagnostic records to stderr. Keep any logs outside the indexed roots.

## Start at login

Install the CLI at a stable absolute path. Use the same user account and environment as the interactive setup. Adapt the paths and names in these examples. Each example explicitly preserves project trust checks when specifying a configuration path. If your account uses the OS password store, sign in and unlock it first. Keep tokens out of service files and command arguments.

### Windows Task Scheduler

Under your normal user account, open Task Scheduler and create a task named **Rust RAG project**. Select **Run only when user is logged on**, leave elevated privileges disabled, then configure the task.

| Field | Example |
| --- | --- |
| Trigger | At log on for your account |
| Action | Start a program |
| Program | `C:\Users\Alice\.cargo\bin\rust-rag.exe` |
| Arguments | `--config "D:\Project\rag.toml" --require-trust watch` |
| Start in | `D:\Project` |
| If the task is already running | Do not start a new instance |

Clear **Stop the task if it runs longer than** for continuous operation. Run the task once to check `rust-rag status`. Disable the task to prevent future starts and end the current task to stop it. A forced stop leaves the last committed index intact.

### Linux systemd user unit

Save this as `~/.config/systemd/user/rust-rag-project.service`.

```ini
[Unit]
Description=Rust RAG project index

[Service]
Type=simple
WorkingDirectory=%h/Project
ExecStart=%h/.cargo/bin/rust-rag --config %h/Project/rag.toml --require-trust watch
Restart=on-failure
RestartSec=60

[Install]
WantedBy=default.target
```

```sh
systemctl --user daemon-reload
systemctl --user enable --now rust-rag-project.service
systemctl --user status rust-rag-project.service
```

Stop automatic starts and the running watcher with `systemctl --user disable --now rust-rag-project.service`.

### macOS LaunchAgent

Save this as `~/Library/LaunchAgents/org.example.rust-rag-project.plist`. Replace the home directory with your absolute path. LaunchAgents do not expand shell variables in the argument list.

```xml
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>org.example.rust-rag-project</string>
  <key>WorkingDirectory</key><string>/Users/alice/Project</string>
  <key>ProgramArguments</key>
  <array>
    <string>/Users/alice/.cargo/bin/rust-rag</string>
    <string>--config</string><string>/Users/alice/Project/rag.toml</string>
    <string>--require-trust</string><string>watch</string>
  </array>
  <key>RunAtLoad</key><true/>
</dict>
</plist>
```

```sh
launchctl bootstrap "gui/$(id -u)" "$HOME/Library/LaunchAgents/org.example.rust-rag-project.plist"
launchctl print "gui/$(id -u)/org.example.rust-rag-project"
```

Stop with `launchctl bootout "gui/$(id -u)/org.example.rust-rag-project"`. Move the plist out of LaunchAgents to prevent future login starts.
