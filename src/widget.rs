//! Taskbar widget — a small window embedded into the Windows taskbar
//! (TrafficMonitor style) that shows OpenCode usage at a glance.
//!
//! Embedding: the widget window is reparented into the taskbar window
//! (`Shell_TrayWnd`) and placed just left of the tray notification area
//! (`TrayNotifyWnd`), filling the taskbar's height. Explorer recreates the
//! taskbar on restarts and display changes; a 1 s timer re-finds the taskbar
//! and rebuilds/re-attaches the widget whenever it disappears.
//!
//! Painting: plain GDI. The background is filled with the taskbar's own
//! color, sampled from a few pixels along its top edge (padding that stays
//! background even when the taskbar is full of icons). On top of that: a
//! status dot (green/amber/red/indigo/gray — see `status.rs`) and the usage
//! label, e.g. `5h 84% · wk 20% · mo 10%`.
//!
//! Interaction: click refreshes, double-click opens the usage page, and
//! right-click shows the menu (info lines, open usage, refresh, refresh
//! interval, start with Windows, start service, quit).
//!
//! Threading: a background worker polls the service and ships each snapshot
//! to a message-only window via `WM_APP_SNAPSHOT` (boxed pointer in
//! `wParam`); the message-only window survives taskbar restarts, while the
//! widget window itself is view-only and recreated as needed.

use std::sync::mpsc;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    BeginPaint, CreateFontIndirectW, CreateSolidBrush, DeleteObject, DrawTextW, Ellipse, EndPaint,
    FillRect, GetDC, GetPixel, GetStockObject, GetTextExtentPoint32W, InvalidateRect, ReleaseDC,
    ScreenToClient, LOGFONTW, NULL_PEN, PAINTSTRUCT, SelectObject, SetBkMode, SetTextColor,
    HBRUSH, HFONT,
};
use windows_sys::Win32::Graphics::Gdi::{
    DT_END_ELLIPSIS, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, TRANSPARENT,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DispatchMessageW,
    DestroyMenu, DestroyWindow, FindWindowExW, FindWindowW, GetClientRect, GetCursorPos,
    GetMessageW, GetParent, GetWindowLongPtrW, GetWindowRect, IsWindow, IsWindowVisible, KillTimer,
    LoadCursorW, PostMessageW, PostQuitMessage, RegisterClassW,
    SetForegroundWindow, SetParent, SetTimer, SetWindowLongPtrW, SetWindowPos, TrackPopupMenu,
    TranslateMessage, GWLP_USERDATA, IDC_ARROW, MF_CHECKED, MF_ENABLED, MF_GRAYED, MF_POPUP,
    MF_SEPARATOR, MF_STRING, MSG, SWP_NOACTIVATE, SWP_NOZORDER, SWP_SHOWWINDOW, TPM_NONOTIFY,
    TPM_RETURNCMD, TPM_RIGHTBUTTON, WM_APP, WM_ERASEBKGND, WM_LBUTTONDBLCLK, WM_LBUTTONUP, WM_NULL,
    WM_PAINT, WM_RBUTTONUP, WM_TIMER, WNDCLASSW, WS_CHILD, WS_CLIPSIBLINGS, WS_EX_NOACTIVATE,
    SetLayeredWindowAttributes, LWA_ALPHA, GWL_EXSTYLE, GWL_STYLE, WS_EX_LAYERED, WS_EX_TOOLWINDOW,
    WS_POPUP, SWP_FRAMECHANGED, SWP_NOMOVE, SWP_NOSIZE,
};

use crate::oc;
use crate::settings::{self, Settings};
use crate::status;

const TIMER_ID: usize = 1;
const WM_APP_SNAPSHOT: u32 = WM_APP + 1;

const MSG_CLASS: &str = "oc_usage_msg";
const WIDGET_CLASS: &str = "oc_usage_widget";
const TASKBAR_CLASS: &str = "Shell_TrayWnd";
const TRAY_NOTIFY_CLASS: &str = "TrayNotifyWnd";

/// Message-only windows are created with this pseudo-parent.
const HWND_MESSAGE: HWND = -3isize as HWND;

// CONTEXT MENU COMMAND IDS ---------------------------------------------------

const ID_OPEN: usize = 1;
const ID_REFRESH: usize = 2;
const ID_START: usize = 3;
const ID_QUIT: usize = 4;
const ID_START_WITH_WINDOWS: usize = 5;
/// Interval commands are `ID_INTERVAL_BASE + index` into `REFRESH_MINUTES`.
const ID_INTERVAL_BASE: usize = 100;

