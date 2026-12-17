//! Taskbar widget — small windows embedded into every Windows taskbar
//! (TrafficMonitor style) that show OpenCode usage at a glance.
//!
//! Embedding: each widget window is reparented into its taskbar
//! (`Shell_TrayWnd` for the primary taskbar, `Shell_SecondaryTrayWnd` for the
//! others) and placed just left of the tray notification area
//! (`TrayNotifyWnd`) on horizontal taskbars, or just above it on vertical
//! ones. Explorer recreates taskbars on restarts and display changes; a 1 s
//! timer re-finds them and rebuilds/re-attaches widgets whenever needed.
//!
//! Painting: plain GDI. The background is filled with the taskbar's own
//! color, sampled from its padding, then a status dot (green/amber/red/
//! indigo/gray — see `status.rs`) and the usage label are drawn. Vertical
//! taskbars have no room for the full label, so they show a compact
//! percentage and the tooltip carries the full details.
//!
//! Interaction: click refreshes, double-click opens the usage page, right-click
//! (or the context-menu key) shows the menu, and hovering shows a tooltip.
//!
//! Threading: a background worker polls the service and ships each snapshot
//! to a message-only window via `WM_APP_SNAPSHOT` (boxed pointer in `wParam`).
//! UI state lives behind a `RefCell` so a snapshot arriving while a popup menu
//! is open cannot alias an outstanding `&mut UiState`.

use std::cell::RefCell;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    BeginPaint, CreateFontIndirectW, CreateSolidBrush, DeleteObject, DrawTextW, Ellipse, EndPaint,
    FillRect, GetDC, GetPixel, GetStockObject, GetTextExtentPoint32W, InvalidateRect, ReleaseDC,
    ScreenToClient, SelectObject, SetBkMode, SetTextColor, HBRUSH, HFONT,
};
use windows_sys::Win32::Graphics::Gdi::{
    DT_END_ELLIPSIS, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, LOGFONTW, NULL_PEN, PAINTSTRUCT,
    TRANSPARENT,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Controls::{
    TTF_IDISHWND, TTF_SUBCLASS, TTM_ADDTOOLW, TTM_SETMAXTIPWIDTH, TTM_UPDATETIPTEXTW,
    TTS_ALWAYSTIP, TTS_NOPREFIX, TTTOOLINFOW,
};
use windows_sys::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
    DispatchMessageW, FindWindowExW, FindWindowW, GetClientRect, GetCursorPos, GetMessageW,
    GetParent, GetWindowLongPtrW, GetWindowRect, IsWindow, IsWindowVisible, KillTimer, LoadCursorW,
    PostMessageW, PostQuitMessage, RegisterClassW, SendMessageW, SetForegroundWindow,
    SetLayeredWindowAttributes, SetParent, SetTimer, SetWindowLongPtrW, SetWindowPos,
    TrackPopupMenu, TranslateMessage, CS_DBLCLKS, GWLP_USERDATA, GWL_EXSTYLE, GWL_STYLE, IDC_ARROW,
    LWA_ALPHA, MF_CHECKED, MF_ENABLED, MF_GRAYED, MF_POPUP, MF_SEPARATOR, MF_STRING, MSG,
    SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW,
    TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON, WM_APP, WM_CONTEXTMENU, WM_ERASEBKGND,
    WM_LBUTTONDBLCLK, WM_LBUTTONUP, WM_NULL, WM_PAINT, WM_RBUTTONUP, WM_TIMER, WNDCLASSW, WS_CHILD,
    WS_CLIPSIBLINGS, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};

use crate::history::History;
use crate::oc;
use crate::settings::{self, Settings, TaskbarMetric};
use crate::status;

const TIMER_ID: usize = 1;
const WM_APP_SNAPSHOT: u32 = WM_APP + 1;
/// While an OpenCode session is active, poll at least this often so token/s
/// and step progress stay fresh even when the menu interval is slower.
const ACTIVE_POLL_INTERVAL: Duration = Duration::from_secs(5);
/// How often the `Cycle` taskbar mode rotates to the next view.
const CYCLE_PERIOD: Duration = Duration::from_secs(5);

const MSG_CLASS: &str = "oc_usage_msg";
const WIDGET_CLASS: &str = "oc_usage_widget";
const TASKBAR_CLASS: &str = "Shell_TrayWnd";
const SECONDARY_TASKBAR_CLASS: &str = "Shell_SecondaryTrayWnd";
const TRAY_NOTIFY_CLASS: &str = "TrayNotifyWnd";
const TOOLTIP_CLASS: &str = "tooltips_class32";

/// Message-only windows are created with this pseudo-parent.
const HWND_MESSAGE: HWND = -3isize as HWND;

// CONTEXT MENU COMMAND IDS ---------------------------------------------------

const ID_OPEN: usize = 1;
const ID_REFRESH: usize = 2;
const ID_START: usize = 3;
const ID_QUIT: usize = 4;
const ID_START_WITH_WINDOWS: usize = 5;
const ID_STATS: usize = 6;
/// Interval commands are `ID_INTERVAL_BASE + index` into `REFRESH_SECONDS`.
const ID_INTERVAL_BASE: usize = 100;
/// Taskbar metric commands are `ID_METRIC_BASE + index` into `TaskbarMetric::ALL`.
const ID_METRIC_BASE: usize = 200;

// FONT -----------------------------------------------------------------------

const DEFAULT_CHARSET: u8 = 1;
const CLEARTYPE_QUALITY: u8 = 5;
const FONT_FACE: &str = "Segoe UI";

/// Keep the taskbar's own 1 px edge (its top highlight/border) uncovered.
/// Painting over it makes the widget look like it spills past the taskbar
/// onto the desktop above.
const EDGE_INSET: i32 = 1;

// WORKER ---------------------------------------------------------------------

pub enum WorkerCmd {
    Refresh,
    StartService,
    /// Change the poll interval without refetching immediately.
    SetInterval(Duration),
}

fn worker_loop(
    hwnd: usize,
    rx: mpsc::Receiver<WorkerCmd>,
    mut interval: Duration,
    auto_start: bool,
    location_dir: String,
) {
    let hwnd = hwnd as HWND;
    let mut last_start: Option<Instant> = None;
    let mut history = History::load();
    let mut last_history_save: Option<Instant> = None;
    'worker: loop {
        let snapshot = oc::fetch_snapshot(&location_dir, auto_start, &mut last_start);
        let active = snapshot.active;
        history.record_snapshot(&snapshot);
        if last_history_save.is_none_or(|t| t.elapsed() >= Duration::from_secs(30)) {
            history.save();
            last_history_save = Some(Instant::now());
        }

        let boxed = Box::into_raw(Box::new(snapshot));
        let posted = unsafe { PostMessageW(hwnd, WM_APP_SNAPSHOT, boxed as usize, 0) };
        if posted == 0 {
            drop(unsafe { Box::from_raw(boxed) });
            break; // UI is gone
        }
        let poll_after = if active {
            interval.min(ACTIVE_POLL_INTERVAL)
        } else {
            interval
        };
        let mut deadline = Instant::now() + poll_after;
        loop {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            match rx.recv_timeout(deadline - now) {
                Ok(WorkerCmd::Refresh) => {
                    let start = drain_pending(&rx, &mut interval);
                    if start {
                        oc::spawn_start_service();
                        oc::wait_for_registration(Duration::from_secs(20));
                    }
                    break;
                }
                Ok(WorkerCmd::SetInterval(new_interval)) => {
                    interval = new_interval;
                    let new_poll = if active {
                        interval.min(ACTIVE_POLL_INTERVAL)
                    } else {
                        interval
                    };
                    deadline = now + new_poll;
                }
                Ok(WorkerCmd::StartService) => {
                    drain_pending(&rx, &mut interval);
                    oc::spawn_start_service();
                    oc::wait_for_registration(Duration::from_secs(20));
                    break;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => break,
                Err(mpsc::RecvTimeoutError::Disconnected) => break 'worker,
            }
        }
    }
    history.save();
}

