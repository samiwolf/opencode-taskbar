# oc-usage-tray

A small Rust app that shows your **OpenCode usage as a text widget embedded
in the Windows taskbar** (next to the tray area, TrafficMonitor style).

## What you get

- A small widget docked into the taskbar, next to the clock area: a **status
  dot plus a one-line label** with all three subscription percentages, like
  `5h 84% · wk 20% · mo 10%`.
- The dot is driven by your OpenCode subscription meters (5h / weekly /
  monthly percent) — green under 70%, amber to 90%, red above
  or when a limit is active.
- If your account reports no limits (e.g. a custom gateway provider), the
  dot is indigo and the label/menu fall back to **today's usage** (cost,
  tokens, sessions) from the OpenCode session stats API — see
  [*No limits?*](#no-limits) below for the common cause and fix.
- When the OpenCode service isn't running, the dot turns gray and the label
  reads `OpenCode offline`; the menu can start it, or pass `--auto-start`.

A single click on the widget refreshes immediately, a double-click opens the
usage page, and the right-click menu shows when the subscription renews and
summarizes the same data — it adds
*Open usage page…* (when OpenCode provides one), *Refresh now*, a *Refresh
interval* submenu (1, 5, 10, 15, 20, or 30 minutes), a *Start with Windows*
toggle, *Start OpenCode service*, and *Quit*. The interval and startup
choices are saved and restored on the next run.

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
4. Embeds a small GDI window into the taskbar (`Shell_TrayWnd`, placed left
   of `TrayNotifyWnd`), samples the taskbar's background color so it blends
   in, and updates the dot, label, and menu on each poll. No image assets.
   If Explorer restarts, the widget re-attaches automatically within a
   second.

## Notes

- The widget lives on the **primary** taskbar only.
- The background is filled with the taskbar's sampled color; on Windows 11
  with taskbar transparency enabled it can look slightly flatter than the
  acrylic taskbar behind it.
- If the taskbar is completely full of icons, the widget may overlap the
  icons to its left.
- `--once` prints to the terminal it was launched from; if launched without a
  terminal it shows the report in a message box.
- *Start with Windows* writes a value under
  `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` pointing at the current
  executable. Disable it from the same menu before moving the exe.

## Settings

The menu's **Refresh interval** and **Start with Windows** choices persist in
`%APPDATA%\oc-usage-tray\settings.json`. On Windows the startup flag is kept in
the registry (as described above); the JSON copy is a fallback for other
platforms. Pass `--interval` to override the saved interval for a single run.

## Dev

```powershell
cargo test
```