// FONT ------------------------------------------------------------------------

const DEFAULT_CHARSET: u8 = 1;
const CLEARTYPE_QUALITY: u8 = 5;
const FONT_FACE: &str = "Segoe UI";

/// Keep the taskbar's own 1 px edge (its top highlight/border) uncovered.
/// Painting over it makes the widget look like it spills past the taskbar
/// onto the desktop above.
const EDGE_INSET: i32 = 1;

// WORKER ----------------------------------------------------------------------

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
    'worker: loop {
        let snapshot = oc::fetch_snapshot(&location_dir, auto_start, &mut last_start);
        let boxed = Box::into_raw(Box::new(snapshot));
        let posted = unsafe { PostMessageW(hwnd, WM_APP_SNAPSHOT, boxed as usize, 0) };
        if posted == 0 {
            drop(unsafe { Box::from_raw(boxed) });
            break; // UI is gone
        }
        loop {
            match rx.recv_timeout(interval) {
                Ok(WorkerCmd::Refresh) => break,
                Ok(WorkerCmd::SetInterval(new_interval)) => interval = new_interval,
                Ok(WorkerCmd::StartService) => {
                    oc::spawn_start_service();
                    oc::wait_for_registration(Duration::from_secs(20));
                    break;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => break,
                Err(mpsc::RecvTimeoutError::Disconnected) => break 'worker,
            }
        }
    }
}

// STATE -----------------------------------------------------------------------

/// Pixel metrics derived from the taskbar height, shared by layout & paint.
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
}

/// All UI-thread state, shared by the message-only window and the widget
/// window through `GWLP_USERDATA` (same raw pointer in both).
struct UiState {
    tx: mpsc::Sender<WorkerCmd>,
    /// Short label shown in the widget, e.g. `5h 84% · wk 20% · mo 10%`.
    label: String,
    spec: status::Spec,
    /// Info lines for the context menu: renewal date, then usage.
    info: (String, String, String, String),
    usage_url: Option<String>,

    msg_wnd: HWND,
    widget: HWND,
    taskbar: HWND,
    font: HFONT,
    /// Taskbar client height the font was sized for.
    font_height: i32,
    metrics: Metrics,
    bg_brush: HBRUSH,
    bg_color: Option<COLORREF>,
    text_color: COLORREF,
    /// Poll interval currently selected in the menu (minutes).
    refresh_minutes: u64,
    /// Whether the app is registered to start with Windows.
    start_with_windows: bool,
    /// Last rectangle handed to SetWindowPos, to skip redundant work.
    placed: Option<[i32; 4]>,
}

fn spec_for(snapshot: &oc::Snapshot) -> status::Spec {
    if snapshot.is_offline() {
        status::Spec { kind: status::Kind::Offline, pct: 0.0, limited: false }
    } else if let Some(pct) = snapshot.headline_pct() {
        status::Spec { kind: status::Kind::Meter, pct, limited: snapshot.limited() }
    } else {
        status::Spec { kind: status::Kind::NoLimits, pct: 0.0, limited: false }
    }
}

