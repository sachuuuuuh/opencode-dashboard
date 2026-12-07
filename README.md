# OpenCode Dashboard

![Release](https://img.shields.io/github/v/release/sachuuuuuh/opencode-dashboard?label=release)
![License](https://img.shields.io/badge/license-MIT-blue.svg)
![Rust](https://img.shields.io/badge/rust-1.93.1-2a2a2a?logo=rust&logoColor=white)
![Platforms](https://img.shields.io/badge/platform-linux%20%7C%20windows%20%7C%20macOS-3f3f46)

**OpenCode Dashboard is a local-first usage observatory for AI-assisted coding.** It turns OpenCode's local history into a clear picture of token use, cost, sessions, models, projects, files, commits, and daily activity. It can also include Codex Router and Cline Desktop data in the same dashboard.

Everything runs on your machine. The HTTP server binds only to `127.0.0.1`, the application has no telemetry, and the web UI loads no scripts or assets from third parties.

> **Status:** early but usable. The current release line is `0.1.x`.

## Project origin and credits

This repository contains a **complete Rust rewrite** of the original Python project [`touchkale/opencode-dashboard`](https://github.com/touchkale/opencode-dashboard), created by [touchkale (Raj Sharma)](https://github.com/touchkale). The original project inspired the OpenCode-first dashboard concept and feature set; this implementation reimplements its data readers, terminal UI, web UI, HTTP server, tests, and release workflow in Rust.

The original project is MIT-licensed and remains available as the upstream reference. This Rust rewrite preserves that attribution and eliminates the Python runtime requirement of the original implementation.

| | Original project | This Rust rewrite |
| --- | --- | --- |
| Language | Python 3.9+ | Rust 1.93.1 |
| Delivery | Single Python file | Native binary |
| Runtime dependencies | Python standard library | No external runtime services |
| Terminal UI | Python/curses | Rust/crossterm |
| Web UI | Embedded in Python | Embedded HTML/CSS/JavaScript asset |
| Build and releases | Python/pytest/Ruff | Cargo/Rustfmt/Clippy and GitHub Actions |

**Original author:** [touchkale (Raj Sharma)](https://github.com/touchkale)  
**Original repository:** [touchkale/opencode-dashboard](https://github.com/touchkale/opencode-dashboard)  
**Original license:** [MIT](https://github.com/touchkale/opencode-dashboard/blob/main/LICENSE)

## Highlights

- **Two interfaces:** a keyboard-friendly terminal UI and a responsive browser dashboard.
- **OpenCode-first:** OpenCode is enabled by default; Codex Router and Cline are optional and can be hidden or enabled independently.
- **Useful breakdowns:** input, output, reasoning, cache, cost, models, providers, projects, agents, files, subsystems, commits, and sessions.
- **Activity analysis:** daily charts, a 52-week heatmap, streaks, personal records, generated insights, and model comparisons.
- **Cross-tool recap:** combine visible harnesses into one daily token view and copy it for recording or sharing.
- **Local exports:** download the current statistics as JSON, a per-day CSV, or a cross-harness recap CSV.
- **Source-safe:** OpenCode, Codex Router, and Cline source data are opened read-only.
- **Deletion-resistant local ledger:** usage metadata is retained in a separate SQLite file so it is not lost when OpenCode deletes old sessions.
- **Native Rust:** no runtime framework, database server, Node.js installation, or Python environment is required.

## Quick start

### Option 1: download a release binary

1. Open the [latest release](https://github.com/sachuuuuuh/opencode-dashboard/releases/latest).
2. Download the asset for your platform:
   - Linux x86-64: `opencode-dashboard-v<version>-linux-x86_64`
   - Windows x86-64: `opencode-dashboard-v<version>-windows-x86_64.exe`
3. Make the Linux binary executable and run it:

```bash
chmod +x opencode-dashboard-v*-linux-x86_64
./opencode-dashboard-v*-linux-x86_64
```

On Windows, run the downloaded `.exe` directly.

On Linux, double-clicking the executable from a graphical file manager opens the dashboard in a terminal automatically. The app looks for `x-terminal-emulator`, `gnome-terminal`, `konsole`, `xterm`, `alacritty`, or `kitty`. Explicit `--web` mode still starts the server without opening a terminal.

The default terminal UI starts a local web server, normally at:

```text
http://127.0.0.1:8765
```

If that port is occupied, the TUI can use a nearby port and displays the URL it actually opened. Press `q` to quit the TUI. In web-only mode, stop the server with `Ctrl+C`.

### Option 2: build from source

You need [Rust](https://www.rust-lang.org/tools/install) and Git. The repository pins Rust `1.93.1` in [`rust-toolchain.toml`](rust-toolchain.toml), so `rustup` installs the correct toolchain automatically.

```bash
git clone https://github.com/sachuuuuuh/opencode-dashboard.git
cd opencode-dashboard
cargo build --release --locked
./target/release/opencode-dashboard
```

On Windows, the executable is:

```powershell
.\target\release\opencode-dashboard.exe
```

For a development build:

```bash
cargo run
```

## What you need

- **OpenCode:** recommended. Run OpenCode at least once so it creates its SQLite database. The dashboard still starts without it and shows a setup message.
- **Codex Router:** optional. Required only for the Codex tab.
- **Cline Desktop:** optional. Required only for the Cline tab.
- **Git:** optional, but recommended if you want commit-level and file/subsystem analytics. The dashboard reads commit metadata from the Git worktrees recorded by OpenCode.
- **A C compiler:** recommended when building from source. The bundled SQLite dependency compiles SQLite locally on platforms without a suitable system SQLite development package.
- **A modern browser:** only needed for the web UI.

## Data sources and default locations

The dashboard auto-detects these locations. Every path can be overridden from the command line.

| Source | Default path | What is read |
| --- | --- | --- |
| OpenCode database (Linux/macOS) | `~/.local/share/opencode/opencode.db` | Sessions, messages, parts, projects, models, agents, and token totals |
| OpenCode database (Windows) | `~/.opencode/opencode.db`, `%APPDATA%\OpenCode\opencode.db`, `%LOCALAPPDATA%\OpenCode\opencode.db`, or `~\.local\share\opencode\opencode.db` | Same OpenCode data; the first existing path is used |
| Codex Router events | `~/.codex/codex-router/usage-events.jsonl` | Per-request model, provider, status, duration, and token usage |
| Codex Router limits | `~/.codex/codex-router/rate-limits.json` | Current provider/model rate-limit metadata |
| Cline Desktop data | `~/.cline/data` | `db/sessions.db` metadata and per-session `*.messages.json` files |
| Usage ledger | Beside the selected OpenCode database, such as `opencode.db.usage-ledger.sqlite` | Retained OpenCode usage metadata and dashboard preferences |

Windows Codex Router and Cline locations are also probed under `%APPDATA%`.

### The separate usage ledger

OpenCode's source database is never modified. However, the dashboard creates a separate writable SQLite file beside it:

```text
opencode.db.usage-ledger.sqlite
```

The ledger:

- snapshots OpenCode session usage and marks sessions deleted after they disappear from the source database;
- preserves token history and other metadata after source sessions are deleted;
- stores TUI preferences such as the selected port, auto-start behavior, and visible harnesses.

The ledger can contain private session titles, project paths, model names, timestamps, and usage totals. Keep it with the same care as the OpenCode database. Remove it to reset the ledger and its stored TUI preferences.

## Command-line usage

```text
opencode-dashboard [DB] [OPTIONS]
```

| Argument or option | Default | Description |
| --- | --- | --- |
| `DB` | Auto-detected OpenCode database | Path to `opencode.db` |
| `--port PORT` | `8765` | Port used by the web server |
| `--tui` | Enabled | Start the terminal UI when stdout is a terminal |
| `--web` | Disabled | Start only the web server |
| `--router-events PATH` | Auto-detected | Path to Codex Router `usage-events.jsonl` |
| `--router-limits PATH` | Auto-detected | Path to Codex Router `rate-limits.json` |
| `--cline-dir PATH` | Auto-detected | Path to the Cline Desktop data directory |
| `--recovered-tokens N` | See below | Add a metadata-only recovered-history token figure; `0` disables it |
| `--idle-timeout SECONDS` | `0` | Shut down the standalone web server after this many seconds without a request |
| `--quiet` | Disabled | Suppress per-request server logs |
| `-h`, `--help` | — | Show command help |
| `-V`, `--version` | — | Show the version |

If `--tui` is selected but stdout is not a terminal, the application warns and starts the web server instead.

### Recovered-history metadata

If the dashboard is using the auto-detected default OpenCode database, it includes a fixed **4,500,000,000-token recovered-history metadata figure** by default. This figure represents usage from deleted sessions; it is shown separately and is excluded from recorded totals and daily charts.

Disable it explicitly:

```bash
opencode-dashboard --recovered-tokens 0
```

You can also provide another non-negative metadata amount with `--recovered-tokens N`. The dashboard never injects this value into a day's recorded usage.

### Environment variables

The application does not use a `.env` file or require configuration through environment variables. It uses a few environment variables when it needs to discover platform paths or adapt the terminal presentation:

| Variable | Purpose |
| --- | --- |
| `HOME` | Home-directory fallback on Unix-like systems |
| `USERPROFILE`, `HOMEDRIVE`, `HOMEPATH` | Home-directory discovery on Windows |
| `APPDATA`, `LOCALAPPDATA` | Windows application-data discovery |
| `ProgramFiles`, `ProgramFiles(x86)` | Chrome discovery on Windows |
| `OCD_ASCII` | Set to force ASCII-only TUI glyphs |
| `TERM=dumb` | Select the ASCII TUI palette |
| `LANG`, `LC_ALL`, `LC_CTYPE` | Help detect whether the terminal supports Unicode glyphs |

## Terminal UI

The TUI is the default interface. It includes OpenCode, Codex, Cline, Recap, and Server views, with OpenCode visible by default.

### Main controls

| Key | Action |
| --- | --- |
| `q` | Quit |
| `r` | Refresh all data and clear caches |
| `o` or `w` | Open the web UI |
| `1`–`9` | Jump to a visible tab |
| `Tab`, `←`, `→` | Cycle tabs |
| `↑` / `↓`, `j` / `k` | Move through lists |
| `PageUp` / `PageDown` | Move quickly through lists |
| `Home` / `End` | Jump to the start or end of a list |
| `Enter` | Open the selected detail, or start/stop the server in the Server tab |
| `/` | Search or filter the current list |
| `t` | Cycle the time range: 14 days, 30 days, 90 days, or all time |
| `i` | Show insights for the current tab |
| `h` | Show or hide harnesses |
| `s` | Jump to the Server tab |
| `?` | Show all keyboard and mouse help |
| `Esc` | Close a modal or clear a filter |

### Server controls

In the Server tab:

| Key | Action |
| --- | --- |
| `Enter`, `c` | Start the server |
| `z` | Stop the server |
| `x` | Restart the server |
| `p` | Type a new port |
| `-` / `+` | Decrease or increase the port |
| `a` | Toggle server auto-start |

The TUI also supports mouse input: click tabs and footer buttons, double-click a row for details, and use the wheel to scroll.

### Fast startup on older machines

The TUI renders its first frame before loading source data. Visible harness data is then loaded on a worker thread, so the terminal stays responsive while SQLite, JSONL, Cline, or Git data is being read. Hidden harnesses are not scanned until they are enabled.

The renderer reuses its screen buffer and writes only changed cells. The web server and TUI share the same in-memory cache, and an occupied HTTP port moves immediately to the next available port instead of delaying startup with repeated bind attempts.

## Web dashboard

The web UI is a single embedded HTML/CSS/JavaScript application. It provides:

- OpenCode, Codex, Cline, and cross-harness Recap views;
- period selectors for all time, 7 days, 30 days, 90 days, and 1 year;
- token charts, filters, sortable tables, heatmaps, insights, and records;
- session detail modals for OpenCode;
- light/dark themes that follow the system preference by default;
- focus mode and independent harness visibility controls;
- deep links for every harness and view;
- JSON, per-day CSV, and recap CSV exports generated locally in the browser.

The initial HTML response includes the current statistics. The page then refreshes visible data from the JSON API every 30 seconds and supports an explicit refresh button.

### Browser shortcuts

| Shortcut | Action |
| --- | --- |
| `Ctrl+K` / `⌘K` | Open the command palette |
| `↑` / `↓` | Move through palette results |
| `Enter` | Open the highlighted result |
| `Esc` | Close the palette, help, or details |
| `Tab` | Jump to the main content |

The command palette can navigate views and sessions, change ranges, toggle the theme, refresh data, open settings, and trigger exports.

## How it works

```mermaid
flowchart LR
    A[OpenCode SQLite] --> C[Source readers]
    B[Codex Router JSONL and JSON] --> C
    D[Cline sessions DB and message JSON] --> C
    E[Local Git worktrees] --> F[Commit and file context]
    C <--> G[Separate usage ledger]
    C --> H[Normalized statistics and cache]
    F --> H
    H --> I[Terminal UI]
    H --> J[Loopback HTTP API]
    J --> K[Embedded web dashboard]
```

### 1. Read the local sources

- **OpenCode:** the SQLite connection uses a read-only URI, `SQLITE_OPEN_READ_ONLY`, and `PRAGMA query_only=ON`. Both legacy OpenCode schemas and the newer `session_v2`/`session_message`/`session_part` layout are supported.
- **Codex Router:** the JSONL reader treats status `0` and HTTP `2xx` as successful. It records `429` and `5xx` errors, request latency, model/provider breakdowns, cache usage, and optional rate-limit metadata.
- **Cline:** session metadata comes from `sessions.db`; token metrics come from assistant messages in `*.messages.json` files.
- **Git:** `git log --numstat` is run only in known local worktrees to connect usage to files, subsystems, and commits. The dashboard does not push, fetch, or modify repositories.

### 2. Normalize and reconcile usage

Each source is converted into a common JSON shape with totals, daily buckets, models, providers, sessions, requests, activity, insights, and records.

For OpenCode, the dashboard starts with session totals and uses `step-finish` parts to attribute usage to individual days. When parts do not cover the session total, it uses assistant-message data and scales it to the remaining amount. Any remaining difference is reported as unattributed instead of being silently assigned.

The current scan limits are:

- 30,000 Codex Router events;
- 30,000 metered Cline assistant messages;
- 500 OpenCode sessions in detail tables;
- 400 recent Codex and Cline table rows.

The UI clearly reports when a source was truncated.

### 3. Cache the result

Expensive scans are cached in memory. The cache key includes the source file metadata, database fingerprint, Git repository heads, and recovered-token setting. Changing the underlying data invalidates the relevant cache automatically; `r` or the browser refresh button clears it explicitly.

### 4. Present the same data in two interfaces

The TUI reads the normalized payloads directly. The web server exposes the same data through a small JSON API and embeds [`assets/page.html`](assets/page.html) into the executable at build time.

## HTTP API

The server listens on `127.0.0.1` only.

| Method | Endpoint | Response |
| --- | --- | --- |
| `GET` | `/` | Dashboard HTML with the initial OpenCode, Codex, and Cline payloads |
| `GET` | `/api/stats` | OpenCode statistics |
| `GET` | `/api/router` | Codex Router statistics |
| `GET` | `/api/cline` | Cline statistics |
| `GET` | `/api/session/{id}` | OpenCode session details and up to 50 recent prompts |
| `POST` | `/api/close?wid={id}` | Notify the server that a browser window closed |

POST requests are rejected when their `Origin` host does not match the request's `Host` header. The API has no authentication because it is intentionally loopback-only and is not designed to be exposed to a network.

## Privacy and safety

- Source databases and usage files are read without modifying them.
- OpenCode's source database is protected by SQLite read-only flags and `query_only`.
- The dashboard only creates the separate usage ledger described above.
- The server binds to `127.0.0.1`; it is not reachable from other machines by default.
- There is no telemetry, analytics, crash reporting, or remote API dependency.
- The web UI is self-contained and does not use a CDN.
- Exports are generated in the browser and saved locally.
- Git commands are read-only `git log` operations in local worktrees.

Do not expose the server to a public interface. It does not include user authentication, authorization, TLS, or multi-user isolation.

## Project structure

| Path | Responsibility |
| --- | --- |
| [`src/main.rs`](src/main.rs) | CLI parsing and application startup |
| [`src/config.rs`](src/config.rs) | Configuration, default paths, and shared caches |
| [`src/opencode.rs`](src/opencode.rs) | OpenCode SQLite reader, usage ledger, and Git context |
| [`src/router.rs`](src/router.rs) | Codex Router JSONL reader and rate-limit data |
| [`src/cline.rs`](src/cline.rs) | Cline Desktop database and message reader |
| [`src/server.rs`](src/server.rs) | Loopback HTTP server and JSON API |
| [`src/tui.rs`](src/tui.rs) | Terminal UI, navigation, charts, and server controls |
| [`src/util.rs`](src/util.rs) | Shared formatting, rounding, cache-rate, and activity helpers |
| [`assets/page.html`](assets/page.html) | Embedded responsive web application |
| [`.github/workflows/release.yml`](.github/workflows/release.yml) | Manual Linux/Windows build and release pipeline |

The test suite is implemented as Rust unit tests inside the source modules.

## Development

```bash
# Run the application
cargo run

# Run the web server only
cargo run -- --web

# Run all tests
cargo test --locked

# Check formatting
cargo fmt --all -- --check

# Run Clippy with warnings denied
cargo clippy --all-targets --all-features -- -D warnings

# Build an optimized binary
cargo build --release --locked
```

The current suite covers read-only database enforcement, legacy and v2 OpenCode schemas, daily-total reconciliation, ledger isolation and deletion retention, recovered-token metadata behavior, Codex Router parsing, Cline parsing, server lifecycle controls, TUI layout/navigation helpers, and shared formatting utilities.

### Releases

The **Build & Release** GitHub Actions workflow is manual:

1. Run it from the Actions tab.
2. Optionally provide a version; otherwise, the patch version is incremented from the latest tag.
3. The workflow runs tests, formatting checks, Clippy, and optimized builds.
4. It publishes Linux and Windows x86-64 binaries as a GitHub release.

No installer or package-manager publication is currently automated.

## Known limitations

- Release binaries are currently published for Linux and Windows x86-64. macOS users can build from source.
- Codex Router's cost display is a local “what-if” estimate and only covers models with rates known to the application; it is not a provider invoice.
- Cline stores transcripts in its own application, so full prompt transcripts are not available in the dashboard.
- Scanner limits keep the dashboard responsive, but very large histories may be partially represented.
- Source schema changes in future OpenCode, Codex Router, or Cline versions may require reader updates.
- `--quiet` suppresses per-request logs in the standalone web launcher; the TUI-hosted server is always quiet.
- The server is intentionally a local, single-user application and has no authentication or remote-access support.

## Contributing

Issues and pull requests are welcome. Please include:

- the operating system and dashboard version;
- the source harness involved (OpenCode, Codex Router, or Cline);
- a minimal reproduction when possible;
- relevant error output, with private paths and prompts removed.

When changing a source reader, preserve the read-only guarantees and add or update the corresponding accuracy tests.

## License and attribution

This project is distributed under the MIT License. See [`LICENSE`](LICENSE) for the full license text. The package license is also declared in [`Cargo.toml`](Cargo.toml).

This Rust implementation is based on the original MIT-licensed project by **touchkale (Raj Sharma)**:

- Original project: [`touchkale/opencode-dashboard`](https://github.com/touchkale/opencode-dashboard)
- Original license and copyright notice: [`LICENSE`](https://github.com/touchkale/opencode-dashboard/blob/main/LICENSE)
- Original copyright notice: `Copyright (c) 2026 touchkale (Raj Sharma)`
