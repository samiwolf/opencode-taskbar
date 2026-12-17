//! oc-usage-tray — shows OpenCode usage in a small widget embedded in the
//! Windows taskbar (TrafficMonitor style).
//!
//! A background thread polls the local OpenCode service; the widget's status
//! dot, label, and right-click menu update on every snapshot. The window and
//! taskbar plumbing live in `widget.rs`.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod history;
mod oc;
mod settings;

#[cfg(windows)]
mod report_window;
#[cfg(windows)]
mod status;
#[cfg(windows)]
mod widget;

use std::time::Duration;

// ---------------------------------------------------------------------------
// CLI
// ---------------------------------------------------------------------------

struct Config {
    interval: Duration,
    /// Whether `--interval` was given (it then overrides the saved setting).
    interval_set: bool,
    once: bool,
    auto_start: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            interval: Duration::from_secs(60),
            interval_set: false,
            once: false,
            auto_start: false,
        }
    }
}

fn print_help() {
    println!(
        "oc-usage-tray — OpenCode usage in the Windows taskbar\n\n\
         USAGE:\n  \
         oc-usage-tray [OPTIONS]\n\n\
         OPTIONS:\n  \
         --once             Fetch once, print to stdout, and exit (no widget)\n  \
         --interval <SECS>  Poll interval, minimum 5 (default: the saved setting)\n  \
         --auto-start       Start the OpenCode service when it is not running\n  \
         -h, --help         Show this help\n\n\
         The right-click menu also sets the refresh interval (5 sec – 30 min)\n\
         and whether the widget starts with Windows; both are saved across runs.\n\
         While a session is active the worker polls at least every 5 seconds.\n\n\
         ENVIRONMENT:\n  \
         OPENCODE_SERVER    Override the service URL\n  \
         OPENCODE_PASSWORD  Override the service password"
    );
}

fn parse_args() -> Config {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut config = Config::default();
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        let apply_secs = |config: &mut Config, raw: &str| {
            if let Ok(secs) = raw.parse::<u64>() {
                if secs >= 5 {
                    config.interval = Duration::from_secs(secs);
                    config.interval_set = true;
                }
            }
        };
        match arg {
            "--once" => config.once = true,
            "--auto-start" => config.auto_start = true,
            "-h" | "--help" => {
                attach_console();
                print_help();
                flush_console();
                std::process::exit(0);
            }
            "--interval" | "-i" => {
                i += 1;
                if let Some(raw) = args.get(i) {
                    apply_secs(&mut config, raw);
                } else {
                    eprintln!("--interval requires a value");
                }
            }
            other if other.starts_with("--interval=") => {
                apply_secs(&mut config, other.trim_start_matches("--interval="));
            }
            other => {
                eprintln!("unknown argument: {other}");
                print_help();
                std::process::exit(2);
            }
        }
        i += 1;
    }
    config
}

fn main() {
    attach_console(); // best effort: only attaches when launched from a terminal

    let config = parse_args();
    let location_dir = std::env::current_dir()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| ".".into());

    if config.once {
        run_once(&location_dir, config.auto_start);
        return;
    }
    let settings = settings::Settings::load();
    let interval = if config.interval_set {
        config.interval
    } else {
        Duration::from_secs(settings.refresh_seconds)
    };
    #[cfg(windows)]
    {
        if !acquire_single_instance() {
            return;
        }
        widget::run(interval, config.auto_start, location_dir, settings);
    }
    #[cfg(not(windows))]
    {
        let _ = (interval, config.auto_start, &location_dir, settings);
        eprintln!("oc-usage-tray: the taskbar widget is only supported on Windows; try --once");
        std::process::exit(2);
    }
}

// ---------------------------------------------------------------------------
// Logging + single-instance guard
// ---------------------------------------------------------------------------

/// Best-effort diagnostic log: the release build is a GUI-subsystem binary, so
/// `eprintln!` output is invisible unless launched from a terminal.
pub fn log_error(message: &str) {
    eprintln!("oc-usage-tray: {message}");
    let Some(base) = std::env::var_os("LOCALAPPDATA").or_else(|| std::env::var_os("APPDATA"))
    else {
        return;
    };
    let dir = std::path::PathBuf::from(base).join("oc-usage-tray");
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    let path = dir.join("oc-usage-tray.log");
    if std::fs::metadata(&path).is_ok_and(|meta| meta.len() > 1_000_000) {
        let _ = std::fs::remove_file(&path);
    }
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        use std::io::Write as _;
        let timestamp = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
        let _ = writeln!(file, "[{timestamp}] {message}");
    }
}

/// Keep the mutex handle alive for the lifetime of the process; Windows
/// releases it when the process exits.
#[cfg(windows)]
fn acquire_single_instance() -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS};
    use windows_sys::Win32::System::Threading::CreateMutexW;

    let name: Vec<u16> = "Local\\oc-usage-tray"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    unsafe {
        let handle = CreateMutexW(std::ptr::null(), 0, name.as_ptr());
        if handle.is_null() {
            log_error("could not create the single-instance mutex");
            return true;
        }
        if GetLastError() == ERROR_ALREADY_EXISTS {
            CloseHandle(handle);
            return false;
        }
    }
    true
}

// ---------------------------------------------------------------------------
// --once mode
// ---------------------------------------------------------------------------

fn run_once(location_dir: &str, auto_start: bool) {
    let mut last_start: Option<std::time::Instant> = None;
    let snapshot = oc::fetch_snapshot(location_dir, auto_start, &mut last_start);
    print!("{}", snapshot.report());
    flush_console();
    if snapshot.is_offline() {
        if !has_console() {
            show_report_box(&snapshot.report());
        }
        std::process::exit(1);
    }
}

// ---------------------------------------------------------------------------
// Windows console helpers (the release build has no console of its own)
// ---------------------------------------------------------------------------

/// Attach to the parent terminal when launched from one, so `--once` output
/// and `--help` are visible.
#[cfg(windows)]
fn attach_console() {
    unsafe {
        const ATTACH_PARENT_PROCESS: u32 = 0xFFFF_FFFF;
        windows_sys::Win32::System::Console::AttachConsole(ATTACH_PARENT_PROCESS);
    }
}

#[cfg(not(windows))]
fn attach_console() {}

#[cfg(windows)]
fn flush_console() {
    use std::io::Write as _;
    let _ = std::io::stdout().flush();
}

#[cfg(not(windows))]
fn flush_console() {}

/// True when the process owns (or attached to) a console.
#[cfg(windows)]
fn has_console() -> bool {
    unsafe { !windows_sys::Win32::System::Console::GetConsoleWindow().is_null() }
}

#[cfg(not(windows))]
fn has_console() -> bool {
    true
}

/// Show the report in a message box when there is no terminal to print to
/// (e.g. `--once` double-clicked from Explorer).
#[cfg(windows)]
fn show_report_box(report: &str) {
    let wide: Vec<u16> = report.encode_utf16().chain(std::iter::once(0)).collect();
    let caption: Vec<u16> = "oc-usage-tray"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    const MB_OK: u32 = 0x0000_0000;
    const MB_ICONERROR: u32 = 0x0000_0010;
    unsafe {
        windows_sys::Win32::UI::WindowsAndMessaging::MessageBoxW(
            std::ptr::null_mut(),
            wide.as_ptr(),
            caption.as_ptr(),
            MB_OK | MB_ICONERROR,
        );
    }
}

#[cfg(not(windows))]
fn show_report_box(_report: &str) {}