/// Drain already-queued commands so repeated clicks coalesce into one fetch.
/// Returns whether a StartService request was among them.
fn drain_pending(rx: &mpsc::Receiver<WorkerCmd>, interval: &mut Duration) -> bool {
    let mut start = false;
    while let Ok(command) = rx.try_recv() {
        match command {
            WorkerCmd::Refresh => {}
            WorkerCmd::SetInterval(new_interval) => *interval = new_interval,
            WorkerCmd::StartService => start = true,
        }
    }
    start
}

// STATE -----------------------------------------------------------------------

/// Pixel metrics derived from the taskbar's cross-axis thickness, shared by
/// layout and paint.
#[derive(Clone, Copy)]
struct Metrics {
    pad: i32,
    gap: i32,
    dot_r: i32,
}

impl Metrics {
    fn for_height(height: i32) -> Self {
        let dot_r = ((height as f64) * 0.07).round().max(2.0) as i32;
        Metrics {
            pad: ((height as f64) * 0.16).round() as i32,
            gap: dot_r + ((height as f64) * 0.09).round() as i32,
            dot_r,
        }
    }

    fn font_px(height: i32) -> i32 {
        ((height as f64) * 0.30).round().max(8.0) as i32
    }
}

struct Widget {
    hwnd: HWND,
    tooltip: HWND,
    taskbar: HWND,
    font: HFONT,
    /// Taskbar thickness the font was sized for.
    font_height: i32,
    metrics: Metrics,
    bg_brush: HBRUSH,
    bg_color: Option<COLORREF>,
    text_color: COLORREF,
    dot_brush: HBRUSH,
    dot_color: Option<COLORREF>,
    /// Last rectangle handed to SetWindowPos, to skip redundant work.
    placed: Option<[i32; 4]>,
    vertical: bool,
    tooltip_text: Vec<u16>,
}

/// All UI-thread state, shared by the message-only window and every widget
/// window through `GWLP_USERDATA` (same raw pointer in all of them).
struct AppState {
    tx: mpsc::Sender<WorkerCmd>,
    /// Short label shown in horizontal taskbars, e.g. `5h 84% · wk 20% · mo 10%`.
    label: String,
    /// Compact label for vertical taskbars (e.g. `84`).
    short_label: String,
    spec: status::Spec,
    /// Info lines for the context menu/tooltip: renewal date, then usage.
    info: (String, String, String, String),
    tooltip: String,
    usage_url: Option<String>,

    msg_wnd: HWND,
    /// Pointer to the owning `RefCell<AppState>` (kept for creating widgets).
    self_ptr: usize,
    widgets: Vec<Widget>,
    /// Directory used for the local API's location parameter.
    location_dir: String,
    /// Poll interval currently selected in the menu (seconds).
    refresh_seconds: u64,
    /// What the taskbar label displays.
    taskbar_metric: TaskbarMetric,
    /// Latest snapshot, kept so metric changes and cycling can relabel
    /// without waiting for the next poll.
    last_snapshot: Option<oc::Snapshot>,
    cycle_index: usize,
    cycle_last: Instant,
    /// Whether the app is registered to start with Windows.
    start_with_windows: bool,
}

fn spec_for(snapshot: &oc::Snapshot) -> status::Spec {
    if snapshot.is_offline() {
        status::Spec {
            kind: status::Kind::Offline,
            pct: 0.0,
            limited: false,
        }
    } else if let Some(pct) = snapshot.headline_pct() {
        status::Spec {
            kind: status::Kind::Meter,
            pct,
            limited: snapshot.limited(),
        }
    } else {
        status::Spec {
            kind: status::Kind::NoLimits,
            pct: 0.0,
            limited: false,
        }
    }
}

/// The subscription percentages part of the label.
fn limits_label(snapshot: &oc::Snapshot) -> String {
    let mut parts = Vec::new();
    for (kind, meter) in snapshot.meters() {
        let name = match kind {
            "rolling" => "5h",
            "weekly" => "wk",
            "monthly" => "mo",
            other => other,
        };
        parts.push(format!("{name} {}%", oc::fmt_pct(meter.percent)));
    }
    if parts.is_empty() {
        "No limits".to_string()
    } else {
        parts.join(" · ")
    }
}

/// One-line label for the widget according to the selected taskbar metric.
fn widget_label(snapshot: &oc::Snapshot, metric: TaskbarMetric) -> String {
    if snapshot.is_offline() {
        return "OpenCode offline".to_string();
    }
    match metric {
        TaskbarMetric::LimitsAndSpeed => {
            let mut parts = vec![limits_label(snapshot)];
            if let Some(speed) = snapshot.speed {
                parts.push(oc::fmt_speed(speed));
            }
            parts.join(" · ")
        }
        TaskbarMetric::Limits => limits_label(snapshot),
        TaskbarMetric::Speed => match snapshot.speed {
            Some(speed) => oc::fmt_speed(speed),
            None => "— tok/s".to_string(),
        },
        TaskbarMetric::Tokens => match &snapshot.today {
            Some(stats) => format!("Today {} tokens", oc::fmt_tokens(stats.total_tokens())),
            None => "Today — tokens".to_string(),
        },
        TaskbarMetric::Cost => match &snapshot.today {
            Some(stats) => format!("Today {}", oc::fmt_money(stats.cost)),
            None => "Today —".to_string(),
        },
        TaskbarMetric::Cycle => limits_label(snapshot),
    }
}

/// Compact label for vertical taskbars, where only a few pixels of text fit.
fn short_label(snapshot: &oc::Snapshot, metric: TaskbarMetric) -> String {
    if snapshot.is_offline() {
        return "off".to_string();
    }
    match metric {
        TaskbarMetric::LimitsAndSpeed | TaskbarMetric::Limits | TaskbarMetric::Cycle => {
            match snapshot.headline_pct() {
                Some(pct) => oc::fmt_pct(pct),
                None => "–".to_string(),
            }
        }
        TaskbarMetric::Speed => match snapshot.speed {
            Some(speed) => format!("{speed:.0}"),
            None => "–".to_string(),
        },
        TaskbarMetric::Tokens => match &snapshot.today {
            Some(stats) => oc::fmt_tokens(stats.total_tokens()),
            None => "–".to_string(),
        },
        TaskbarMetric::Cost => match &snapshot.today {
            Some(stats) => oc::fmt_money(stats.cost),
            None => "–".to_string(),
        },
    }
}

fn tooltip_text(info: &(String, String, String, String)) -> String {
    let mut lines: Vec<&str> = [&info.0, &info.1, &info.2, &info.3]
        .into_iter()
        .map(String::as_str)
        .filter(|line| !line.is_empty() && *line != "—")
        .collect();
    lines.push("Click: refresh · Double-click: usage page · Right-click: menu");
    lines.join("\n")
}

/// Recompute the displayed label from the latest snapshot and the selected
/// metric (resolving `Cycle` to its current step).
fn update_taskbar_labels(state: &mut AppState) {
    let Some(snapshot) = state.last_snapshot.as_ref() else {
        return;
    };
    let metric = match state.taskbar_metric {
        TaskbarMetric::Cycle => {
            TaskbarMetric::CYCLE[state.cycle_index % TaskbarMetric::CYCLE.len()]
        }
        other => other,
    };
    let label = widget_label(snapshot, metric);
    let short = short_label(snapshot, metric);
    state.label = label;
    state.short_label = short;
}

unsafe fn apply_snapshot(state: &mut AppState, snapshot: &oc::Snapshot) {
    state.usage_url = snapshot.usage_url.clone();
    state.spec = spec_for(snapshot);
    state.last_snapshot = Some(snapshot.clone());
    state.info = snapshot.menu_texts();
    state.tooltip = tooltip_text(&state.info);
    update_taskbar_labels(state);
    update_dot_brushes(state);
    update_tooltips(state);
}

// ENTRY POINT -----------------------------------------------------------------

