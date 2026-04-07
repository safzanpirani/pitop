# pitop

A fork of [`cctop`](https://github.com/olofj/cctop), adapted for `pi-coding-agent` session usage.

Live terminal monitor for `pi-coding-agent` session usage.

![Rust](https://img.shields.io/badge/rust-stable-orange)
![License](https://img.shields.io/badge/license-MIT-blue)

`pitop` watches Pi session JSONL files in real time and displays per-project
usage rates, costs, and activity trends in an interactive TUI — think `top(1)`
for your Pi coding sessions.

![pitop screenshot showing an 8-hour window with multiple projects](doc/screenshot.png)

## What changed from cctop?

This fork adapts the original cctop monitor to Pi's session format:

- reads sessions from `~/.pi/agent/sessions/` by default
- respects `PI_CODING_AGENT_DIR`
- can scan a custom session directory via `--session-dir`
- parses assistant usage directly from Pi session JSONL entries
- uses Pi's persisted per-message cost instead of an external pricing table
- deduplicates copied history across Pi branched/forked sessions so usage is not
  double-counted

That last point matters because Pi session management can create new session files
that copy historical entries from a parent session. A naive all-files scanner
would count the same assistant usage multiple times; `pitop` avoids that.

## Features

- **Live monitoring** via filesystem notifications — no polling loop
- **Hierarchical tree view**: projects > sessions, expandable with Enter
- **Per-row sparkline** showing each project's activity trend over the window
- **Stacked bar histogram** on the lower half with color-coded token types
  (green = input, blue = output, magenta = cache)
- **Configurable sliding window**: 1m, 5m, 15m, 30m, 1h, 2h, 4h, 8h, 24h
- **Wall-clock-quantized bucketing** so the chart slides smoothly instead of jittering
- **Fast startup**: tail-reads recent session data instead of scanning entire files eagerly
- **Keyboard-driven**: vim-style navigation (`hjkl`), sort cycling, collapse all

## Prerequisites

- **Rust toolchain** (1.85+ for edition 2024) — install via [rustup](https://rustup.rs/)
- **pi-coding-agent** installed and used at least once
- a session directory such as `~/.pi/agent/sessions/`

## Installation

### From source

```sh
git clone <your-fork-url>
cd pitop
cargo install --path .
```

This installs the `pitop` binary to `~/.cargo/bin/`.

### Build without installing

```sh
git clone <your-fork-url>
cd pitop
cargo build --release
# Binary at ./target/release/pitop
```

## Usage

Run `pitop` while Pi is active in another terminal:

```sh
pitop
```

It will immediately show projects with activity from the last 24 hours and keep
updating as new assistant messages are written to session files.

### Command-line options

```text
pitop [OPTIONS]

Options:
  -w, --window <WINDOW>      Initial time window [default: 5m]
  -p, --project <PROJECT>    Filter to projects matching this substring
      --list-projects        List all discovered projects and exit
      --session-dir <DIR>    Scan a specific Pi session directory
      --tick-rate <MS>       UI refresh interval in milliseconds [default: 3000]
  -h, --help                 Print help
  -V, --version              Print version
```

### Examples

```sh
# Monitor using the default ~/.pi/agent/sessions directory
pitop

# Monitor a custom session directory
pitop --session-dir /tmp/pi-sessions

# One-hour view
pitop -w 1h

# Show only projects containing "pitop"
pitop -p pitop

# List discovered projects and exit
pitop --list-projects
```

## Reading the display

The top half shows a table grouped by project:

- **PROJECT** — project cwd from the Pi session header
- **TREND** — sparkline of activity over the current window
- **SESS** — number of active sessions in the window
- **MODEL** — dominant model for that row
- **IN/min** — input tokens per minute
- **OUT/min** — output tokens per minute
- **$/min** — cost per minute from Pi's recorded usage metadata
- **$TOTAL** — total cost for that row across loaded data
- **LAST** — time since the last assistant activity

The lower half shows a histogram of total activity over the window,
color-coded by token type (input/output/cache).

## Keyboard shortcuts

| Key | Action |
|-----|--------|
| `q` / `Esc` | Quit |
| `↑` `↓` / `j` `k` | Navigate rows |
| `Enter` / `Space` | Expand/collapse project or session |
| `←` `→` / `h` `l` | Shrink/grow time window |
| `s` | Cycle sort column |
| `S` | Reverse sort direction |
| `v` | Toggle view (project / model) |
| `t` | Toggle graph highlight (all / selected) |
| `m` | Toggle graph metric ($ / tokens) |
| `d` | Hide selected project |
| `u` | Unhide all hidden projects |
| `c` | Collapse all expanded rows |
| `g` / `G` | Jump to top/bottom |
| `PgUp` / `PgDn` | Scroll by page |
| `Ctrl-L` | Force full redraw |
| `?` | Toggle help |
| `Ctrl-C` | Quit |

## How it works

Pi stores session history as JSONL files. `pitop`:

1. discovers session files under the configured session root
2. tail-reads recent assistant entries on startup
3. watches for file creation/modification events
4. parses assistant message usage from Pi session entries
5. deduplicates copied history across branched/forked sessions
6. keeps a windowed in-memory view for live aggregation and rendering

## Acknowledgments

This project started from [`cctop`](https://github.com/olofj/cctop) by
[@olofj](https://github.com/olofj), which in turn was inspired by
[`ccusage`](https://github.com/ryoppippi/ccusage).

## License

[MIT](LICENSE)
