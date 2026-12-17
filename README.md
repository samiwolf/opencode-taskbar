# oc-usage-tray

OpenCode usage and token speed in the Windows taskbar (TrafficMonitor style).

## Features

- **Taskbar widget** docked next to the tray on every monitor: status dot plus a
  one-line label. Vertical taskbars show a compact value; the tooltip shows full
  details.
- **Taskbar display** submenu selects what the label shows: *Limits + token/s*
  (default), *Limits only*, *Token/s only*, *Today's tokens*, *Today's cost*, or
  *Cycle all* (rotates every 5 seconds).
- **Token/s** is the latest completed assistant step: generated tokens (output +
  reasoning) divided by streaming time (first token to final stream chunk).
- **Fast polling**: menu intervals from 5 sec to 30 min; while a session is active
  the worker polls at least every 5 seconds.
- **Status dot**: green < 70%, amber 70–89%, red ≥ 90% or limited, indigo when no
  limits are reported, gray when OpenCode is offline.
- **Single click** refreshes, **double-click** opens the usage page, right-click
  (or the context-menu key) shows the menu: *Open usage page…*, *Token/s &
  usage…*, *Refresh now*, *Refresh interval*, *Taskbar display*, *Start with
  Windows*, *Start OpenCode service*, *Quit*.
- **Token/s & usage…** report window:
  - Token speed by model (sortable)
  - Usage by period: day, week (Monday start), month, year
  - Tool reliability: calls, succeeded, failed, unfinished, success rate
  - Usage by model with Day/Week/Month/Year tabs, tokens, cost, steps, sortable
    headers and expandable rows (all-period breakdown + speed)
  - Local history charts: 30-day tokens and recent token/s
  - Light/dark theme, mouse-wheel/keyboard scrolling, **Copy TSV** (`Ctrl+C`),
    **Export CSV** (saves to Downloads), remembers size/position/scroll
- **Local history**: daily totals and one token-speed sample per minute, saved in
  `%LOCALAPPDATA%\oc-usage-tray\history.json`.

## Build

Requires the Rust MSVC toolchain on Windows.

```powershell
cargo build --release
```

Binary: `target\release\oc-usage-tray.exe`. The release build uses the Windows
GUI subsystem (no console window) and attaches to a parent terminal when run from
one.

## Run

```powershell
cargo run --release                         # taskbar widget
.\target\release\oc-usage-tray.exe --once   # one-shot report
```

| Flag | Meaning |
| --- | --- |
| `--interval <SECS>` | Poll interval, minimum 5 seconds (overrides saved setting) |
| `--auto-start` | Start the OpenCode service if not running (max once per 5 min) |
| `--once` | Fetch once, print the report, exit |
| `-h`, `--help` | Show help |

Environment: `OPENCODE_SERVER` overrides the service URL, `OPENCODE_PASSWORD`
overrides the service password.

## No limits?

Meters come from the OpenCode console status API, which requires the `opencode`
provider key in `~/.local/share/opencode/auth.json`. If only `opencode-go` is
configured, the widget shows an indigo dot and falls back to today's usage. Fix
by logging in with the console provider:

```powershell
opencode auth login   # choose the "opencode" provider
```

## Settings

- `%APPDATA%\oc-usage-tray\settings.json` — refresh interval, taskbar display, startup fallback
- `%APPDATA%\oc-usage-tray\report.json` — report window size, position, scroll
- `%LOCALAPPDATA%\oc-usage-tray\history.json` — local usage/speed history
- `%LOCALAPPDATA%\oc-usage-tray\oc-usage-tray.log` — diagnostics

*Start with Windows* uses the `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`
registry value; disable it before moving the exe. Only one instance runs at a
time. On Windows 11 with taskbar transparency the sampled widget background can
look slightly flatter than the real taskbar.

## Dev

```powershell
cargo test
cargo clippy --all-targets -- -D warnings
cargo fmt -- --check
```

CI runs the same checks on Windows.