pub fn run(interval: Duration, auto_start: bool, location_dir: String, settings: Settings) {
    unsafe {
        // Per-monitor DPI awareness keeps coordinates and pixels physical,
        // which the taskbar sampling and layout math rely on.
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }

    let (tx, rx) = mpsc::channel::<WorkerCmd>();
    let cell = Box::into_raw(Box::new(RefCell::new(AppState {
        tx,
        label: "OpenCode…".to_string(),
        short_label: "…".to_string(),
        spec: status::Spec {
            kind: status::Kind::Offline,
            pct: 0.0,
            limited: false,
        },
        info: (
            "Connecting…".to_string(),
            "—".to_string(),
            "—".to_string(),
            "—".to_string(),
        ),
        tooltip: "Connecting…".to_string(),
        usage_url: None,
        msg_wnd: std::ptr::null_mut(),
        self_ptr: 0,
        widgets: Vec::new(),
        location_dir: location_dir.clone(),
        refresh_seconds: settings.refresh_seconds,
        taskbar_metric: settings.taskbar_metric,
        last_snapshot: None,
        cycle_index: 0,
        cycle_last: Instant::now(),
        start_with_windows: settings.start_with_windows,
    })));

    unsafe {
        let app_ptr = cell as usize;
        cell.as_ref().unwrap().borrow_mut().self_ptr = app_ptr;
        register_classes();

        let msg_class_name = wide(MSG_CLASS);
        let msg_wnd = CreateWindowExW(
            0,
            msg_class_name.as_ptr(),
            std::ptr::null(),
            0,
            0,
            0,
            0,
            0,
            HWND_MESSAGE,
            std::ptr::null_mut(),
            GetModuleHandleW(std::ptr::null()),
            std::ptr::null(),
        );
        if msg_wnd.is_null() {
            crate::log_error("failed to create the message window");
            std::process::exit(1);
        }
        set_state_ptr(msg_wnd, cell as isize);
        cell.as_ref().unwrap().borrow_mut().msg_wnd = msg_wnd;

        let worker_hwnd = msg_wnd as usize;
        std::thread::spawn(move || {
            worker_loop(worker_hwnd, rx, interval, auto_start, location_dir)
        });

        SetTimer(msg_wnd, TIMER_ID, 1000, None);
        tick(&mut cell.as_ref().unwrap().borrow_mut()); // show widgets immediately

        let mut msg: MSG = std::mem::zeroed();
        loop {
            let result = GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0);
            if result > 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            } else {
                if result < 0 {
                    crate::log_error("GetMessageW failed");
                }
                break;
            }
        }

        KillTimer(msg_wnd, TIMER_ID);
        crate::report_window::shutdown();
        {
            let mut state = cell.as_ref().unwrap().borrow_mut();
            cleanup_all_widgets(&mut state);
        }
        DestroyWindow(msg_wnd);
        drop(Box::from_raw(cell));
    }
}

unsafe fn register_classes() {
    let hinstance = GetModuleHandleW(std::ptr::null());

    let msg_name = wide(MSG_CLASS);
    let mut msg_class: WNDCLASSW = std::mem::zeroed();
    msg_class.lpfnWndProc = Some(msg_wndproc);
    msg_class.hInstance = hinstance;
    msg_class.lpszClassName = msg_name.as_ptr();
    if RegisterClassW(&msg_class) == 0 {
        crate::log_error("failed to register the message window class");
    }

    let widget_name = wide(WIDGET_CLASS);
    let mut widget_class: WNDCLASSW = std::mem::zeroed();
    widget_class.style = CS_DBLCLKS;
    widget_class.lpfnWndProc = Some(widget_wndproc);
    widget_class.hInstance = hinstance;
    widget_class.hCursor = LoadCursorW(std::ptr::null_mut(), IDC_ARROW);
    widget_class.lpszClassName = widget_name.as_ptr();
    if RegisterClassW(&widget_class) == 0 {
        crate::log_error("failed to register the widget window class");
    }

    crate::report_window::register_class();
}

// WINDOW PROCEDURES -----------------------------------------------------------

