# oc-usage-tray

A small Rust app that shows your **OpenCode usage as a text widget embedded
in the Windows taskbar** (next to the tray area, TrafficMonitor style).

## What you get

- A small widget docked into each taskbar (primary and secondary monitors),
  next to the clock area: a **status dot plus a one-line label** with all
  three subscription percentages and the latest generation speed, like
  `5h 84% · wk 20% · mo 10% · 103 tok/s`. On vertical taskbars, where there
  is no room for the full label, it shows the compact headline percentage
  instead (the tooltip still carries the full details, including token/s).
- The dot is driven by the highest of your OpenCode subscription meters
  (5h / weekly / monthly percent) — green under 70%, amber from 70% to 89%,
  red at 90% or above, or when any limit is active.
- If your account reports no limits (e.g. a custom gateway provider), the
  dot is indigo and the label/menu fall back to **today's usage** (cost,
  tokens, sessions) from the OpenCode session stats API — see
  [*No limits?*](#no-limits) below for the common cause and fix.
- When the OpenCode service isn't running, the dot turns gray and the label
  reads `OpenCode offline`; the menu can start it, or pass `--auto-start`.

Hovering shows a tooltip with the same summary, a single click on the widget
refreshes immediately, a double-click opens the usage page, and the
right-click menu (also available via the context-menu key) shows when the
subscription renews and summarizes the same data — it adds
*Open usage page…* (when OpenCode provides one), *Token/s & usage…*,
*Refresh now*, a *Refresh interval* submenu (5 sec, 10 sec, 30 sec, 1 min,
5, 10, 15, 20, or 30 min), a *Taskbar display* submenu, a *Start with
Windows* toggle, *Start OpenCode service*, and *Quit*. The interval, taskbar
display, and startup choices are saved and restored on the next run.

While an OpenCode session is actively running, the worker automatically
polls at least every 5 seconds so token/s and step totals stay fresh, even
if a slower interval is selected. Short intervals can also be picked
explicitly from *Refresh interval*.

The *Taskbar display* submenu chooses what the label shows:

- **Limits + token/s** — the subscription percentages followed by the latest
  token/s (default)
- **Limits only** — just the 5h / weekly / monthly percentages
- **Token/s only** — just the latest generation speed
- **Today's tokens** — today's cumulative token count
- **Today's cost** — today's cumulative cost
- **Cycle all** — rotates through limits, token/s, tokens, and cost every
  five seconds

*Token/s & usage…* opens a scrollable, resizable report window with:

- **Token speed by model** — weighted average generation speed for each
  model, measured from completed assistant steps. Click a column header to
  sort.
- **Usage by period** — total tokens, cost, sessions, and steps for the
  current day, week (Monday start), month, and year.
- **Tool reliability** — tool calls, successes, failures, unfinished calls,
  and success rate per period.
- **Usage by model** — select Day / Week / Month / Year tabs to see each
  model's tokens, cost, and steps; click headers to sort and click a model
  row to expand its full four-period breakdown plus token speed.
- **Local history** — a 30-day token bar chart and a recent token/s line
  chart built from samples saved locally while the widget runs.

The report follows the Windows light/dark app theme, uses double buffering,
and supports mouse-wheel, keyboard (Page Up/Down, Home/End, arrows), and
`Ctrl+C` copying. **Copy TSV** copies the report to the clipboard and
**Export CSV** writes it to `Downloads\opencode-usage-<timestamp>.csv`.
Window size, position, and scroll position are remembered and restored, and
refreshing no longer resets the scroll position.

The taskbar speed is the most recent completed assistant step: generated
tokens (output + reasoning) divided by streaming time (first token to final
stream chunk).

## Build

Requires the Rust toolchain (MSVC target on Windows).

```powershell
cargo build --release
```

The binary ends up at `target\release\oc-usage-tray.exe`. The release build
uses the `windows` subsystem (no console window); it attaches to the parent
terminal when you run it from one.

## Run

```powershell
cargo run --release                # widget mode
.\target\release\oc-usage-tray.exe --once    # print a one-shot report
```

Options:

| Flag | Meaning |
| --- | --- |
| `--interval <SECS>` | Poll interval, minimum 5 seconds (default: the saved setting, initially 60) |
| `--auto-start` | Start the OpenCode service when it isn't running (at most once per 5 minutes) |
| `--once` | Fetch once, print the usage report, and exit — no widget |
| `-h`, `--help` | Show help |

Environment overrides (for non-default servers such as `opencode serve`):

- `OPENCODE_SERVER` — service base URL (default: the running service's
  registration at `~/.local/state/opencode/service.json`)
- `OPENCODE_PASSWORD` — service password

## No limits?

The widget shows an indigo dot and the label `No limits` when it is connected
but the account reports no usage meters. The 5h / weekly / monthly meters
come from the OpenCode console status API, and that endpoint only accepts the
`opencode` provider key from `~/.local/share/opencode/auth.json`. If you have
only ever logged in with the `opencode-go` gateway key, the console API
rejects it and no other source reports meters either — so the widget falls
back to today's usage (cost, tokens, sessions) in the right-click menu
instead of the percentages.

To fix, log in with the console provider as well:

```powershell
opencode auth login
```

Pick the `opencode` provider and sign in with your OpenCode account. The
meters appear on the next refresh — single-click the widget, or wait for the
poll interval.

To check which providers are configured:

```powershell
(Get-Content "$env:USERPROFILE\.local\share\opencode\auth.json" -Raw |
    ConvertFrom-Json).PSObject.Properties.Name
```

This should list `opencode` (console) and/or `opencode-go` (gateway). Only
the first one provides the subscription meters.

## How it works

1. Reads the account key from `~/.local/share/opencode/auth.json` (`opencode`
   provider) and calls the console status API —
   `GET https://opencode.ai/console/api/go/status` — for the 5h, weekly, and
   monthly meters (microcents → percent, ISO-8601 reset times). The
   `opencode-go` inference key is not accepted by that endpoint; run
   `opencode auth login` (see [*No limits?*](#no-limits)) if the widget
   reports *No limits*.
2. Reads the OpenCode background service registration at
   `~/.local/state/opencode/service.json` (URL + password), refreshing it every
   poll so service restarts with new ports are picked up.
3. Calls the local API with HTTP Basic auth (`opencode:<password>`), the same
   credentials scheme the OpenCode clients use:
   - `GET /api/experimental/usage/limits` — fallback meters and budgets
   - `GET /api/experimental/session/stats?from=<local midnight>` — today's
     cost/tokens/sessions
   - `GET /api/session`, `GET /api/session/{id}/message`, and
     `GET /api/session/active` — assistant step timings and token counts for
     the taskbar token/s, plus whether a session is running (for faster
     active polling); the *Token/s & usage…* report also queries stats for
     the current local day, week, month, and year plus all recent sessions
     for per-model speeds
4. Embeds a small GDI window into every taskbar (`Shell_TrayWnd` and
   `Shell_SecondaryTrayWnd`, placed left of `TrayNotifyWnd` — or above it
   on vertical taskbars), samples the taskbar's background color so it blends
   in, and updates the dot, label, tooltip, and menu on each poll. No image
   assets. If Explorer restarts, the widgets re-attach automatically within
   a second.

## Notes

- The background is filled with the taskbar's sampled color; on Windows 11
  with taskbar transparency enabled it can look slightly flatter than the
  acrylic taskbar behind it.
- Only one instance runs at a time; launching a second copy exits quietly.
- Diagnostics (window/registry/settings failures) are appended to
  `%LOCALAPPDATA%\oc-usage-tray\oc-usage-tray.log`.
- If the taskbar is completely full of icons, the widget may overlap the
  icons to its left.
- `--once` prints to the terminal it was launched from; if launched without a
  terminal it shows the report in a message box.
- *Start with Windows* writes a value under
  `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` pointing at the current
  executable. Disable it from the same menu before moving the exe.

## Settings

The menu's **Refresh interval**, **Taskbar display**, and **Start with
Windows** choices persist in `%APPDATA%\oc-usage-tray\settings.json`. On
Windows the startup flag is kept in the registry (as described above); the
JSON copy is a fallback for other platforms. Pass `--interval` to override
the saved interval for a single run. Local usage history is stored in
`%LOCALAPPDATA%\oc-usage-tray\history.json`, and the report window's
size/position/scroll state in `%APPDATA%\oc-usage-tray\report.json`.

## Dev

```powershell
cargo test
cargo clippy --all-targets -- -D warnings
cargo fmt -- --check
```

CI runs the same three checks on Windows.