/// One-line label for the widget: the 5h, weekly and monthly percentages.
fn widget_label(snapshot: &oc::Snapshot) -> String {
    if snapshot.is_offline() {
        return "OpenCode offline".to_string();
    }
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

fn apply_snapshot(state: &mut UiState, snapshot: &oc::Snapshot) {
    state.usage_url = snapshot.usage_url.clone();
    state.spec = spec_for(snapshot);
    state.label = widget_label(snapshot);
    state.info = snapshot.menu_texts();
}

// ENTRY POINT -----------------------------------------------------------------

pub fn run(interval: Duration, auto_start: bool, location_dir: String, settings: Settings) {
    unsafe {
        // Per-monitor DPI awareness keeps coordinates and pixels physical,
        // which the taskbar sampling and layout math rely on.
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }

    let (tx, rx) = mpsc::channel::<WorkerCmd>();
    let state = Box::into_raw(Box::new(UiState {
        tx,
        label: "OpenCode…".to_string(),
        spec: status::Spec { kind: status::Kind::Offline, pct: 0.0, limited: false },
        info: ("Connecting…".to_string(), "—".to_string(), "—".to_string(), "—".to_string()),
        usage_url: None,
        msg_wnd: std::ptr::null_mut(),
        widget: std::ptr::null_mut(),
        taskbar: std::ptr::null_mut(),
        font: std::ptr::null_mut(),
        font_height: 0,
        metrics: Metrics::for_height(40),
        bg_brush: std::ptr::null_mut(),
        bg_color: None,
        text_color: colorref((243.0, 243.0, 243.0)),
        refresh_minutes: settings.refresh_minutes,
        start_with_windows: settings.start_with_windows,
        placed: None,
    }));

    unsafe {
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
            eprintln!("failed to create the message window");
            std::process::exit(1);
        }
        set_state_ptr(msg_wnd, state as isize);
        (*state).msg_wnd = msg_wnd;

        let worker_hwnd = msg_wnd as usize;
        std::thread::spawn(move || worker_loop(worker_hwnd, rx, interval, auto_start, location_dir));

        SetTimer(msg_wnd, TIMER_ID, 1000, None);
        tick(&mut *state); // show the widget immediately

        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        KillTimer(msg_wnd, TIMER_ID);
        if IsWindow((*state).widget) != 0 {
            DestroyWindow((*state).widget);
        }
        DestroyWindow(msg_wnd);
        if !(*state).font.is_null() {
            DeleteObject((*state).font);
        }
        if !(*state).bg_brush.is_null() {
            DeleteObject((*state).bg_brush);
        }
        drop(Box::from_raw(state));
    }
}

unsafe fn register_classes() {
    let hinstance = GetModuleHandleW(std::ptr::null());

    let msg_name = wide(MSG_CLASS);
    let mut msg_class: WNDCLASSW = std::mem::zeroed();
    msg_class.lpfnWndProc = Some(msg_wndproc);
    msg_class.hInstance = hinstance;
    msg_class.lpszClassName = msg_name.as_ptr();
    RegisterClassW(&msg_class);

    let widget_name = wide(WIDGET_CLASS);
    let mut widget_class: WNDCLASSW = std::mem::zeroed();
    widget_class.lpfnWndProc = Some(widget_wndproc);
    widget_class.hInstance = hinstance;
    widget_class.hCursor = LoadCursorW(std::ptr::null_mut(), IDC_ARROW);
    widget_class.lpszClassName = widget_name.as_ptr();
    RegisterClassW(&widget_class);
}

// WINDOW PROCEDURES -----------------------------------------------------------