unsafe extern "system" fn msg_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_APP_SNAPSHOT => {
            let snapshot: Box<oc::Snapshot> = Box::from_raw(wparam as *mut oc::Snapshot);
            if let Some(cell) = app_cell_from(hwnd) {
                let applied = match cell.try_borrow_mut() {
                    Ok(mut state) => {
                        apply_snapshot(&mut state, &snapshot);
                        tick(&mut state);
                        // Repaint even when the label's pixel width is unchanged.
                        invalidate_all(&state);
                        true
                    }
                    Err(_) => {
                        crate::log_error("snapshot arrived while UI state was borrowed");
                        false
                    }
                };
                if applied {
                    // UpdateWindow must run after the RefCell borrow is released:
                    // the synchronous WM_PAINT handler borrows the state again.
                    flush_widget_paints(cell);
                }
            }
            0
        }
        WM_TIMER if wparam == TIMER_ID => {
            if let Some(cell) = app_cell_from(hwnd) {
                let changed = match cell.try_borrow_mut() {
                    Ok(mut state) => tick(&mut state),
                    Err(_) => {
                        crate::log_error("timer fired while UI state was borrowed");
                        false
                    }
                };
                if changed {
                    repaint_all(cell);
                }
            }
            0
        }
        crate::report_window::WM_APP_REPORT => {
            let payload: Box<crate::report_window::ReportPayload> =
                Box::from_raw(wparam as *mut crate::report_window::ReportPayload);
            crate::report_window::deliver(*payload);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe extern "system" fn widget_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_PAINT => {
            if let Some(cell) = app_cell_from(hwnd) {
                if let Ok(state) = cell.try_borrow() {
                    paint(&state, hwnd);
                    return 0;
                }
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_ERASEBKGND => 1, // WM_PAINT fills the whole client area
        WM_LBUTTONUP => {
            if let Some(cell) = app_cell_from(hwnd) {
                if let Ok(state) = cell.try_borrow() {
                    let _ = state.tx.send(WorkerCmd::Refresh);
                }
            }
            0
        }
        WM_LBUTTONDBLCLK => {
            let url = app_cell_from(hwnd)
                .and_then(|cell| cell.try_borrow().ok())
                .and_then(|state| state.usage_url.clone());
            if let Some(url) = url {
                open_url(&url);
            }
            0
        }
        WM_RBUTTONUP | WM_CONTEXTMENU => {
            show_menu(hwnd);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe fn app_cell_from(hwnd: HWND) -> Option<&'static RefCell<AppState>> {
    let ptr = get_state_ptr(hwnd) as *const RefCell<AppState>;
    if ptr.is_null() {
        None
    } else {
        Some(&*ptr)
    }
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
unsafe fn get_state_ptr(hwnd: HWND) -> isize {
    GetWindowLongPtrW(hwnd, GWLP_USERDATA)
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
unsafe fn set_state_ptr(hwnd: HWND, value: isize) {
    SetWindowLongPtrW(hwnd, GWLP_USERDATA, value);
}

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
unsafe fn get_state_ptr(hwnd: HWND) -> isize {
    windows_sys::Win32::UI::WindowsAndMessaging::GetWindowLongW(hwnd, GWLP_USERDATA) as isize
}

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
unsafe fn set_state_ptr(hwnd: HWND, value: isize) {
    windows_sys::Win32::UI::WindowsAndMessaging::SetWindowLongW(hwnd, GWLP_USERDATA, value as i32);
}

// TICK / LAYOUT ---------------------------------------------------------------

/// All visible taskbar windows: the primary `Shell_TrayWnd` plus every
/// secondary monitor's `Shell_SecondaryTrayWnd`.
unsafe fn taskbar_windows() -> Vec<HWND> {
    let mut found = Vec::new();
    let primary = FindWindowW(wide(TASKBAR_CLASS).as_ptr(), std::ptr::null());
    if !primary.is_null() && taskbar_usable(primary) {
        found.push(primary);
    }
    let secondary = wide(SECONDARY_TASKBAR_CLASS);
    let mut after: HWND = std::ptr::null_mut();
    loop {
        let hwnd = FindWindowExW(
            std::ptr::null_mut(),
            after,
            secondary.as_ptr(),
            std::ptr::null(),
        );
        if hwnd.is_null() {
            break;
        }
        after = hwnd;
        if IsWindowVisible(hwnd) != 0 && taskbar_usable(hwnd) {
            found.push(hwnd);
        }
    }
    found
}

unsafe fn taskbar_usable(taskbar: HWND) -> bool {
    let mut rc: RECT = std::mem::zeroed();
    GetWindowRect(taskbar, &mut rc) != 0 && rc.right > rc.left && rc.bottom > rc.top
}

/// Reconnect widgets to their (possibly recreated) taskbars, refresh the
/// background color, lay them out, and drop widgets for vanished taskbars.
/// Cheap enough to run every second.
unsafe fn tick(state: &mut AppState) -> bool {
    let mut changed = false;
    if state.taskbar_metric == TaskbarMetric::Cycle
        && state.last_snapshot.is_some()
        && state.cycle_last.elapsed() >= CYCLE_PERIOD
    {
        state.cycle_index = (state.cycle_index + 1) % TaskbarMetric::CYCLE.len();
        state.cycle_last = Instant::now();
        update_taskbar_labels(state);
        changed = true;
    }

    let taskbars = taskbar_windows();

    let mut index = 0;
    while index < state.widgets.len() {
        let widget = &state.widgets[index];
        let keep = IsWindow(widget.taskbar) != 0
            && taskbars.contains(&widget.taskbar)
            && IsWindow(widget.hwnd) != 0;
        if keep {
            index += 1;
        } else {
            let mut gone = state.widgets.remove(index);
            destroy_widget_resources(&mut gone);
        }
    }

    let full_label = state.label.clone();
    let tooltip = state.tooltip.clone();
    let dot_color = colorref(state.spec.color());
    let app_ptr = state.self_ptr;

    for taskbar in taskbars {
        if !state.widgets.iter().any(|widget| widget.taskbar == taskbar) {
            match create_widget(app_ptr, dot_color, &tooltip) {
                Some(mut widget) => {
                    widget.taskbar = taskbar;
                    state.widgets.push(widget);
                    changed = true;
                }
                None => continue,
            }
        }
        let Some(index) = state
            .widgets
            .iter()
            .position(|widget| widget.taskbar == taskbar)
        else {
            continue;
        };
        let widget = &mut state.widgets[index];
        if widget.taskbar != taskbar || GetParent(widget.hwnd) != taskbar {
            widget.placed = None;
            SetParent(widget.hwnd, taskbar);
        }
        widget.taskbar = taskbar;
        resample_background(widget);
        if layout(widget, &full_label) {
            changed = true;
        }
        // The taskbar's XAML content re-asserts its z-order and would clip us
        // out of existence; reclaim the top slot every tick.
        SetWindowPos(
            widget.hwnd,
            std::ptr::null_mut(), // HWND_TOP
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        );
    }
    changed
}

unsafe fn create_widget(app_ptr: usize, dot_color: COLORREF, tooltip_text: &str) -> Option<Widget> {
    let class_name = wide(WIDGET_CLASS);
    // Follow TrafficMonitor's proven sequence: create the window top-level,
    // make it layered (DWM composites layered children above the taskbar's
    // XAML content), and only then reparent it into the taskbar. Creating a
    // layered window directly as a child of the cross-process taskbar fails.
    let hwnd = CreateWindowExW(
        WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
        class_name.as_ptr(),
        std::ptr::null(),
        WS_POPUP | WS_CLIPSIBLINGS,
        0,
        0,
        10,
        10,
        std::ptr::null_mut(),
        std::ptr::null_mut(),
        GetModuleHandleW(std::ptr::null()),
        std::ptr::null(),
    );
    if hwnd.is_null() {
        crate::log_error("failed to create a widget window");
        return None;
    }
    set_state_ptr(hwnd, app_ptr as isize);
    set_layered(hwnd);

    let mut tooltip_text = wide(tooltip_text);
    let tooltip = create_tooltip(hwnd, &mut tooltip_text);
    Some(Widget {
        hwnd,
        tooltip,
        taskbar: std::ptr::null_mut(),
        font: std::ptr::null_mut(),
        font_height: 0,
        metrics: Metrics::for_height(40),
        bg_brush: std::ptr::null_mut(),
        bg_color: None,
        text_color: colorref((243.0, 243.0, 243.0)),
        dot_brush: CreateSolidBrush(dot_color),
        dot_color: Some(dot_color),
        placed: None,
        vertical: false,
        tooltip_text,
    })
}

unsafe fn create_tooltip(owner: HWND, text: &mut [u16]) -> HWND {
    let class_name = wide(TOOLTIP_CLASS);
    let tooltip = CreateWindowExW(
        WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
        class_name.as_ptr(),
        std::ptr::null(),
        WS_POPUP | TTS_ALWAYSTIP | TTS_NOPREFIX,
        0,
        0,
        0,
        0,
        owner,
        std::ptr::null_mut(),
        GetModuleHandleW(std::ptr::null()),
        std::ptr::null(),
    );
    if tooltip.is_null() {
        crate::log_error("failed to create the tooltip window");
        return tooltip;
    }
    SendMessageW(tooltip, TTM_SETMAXTIPWIDTH, 0, 360);
    add_tool_info(tooltip, owner, text);
    tooltip
}

unsafe fn add_tool_info(tooltip: HWND, hwnd: HWND, text: &mut [u16]) {
    let mut info: TTTOOLINFOW = std::mem::zeroed();
    info.cbSize = std::mem::size_of::<TTTOOLINFOW>() as u32;
    info.uFlags = TTF_IDISHWND | TTF_SUBCLASS;
    info.hwnd = hwnd;
    info.uId = hwnd as usize;
    info.lpszText = text.as_mut_ptr();
    info.hinst = GetModuleHandleW(std::ptr::null());
    SendMessageW(tooltip, TTM_ADDTOOLW, 0, &mut info as *mut _ as isize);
}

unsafe fn update_tooltip(tooltip: HWND, hwnd: HWND, text: &mut [u16]) {
    if tooltip.is_null() {
        return;
    }
    let mut info: TTTOOLINFOW = std::mem::zeroed();
    info.cbSize = std::mem::size_of::<TTTOOLINFOW>() as u32;
    info.uFlags = TTF_IDISHWND;
    info.hwnd = hwnd;
    info.uId = hwnd as usize;
    info.lpszText = text.as_mut_ptr();
    info.hinst = GetModuleHandleW(std::ptr::null());
    SendMessageW(tooltip, TTM_UPDATETIPTEXTW, 0, &mut info as *mut _ as isize);
}

unsafe fn update_tooltips(state: &mut AppState) {
    let text = wide(&state.tooltip);
    for widget in &mut state.widgets {
        widget.tooltip_text = text.clone();
        update_tooltip(widget.tooltip, widget.hwnd, &mut widget.tooltip_text);
    }
}

unsafe fn update_dot_brushes(state: &mut AppState) {
    let color = colorref(state.spec.color());
    for widget in &mut state.widgets {
        if widget.dot_color == Some(color) {
            continue;
        }
        if !widget.dot_brush.is_null() {
            DeleteObject(widget.dot_brush);
        }
        widget.dot_brush = CreateSolidBrush(color);
        widget.dot_color = Some(color);
        invalidate_hwnd(widget.hwnd);
    }
}

/// Make the window layered (fully opaque). Must happen while the window is
/// still top-level; see `create_widget`.
///
/// Order matters: `SetLayeredWindowAttributes` fails on a window that does
/// not have `WS_EX_LAYERED` yet, and a layered window without attributes
/// never composites — it stays blank and gets no meaningful paint region.
unsafe fn set_layered(hwnd: HWND) {
    let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
    SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ex | WS_EX_LAYERED as isize);
    SetLayeredWindowAttributes(hwnd, 0, 255, LWA_ALPHA);
    SetWindowLongPtrW(hwnd, GWL_STYLE, (WS_CHILD | WS_CLIPSIBLINGS) as isize);
    SetWindowPos(
        hwnd,
        std::ptr::null_mut(),
        0,
        0,
        0,
        0,
        SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_FRAMECHANGED | SWP_NOACTIVATE,
    );
}

unsafe fn resample_background(widget: &mut Widget) {
    let Some(color) = sample_taskbar_color(widget.taskbar) else {
        return;
    };
    if widget.bg_color == Some(color) {
        return;
    }
    widget.bg_color = Some(color);
    if !widget.bg_brush.is_null() {
        DeleteObject(widget.bg_brush);
    }
    widget.bg_brush = CreateSolidBrush(color);
    let r = (color & 0xFF) as f64;
    let g = ((color >> 8) & 0xFF) as f64;
    let b = ((color >> 16) & 0xFF) as f64;
    let luminance = 0.299 * r + 0.587 * g + 0.114 * b;
    widget.text_color = if luminance > 140.0 {
        colorref((20.0, 20.0, 20.0))
    } else {
        colorref((243.0, 243.0, 243.0))
    };
    invalidate_hwnd(widget.hwnd);
}

/// Sample the taskbar's background color from pixels in its padding (which
/// stays background even when the taskbar is full of icons) and take the
/// most common one. Vertical taskbars are sampled along their left edge.
unsafe fn sample_taskbar_color(taskbar: HWND) -> Option<COLORREF> {
    let mut rc: RECT = std::mem::zeroed();
    if GetWindowRect(taskbar, &mut rc) == 0 {
        return None;
    }
    let dc = GetDC(std::ptr::null_mut());
    if dc.is_null() {
        return None;
    }
    let width = rc.right - rc.left;
    let height = rc.bottom - rc.top;
    let mut points = Vec::with_capacity(6);
    if height > width {
        let x = rc.left + width - 3;
        for fraction in [0.05, 0.20, 0.35, 0.50, 0.65] {
            let y = rc.top + (height as f64 * fraction) as i32;
            points.push((x, y));
        }
    } else {
        // The top few pixels are often a tinted border; the bottom padding
        // below the icons is flat background.
        let y = rc.bottom - 3;
        for fraction in [0.10, 0.25, 0.40, 0.55, 0.70, 0.88] {
            let x = rc.left + (width as f64 * fraction) as i32;
            points.push((x, y));
        }
    }
    let mut counts: Vec<(COLORREF, u32)> = Vec::new();
    for (x, y) in points {
        let pixel = GetPixel(dc, x, y);
        if pixel == 0xFFFF_FFFF {
            continue; // CLR_INVALID
        }
        match counts.iter_mut().find(|(seen, _)| *seen == pixel) {
            Some((_, n)) => *n += 1,
            None => counts.push((pixel, 1)),
        }
    }
    ReleaseDC(std::ptr::null_mut(), dc);
    counts.sort_by_key(|(_, count)| *count);
    counts.pop().map(|(color, _)| color)
}

unsafe fn ensure_font(widget: &mut Widget, thickness: i32) {
    if !widget.font.is_null() && widget.font_height == thickness {
        return;
    }
    if !widget.font.is_null() {
        DeleteObject(widget.font);
        widget.font = std::ptr::null_mut();
    }
    let px = Metrics::font_px(thickness);
    let mut logfont: LOGFONTW = std::mem::zeroed();
    logfont.lfHeight = -px;
    logfont.lfWeight = 400;
    logfont.lfCharSet = DEFAULT_CHARSET;
    logfont.lfQuality = CLEARTYPE_QUALITY;
    let mut face = [0u16; 32];
    for (i, unit) in FONT_FACE.encode_utf16().take(31).enumerate() {
        face[i] = unit;
    }
    logfont.lfFaceName = face;
    widget.font = CreateFontIndirectW(&logfont);
    widget.font_height = thickness;
}

unsafe fn layout(widget: &mut Widget, label: &str) -> bool {
    if IsWindow(widget.hwnd) == 0 || IsWindow(widget.taskbar) == 0 {
        return false;
    }
    let mut taskbar_rc: RECT = std::mem::zeroed();
    if GetClientRect(widget.taskbar, &mut taskbar_rc) == 0 {
        return false;
    }
    let width = taskbar_rc.right - taskbar_rc.left;
    let height = taskbar_rc.bottom - taskbar_rc.top;
    if width <= 0 || height <= 0 {
        return false;
    }
    widget.vertical = height > width;
    if widget.vertical {
        layout_vertical(widget, &taskbar_rc)
    } else {
        layout_horizontal(widget, &taskbar_rc, label)
    }
}

unsafe fn layout_horizontal(widget: &mut Widget, taskbar_rc: &RECT, label: &str) -> bool {
    let height = taskbar_rc.bottom - taskbar_rc.top;
    // Inset vertically so the taskbar's edge stays visible and the widget
    // reads as embedded rather than overlapping the desktop.
    let inner_height = (height - EDGE_INSET * 2).max(1);
    ensure_font(widget, inner_height);
    widget.metrics = Metrics::for_height(inner_height);

    let label_wide = wide(label);
    let mut text_width = 0;
    let dc = GetDC(widget.hwnd);
    if !dc.is_null() {
        let old = SelectObject(dc, widget.font);
        let mut size: SIZE = std::mem::zeroed();
        let len = label_wide.len() as i32 - 1;
        if len > 0 && GetTextExtentPoint32W(dc, label_wide.as_ptr(), len, &mut size) != 0 {
            text_width = size.cx;
        }
        SelectObject(dc, old);
        ReleaseDC(widget.hwnd, dc);
    }

    let m = widget.metrics;
    let width = m.pad * 2 + m.dot_r * 2 + m.gap + text_width;

    // Place just left of the tray notification area (clock + chevron).
    let mut right_limit = taskbar_rc.right;
    let tray = FindWindowExW(
        widget.taskbar,
        std::ptr::null_mut(),
        wide(TRAY_NOTIFY_CLASS).as_ptr(),
        std::ptr::null(),
    );
    if !tray.is_null() {
        let mut tray_rc: RECT = std::mem::zeroed();
        if GetWindowRect(tray, &mut tray_rc) != 0 {
            let mut top_left = POINT {
                x: tray_rc.left,
                y: tray_rc.top,
            };
            ScreenToClient(widget.taskbar, &mut top_left);
            right_limit = top_left.x;
        }
    }
    right_limit -= m.pad;

    // Other widget apps dock into the same strip left of the tray; walk left
    // past them instead of painting on top of them.
    let occupied = child_rects(widget.taskbar, widget.hwnd);
    let band = (EDGE_INSET, EDGE_INSET + inner_height);
    for _ in 0..8 {
        match blocking_left(
            &occupied,
            right_limit - width,
            right_limit,
            band,
            taskbar_rc.right,
        ) {
            Some(other_left) => right_limit = other_left - m.pad,
            None => break,
        }
    }

    let x = (right_limit - width).max(0);
    let rect = [x, EDGE_INSET, width, inner_height];
    place_widget(widget, rect)
}

/// Vertical taskbars are only ~48 px wide: dock the compact label just above
/// the tray area and let the tooltip carry the full details.
unsafe fn layout_vertical(widget: &mut Widget, taskbar_rc: &RECT) -> bool {
    let inner_width = (taskbar_rc.right - taskbar_rc.left - EDGE_INSET * 2).max(1);
    ensure_font(widget, inner_width);
    widget.metrics = Metrics::for_height(inner_width);
    let m = widget.metrics;
    let height =
        (m.pad * 2 + (m.dot_r * 2).max(Metrics::font_px(inner_width))).min(taskbar_rc.bottom);

    let mut bottom_limit = taskbar_rc.bottom;
    let tray = FindWindowExW(
        widget.taskbar,
        std::ptr::null_mut(),
        wide(TRAY_NOTIFY_CLASS).as_ptr(),
        std::ptr::null(),
    );
    if !tray.is_null() {
        let mut tray_rc: RECT = std::mem::zeroed();
        if GetWindowRect(tray, &mut tray_rc) != 0 {
            let mut top_left = POINT {
                x: tray_rc.left,
                y: tray_rc.top,
            };
            ScreenToClient(widget.taskbar, &mut top_left);
            bottom_limit = top_left.y;
        }
    }
    bottom_limit -= m.pad;

    let left_limit = EDGE_INSET;
    let right_limit = EDGE_INSET + inner_width;
    let occupied = child_rects(widget.taskbar, widget.hwnd);
    for _ in 0..8 {
        match blocking_top(
            &occupied,
            left_limit,
            right_limit,
            bottom_limit - height,
            bottom_limit,
            taskbar_rc.bottom,
        ) {
            Some(other_top) => bottom_limit = other_top - m.pad,
            None => break,
        }
    }

    let y = (bottom_limit - height).max(0);
    let rect = [EDGE_INSET, y, inner_width, height];
    place_widget(widget, rect)
}

unsafe fn place_widget(widget: &mut Widget, rect: [i32; 4]) -> bool {
    if widget.placed == Some(rect) {
        return false;
    }
    widget.placed = Some(rect);
    SetWindowPos(
        widget.hwnd,
        // HWND_TOP: the taskbar's XAML content is a sibling that covers
        // the whole taskbar; if it sits above us, our update region is
        // clipped to nothing and Windows never paints us.
        std::ptr::null_mut(),
        rect[0],
        rect[1],
        rect[2],
        rect[3],
        SWP_NOACTIVATE | SWP_SHOWWINDOW,
    );
    // A child shown/resized this way is not always handed a WM_PAINT;
    // invalidate now and let the caller flush after releasing the state borrow
    // (WM_PAINT re-borrows AppState).
    invalidate_hwnd(widget.hwnd);
    true
}

unsafe fn invalidate_all(state: &AppState) {
    for widget in &state.widgets {
        invalidate_hwnd(widget.hwnd);
    }
}

/// Force pending paints to run; callers must not hold an `AppState` borrow
/// because `WM_PAINT` borrows it again.
unsafe fn flush_widget_paints(cell: &RefCell<AppState>) {
    let hwnds: Vec<HWND> = match cell.try_borrow() {
        Ok(state) => state.widgets.iter().map(|widget| widget.hwnd).collect(),
        Err(_) => return,
    };
    for hwnd in hwnds {
        if IsWindow(hwnd) != 0 {
            windows_sys::Win32::Graphics::Gdi::UpdateWindow(hwnd);
        }
    }
}

/// Invalidate every widget's label, then paint after the state borrow drops.
unsafe fn repaint_all(cell: &RefCell<AppState>) {
    if let Ok(state) = cell.try_borrow() {
        invalidate_all(&state);
    }
    flush_widget_paints(cell);
}

unsafe fn invalidate_hwnd(hwnd: HWND) {
    if IsWindow(hwnd) != 0 {
        InvalidateRect(hwnd, std::ptr::null(), 0);
    }
}

/// Client-space rects `(left, top, right, bottom)` of the taskbar's visible
/// child windows, excluding `skip` (our own widget).
unsafe fn child_rects(taskbar: HWND, skip: HWND) -> Vec<(i32, i32, i32, i32)> {
    let mut rects = Vec::new();
    let mut sibling = std::ptr::null_mut();
    loop {
        sibling = FindWindowExW(taskbar, sibling, std::ptr::null(), std::ptr::null());
        if sibling.is_null() {
            break;
        }
        if sibling == skip || IsWindowVisible(sibling) == 0 {
            continue;
        }
        let mut rc: RECT = std::mem::zeroed();
        if GetWindowRect(sibling, &mut rc) == 0 {
            continue;
        }
        let mut top_left = POINT {
            x: rc.left,
            y: rc.top,
        };
        let mut bottom_right = POINT {
            x: rc.right,
            y: rc.bottom,
        };
        ScreenToClient(taskbar, &mut top_left);
        ScreenToClient(taskbar, &mut bottom_right);
        rects.push((top_left.x, top_left.y, bottom_right.x, bottom_right.y));
    }
    rects
}

/// Left edge of the leftmost window from `occupied` that blocks the strip
/// `[left_limit, right_limit]` × `band` of the taskbar, or `None` when the
/// strip is clear. System containers (the XAML host, the Win10 rebar) span
/// most of the taskbar width, so windows at least half as wide as the
/// taskbar are ignored — real widget windows are narrow.
fn blocking_left(
    occupied: &[(i32, i32, i32, i32)],
    left_limit: i32,
    right_limit: i32,
    band: (i32, i32),
    taskbar_width: i32,
) -> Option<i32> {
    let mut best: Option<i32> = None;
    for &(left, top, right, bottom) in occupied {
        if right - left >= taskbar_width / 2 {
            continue;
        }
        if bottom <= band.0 || top >= band.1 {
            continue; // no vertical overlap
        }
        if left >= right_limit || right <= left_limit {
            continue; // no horizontal overlap with our strip
        }
        best = Some(best.map_or(left, |edge| edge.min(left)));
    }
    best
}

/// Top edge of the highest window from `occupied` that blocks the strip
/// `[left_limit, right_limit]` × `[top_limit, bottom_limit]` of a vertical
/// taskbar, or `None` when the strip is clear.
fn blocking_top(
    occupied: &[(i32, i32, i32, i32)],
    left_limit: i32,
    right_limit: i32,
    top_limit: i32,
    bottom_limit: i32,
    taskbar_height: i32,
) -> Option<i32> {
    let mut best: Option<i32> = None;
    for &(left, top, right, bottom) in occupied {
        if bottom - top >= taskbar_height / 2 {
            continue; // system container, not a docked widget
        }
        if right <= left_limit || left >= right_limit {
            continue; // no horizontal overlap with our strip
        }
        if top >= bottom_limit || bottom <= top_limit {
            continue; // no vertical overlap with our strip
        }
        best = Some(best.map_or(top, |edge| edge.min(top)));
    }
    best
}

unsafe fn destroy_widget_resources(widget: &mut Widget) {
    if !widget.tooltip.is_null() && IsWindow(widget.tooltip) != 0 {
        DestroyWindow(widget.tooltip);
    }
    if !widget.hwnd.is_null() && IsWindow(widget.hwnd) != 0 {
        DestroyWindow(widget.hwnd);
    }
    if !widget.font.is_null() {
        DeleteObject(widget.font);
        widget.font = std::ptr::null_mut();
    }
    if !widget.bg_brush.is_null() {
        DeleteObject(widget.bg_brush);
        widget.bg_brush = std::ptr::null_mut();
    }
    if !widget.dot_brush.is_null() {
        DeleteObject(widget.dot_brush);
        widget.dot_brush = std::ptr::null_mut();
    }
}

unsafe fn cleanup_all_widgets(state: &mut AppState) {
    while let Some(mut widget) = state.widgets.pop() {
        destroy_widget_resources(&mut widget);
    }
}

// PAINT -----------------------------------------------------------------------

unsafe fn paint(state: &AppState, hwnd: HWND) {
    let Some(widget) = state.widgets.iter().find(|widget| widget.hwnd == hwnd) else {
        return;
    };
    let mut ps: PAINTSTRUCT = std::mem::zeroed();
    let hdc = BeginPaint(hwnd, &mut ps);
    if hdc.is_null() {
        return;
    }
    // Always lay out against the full client rect; ps.rcPaint is only the
    // clip region and may cover just a sliver of the widget.
    let mut client: RECT = std::mem::zeroed();
    if GetClientRect(hwnd, &mut client) == 0 {
        EndPaint(hwnd, &ps);
        return;
    }
    // The whole client area is background; WM_ERASEBKGND is a no-op.
    if !widget.bg_brush.is_null() {
        FillRect(hdc, &client, widget.bg_brush);
    }

    if !widget.font.is_null() {
        let m = widget.metrics;
        let cy = (client.top + client.bottom) / 2;
        let cx = client.left + m.pad + m.dot_r;

        // Status dot (brush is cached and refreshed on snapshot updates).
        if !widget.dot_brush.is_null() {
            let old_pen = SelectObject(hdc, GetStockObject(NULL_PEN));
            let old_brush = SelectObject(hdc, widget.dot_brush);
            Ellipse(hdc, cx - m.dot_r, cy - m.dot_r, cx + m.dot_r, cy + m.dot_r);
            SelectObject(hdc, old_brush);
            SelectObject(hdc, old_pen);
        }

        // Label.
        let old_font = SelectObject(hdc, widget.font);
        SetBkMode(hdc, TRANSPARENT as i32);
        SetTextColor(hdc, widget.text_color);
        let shown = if widget.vertical {
            &state.short_label
        } else {
            &state.label
        };
        let label = wide(shown);
        let mut text_rc = RECT {
            left: cx + m.dot_r + m.gap,
            top: client.top,
            right: client.right - m.pad,
            bottom: client.bottom,
        };
        DrawTextW(
            hdc,
            label.as_ptr(),
            label.len() as i32 - 1,
            &mut text_rc,
            DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX,
        );
        SelectObject(hdc, old_font);
    }
    EndPaint(hwnd, &ps);
}

// CONTEXT MENU ----------------------------------------------------------------

unsafe fn show_menu(hwnd: HWND) {
    let Some(cell) = app_cell_from(hwnd) else {
        return;
    };
    // Copy what the menu needs, then release the borrow before the modal
    // TrackPopupMenu loop so an incoming snapshot is never blocked.
    let (info, usage_url, refresh_seconds, taskbar_metric, start_with_windows) = {
        let Ok(state) = cell.try_borrow() else {
            return;
        };
        (
            state.info.clone(),
            state.usage_url.clone(),
            state.refresh_seconds,
            state.taskbar_metric,
            state.start_with_windows,
        )
    };

    let menu = CreatePopupMenu();
    if menu.is_null() {
        return;
    }
    for line in [&info.0, &info.1, &info.2, &info.3] {
        if line.is_empty() || line == "—" {
            continue;
        }
        let text = wide(line);
        AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, text.as_ptr());
    }
    AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
    let open_flags = if usage_url.is_some() {
        MF_STRING | MF_ENABLED
    } else {
        MF_STRING | MF_GRAYED
    };
    AppendMenuW(menu, open_flags, ID_OPEN, wide("Open usage page…").as_ptr());
    AppendMenuW(
        menu,
        MF_STRING | MF_ENABLED,
        ID_STATS,
        wide("Token/s & usage…").as_ptr(),
    );
    AppendMenuW(
        menu,
        MF_STRING | MF_ENABLED,
        ID_REFRESH,
        wide("Refresh now").as_ptr(),
    );

    // Refresh interval submenu, with the current value checked.
    let interval_menu = CreatePopupMenu();
    if !interval_menu.is_null() {
        for (index, &seconds) in settings::REFRESH_SECONDS.iter().enumerate() {
            let flags = if seconds == refresh_seconds {
                MF_STRING | MF_CHECKED
            } else {
                MF_STRING
            };
            let text = wide(&settings::format_interval(seconds));
            AppendMenuW(
                interval_menu,
                flags,
                ID_INTERVAL_BASE + index,
                text.as_ptr(),
            );
        }
        AppendMenuW(
            menu,
            MF_POPUP,
            interval_menu as usize,
            wide("Refresh interval").as_ptr(),
        );
    }

    // Taskbar display submenu, with the current metric checked.
    let metric_menu = CreatePopupMenu();
    if !metric_menu.is_null() {
        for (index, metric) in TaskbarMetric::ALL.iter().enumerate() {
            let flags = if *metric == taskbar_metric {
                MF_STRING | MF_CHECKED
            } else {
                MF_STRING
            };
            let text = wide(metric.menu_label());
            AppendMenuW(metric_menu, flags, ID_METRIC_BASE + index, text.as_ptr());
        }
        AppendMenuW(
            menu,
            MF_POPUP,
            metric_menu as usize,
            wide("Taskbar display").as_ptr(),
        );
    }

    let startup_flags = if start_with_windows {
        MF_STRING | MF_CHECKED
    } else {
        MF_STRING
    };
    AppendMenuW(
        menu,
        startup_flags,
        ID_START_WITH_WINDOWS,
        wide("Start with Windows").as_ptr(),
    );
    AppendMenuW(
        menu,
        MF_STRING | MF_ENABLED,
        ID_START,
        wide("Start OpenCode service").as_ptr(),
    );
    AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
    AppendMenuW(menu, MF_STRING | MF_ENABLED, ID_QUIT, wide("Quit").as_ptr());

    let mut pt: POINT = std::mem::zeroed();
    GetCursorPos(&mut pt);
    SetForegroundWindow(hwnd);
    let command = TrackPopupMenu(
        menu,
        TPM_RIGHTBUTTON | TPM_RETURNCMD | TPM_NONOTIFY,
        pt.x,
        pt.y,
        0,
        hwnd,
        std::ptr::null(),
    );
    PostMessageW(hwnd, WM_NULL, 0, 0);
    DestroyMenu(menu);

    match command as usize {
        ID_OPEN => {
            let url = cell
                .try_borrow()
                .ok()
                .and_then(|state| state.usage_url.clone());
            if let Some(url) = url {
                open_url(&url);
            }
        }
        ID_STATS => {
            if let Ok(state) = cell.try_borrow() {
                crate::report_window::open(state.msg_wnd, &state.location_dir);
            }
        }
        ID_REFRESH => {
            if let Ok(state) = cell.try_borrow() {
                let _ = state.tx.send(WorkerCmd::Refresh);
            }
        }
        ID_START => {
            if let Ok(state) = cell.try_borrow() {
                let _ = state.tx.send(WorkerCmd::StartService);
            }
        }
        ID_START_WITH_WINDOWS => {
            let enable = !start_with_windows;
            if settings::set_start_with_windows(enable) {
                if let Ok(mut state) = cell.try_borrow_mut() {
                    state.start_with_windows = enable;
                    persist_settings(&state);
                }
            } else {
                let action = if enable { "enable" } else { "disable" };
                crate::show_report_box(&format!(
                    "Could not {action} starting with Windows.\n\nThe registry could not be updated."
                ));
            }
        }
        ID_QUIT => PostQuitMessage(0),
        other
            if other >= ID_INTERVAL_BASE
                && other < ID_INTERVAL_BASE + settings::REFRESH_SECONDS.len() =>
        {
            let seconds = settings::REFRESH_SECONDS[other - ID_INTERVAL_BASE];
            if let Ok(mut state) = cell.try_borrow_mut() {
                state.refresh_seconds = seconds;
                let _ = state
                    .tx
                    .send(WorkerCmd::SetInterval(Duration::from_secs(seconds)));
                persist_settings(&state);
            }
        }
        other if other >= ID_METRIC_BASE && other < ID_METRIC_BASE + TaskbarMetric::ALL.len() => {
            let metric = TaskbarMetric::ALL[other - ID_METRIC_BASE];
            if let Ok(mut state) = cell.try_borrow_mut() {
                let state = &mut *state;
                state.taskbar_metric = metric;
                if metric == TaskbarMetric::Cycle {
                    state.cycle_index = 0;
                    state.cycle_last = Instant::now();
                }
                update_taskbar_labels(state);
                persist_settings(state);
                tick(state);
            }
            // Repaint after the mutable borrow is released; otherwise the
            // nested WM_PAINT cannot borrow AppState and the widget stays
            // blank/dark until the next snapshot.
            repaint_all(cell);
        }
        _ => {}
    }
}

fn persist_settings(state: &AppState) {
    Settings {
        refresh_seconds: state.refresh_seconds,
        start_with_windows: state.start_with_windows,
        taskbar_metric: state.taskbar_metric,
    }
    .save();
}

fn is_safe_http_url(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    lower.starts_with("https://") || lower.starts_with("http://")
}

fn open_url(url: &str) {
    if !is_safe_http_url(url) {
        crate::log_error(&format!("refusing to open non-http URL: {url}"));
        return;
    }
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("explorer").arg(url).spawn();
    }
    #[cfg(not(windows))]
    {
        let _ = std::process::Command::new("xdg-open").arg(url).spawn();
    }
}

// HELPERS ---------------------------------------------------------------------

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// RGB triple → Win32 COLORREF (0x00BBGGRR).
fn colorref((r, g, b): (f64, f64, f64)) -> COLORREF {
    (b.round() as u32) << 16 | (g.round() as u32) << 8 | r.round() as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meter(percent: f64) -> oc::Meter {
        oc::Meter {
            percent,
            limited: false,
            resets_at: None,
        }
    }

    fn snapshot(go: Option<oc::Go>) -> oc::Snapshot {
        oc::Snapshot {
            at: chrono::Local::now(),
            go,
            budgets: Vec::new(),
            usage_url: None,
            today: None,
            speed: None,
            active: false,
            error: None,
            warning: None,
        }
    }

    fn full_snapshot() -> oc::Snapshot {
        let mut snap = snapshot(Some(oc::Go {
            rolling: Some(meter(16.965)),
            weekly: Some(meter(9.064)),
            monthly: Some(meter(4.532)),
        }));
        snap.speed = Some(42.26);
        snap.today = Some(oc::Stats {
            sessions: 2,
            prompts: 3,
            steps: 4,
            tokens: oc::Tokens {
                output: 1_540_000,
                ..Default::default()
            },
            cost: 0.126,
            models: Vec::new(),
            ..Default::default()
        });
        snap
    }

    #[test]
    fn label_lists_all_three_meters() {
        let snapshot = snapshot(Some(oc::Go {
            rolling: Some(meter(16.965)),
            weekly: Some(meter(9.064)),
            monthly: Some(meter(4.532)),
        }));
        assert_eq!(
            widget_label(&snapshot, TaskbarMetric::LimitsAndSpeed),
            "5h 17% · wk 9% · mo 5%"
        );
        assert_eq!(
            widget_label(&snapshot, TaskbarMetric::Limits),
            "5h 17% · wk 9% · mo 5%"
        );
    }

    #[test]
    fn label_skips_missing_meters() {
        let snapshot = snapshot(Some(oc::Go {
            rolling: None,
            weekly: Some(meter(9.064)),
            monthly: Some(meter(4.532)),
        }));
        assert_eq!(
            widget_label(&snapshot, TaskbarMetric::LimitsAndSpeed),
            "wk 9% · mo 5%"
        );
    }

    #[test]
    fn label_without_meters() {
        let snap = snapshot(None);
        assert_eq!(
            widget_label(&snap, TaskbarMetric::LimitsAndSpeed),
            "No limits"
        );
        let mut snap = snapshot(None);
        snap.speed = Some(103.4);
        assert_eq!(
            widget_label(&snap, TaskbarMetric::LimitsAndSpeed),
            "No limits · 103 tok/s"
        );
    }

    #[test]
    fn label_appends_token_speed() {
        let snap = full_snapshot();
        assert_eq!(
            widget_label(&snap, TaskbarMetric::LimitsAndSpeed),
            "5h 17% · wk 9% · mo 5% · 42.3 tok/s"
        );
    }

    #[test]
    fn configurable_metrics_show_speed_tokens_and_cost() {
        let snap = full_snapshot();
        assert_eq!(widget_label(&snap, TaskbarMetric::Speed), "42.3 tok/s");
        assert_eq!(
            widget_label(&snap, TaskbarMetric::Tokens),
            "Today 1.5M tokens"
        );
        assert_eq!(widget_label(&snap, TaskbarMetric::Cost), "Today $0.13");

        let mut empty = snapshot(None);
        empty.speed = Some(103.4);
        assert_eq!(widget_label(&empty, TaskbarMetric::Speed), "103 tok/s");
        assert_eq!(
            widget_label(&empty, TaskbarMetric::Tokens),
            "Today — tokens"
        );
        let offline = oc::Snapshot {
            error: Some("down".into()),
            ..empty
        };
        assert_eq!(
            widget_label(&offline, TaskbarMetric::Speed),
            "OpenCode offline"
        );
        assert_eq!(short_label(&offline, TaskbarMetric::Speed), "off");
    }

    #[test]
    fn compact_label_shows_metric_compact_value() {
        let snap = full_snapshot();
        assert_eq!(short_label(&snap, TaskbarMetric::LimitsAndSpeed), "17");
        assert_eq!(short_label(&snap, TaskbarMetric::Speed), "42");
        assert_eq!(short_label(&snap, TaskbarMetric::Tokens), "1.5M");
        assert_eq!(short_label(&snap, TaskbarMetric::Cost), "$0.13");
        let snap = snapshot(Some(oc::Go {
            rolling: Some(meter(12.0)),
            weekly: Some(meter(88.0)),
            monthly: None,
        }));
        assert_eq!(short_label(&snap, TaskbarMetric::LimitsAndSpeed), "88");
        let offline = oc::Snapshot {
            error: Some("down".into()),
            ..snap
        };
        assert_eq!(short_label(&offline, TaskbarMetric::Limits), "off");
        let no_limits = snapshot(None);
        assert_eq!(short_label(&no_limits, TaskbarMetric::Limits), "–");
        assert_eq!(short_label(&no_limits, TaskbarMetric::Speed), "–");
    }

    #[test]
    fn tooltip_lists_info_lines_and_hints() {
        let info = (
            "Renews Jan 1, 2027".into(),
            "5h 12%".into(),
            "—".into(),
            "Today: $0.00 · 0 tokens · 0 sessions".into(),
        );
        let text = tooltip_text(&info);
        assert!(text.contains("Renews Jan 1, 2027\n5h 12%\nToday:"));
        assert!(text.contains("Double-click: usage page"));
    }

    #[test]
    fn url_scheme_validation() {
        assert!(is_safe_http_url("https://opencode.ai/console"));
        assert!(is_safe_http_url("  HTTP://localhost:4096/usage "));
        assert!(!is_safe_http_url("file:///C:/Windows/System32/calc.exe"));
        assert!(!is_safe_http_url("javascript:alert(1)"));
        assert!(!is_safe_http_url("explorer.exe"));
    }

    const BAND: (i32, i32) = (4, 40);

    #[test]
    fn clear_strip_blocks_nothing() {
        let occupied = [(1600, 4, 1700, 40), (1200, 4, 1300, 40)];
        assert_eq!(blocking_left(&occupied, 1400, 1600, BAND, 1800), None);
    }

    #[test]
    fn docked_widget_blocks_the_strip() {
        // TrafficMonitor-style neighbor docked right of our strip.
        let occupied = [(1450, 4, 1590, 40)];
        assert_eq!(blocking_left(&occupied, 1400, 1600, BAND, 1800), Some(1450));
    }

    #[test]
    fn leftmost_blocker_wins() {
        let occupied = [(1300, 4, 1400, 40), (1450, 4, 1590, 40)];
        assert_eq!(blocking_left(&occupied, 1200, 1600, BAND, 1800), Some(1300));
    }

    #[test]
    fn system_containers_are_ignored() {
        // Full-width XAML host and a Win10-sized rebar: too wide to be
        // docked widgets, must not push us away.
        let occupied = [(0, 0, 1800, 40), (0, 0, 1000, 40)];
        assert_eq!(blocking_left(&occupied, 1400, 1600, BAND, 1800), None);
    }

    #[test]
    fn vertically_disjoint_windows_are_ignored() {
        // Above/below the widget's band (e.g. a hidden helper window).
        let occupied = [(1500, 60, 1600, 100), (1500, -50, 1600, -10)];
        assert_eq!(blocking_left(&occupied, 1400, 1600, BAND, 1800), None);
    }

    #[test]
    fn touching_strips_do_not_conflict() {
        // A window ending exactly at our left edge is the normal,
        // no-overlap arrangement — not a blocker.
        let occupied = [(1300, 4, 1400, 40)];
        assert_eq!(blocking_left(&occupied, 1400, 1600, BAND, 1800), None);
    }

    #[test]
    fn vertical_strip_walks_above_blockers() {
        // Widget strip is x 1..47; a compact neighboring widget sits above.
        let occupied = [(0, 700, 48, 760), (0, 0, 48, 700)];
        // The full-height container must be ignored (height >= half taskbar).
        let occupied = [occupied[0]];
        assert_eq!(blocking_top(&occupied, 1, 47, 680, 720, 1080), Some(700));
        assert_eq!(blocking_top(&occupied, 1, 47, 600, 640, 1080), None);
    }

    #[test]
    fn vertical_strip_ignores_system_containers_and_touching_windows() {
        let occupied = [(0, 0, 48, 1000), (1, 600, 47, 640)];
        // Tall XAML host ignored; the window touching our top edge ignored.
        assert_eq!(blocking_top(&occupied, 1, 47, 640, 680, 1080), None);
    }
}