unsafe extern "system" fn msg_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let state = state_from(hwnd);
    match msg {
        WM_APP_SNAPSHOT => {
            let snapshot: Box<oc::Snapshot> =
                Box::from_raw(wparam as usize as *mut oc::Snapshot);
            if let Some(state) = state {
                apply_snapshot(state, &snapshot);
                tick(state);
                // Repaint even when the label's pixel width is unchanged.
                invalidate(state);
            }
            0
        }
        WM_TIMER if wparam == TIMER_ID => {
            if let Some(state) = state {
                tick(state);
            }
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
    let state = state_from(hwnd);
    match msg {
        WM_PAINT => {
            if let Some(state) = state {
                paint(state, hwnd);
            }
            0
        }
        WM_ERASEBKGND => 1, // WM_PAINT fills the whole client area
        WM_LBUTTONUP => {
            if let Some(state) = state {
                let _ = state.tx.send(WorkerCmd::Refresh);
            }
            0
        }
        WM_LBUTTONDBLCLK => {
            if let Some(state) = state {
                if let Some(url) = state.usage_url.clone() {
                    open_url(&url);
                }
            }
            0
        }
        WM_RBUTTONUP => {
            if let Some(state) = state {
                show_menu(state, hwnd);
            }
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe fn state_from(hwnd: HWND) -> Option<&'static mut UiState> {
    (get_state_ptr(hwnd) as *mut UiState).as_mut()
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

/// Reconnect the widget to the (possibly recreated) taskbar, refresh the
/// background color, and re-layout. Cheap enough to run every second.
unsafe fn tick(state: &mut UiState) {
    if IsWindow(state.taskbar) == 0 {
        state.taskbar = FindWindowW(wide(TASKBAR_CLASS).as_ptr(), std::ptr::null());
    }
    if IsWindow(state.taskbar) == 0 {
        return; // explorer not up yet; retry on the next tick
    }
    if IsWindow(state.widget) == 0 {
        state.widget = create_widget(state);
        state.placed = None;
    }
    if IsWindow(state.widget) == 0 {
        return;
    }
    if GetParent(state.widget) != state.taskbar {
        state.placed = None;
        SetParent(state.widget, state.taskbar);
    }
    resample_background(state);
    layout(state);
    // The taskbar's XAML content re-asserts its z-order and would clip us
    // out of existence; reclaim the top slot every tick.
    SetWindowPos(
        state.widget,
        std::ptr::null_mut(), // HWND_TOP
        0,
        0,
        0,
        0,
        SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
    );
}

unsafe fn create_widget(state: &UiState) -> HWND {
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
    if !hwnd.is_null() {
        set_state_ptr(hwnd, state as *const UiState as isize);
        set_layered(hwnd);
        return hwnd;
    }
    hwnd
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

unsafe fn resample_background(state: &mut UiState) {
    let Some(color) = sample_taskbar_color(state.taskbar) else {
        return;
    };
    if state.bg_color == Some(color) {
        return;
    }
    state.bg_color = Some(color);
    if !state.bg_brush.is_null() {
        DeleteObject(state.bg_brush);
    }
    state.bg_brush = CreateSolidBrush(color);
    let r = (color & 0xFF) as f64;
    let g = ((color >> 8) & 0xFF) as f64;
    let b = ((color >> 16) & 0xFF) as f64;
    let luminance = 0.299 * r + 0.587 * g + 0.114 * b;
    state.text_color = if luminance > 140.0 {
        colorref((20.0, 20.0, 20.0))
    } else {
        colorref((243.0, 243.0, 243.0))
    };
    invalidate(state);
}

/// Sample the taskbar's background color: read a few pixels along its bottom
/// padding (stays background even when the taskbar is full of icons) and take
/// the most common one. The widget sits at the right side, so at most one or
/// two samples see it.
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
    // The top few pixels are often a tinted border; the bottom padding below
    // the icons is flat background.
    let y = rc.bottom - 3;
    let mut counts: Vec<(COLORREF, u32)> = Vec::new();
    for fraction in [0.10, 0.25, 0.40, 0.55, 0.70, 0.88] {
        let x = rc.left + (width as f64 * fraction) as i32;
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

unsafe fn ensure_font(state: &mut UiState, taskbar_height: i32) {
    if !state.font.is_null() && state.font_height == taskbar_height {
        return;
    }
    if !state.font.is_null() {
        DeleteObject(state.font);
        state.font = std::ptr::null_mut();
    }
    let px = ((taskbar_height as f64) * 0.30).round().max(8.0) as i32;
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
    state.font = CreateFontIndirectW(&logfont);
    state.font_height = taskbar_height;
}

unsafe fn layout(state: &mut UiState) {
    if IsWindow(state.widget) == 0 || IsWindow(state.taskbar) == 0 {
        return;
    }
    let mut taskbar_rc: RECT = std::mem::zeroed();
    if GetClientRect(state.taskbar, &mut taskbar_rc) == 0 {
        return;
    }
    let height = taskbar_rc.bottom - taskbar_rc.top;
    if height <= 0 {
        return;
    }
    // Inset vertically so the taskbar's edge stays visible and the widget
    // reads as embedded rather than overlapping the desktop.
    let inner_height = (height - EDGE_INSET * 2).max(1);
    ensure_font(state, inner_height);
    state.metrics = Metrics::for_height(inner_height);

    let label = wide(&state.label);
    let mut text_width = 0;
    let dc = GetDC(state.widget);
    if !dc.is_null() {
        let old = SelectObject(dc, state.font);
        let mut size: SIZE = std::mem::zeroed();
        let len = label.len() as i32 - 1;
        if len > 0 && GetTextExtentPoint32W(dc, label.as_ptr(), len, &mut size) != 0 {
            text_width = size.cx;
        }
        SelectObject(dc, old);
        ReleaseDC(state.widget, dc);
    }

    let m = state.metrics;
    let width = m.pad * 2 + m.dot_r * 2 + m.gap + text_width;

    // Place just left of the tray notification area (clock + chevron).
    let mut right_limit = taskbar_rc.right;
    let tray = FindWindowExW(
        state.taskbar,
        std::ptr::null_mut(),
        wide(TRAY_NOTIFY_CLASS).as_ptr(),
        std::ptr::null(),
    );
    if !tray.is_null() {
        let mut tray_rc: RECT = std::mem::zeroed();
        if GetWindowRect(tray, &mut tray_rc) != 0 {
            let mut top_left = POINT { x: tray_rc.left, y: tray_rc.top };
            ScreenToClient(state.taskbar, &mut top_left);
            right_limit = top_left.x;
        }
    }
    right_limit -= m.pad;

    // Other widget apps dock into the same strip left of the tray; walk left
    // past them instead of painting on top of them.
    let occupied = child_rects(state.taskbar, state.widget);
    let band = (EDGE_INSET, EDGE_INSET + inner_height);
    for _ in 0..8 {
        match blocking_left(&occupied, right_limit - width, right_limit, band, taskbar_rc.right) {
            Some(other_left) => right_limit = other_left - m.pad,
            None => break,
        }
    }

    let x = (right_limit - width).max(0);
    let rect = [x, EDGE_INSET, width, inner_height];
    if state.placed != Some(rect) {
        state.placed = Some(rect);
        SetWindowPos(
            state.widget,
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
        // force one synchronously.
        invalidate(state);
        windows_sys::Win32::Graphics::Gdi::UpdateWindow(state.widget);
    }
}

unsafe fn invalidate(state: &UiState) {
    if IsWindow(state.widget) != 0 {
        InvalidateRect(state.widget, std::ptr::null(), 0);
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
        let mut top_left = POINT { x: rc.left, y: rc.top };
        let mut bottom_right = POINT { x: rc.right, y: rc.bottom };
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

// PAINT -----------------------------------------------------------------------

unsafe fn paint(state: &UiState, hwnd: HWND) {
    let mut ps: PAINTSTRUCT = std::mem::zeroed();
    let hdc = BeginPaint(hwnd, &mut ps);
    if hdc.is_null() {
        return;
    }
    // The whole client area is background; WM_ERASEBKGND is a no-op.
    if !state.bg_brush.is_null() {
        FillRect(hdc, &ps.rcPaint, state.bg_brush);
    }

    if !state.font.is_null() {
        let rc = ps.rcPaint;
        let m = state.metrics;

        // Status dot.
        let cy = (rc.top + rc.bottom) / 2;
        let cx = rc.left + m.pad + m.dot_r;
        let old_pen = SelectObject(hdc, GetStockObject(NULL_PEN));
        let dot = CreateSolidBrush(colorref(state.spec.color()));
        let old_brush = SelectObject(hdc, dot);
        Ellipse(hdc, cx - m.dot_r, cy - m.dot_r, cx + m.dot_r, cy + m.dot_r);
        SelectObject(hdc, old_brush);
        SelectObject(hdc, old_pen);
        DeleteObject(dot);

        // Label.
        let old_font = SelectObject(hdc, state.font);
        SetBkMode(hdc, TRANSPARENT as i32);
        SetTextColor(hdc, state.text_color);
        let label = wide(&state.label);
        let mut text_rc = RECT {
            left: cx + m.dot_r + m.gap,
            top: rc.top,
            right: rc.right - m.pad,
            bottom: rc.bottom,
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

unsafe fn show_menu(state: &mut UiState, hwnd: HWND) {
    let menu = CreatePopupMenu();
    if menu.is_null() {
        return;
    }
    let (renew_line, line1, line2, line3) = &state.info;
    for line in [renew_line, line1, line2, line3] {
        if line.is_empty() || line == "—" {
            continue;
        }
        let text = wide(line);
        AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, text.as_ptr());
    }
    AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
    let open_flags = if state.usage_url.is_some() {
        MF_STRING | MF_ENABLED
    } else {
        MF_STRING | MF_GRAYED
    };
    AppendMenuW(menu, open_flags, ID_OPEN, wide("Open usage page…").as_ptr());
    AppendMenuW(menu, MF_STRING | MF_ENABLED, ID_REFRESH, wide("Refresh now").as_ptr());

    // Refresh interval submenu, with the current value checked.
    let interval_menu = CreatePopupMenu();
    if !interval_menu.is_null() {
        for (index, &minutes) in settings::REFRESH_MINUTES.iter().enumerate() {
            let flags = if minutes == state.refresh_minutes {
                MF_STRING | MF_CHECKED
            } else {
                MF_STRING
            };
            let text = wide(&format!("{minutes} min"));
            AppendMenuW(interval_menu, flags, ID_INTERVAL_BASE + index, text.as_ptr());
        }
        AppendMenuW(
            menu,
            MF_POPUP,
            interval_menu as usize,
            wide("Refresh interval").as_ptr(),
        );
    }

    let startup_flags = if state.start_with_windows {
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
            if let Some(url) = &state.usage_url {
                open_url(url);
            }
        }
        ID_REFRESH => {
            let _ = state.tx.send(WorkerCmd::Refresh);
        }
        ID_START => {
            let _ = state.tx.send(WorkerCmd::StartService);
        }
        ID_START_WITH_WINDOWS => {
            let enable = !state.start_with_windows;
            if settings::set_start_with_windows(enable) {
                state.start_with_windows = enable;
                persist_settings(state);
            } else {
                let action = if enable { "enable" } else { "disable" };
                crate::show_report_box(
                    &format!("Could not {action} starting with Windows.\n\nThe registry could not be updated."),
                );
            }
        }
        ID_QUIT => PostQuitMessage(0),
        other if other >= ID_INTERVAL_BASE
            && other < ID_INTERVAL_BASE + settings::REFRESH_MINUTES.len() =>
        {
            let minutes = settings::REFRESH_MINUTES[other - ID_INTERVAL_BASE];
            state.refresh_minutes = minutes;
            let _ = state
                .tx
                .send(WorkerCmd::SetInterval(Duration::from_secs(minutes * 60)));
            persist_settings(state);
        }
        _ => {}
    }
}

fn persist_settings(state: &UiState) {
    Settings {
        refresh_minutes: state.refresh_minutes,
        start_with_windows: state.start_with_windows,
    }
    .save();
}

fn open_url(url: &str) {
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
        oc::Meter { percent, limited: false, resets_at: None }
    }

    fn snapshot(go: Option<oc::Go>) -> oc::Snapshot {
        oc::Snapshot {
            at: chrono::Local::now(),
            go,
            budgets: Vec::new(),
            usage_url: None,
            today: None,
            error: None,
            warning: None,
        }
    }

    #[test]
    fn label_lists_all_three_meters() {
        let snapshot = snapshot(Some(oc::Go {
            rolling: Some(meter(16.965)),
            weekly: Some(meter(9.064)),
            monthly: Some(meter(4.532)),
        }));
        assert_eq!(widget_label(&snapshot), "5h 17% · wk 9% · mo 5%");
    }

    #[test]
    fn label_skips_missing_meters() {
        let snapshot = snapshot(Some(oc::Go {
            rolling: None,
            weekly: Some(meter(9.064)),
            monthly: Some(meter(4.532)),
        }));
        assert_eq!(widget_label(&snapshot), "wk 9% · mo 5%");
    }

    #[test]
    fn label_without_meters() {
        assert_eq!(widget_label(&snapshot(None)), "No limits");
    }

    const BAND: (i32, i32) = (4, 40);

    #[test]
    fn clear_strip_blocks_nothing() {
        let occupied = [(1600, 4, 1700, 40), (1200, 4, 1300, 40)];
        assert_eq!(
            blocking_left(&occupied, 1400, 1600, BAND, 1800),
            None
        );
    }

    #[test]
    fn docked_widget_blocks_the_strip() {
        // TrafficMonitor-style neighbor docked right of our strip.
        let occupied = [(1450, 4, 1590, 40)];
        assert_eq!(
            blocking_left(&occupied, 1400, 1600, BAND, 1800),
            Some(1450)
        );
    }

    #[test]
    fn leftmost_blocker_wins() {
        let occupied = [(1300, 4, 1400, 40), (1450, 4, 1590, 40)];
        assert_eq!(
            blocking_left(&occupied, 1200, 1600, BAND, 1800),
            Some(1300)
        );
    }

    #[test]
    fn system_containers_are_ignored() {
        // Full-width XAML host and a Win10-sized rebar: too wide to be
        // docked widgets, must not push us away.
        let occupied = [(0, 0, 1800, 40), (0, 0, 1000, 40)];
        assert_eq!(
            blocking_left(&occupied, 1400, 1600, BAND, 1800),
            None
        );
    }

    #[test]
    fn vertically_disjoint_windows_are_ignored() {
        // Above/below the widget's band (e.g. a hidden helper window).
        let occupied = [(1500, 60, 1600, 100), (1500, -50, 1600, -10)];
        assert_eq!(
            blocking_left(&occupied, 1400, 1600, BAND, 1800),
            None
        );
    }

    #[test]
    fn touching_strips_do_not_conflict() {
        // A window ending exactly at our left edge is the normal,
        // no-overlap arrangement — not a blocker.
        let occupied = [(1300, 4, 1400, 40)];
        assert_eq!(
            blocking_left(&occupied, 1400, 1600, BAND, 1800),
            None
        );
    }
}
