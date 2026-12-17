//! Standalone report window opened from the widget's context menu.
//!
//! Shows token generation speed for each model, usage totals for the current
//! day, week (Monday start), month, and year, per-model usage with cost, tool
//! reliability, and locally recorded trend charts. Data loads on a worker
//! thread and is delivered back through the widget's message-only window.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicIsize, Ordering};

use chrono::{Local, NaiveDate, TimeZone};
use serde::{Deserialize, Serialize};
use windows_sys::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, CreateFontIndirectW, CreatePen,
    CreateSolidBrush, DeleteDC, DeleteObject, DrawTextW, EndPaint, FillRect, InvalidateRect,
    Polyline, SelectObject, SetBkMode, SetTextColor, UpdateWindow, HBRUSH, HFONT, PS_SOLID,
    SRCCOPY,
};
use windows_sys::Win32::Graphics::Gdi::{
    DT_CENTER, DT_END_ELLIPSIS, DT_NOPREFIX, DT_RIGHT, DT_SINGLELINE, DT_VCENTER, DT_WORDBREAK,
    LOGFONTW, PAINTSTRUCT, TRANSPARENT,
};
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD};
use windows_sys::Win32::UI::HiDpi::GetDpiForSystem;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, SetFocus};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetClientRect, GetSystemMetrics, GetWindowRect,
    LoadCursorW, PostMessageW, RegisterClassW, SetForegroundWindow, ShowWindow, CW_USEDEFAULT,
    GWLP_USERDATA, IDC_ARROW, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
    SM_YVIRTUALSCREEN, SW_RESTORE, SW_SHOWNORMAL, WM_APP, WM_ERASEBKGND, WM_EXITSIZEMOVE,
    WM_KEYDOWN, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEWHEEL, WM_NCDESTROY, WM_PAINT,
    WM_SETTINGCHANGE, WM_SIZE, WM_THEMECHANGED, WNDCLASSW, WS_CLIPCHILDREN, WS_OVERLAPPEDWINDOW,
};

use crate::history::{History, SpeedPoint};
use crate::oc;

const CLASS_NAME: &str = "oc_usage_report";
pub const WM_APP_REPORT: u32 = WM_APP + 2;

static REPORT_HWND: AtomicIsize = AtomicIsize::new(0);

const DEFAULT_CHARSET: u8 = 1;
const CLEARTYPE_QUALITY: u8 = 5;
const FONT_FACE: &str = "Segoe UI";
const CF_UNICODETEXT: u32 = 13;
const VK_CONTROL: i32 = 0x11;

const fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    r as u32 | (g as u32) << 8 | (b as u32) << 16
}

#[derive(Clone, Copy)]
struct Palette {
    bg: COLORREF,
    text: COLORREF,
    muted: COLORREF,
    line: COLORREF,
    warn: COLORREF,
    error: COLORREF,
    track: COLORREF,
    thumb: COLORREF,
    button: COLORREF,
    button_border: COLORREF,
    accent: COLORREF,
    chart_grid: COLORREF,
}

impl Palette {
    fn light() -> Self {
        Palette {
            bg: rgb(250, 250, 251),
            text: rgb(24, 24, 27),
            muted: rgb(107, 114, 128),
            line: rgb(229, 231, 235),
            warn: rgb(180, 83, 9),
            error: rgb(185, 28, 28),
            track: rgb(236, 237, 240),
            thumb: rgb(180, 184, 192),
            button: rgb(243, 244, 246),
            button_border: rgb(209, 213, 219),
            accent: rgb(37, 99, 235),
            chart_grid: rgb(226, 232, 240),
        }
    }

    fn dark() -> Self {
        Palette {
            bg: rgb(24, 24, 27),
            text: rgb(244, 244, 245),
            muted: rgb(161, 161, 170),
            line: rgb(63, 63, 70),
            warn: rgb(251, 191, 36),
            error: rgb(248, 113, 113),
            track: rgb(39, 39, 42),
            thumb: rgb(113, 113, 122),
            button: rgb(39, 39, 42),
            button_border: rgb(82, 82, 91),
            accent: rgb(96, 165, 250),
            chart_grid: rgb(39, 39, 46),
        }
    }
}

fn system_prefers_dark() -> bool {
    let key = wide("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize");
    let value = wide("AppsUseLightTheme");
    let mut data: u32 = 1;
    let mut size = std::mem::size_of::<u32>() as u32;
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_DWORD,
            std::ptr::null_mut(),
            &mut data as *mut u32 as *mut std::ffi::c_void,
            &mut size,
        )
    };
    status == 0 && data == 0
}

// ---------------------------------------------------------------------------
// Report data + exportable view model
// ---------------------------------------------------------------------------

type ModelKey = (String, String, Option<String>);

pub struct ReportPayload {
    pub report: oc::StatsReport,
    pub history: History,
}

struct SpeedRow {
    model: String,
    provider: String,
    tokens_per_s: f64,
}

struct ModelUsageRow {
    key: ModelKey,
    model: String,
    provider: String,
    /// Tokens for Day, Week, Month, Year.
    tokens: [u64; 4],
    cost: [f64; 4],
    steps: [u64; 4],
    speed: Option<f64>,
}

struct PeriodRow {
    label: &'static str,
    available: bool,
    tokens: u64,
    cost: f64,
    sessions: u64,
    steps: u64,
    tools: Option<oc::ToolTotals>,
}

#[derive(Default)]
struct ReportView {
    speeds: Vec<SpeedRow>,
    periods: Vec<PeriodRow>,
    models: Vec<ModelUsageRow>,
    speed_note: Option<String>,
    warnings: Vec<String>,
    error: Option<String>,
    /// Last 30 days of locally recorded tokens, oldest first.
    history_days: Vec<(String, u64)>,
    /// Recent locally recorded speed samples, oldest first.
    history_speed: Vec<SpeedPoint>,
}

fn build_view(report: &oc::StatsReport, history: &History) -> ReportView {
    if let Some(error) = &report.error {
        return ReportView {
            error: Some(error.clone()),
            ..ReportView::default()
        };
    }

    let speed_map: HashMap<ModelKey, f64> = report
        .speeds
        .iter()
        .map(|speed| {
            (
                (
                    speed.model.provider_id.clone(),
                    speed.model.id.clone(),
                    speed.model.variant.clone(),
                ),
                speed.tokens_per_s,
            )
        })
        .collect();
    let speeds: Vec<SpeedRow> = report
        .speeds
        .iter()
        .map(|speed| SpeedRow {
            model: speed.model.display_name(),
            provider: speed.model.provider_id.clone(),
            tokens_per_s: speed.tokens_per_s,
        })
        .collect();

    let mut warnings = Vec::new();
    let mut periods = Vec::new();
    let mut models: HashMap<ModelKey, ModelUsageRow> = HashMap::new();
    for (index, period) in report.periods.iter().take(4).enumerate() {
        match &period.stats {
            Some(stats) => {
                periods.push(PeriodRow {
                    label: period.label,
                    available: true,
                    tokens: stats.total_tokens(),
                    cost: stats.cost,
                    sessions: stats.sessions,
                    steps: stats.steps,
                    tools: Some(stats.tools.totals.clone()),
                });
                for usage in &stats.models {
                    let key = (
                        usage.model.provider_id.clone(),
                        usage.model.id.clone(),
                        usage.model.variant.clone(),
                    );
                    let row = models.entry(key.clone()).or_insert_with(|| ModelUsageRow {
                        key: key.clone(),
                        model: usage.model.display_name(),
                        provider: usage.model.provider_id.clone(),
                        tokens: [0; 4],
                        cost: [0.0; 4],
                        steps: [0; 4],
                        speed: speed_map.get(&key).copied(),
                    });
                    row.tokens[index] += usage.total_tokens();
                    row.cost[index] += usage.cost;
                    row.steps[index] += usage.steps;
                }
            }
            None => {
                periods.push(PeriodRow {
                    label: period.label,
                    available: false,
                    tokens: 0,
                    cost: 0.0,
                    sessions: 0,
                    steps: 0,
                    tools: None,
                });
                if let Some(error) = &period.error {
                    warnings.push(format!("{}: {error}", period.label));
                }
            }
        }
    }

    if let Some(error) = &report.speed_error {
        warnings.push(format!("Token speed: {error}"));
    }
    let speed_note = if speeds.is_empty() && report.speed_error.is_none() {
        Some("No completed assistant steps with timings yet.".to_string())
    } else {
        None
    };

    let today = Local::now().date_naive();
    let mut history_days = history.daily_tokens(today, 30);
    if let (Some(last), Some(day)) = (
        history_days.last_mut(),
        report
            .periods
            .first()
            .and_then(|period| period.stats.as_ref()),
    ) {
        last.1 = day.total_tokens();
    }
    let history_speed = history.recent_speed(120);

    let mut models: Vec<ModelUsageRow> = models.into_values().collect();
    models.sort_by(|a, b| {
        a.model
            .cmp(&b.model)
            .then_with(|| a.provider.cmp(&b.provider))
    });

    ReportView {
        speeds,
        periods,
        models,
        speed_note,
        warnings,
        error: None,
        history_days,
        history_speed,
    }
}

// ---------------------------------------------------------------------------
// Sorting
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum SpeedCol {
    Model,
    Provider,
    Speed,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum UsageCol {
    Model,
    Provider,
    Tokens,
    Cost,
    Steps,
}

fn sorted_speed_rows(view: &ReportView, col: SpeedCol, desc: bool) -> Vec<usize> {
    let mut rows: Vec<usize> = (0..view.speeds.len()).collect();
    rows.sort_by(|&a, &b| {
        let sa = &view.speeds[a];
        let sb = &view.speeds[b];
        let ord = match col {
            SpeedCol::Model => sa.model.to_lowercase().cmp(&sb.model.to_lowercase()),
            SpeedCol::Provider => sa.provider.to_lowercase().cmp(&sb.provider.to_lowercase()),
            SpeedCol::Speed => sa
                .tokens_per_s
                .partial_cmp(&sb.tokens_per_s)
                .unwrap_or(std::cmp::Ordering::Equal),
        };
        let ord = if desc { ord.reverse() } else { ord };
        ord.then_with(|| sa.model.cmp(&sb.model))
            .then_with(|| sa.provider.cmp(&sb.provider))
    });
    rows
}

fn sorted_usage_rows(view: &ReportView, period: usize, col: UsageCol, desc: bool) -> Vec<usize> {
    let period = period.min(3);
    let mut rows: Vec<usize> = view
        .models
        .iter()
        .enumerate()
        .filter(|(_, model)| {
            model.tokens[period] > 0 || model.cost[period] != 0.0 || model.steps[period] > 0
        })
        .map(|(index, _)| index)
        .collect();
    rows.sort_by(|&a, &b| {
        let ma = &view.models[a];
        let mb = &view.models[b];
        let ord = match col {
            UsageCol::Model => ma.model.to_lowercase().cmp(&mb.model.to_lowercase()),
            UsageCol::Provider => ma.provider.to_lowercase().cmp(&mb.provider.to_lowercase()),
            UsageCol::Tokens => ma.tokens[period].cmp(&mb.tokens[period]),
            UsageCol::Cost => ma.cost[period]
                .partial_cmp(&mb.cost[period])
                .unwrap_or(std::cmp::Ordering::Equal),
            UsageCol::Steps => ma.steps[period].cmp(&mb.steps[period]),
        };
        let ord = if desc { ord.reverse() } else { ord };
        ord.then_with(|| ma.model.cmp(&mb.model))
            .then_with(|| ma.provider.cmp(&mb.provider))
    });
    rows
}

// ---------------------------------------------------------------------------
// Window state persistence
// ---------------------------------------------------------------------------

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
struct WindowState {
    x: Option<i32>,
    y: Option<i32>,
    width: Option<i32>,
    height: Option<i32>,
    scroll: Option<i32>,
}

fn state_path() -> Option<PathBuf> {
    let base = std::env::var_os("APPDATA").or_else(|| std::env::var_os("LOCALAPPDATA"))?;
    Some(
        PathBuf::from(base)
            .join("oc-usage-tray")
            .join("report.json"),
    )
}

fn load_window_state() -> WindowState {
    state_path()
        .and_then(|path| load_window_state_from(&path).ok())
        .unwrap_or_default()
}

fn load_window_state_from(path: &Path) -> Result<WindowState, String> {
    let text = fs::read_to_string(path).map_err(|e| e.to_string())?;
    serde_json::from_str(&text).map_err(|e| e.to_string())
}

fn save_window_state(state: &WindowState) {
    let Some(path) = state_path() else {
        return;
    };
    if let Err(error) = save_window_state_to(state, &path) {
        crate::log_error(&format!(
            "could not save report window state to {}: {error}",
            path.display()
        ));
    }
}

fn save_window_state_to(state: &WindowState, path: &Path) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let text = serde_json::to_string_pretty(state).map_err(|e| e.to_string())?;
    let temp = path.with_extension("json.tmp");
    fs::write(&temp, text).map_err(|e| e.to_string())?;
    if let Err(error) = fs::rename(&temp, path) {
        let _ = fs::remove_file(&temp);
        return Err(error.to_string());
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Window UI state + plumbing
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum ToolbarAction {
    CopyTsv,
    ExportCsv,
}

struct ReportUi {
    view: Option<ReportView>,
    loading: bool,
    status: Option<String>,
    scroll: i32,
    content_height: i32,
    client_height: i32,
    scale: f64,
    dark: bool,
    palette: Palette,
    font_title: HFONT,
    font_section: HFONT,
    font_body: HFONT,
    font_header: HFONT,
    bg_brush: HBRUSH,
    line_brush: HBRUSH,
    track_brush: HBRUSH,
    thumb_brush: HBRUSH,
    button_brush: HBRUSH,
    button_border_brush: HBRUSH,
    accent_brush: HBRUSH,
    grid_brush: HBRUSH,
    speed_col: SpeedCol,
    speed_desc: bool,
    speed_rows: Vec<usize>,
    usage_period: usize,
    usage_col: UsageCol,
    usage_desc: bool,
    usage_rows: Vec<usize>,
    expanded: HashSet<ModelKey>,
    speed_header_hits: Vec<(SpeedCol, RECT)>,
    usage_tab_hits: Vec<(usize, RECT)>,
    usage_header_hits: Vec<(UsageCol, RECT)>,
    model_row_hits: Vec<(ModelKey, RECT)>,
    toolbar_hits: Vec<(ToolbarAction, RECT)>,
}

impl ReportUi {
    unsafe fn new(scale: f64) -> Self {
        let px = |value: f64| ((value * scale).round() as i32).max(8);
        let dark = system_prefers_dark();
        let palette = if dark {
            Palette::dark()
        } else {
            Palette::light()
        };
        let mut ui = ReportUi {
            view: None,
            loading: true,
            status: None,
            scroll: 0,
            content_height: 0,
            client_height: 0,
            scale,
            dark,
            palette,
            font_title: make_font(px(20.0), 700),
            font_section: make_font(px(15.0), 700),
            font_body: make_font(px(14.0), 400),
            font_header: make_font(px(12.0), 600),
            bg_brush: std::ptr::null_mut(),
            line_brush: std::ptr::null_mut(),
            track_brush: std::ptr::null_mut(),
            thumb_brush: std::ptr::null_mut(),
            button_brush: std::ptr::null_mut(),
            button_border_brush: std::ptr::null_mut(),
            accent_brush: std::ptr::null_mut(),
            grid_brush: std::ptr::null_mut(),
            speed_col: SpeedCol::Speed,
            speed_desc: true,
            speed_rows: Vec::new(),
            usage_period: 3,
            usage_col: UsageCol::Tokens,
            usage_desc: true,
            usage_rows: Vec::new(),
            expanded: HashSet::new(),
            speed_header_hits: Vec::new(),
            usage_tab_hits: Vec::new(),
            usage_header_hits: Vec::new(),
            model_row_hits: Vec::new(),
            toolbar_hits: Vec::new(),
        };
        ui.apply_palette(palette, dark);
        ui
    }

    unsafe fn apply_palette(&mut self, palette: Palette, dark: bool) {
        for brush in [
            self.bg_brush,
            self.line_brush,
            self.track_brush,
            self.thumb_brush,
            self.button_brush,
            self.button_border_brush,
            self.accent_brush,
            self.grid_brush,
        ] {
            if !brush.is_null() {
                DeleteObject(brush);
            }
        }
        self.palette = palette;
        self.dark = dark;
        self.bg_brush = CreateSolidBrush(palette.bg);
        self.line_brush = CreateSolidBrush(palette.line);
        self.track_brush = CreateSolidBrush(palette.track);
        self.thumb_brush = CreateSolidBrush(palette.thumb);
        self.button_brush = CreateSolidBrush(palette.button);
        self.button_border_brush = CreateSolidBrush(palette.button_border);
        self.accent_brush = CreateSolidBrush(palette.accent);
        self.grid_brush = CreateSolidBrush(palette.chart_grid);
    }

    unsafe fn destroy_resources(&self) {
        for font in [
            self.font_title,
            self.font_section,
            self.font_body,
            self.font_header,
        ] {
            if !font.is_null() {
                DeleteObject(font);
            }
        }
        for brush in [
            self.bg_brush,
            self.line_brush,
            self.track_brush,
            self.thumb_brush,
            self.button_brush,
            self.button_border_brush,
            self.accent_brush,
            self.grid_brush,
        ] {
            if !brush.is_null() {
                DeleteObject(brush);
            }
        }
    }
}

fn recompute_speed_rows(ui: &mut ReportUi) {
    let rows = {
        let Some(view) = ui.view.as_ref() else {
            ui.speed_rows.clear();
            return;
        };
        sorted_speed_rows(view, ui.speed_col, ui.speed_desc)
    };
    ui.speed_rows = rows;
}

fn recompute_usage_rows(ui: &mut ReportUi) {
    let rows = {
        let Some(view) = ui.view.as_ref() else {
            ui.usage_rows.clear();
            return;
        };
        sorted_usage_rows(view, ui.usage_period, ui.usage_col, ui.usage_desc)
    };
    ui.usage_rows = rows;
}

#[derive(Clone, Copy)]
struct Layout {
    margin: i32,
    row_h: i32,
    section_h: i32,
    sub_h: i32,
    header_h: i32,
    gap: i32,
    tab_h: i32,
}

impl Layout {
    fn for_scale(scale: f64) -> Self {
        let px = |value: f64| ((value * scale).round() as i32).max(1);
        Layout {
            margin: px(22.0),
            row_h: px(25.0),
            section_h: px(26.0),
            sub_h: px(20.0),
            header_h: px(24.0),
            gap: px(26.0),
            tab_h: px(28.0),
        }
    }
}

#[derive(Clone, Copy)]
struct ChartMetrics {
    label_h: i32,
    day_h: i32,
    axis_h: i32,
    gap: i32,
    speed_h: i32,
    speed_axis_h: i32,
}

impl ChartMetrics {
    fn for_scale(scale: f64) -> Self {
        let px = |value: f64| ((value * scale).round() as i32).max(1);
        ChartMetrics {
            label_h: px(20.0),
            day_h: px(96.0),
            axis_h: px(18.0),
            gap: px(12.0),
            speed_h: px(80.0),
            speed_axis_h: px(18.0),
        }
    }

    fn total(self) -> i32 {
        self.label_h
            + self.day_h
            + self.axis_h
            + self.gap
            + self.label_h
            + self.speed_h
            + self.speed_axis_h
    }
}

fn toolbar_height(scale: f64) -> i32 {
    ((54.0 * scale).round() as i32).max(40)
}

pub unsafe fn register_class() {
    let hinstance = GetModuleHandleW(std::ptr::null());
    let name = wide(CLASS_NAME);
    let mut class: WNDCLASSW = std::mem::zeroed();
    class.lpfnWndProc = Some(wndproc);
    class.hInstance = hinstance;
    class.hCursor = LoadCursorW(std::ptr::null_mut(), IDC_ARROW);
    class.lpszClassName = name.as_ptr();
    let _ = RegisterClassW(&class);
}

/// Open the report window (or bring it forward) and refresh its data without
/// discarding the current scroll position.
pub unsafe fn open(msg_hwnd: HWND, location_dir: &str) {
    let existing = REPORT_HWND.load(Ordering::SeqCst) as HWND;
    if existing as isize != 0 && is_window_valid(existing) {
        ShowWindow(existing, SW_RESTORE);
        SetForegroundWindow(existing);
        spawn_fetch(msg_hwnd, location_dir);
        return;
    }

    let saved = load_window_state();
    let dpi = GetDpiForSystem();
    let scale = if dpi >= 72 { dpi as f64 / 96.0 } else { 1.0 };
    let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
    let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
    let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1);
    let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1);
    let max_w = (vw - 40).max(320);
    let max_h = (vh - 40).max(260);
    let width = saved
        .width
        .filter(|w| *w >= 320)
        .unwrap_or((1000.0 * scale).round() as i32)
        .min(max_w);
    let height = saved
        .height
        .filter(|h| *h >= 260)
        .unwrap_or((800.0 * scale).round() as i32)
        .min(max_h);
    let (x, y) = match (saved.x, saved.y) {
        (Some(x), Some(y))
            if x + 100 > vx && x < vx + vw - 100 && y + 50 > vy && y < vy + vh - 50 =>
        {
            (x, y)
        }
        _ => (CW_USEDEFAULT, CW_USEDEFAULT),
    };

    let class_name = wide(CLASS_NAME);
    let title = wide("OpenCode token/s & usage");
    let hwnd = CreateWindowExW(
        0,
        class_name.as_ptr(),
        title.as_ptr(),
        WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
        x,
        y,
        width,
        height,
        std::ptr::null_mut(),
        std::ptr::null_mut(),
        GetModuleHandleW(std::ptr::null()),
        std::ptr::null(),
    );
    if hwnd.is_null() {
        crate::log_error("failed to create the report window");
        return;
    }
    let ui = Box::into_raw(Box::new(ReportUi::new(scale)));
    (*ui).scroll = saved.scroll.unwrap_or(0).max(0);
    set_ui_ptr(hwnd, ui);
    REPORT_HWND.store(hwnd as isize, Ordering::SeqCst);
    ShowWindow(hwnd, SW_SHOWNORMAL);
    UpdateWindow(hwnd);
    spawn_fetch(msg_hwnd, location_dir);
}

unsafe fn spawn_fetch(msg_hwnd: HWND, location_dir: &str) {
    let target = msg_hwnd as usize;
    let location = location_dir.to_string();
    std::thread::spawn(move || {
        let report = oc::fetch_report(&location);
        let history = History::load();
        let boxed = Box::into_raw(Box::new(ReportPayload { report, history }));
        if PostMessageW(target as HWND, WM_APP_REPORT, boxed as usize, 0) == 0 {
            drop(Box::from_raw(boxed));
        }
    });
}

/// Called on the UI thread when the worker finishes fetching a report.
pub unsafe fn deliver(payload: ReportPayload) {
    let hwnd = REPORT_HWND.load(Ordering::SeqCst) as HWND;
    if hwnd as isize == 0 || !is_window_valid(hwnd) {
        return;
    }
    let ui = get_ui_ptr(hwnd);
    if ui.is_null() {
        return;
    }
    let ui = &mut *ui;
    let view = build_view(&payload.report, &payload.history);
    ui.view = Some(view);
    ui.loading = false;
    ui.scroll = ui.scroll.max(0);
    recompute_speed_rows(ui);
    recompute_usage_rows(ui);
    InvalidateRect(hwnd, std::ptr::null(), 0);
}

/// Close the report window on app shutdown so its placement is saved.
pub unsafe fn shutdown() {
    let hwnd = REPORT_HWND.load(Ordering::SeqCst) as HWND;
    if hwnd as isize != 0 && is_window_valid(hwnd) {
        DestroyWindow(hwnd);
    }
}

fn is_window_valid(hwnd: HWND) -> bool {
    unsafe { windows_sys::Win32::UI::WindowsAndMessaging::IsWindow(hwnd) != 0 }
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
unsafe fn get_ui_ptr(hwnd: HWND) -> *mut ReportUi {
    windows_sys::Win32::UI::WindowsAndMessaging::GetWindowLongPtrW(hwnd, GWLP_USERDATA)
        as *mut ReportUi
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
unsafe fn set_ui_ptr(hwnd: HWND, ptr: *mut ReportUi) {
    windows_sys::Win32::UI::WindowsAndMessaging::SetWindowLongPtrW(
        hwnd,
        GWLP_USERDATA,
        ptr as isize,
    );
}

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
unsafe fn get_ui_ptr(hwnd: HWND) -> *mut ReportUi {
    windows_sys::Win32::UI::WindowsAndMessaging::GetWindowLongW(hwnd, GWLP_USERDATA)
        as *mut ReportUi
}

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
unsafe fn set_ui_ptr(hwnd: HWND, ptr: *mut ReportUi) {
    windows_sys::Win32::UI::WindowsAndMessaging::SetWindowLongW(hwnd, GWLP_USERDATA, ptr as i32);
}

unsafe fn save_state_now(hwnd: HWND, ui: &ReportUi) {
    let mut rc: RECT = std::mem::zeroed();
    if GetWindowRect(hwnd, &mut rc) == 0 {
        return;
    }
    let state = WindowState {
        x: Some(rc.left),
        y: Some(rc.top),
        width: Some(rc.right - rc.left),
        height: Some(rc.bottom - rc.top),
        scroll: Some(ui.scroll),
    };
    save_window_state(&state);
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_PAINT => {
            let ui = get_ui_ptr(hwnd);
            if !ui.is_null() {
                paint(hwnd, &mut *ui);
            } else {
                return DefWindowProcW(hwnd, msg, wparam, lparam);
            }
            0
        }
        WM_ERASEBKGND => 1,
        WM_SIZE => {
            let ui = get_ui_ptr(hwnd);
            if !ui.is_null() {
                let ui = &mut *ui;
                ui.client_height = ((lparam >> 16) & 0xFFFF) as i32;
                ui.scroll = clamp_scroll(ui);
                InvalidateRect(hwnd, std::ptr::null(), 0);
            }
            0
        }
        WM_MOUSEWHEEL => {
            let ui = get_ui_ptr(hwnd);
            if !ui.is_null() {
                let ui = &mut *ui;
                let delta = (((wparam >> 16) & 0xFFFF) as u16 as i16) as i32;
                let l = Layout::for_scale(ui.scale);
                let step = (l.row_h * 3).max(30);
                if delta != 0 {
                    ui.scroll = (ui.scroll - delta.signum() * step).clamp(0, max_scroll(ui).max(0));
                    InvalidateRect(hwnd, std::ptr::null(), 0);
                }
            }
            0
        }
        WM_LBUTTONDOWN => {
            SetFocus(hwnd);
            0
        }
        WM_LBUTTONUP => {
            let ui = get_ui_ptr(hwnd);
            if !ui.is_null() {
                let pt = POINT {
                    x: ((lparam & 0xFFFF) as u16 as i16) as i32,
                    y: (((lparam >> 16) & 0xFFFF) as u16 as i16) as i32,
                };
                let handled = handle_click(hwnd, &mut *ui, pt);
                if handled {
                    InvalidateRect(hwnd, std::ptr::null(), 0);
                }
            }
            0
        }
        WM_KEYDOWN => {
            let ui = get_ui_ptr(hwnd);
            if ui.is_null() {
                return DefWindowProcW(hwnd, msg, wparam, lparam);
            }
            let ui = &mut *ui;
            if wparam as u32 == b'C' as u32 && (GetKeyState(VK_CONTROL) & 0x8000u16 as i16) != 0 {
                copy_tsv(hwnd, ui);
                InvalidateRect(hwnd, std::ptr::null(), 0);
                return 0;
            }
            let l = Layout::for_scale(ui.scale);
            let page = (ui.client_height - toolbar_height(ui.scale) - l.row_h * 2).max(l.row_h * 2);
            let new_scroll = match wparam as u32 {
                0x21 => Some(ui.scroll - page),        // Page Up
                0x22 => Some(ui.scroll + page),        // Page Down
                0x23 => Some(max_scroll(ui).max(0)),   // End
                0x24 => Some(0),                       // Home
                0x26 => Some(ui.scroll - l.row_h * 2), // Up
                0x28 => Some(ui.scroll + l.row_h * 2), // Down
                _ => None,
            };
            match new_scroll {
                Some(scroll) => {
                    ui.scroll = scroll.clamp(0, max_scroll(ui).max(0));
                    InvalidateRect(hwnd, std::ptr::null(), 0);
                    0
                }
                None => DefWindowProcW(hwnd, msg, wparam, lparam),
            }
        }
        WM_SETTINGCHANGE | WM_THEMECHANGED => {
            let ui = get_ui_ptr(hwnd);
            if !ui.is_null() {
                let ui = &mut *ui;
                let dark = system_prefers_dark();
                if dark != ui.dark {
                    let palette = if dark {
                        Palette::dark()
                    } else {
                        Palette::light()
                    };
                    ui.apply_palette(palette, dark);
                    InvalidateRect(hwnd, std::ptr::null(), 0);
                }
            }
            0
        }
        WM_EXITSIZEMOVE => {
            let ui = get_ui_ptr(hwnd);
            if !ui.is_null() {
                save_state_now(hwnd, &*ui);
            }
            0
        }
        WM_NCDESTROY => {
            let ui = get_ui_ptr(hwnd);
            if !ui.is_null() {
                let ui = &mut *ui;
                save_state_now(hwnd, ui);
                set_ui_ptr(hwnd, std::ptr::null_mut());
                let ui = Box::from_raw(ui as *mut ReportUi);
                ui.destroy_resources();
                drop(ui);
            }
            if REPORT_HWND.load(Ordering::SeqCst) == hwnd as isize {
                REPORT_HWND.store(0, Ordering::SeqCst);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe fn handle_click(hwnd: HWND, ui: &mut ReportUi, pt: POINT) -> bool {
    let inside =
        |rc: &RECT| pt.x >= rc.left && pt.x < rc.right && pt.y >= rc.top && pt.y < rc.bottom;
    let toolbar_action = ui
        .toolbar_hits
        .iter()
        .find(|(_, rc)| inside(rc))
        .map(|(action, _)| *action);
    if let Some(action) = toolbar_action {
        match action {
            ToolbarAction::CopyTsv => copy_tsv(hwnd, ui),
            ToolbarAction::ExportCsv => export_csv(ui),
        }
        return true;
    }
    if let Some((period, _)) = ui.usage_tab_hits.iter().find(|(_, rc)| inside(rc)) {
        ui.usage_period = *period;
        recompute_usage_rows(ui);
        ui.scroll = clamp_scroll(ui);
        return true;
    }
    if let Some((col, _)) = ui.speed_header_hits.iter().find(|(_, rc)| inside(rc)) {
        if ui.speed_col == *col {
            ui.speed_desc = !ui.speed_desc;
        } else {
            ui.speed_col = *col;
            ui.speed_desc = matches!(col, SpeedCol::Speed);
        }
        recompute_speed_rows(ui);
        return true;
    }
    if let Some((col, _)) = ui.usage_header_hits.iter().find(|(_, rc)| inside(rc)) {
        if ui.usage_col == *col {
            ui.usage_desc = !ui.usage_desc;
        } else {
            ui.usage_col = *col;
            ui.usage_desc = matches!(col, UsageCol::Tokens | UsageCol::Cost | UsageCol::Steps);
        }
        recompute_usage_rows(ui);
        return true;
    }
    if let Some((key, _)) = ui.model_row_hits.iter().find(|(_, rc)| inside(rc)) {
        if ui.expanded.contains(key) {
            ui.expanded.remove(key);
        } else {
            ui.expanded.insert(key.clone());
        }
        ui.scroll = clamp_scroll(ui);
        return true;
    }
    false
}

unsafe fn copy_tsv(hwnd: HWND, ui: &mut ReportUi) {
    let Some(view) = ui.view.as_ref() else {
        return;
    };
    let text = export_tsv(view);
    ui.status = Some(match copy_to_clipboard(hwnd, &text) {
        Ok(()) => "Copied TSV to clipboard".to_string(),
        Err(error) => format!("Copy failed: {error}"),
    });
}

unsafe fn export_csv(ui: &mut ReportUi) {
    let Some(view) = ui.view.as_ref() else {
        return;
    };
    let text = export_csv_text(view);
    ui.status = Some(match write_export_csv(&text) {
        Ok(path) => format!("Exported to {path}"),
        Err(error) => format!("Export failed: {error}"),
    });
}

unsafe fn copy_to_clipboard(owner: HWND, text: &str) -> Result<(), String> {
    let wide_text: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let bytes = wide_text.len() * std::mem::size_of::<u16>();
    if OpenClipboard(owner) == 0 {
        return Err("could not open clipboard".to_string());
    }
    if EmptyClipboard() == 0 {
        CloseClipboard();
        return Err("could not clear clipboard".to_string());
    }
    let handle = GlobalAlloc(GMEM_MOVEABLE, bytes);
    if handle.is_null() {
        CloseClipboard();
        return Err("could not allocate clipboard memory".to_string());
    }
    let ptr = GlobalLock(handle) as *mut u16;
    if ptr.is_null() {
        windows_sys::Win32::Foundation::GlobalFree(handle);
        CloseClipboard();
        return Err("could not lock clipboard memory".to_string());
    }
    std::ptr::copy_nonoverlapping(wide_text.as_ptr(), ptr, wide_text.len());
    GlobalUnlock(handle);
    if SetClipboardData(CF_UNICODETEXT, handle).is_null() {
        windows_sys::Win32::Foundation::GlobalFree(handle);
        CloseClipboard();
        return Err("could not set clipboard data".to_string());
    }
    CloseClipboard();
    Ok(())
}

fn write_export_csv(text: &str) -> Result<String, String> {
    let base = std::env::var_os("USERPROFILE")
        .map(PathBuf::from)
        .map(|home| {
            let downloads = home.join("Downloads");
            if downloads.is_dir() {
                downloads
            } else {
                home
            }
        })
        .or_else(|| std::env::var_os("LOCALAPPDATA").map(PathBuf::from))
        .ok_or_else(|| "no export directory found".to_string())?;
    let stamp = Local::now().format("%Y%m%d-%H%M%S");
    let mut path = base.join(format!("opencode-usage-{stamp}.csv"));
    let mut suffix = 1;
    while path.exists() {
        path = base.join(format!("opencode-usage-{stamp}-{suffix}.csv"));
        suffix += 1;
    }
    fs::write(&path, text).map_err(|e| e.to_string())?;
    Ok(path.display().to_string())
}

// ---------------------------------------------------------------------------
// Export formatting
// ---------------------------------------------------------------------------

fn csv_field(text: &str, delimiter: char) -> String {
    if text.contains(delimiter) || text.contains('"') || text.contains('\n') || text.contains('\r')
    {
        format!("\"{}\"", text.replace('"', "\"\""))
    } else {
        text.to_string()
    }
}

fn push_export_line(out: &mut String, fields: &[String], delimiter: char, newline: &str) {
    let row: Vec<String> = fields
        .iter()
        .map(|field| csv_field(field, delimiter))
        .collect();
    out.push_str(&row.join(&delimiter.to_string()));
    out.push_str(newline);
}

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_string()).collect()
}

fn export_delimited(view: &ReportView, delimiter: char, newline: &str) -> String {
    let mut out = String::new();
    if let Some(error) = &view.error {
        push_export_line(&mut out, &strings(&["Error", error]), delimiter, newline);
        return out;
    }

    push_export_line(
        &mut out,
        &strings(&["Token speed by model"]),
        delimiter,
        newline,
    );
    push_export_line(
        &mut out,
        &strings(&["Model", "Provider", "Token/s"]),
        delimiter,
        newline,
    );
    for speed in &view.speeds {
        push_export_line(
            &mut out,
            &[
                speed.model.clone(),
                speed.provider.clone(),
                format!("{:.2}", speed.tokens_per_s),
            ],
            delimiter,
            newline,
        );
    }
    out.push_str(newline);

    push_export_line(&mut out, &strings(&["Usage by period"]), delimiter, newline);
    push_export_line(
        &mut out,
        &strings(&[
            "Period",
            "Tokens",
            "Cost",
            "Sessions",
            "Steps",
            "Tool calls",
            "Tool succeeded",
            "Tool failed",
            "Tool unfinished",
        ]),
        delimiter,
        newline,
    );
    for period in &view.periods {
        let mut fields = vec![period.label.to_string()];
        if period.available {
            fields.extend([
                period.tokens.to_string(),
                format!("{:.6}", period.cost),
                period.sessions.to_string(),
                period.steps.to_string(),
            ]);
            match &period.tools {
                Some(tools) => fields.extend([
                    tools.calls.to_string(),
                    tools.succeeded.to_string(),
                    tools.failed.to_string(),
                    tools.unfinished.to_string(),
                ]),
                None => fields.extend(std::iter::repeat_n("—".to_string(), 4)),
            }
        } else {
            fields.extend(std::iter::repeat_n("—".to_string(), 8));
        }
        push_export_line(&mut out, &fields, delimiter, newline);
    }
    out.push_str(newline);

    push_export_line(&mut out, &strings(&["Usage by model"]), delimiter, newline);
    push_export_line(
        &mut out,
        &strings(&[
            "Model", "Provider", "Period", "Tokens", "Cost", "Steps", "Token/s",
        ]),
        delimiter,
        newline,
    );
    for model in &view.models {
        for (period_index, period_label) in ["Day", "Week", "Month", "Year"].iter().enumerate() {
            if model.tokens[period_index] == 0
                && model.cost[period_index] == 0.0
                && model.steps[period_index] == 0
            {
                continue;
            }
            push_export_line(
                &mut out,
                &[
                    model.model.clone(),
                    model.provider.clone(),
                    (*period_label).to_string(),
                    model.tokens[period_index].to_string(),
                    format!("{:.6}", model.cost[period_index]),
                    model.steps[period_index].to_string(),
                    model
                        .speed
                        .map(|speed| format!("{speed:.2}"))
                        .unwrap_or_default(),
                ],
                delimiter,
                newline,
            );
        }
    }
    out.push_str(newline);

    push_export_line(
        &mut out,
        &strings(&["Daily token history"]),
        delimiter,
        newline,
    );
    push_export_line(&mut out, &strings(&["Date", "Tokens"]), delimiter, newline);
    for (date, tokens) in &view.history_days {
        push_export_line(
            &mut out,
            &[date.clone(), tokens.to_string()],
            delimiter,
            newline,
        );
    }

    if !view.warnings.is_empty() {
        out.push_str(newline);
        push_export_line(
            &mut out,
            &strings(&["Warnings", "Message"]),
            delimiter,
            newline,
        );
        for warning in &view.warnings {
            push_export_line(&mut out, std::slice::from_ref(warning), delimiter, newline);
        }
    }
    out
}

fn export_tsv(view: &ReportView) -> String {
    export_delimited(view, '\t', "\n")
}

fn export_csv_text(view: &ReportView) -> String {
    export_delimited(view, ',', "\r\n")
}

// ---------------------------------------------------------------------------
// Layout + painting
// ---------------------------------------------------------------------------

fn max_scroll(ui: &ReportUi) -> i32 {
    let viewport = (ui.client_height - toolbar_height(ui.scale)).max(1);
    (ui.content_height - viewport).max(0)
}

fn clamp_scroll(ui: &ReportUi) -> i32 {
    if ui.content_height <= 0 {
        return ui.scroll.max(0);
    }
    ui.scroll.clamp(0, max_scroll(ui))
}

fn content_height(ui: &ReportUi, view: Option<&ReportView>) -> i32 {
    let Some(view) = view else {
        return 0;
    };
    if view.error.is_some() {
        return 0;
    }
    let l = Layout::for_scale(ui.scale);
    let charts = ChartMetrics::for_scale(ui.scale);
    let mut height = l.margin;

    let speed_rows = if ui.speed_rows.is_empty() {
        1
    } else {
        ui.speed_rows.len() as i32
    };
    height += l.section_h + l.sub_h + l.header_h + speed_rows * l.row_h;
    height += l.gap;

    let period_rows = view.periods.len().max(1) as i32;
    height += l.section_h + l.sub_h + l.header_h + period_rows * l.row_h;
    height += l.gap;

    // Tool reliability.
    height += l.section_h + l.sub_h + l.header_h + period_rows * l.row_h;
    height += l.gap;

    // Usage by model: heading, tabs, header, rows + expanded details.
    let usage_rows = if ui.usage_rows.is_empty() {
        1
    } else {
        ui.usage_rows.len() as i32
    };
    let expanded = ui
        .usage_rows
        .iter()
        .filter(|&&index| ui.expanded.contains(&view.models[index].key))
        .count() as i32;
    height += l.section_h
        + l.sub_h
        + l.tab_h
        + l.header_h
        + usage_rows * l.row_h
        + expanded * l.row_h * 2;
    height += l.gap;

    // Local history charts.
    height += l.section_h + l.sub_h + charts.total();

    if !view.warnings.is_empty() {
        height += l.gap + l.section_h + view.warnings.len() as i32 * l.row_h;
    }
    height += l.margin;
    height
}

unsafe fn paint(hwnd: HWND, ui: &mut ReportUi) {
    let mut ps: PAINTSTRUCT = std::mem::zeroed();
    let hdc = BeginPaint(hwnd, &mut ps);
    if hdc.is_null() {
        return;
    }
    let mut client: RECT = std::mem::zeroed();
    if GetClientRect(hwnd, &mut client) == 0 {
        EndPaint(hwnd, &ps);
        return;
    }
    let width = (client.right - client.left).max(1);
    let height = (client.bottom - client.top).max(1);
    ui.client_height = height;
    let view = ui.view.take();
    ui.content_height = content_height(ui, view.as_ref());
    ui.scroll = if view.is_some() {
        clamp_scroll(ui)
    } else {
        ui.scroll.max(0)
    };
    let scroll = ui.scroll;
    let max_scroll = max_scroll(ui);
    let toolbar_h = toolbar_height(ui.scale);

    let mem_dc = CreateCompatibleDC(hdc);
    let bitmap = CreateCompatibleBitmap(hdc, width, height);
    let using_mem = !mem_dc.is_null() && !bitmap.is_null();
    let old_bitmap = if using_mem {
        SelectObject(mem_dc, bitmap)
    } else {
        std::ptr::null_mut()
    };
    let target = if using_mem { mem_dc } else { hdc };
    FillRect(target, &client, ui.bg_brush);

    if ui.loading && view.is_none() {
        let content_rc = RECT {
            left: client.left,
            top: client.top + toolbar_h,
            right: client.right,
            bottom: client.bottom,
        };
        draw_text(
            target,
            "Loading token/s & usage…",
            ui.font_section,
            ui.palette.muted,
            content_rc,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
        );
    } else if let Some(view) = view.as_ref() {
        if let Some(error) = &view.error {
            let margin = Layout::for_scale(ui.scale).margin;
            let content_rc = RECT {
                left: client.left + margin,
                top: client.top + toolbar_h,
                right: client.right - margin,
                bottom: client.bottom,
            };
            draw_text(
                target,
                error,
                ui.font_section,
                ui.palette.error,
                content_rc,
                DT_CENTER | DT_VCENTER | DT_WORDBREAK | DT_NOPREFIX,
            );
        } else {
            draw_report(target, ui, view, width, toolbar_h, scroll);
        }
    }
    draw_toolbar(target, ui, width, toolbar_h);
    if max_scroll > 0 {
        draw_scrollbar(target, ui, width, height, toolbar_h, scroll, max_scroll);
    }

    if using_mem {
        BitBlt(hdc, 0, 0, width, height, mem_dc, 0, 0, SRCCOPY);
        SelectObject(mem_dc, old_bitmap);
        DeleteObject(bitmap);
    }
    if !mem_dc.is_null() {
        DeleteDC(mem_dc);
    }
    ui.view = view;
    EndPaint(hwnd, &ps);
}

unsafe fn draw_toolbar(
    hdc: windows_sys::Win32::Graphics::Gdi::HDC,
    ui: &mut ReportUi,
    width: i32,
    toolbar_h: i32,
) {
    ui.toolbar_hits.clear();
    let bar = RECT {
        left: 0,
        top: 0,
        right: width,
        bottom: toolbar_h,
    };
    FillRect(hdc, &bar, ui.bg_brush);
    let bottom_line = RECT {
        left: 0,
        top: toolbar_h - 1,
        right: width,
        bottom: toolbar_h,
    };
    FillRect(hdc, &bottom_line, ui.line_brush);

    let l = Layout::for_scale(ui.scale);
    let s = ui.scale;
    let gap = ((8.0 * s).round() as i32).max(4);
    let btn_w = ((98.0 * s).round() as i32).max(68);
    let btn_h = ((27.0 * s).round() as i32).max(20);
    let btn_top = ((toolbar_h - btn_h) / 2).max(2);
    let export_rect = RECT {
        left: (width - l.margin - btn_w).max(1),
        top: btn_top,
        right: (width - l.margin).max(2),
        bottom: btn_top + btn_h,
    };
    let copy_rect = RECT {
        left: (export_rect.left - gap - btn_w).max(1),
        top: btn_top,
        right: (export_rect.left - gap).max(2),
        bottom: btn_top + btn_h,
    };
    draw_button(hdc, ui, copy_rect, "Copy TSV");
    draw_button(hdc, ui, export_rect, "Export CSV");
    ui.toolbar_hits.push((ToolbarAction::CopyTsv, copy_rect));
    ui.toolbar_hits
        .push((ToolbarAction::ExportCsv, export_rect));

    let title_right = (copy_rect.left - gap * 2).max(l.margin + 40);
    let title_rect = RECT {
        left: l.margin,
        top: 0,
        right: title_right,
        bottom: toolbar_h,
    };
    draw_text(
        hdc,
        "OpenCode token/s & usage",
        ui.font_section,
        ui.palette.text,
        title_rect,
        DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX,
    );
    let hint_left = (l.margin + (225.0 * s).round() as i32).max(1);
    let hint_right = copy_rect.left - gap;
    if hint_right > hint_left + 20 {
        let (hint, color) = match &ui.status {
            Some(status) => (status.as_str(), ui.palette.text),
            None => (
                "Click headers to sort · Click a model row to expand",
                ui.palette.muted,
            ),
        };
        let hint_rect = RECT {
            left: hint_left,
            top: 0,
            right: hint_right,
            bottom: toolbar_h,
        };
        draw_text(
            hdc,
            hint,
            ui.font_header,
            color,
            hint_rect,
            DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_RIGHT | DT_NOPREFIX,
        );
    }
}

unsafe fn draw_button(
    hdc: windows_sys::Win32::Graphics::Gdi::HDC,
    ui: &ReportUi,
    rect: RECT,
    label: &str,
) {
    FillRect(hdc, &rect, ui.button_brush);
    draw_border(hdc, &rect, ui.button_border_brush);
    draw_text(
        hdc,
        label,
        ui.font_body,
        ui.palette.text,
        rect,
        DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
    );
}

unsafe fn draw_border(hdc: windows_sys::Win32::Graphics::Gdi::HDC, rect: &RECT, brush: HBRUSH) {
    let top = RECT {
        left: rect.left,
        top: rect.top,
        right: rect.right,
        bottom: rect.top + 1,
    };
    let bottom = RECT {
        left: rect.left,
        top: rect.bottom - 1,
        right: rect.right,
        bottom: rect.bottom,
    };
    let left = RECT {
        left: rect.left,
        top: rect.top,
        right: rect.left + 1,
        bottom: rect.bottom,
    };
    let right = RECT {
        left: rect.right - 1,
        top: rect.top,
        right: rect.right,
        bottom: rect.bottom,
    };
    for edge in [top, bottom, left, right] {
        FillRect(hdc, &edge, brush);
    }
}

unsafe fn draw_report(
    hdc: windows_sys::Win32::Graphics::Gdi::HDC,
    ui: &mut ReportUi,
    view: &ReportView,
    width: i32,
    toolbar_h: i32,
    scroll: i32,
) {
    ui.speed_header_hits.clear();
    ui.usage_tab_hits.clear();
    ui.usage_header_hits.clear();
    ui.model_row_hits.clear();

    let l = Layout::for_scale(ui.scale);
    let pad = ((8.0 * ui.scale).round() as i32).max(2);
    let scroll_reserve = ((16.0 * ui.scale).round() as i32).max(8);
    let left = l.margin;
    let right = (width - l.margin - scroll_reserve).max(left + 1);
    let content_w = right - left;
    let mut y = toolbar_h + l.margin - scroll;
    let cell_flags = DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX;

    // Token/s by model.
    y = draw_section_heading(
        hdc,
        ui,
        "Token speed by model",
        "Weighted average generation speed from completed assistant steps.",
        left,
        right,
        y,
    );
    let speed_cols = [0.0, 0.52, 0.78, 1.0];
    let speed_labels = [
        header_label("Model", ui.speed_col == SpeedCol::Model, ui.speed_desc),
        header_label(
            "Provider",
            ui.speed_col == SpeedCol::Provider,
            ui.speed_desc,
        ),
        header_label("Token/s", ui.speed_col == SpeedCol::Speed, ui.speed_desc),
    ];
    draw_table_header(
        hdc,
        ui,
        left,
        content_w,
        y,
        &speed_cols,
        &speed_labels,
        &[false, false, true],
    );
    for (index, col) in [SpeedCol::Model, SpeedCol::Provider, SpeedCol::Speed]
        .into_iter()
        .enumerate()
    {
        let rc = cell_rect(left, content_w, &speed_cols, index, y, l.header_h, pad);
        ui.speed_header_hits.push((col, rc));
    }
    y += l.header_h;
    if ui.speed_rows.is_empty() {
        let row = RECT {
            left,
            top: y,
            right,
            bottom: y + l.row_h,
        };
        let note = view.speed_note.as_deref().unwrap_or("No token speed data.");
        draw_text(hdc, note, ui.font_body, ui.palette.muted, row, cell_flags);
        y += l.row_h;
    } else {
        for &index in &ui.speed_rows {
            let speed = &view.speeds[index];
            let row_top = y;
            draw_cell(
                hdc,
                ui,
                &speed.model,
                ui.font_body,
                ui.palette.text,
                left,
                content_w,
                &speed_cols,
                0,
                row_top,
                l.row_h,
                pad,
                false,
            );
            draw_cell(
                hdc,
                ui,
                &speed.provider,
                ui.font_body,
                ui.palette.muted,
                left,
                content_w,
                &speed_cols,
                1,
                row_top,
                l.row_h,
                pad,
                false,
            );
            draw_cell(
                hdc,
                ui,
                &oc::fmt_speed(speed.tokens_per_s),
                ui.font_body,
                ui.palette.text,
                left,
                content_w,
                &speed_cols,
                2,
                row_top,
                l.row_h,
                pad,
                true,
            );
            y += l.row_h;
            draw_separator(hdc, ui, left, right, y);
        }
    }
    y += l.gap;

    // Usage totals by period.
    y = draw_section_heading(
        hdc,
        ui,
        "Usage by period",
        "Totals for the current local day, week (Monday start), month, and year.",
        left,
        right,
        y,
    );
    let period_cols = [0.0, 0.24, 0.48, 0.66, 0.84, 1.0];
    draw_table_header(
        hdc,
        ui,
        left,
        content_w,
        y,
        &period_cols,
        &["Period", "Tokens", "Cost", "Sessions", "Steps"],
        &[false, true, true, true, true],
    );
    y += l.header_h;
    if view.periods.is_empty() {
        let row = RECT {
            left,
            top: y,
            right,
            bottom: y + l.row_h,
        };
        draw_text(
            hdc,
            "No usage data.",
            ui.font_body,
            ui.palette.muted,
            row,
            cell_flags,
        );
        y += l.row_h;
    } else {
        for period in &view.periods {
            let row_top = y;
            let cells = if period.available {
                [
                    period.label.to_string(),
                    oc::fmt_tokens(period.tokens),
                    oc::fmt_money(period.cost),
                    period.sessions.to_string(),
                    period.steps.to_string(),
                ]
            } else {
                [
                    period.label.to_string(),
                    "—".to_string(),
                    "—".to_string(),
                    "—".to_string(),
                    "—".to_string(),
                ]
            };
            for (index, text) in cells.iter().enumerate() {
                draw_cell(
                    hdc,
                    ui,
                    text,
                    ui.font_body,
                    ui.palette.text,
                    left,
                    content_w,
                    &period_cols,
                    index,
                    row_top,
                    l.row_h,
                    pad,
                    index != 0,
                );
            }
            y += l.row_h;
            draw_separator(hdc, ui, left, right, y);
        }
    }
    y += l.gap;

    // Tool reliability.
    y = draw_section_heading(
        hdc,
        ui,
        "Tool reliability",
        "Tool call outcomes reported for each period.",
        left,
        right,
        y,
    );
    let tool_cols = [0.0, 0.20, 0.40, 0.57, 0.72, 0.86, 1.0];
    draw_table_header(
        hdc,
        ui,
        left,
        content_w,
        y,
        &tool_cols,
        &[
            "Period",
            "Calls",
            "Succeeded",
            "Failed",
            "Unfinished",
            "Success",
        ],
        &[false, true, true, true, true, true],
    );
    y += l.header_h;
    if view.periods.is_empty() {
        let row = RECT {
            left,
            top: y,
            right,
            bottom: y + l.row_h,
        };
        draw_text(
            hdc,
            "No tool data.",
            ui.font_body,
            ui.palette.muted,
            row,
            cell_flags,
        );
        y += l.row_h;
    } else {
        for period in &view.periods {
            let row_top = y;
            let cells = match &period.tools {
                Some(tools) => {
                    let success = if tools.calls > 0 {
                        format!(
                            "{:.1}%",
                            tools.succeeded as f64 / tools.calls as f64 * 100.0
                        )
                    } else {
                        "—".to_string()
                    };
                    [
                        period.label.to_string(),
                        tools.calls.to_string(),
                        tools.succeeded.to_string(),
                        tools.failed.to_string(),
                        tools.unfinished.to_string(),
                        success,
                    ]
                }
                None => [
                    period.label.to_string(),
                    "—".to_string(),
                    "—".to_string(),
                    "—".to_string(),
                    "—".to_string(),
                    "—".to_string(),
                ],
            };
            for (index, text) in cells.iter().enumerate() {
                draw_cell(
                    hdc,
                    ui,
                    text,
                    ui.font_body,
                    ui.palette.text,
                    left,
                    content_w,
                    &tool_cols,
                    index,
                    row_top,
                    l.row_h,
                    pad,
                    index != 0,
                );
            }
            y += l.row_h;
            draw_separator(hdc, ui, left, right, y);
        }
    }
    y += l.gap;

    // Per-model usage with selected period, cost, and expandable rows.
    y = draw_section_heading(
        hdc,
        ui,
        "Usage by model",
        "Tokens, cost, and steps per model for the selected period. Click headers to sort, rows to expand.",
        left,
        right,
        y,
    );
    let tab_labels = ["Day", "Week", "Month", "Year"];
    let tab_width = ((72.0 * ui.scale).round() as i32).max(52);
    let tab_gap = ((6.0 * ui.scale).round() as i32).max(2);
    let mut tab_x = left;
    for (index, label) in tab_labels.iter().enumerate() {
        let rc = RECT {
            left: tab_x,
            top: y + 2,
            right: tab_x + tab_width,
            bottom: y + l.tab_h - 2,
        };
        let active = index == ui.usage_period;
        FillRect(
            hdc,
            &rc,
            if active {
                ui.accent_brush
            } else {
                ui.button_brush
            },
        );
        if !active {
            draw_border(hdc, &rc, ui.button_border_brush);
        }
        let active_text = if ui.dark {
            ui.palette.bg
        } else {
            rgb(255, 255, 255)
        };
        draw_text(
            hdc,
            label,
            ui.font_header,
            if active { active_text } else { ui.palette.text },
            rc,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
        );
        ui.usage_tab_hits.push((index, rc));
        tab_x += tab_width + tab_gap;
    }
    y += l.tab_h;

    let model_cols = [0.0, 0.34, 0.52, 0.73, 0.86, 1.0];
    let usage_labels = [
        header_label("Model", ui.usage_col == UsageCol::Model, ui.usage_desc),
        header_label(
            "Provider",
            ui.usage_col == UsageCol::Provider,
            ui.usage_desc,
        ),
        header_label("Tokens", ui.usage_col == UsageCol::Tokens, ui.usage_desc),
        header_label("Cost", ui.usage_col == UsageCol::Cost, ui.usage_desc),
        header_label("Steps", ui.usage_col == UsageCol::Steps, ui.usage_desc),
    ];
    draw_table_header(
        hdc,
        ui,
        left,
        content_w,
        y,
        &model_cols,
        &usage_labels,
        &[false, false, true, true, true],
    );
    for (index, col) in [
        UsageCol::Model,
        UsageCol::Provider,
        UsageCol::Tokens,
        UsageCol::Cost,
        UsageCol::Steps,
    ]
    .into_iter()
    .enumerate()
    {
        let rc = cell_rect(left, content_w, &model_cols, index, y, l.header_h, pad);
        ui.usage_header_hits.push((col, rc));
    }
    y += l.header_h;
    if ui.usage_rows.is_empty() {
        let row = RECT {
            left,
            top: y,
            right,
            bottom: y + l.row_h,
        };
        draw_text(
            hdc,
            "No model usage in this period.",
            ui.font_body,
            ui.palette.muted,
            row,
            cell_flags,
        );
        y += l.row_h;
    } else {
        let period = ui.usage_period.min(3);
        for &index in &ui.usage_rows {
            let model = &view.models[index];
            let row_top = y;
            let expanded = ui.expanded.contains(&model.key);
            let cells = [
                format!("{} {}", if expanded { "▾" } else { "▸" }, model.model),
                model.provider.clone(),
                if model.tokens[period] == 0 {
                    "—".to_string()
                } else {
                    oc::fmt_tokens(model.tokens[period])
                },
                if model.cost[period] == 0.0 {
                    "—".to_string()
                } else {
                    oc::fmt_money(model.cost[period])
                },
                if model.steps[period] == 0 {
                    "—".to_string()
                } else {
                    model.steps[period].to_string()
                },
            ];
            for (cell_index, text) in cells.iter().enumerate() {
                draw_cell(
                    hdc,
                    ui,
                    text,
                    ui.font_body,
                    if cell_index == 0 {
                        ui.palette.text
                    } else if cell_index == 1 {
                        ui.palette.muted
                    } else {
                        ui.palette.text
                    },
                    left,
                    content_w,
                    &model_cols,
                    cell_index,
                    row_top,
                    l.row_h,
                    pad,
                    cell_index >= 2,
                );
            }
            ui.model_row_hits.push((
                model.key.clone(),
                RECT {
                    left,
                    top: row_top,
                    right,
                    bottom: row_top + l.row_h,
                },
            ));
            y += l.row_h;
            if expanded {
                let line1 = format!(
                    "Day {}  ·  Week {}",
                    token_cost(model.tokens[0], model.cost[0]),
                    token_cost(model.tokens[1], model.cost[1]),
                );
                let speed_part = model
                    .speed
                    .map(|speed| format!("  ·  Speed {}", oc::fmt_speed(speed)))
                    .unwrap_or_default();
                let line2 = format!(
                    "Month {}  ·  Year {}{}",
                    token_cost(model.tokens[2], model.cost[2]),
                    token_cost(model.tokens[3], model.cost[3]),
                    speed_part,
                );
                let detail1 = RECT {
                    left: left + pad * 2,
                    top: y,
                    right,
                    bottom: y + l.row_h,
                };
                let detail2 = RECT {
                    left: left + pad * 2,
                    top: y + l.row_h,
                    right,
                    bottom: y + l.row_h * 2,
                };
                draw_text(
                    hdc,
                    &line1,
                    ui.font_header,
                    ui.palette.muted,
                    detail1,
                    cell_flags,
                );
                draw_text(
                    hdc,
                    &line2,
                    ui.font_header,
                    ui.palette.muted,
                    detail2,
                    cell_flags,
                );
                y += l.row_h * 2;
            }
            draw_separator(hdc, ui, left, right, y);
        }
    }
    y += l.gap;

    y = draw_history_section(hdc, ui, view, left, right, y);
    if !view.warnings.is_empty() {
        y += l.gap;
        let title_rc = RECT {
            left,
            top: y,
            right,
            bottom: y + l.section_h,
        };
        draw_text(
            hdc,
            "Warnings",
            ui.font_section,
            ui.palette.warn,
            title_rc,
            cell_flags,
        );
        y += l.section_h;
        for warning in &view.warnings {
            let row = RECT {
                left,
                top: y,
                right,
                bottom: y + l.row_h,
            };
            draw_text(hdc, warning, ui.font_body, ui.palette.warn, row, cell_flags);
            y += l.row_h;
        }
    }
}

fn token_cost(tokens: u64, cost: f64) -> String {
    let tokens = if tokens == 0 {
        "0".to_string()
    } else {
        oc::fmt_tokens(tokens)
    };
    format!("{tokens} ({})", oc::fmt_money(cost))
}

fn header_label(label: &str, active: bool, desc: bool) -> String {
    if active {
        format!("{label} {}", if desc { "▼" } else { "▲" })
    } else {
        label.to_string()
    }
}

unsafe fn draw_history_section(
    hdc: windows_sys::Win32::Graphics::Gdi::HDC,
    ui: &ReportUi,
    view: &ReportView,
    left: i32,
    right: i32,
    y: i32,
) -> i32 {
    let mut y = draw_section_heading(
        hdc,
        ui,
        "Local history",
        "Recorded locally while the widget runs (last 30 days plus recent token/s samples).",
        left,
        right,
        y,
    );
    let charts = ChartMetrics::for_scale(ui.scale);
    let cell_flags = DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX;
    let plot_w = (right - left).max(1);

    // Tokens per day bars.
    let total: u64 = view.history_days.iter().map(|(_, tokens)| *tokens).sum();
    let max_day = view
        .history_days
        .iter()
        .map(|(_, tokens)| *tokens)
        .max()
        .unwrap_or(0);
    let label_rc = RECT {
        left,
        top: y,
        right,
        bottom: y + charts.label_h,
    };
    draw_text(
        hdc,
        &format!(
            "Tokens per day · last 30 days · total {}",
            oc::fmt_tokens(total)
        ),
        ui.font_header,
        ui.palette.muted,
        label_rc,
        cell_flags,
    );
    if max_day > 0 {
        let max_rc = RECT {
            left,
            top: y,
            right,
            bottom: y + charts.label_h,
        };
        draw_text(
            hdc,
            &format!("max {}", oc::fmt_tokens(max_day)),
            ui.font_header,
            ui.palette.muted,
            max_rc,
            DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_RIGHT | DT_NOPREFIX,
        );
    }
    y += charts.label_h;
    let plot_top = y;
    let baseline = y + charts.day_h - 1;
    let grid = RECT {
        left,
        top: plot_top,
        right,
        bottom: plot_top + 1,
    };
    FillRect(hdc, &grid, ui.grid_brush);
    let axis = RECT {
        left,
        top: baseline,
        right,
        bottom: baseline + 1,
    };
    FillRect(hdc, &axis, ui.line_brush);
    let day_count = view.history_days.len().max(1) as i32;
    let gap = ((2.0 * ui.scale).round() as i32).max(1);
    let usable_h = (charts.day_h - 3).max(1) as f64;
    for (index, (_, tokens)) in view.history_days.iter().enumerate() {
        if *tokens == 0 || max_day == 0 {
            continue;
        }
        let slot_left = left + (plot_w as f64 * index as f64 / day_count as f64).round() as i32;
        let slot_right =
            left + (plot_w as f64 * (index + 1) as f64 / day_count as f64).round() as i32;
        let bar_left = slot_left + gap / 2;
        let bar_right = (slot_right - gap).max(bar_left + 1);
        let bar_height = ((*tokens as f64 / max_day as f64) * usable_h).round() as i32;
        let bar = RECT {
            left: bar_left,
            top: baseline - bar_height.max(1),
            right: bar_right,
            bottom: baseline,
        };
        FillRect(hdc, &bar, ui.accent_brush);
    }
    y += charts.day_h;
    let axis_rc = RECT {
        left,
        top: y,
        right,
        bottom: y + charts.axis_h,
    };
    draw_text(
        hdc,
        &day_axis_label(view.history_days.first().map(|(date, _)| date.as_str())),
        ui.font_header,
        ui.palette.muted,
        axis_rc,
        cell_flags,
    );
    draw_text(
        hdc,
        &day_axis_label(view.history_days.last().map(|(date, _)| date.as_str())),
        ui.font_header,
        ui.palette.muted,
        axis_rc,
        DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_RIGHT | DT_NOPREFIX,
    );
    y += charts.axis_h + charts.gap;

    // Recent token/s line chart.
    let speed_max = view
        .history_speed
        .iter()
        .map(|point| point.tok_per_s)
        .fold(0.0_f64, f64::max);
    let speed_label = match view.history_speed.last() {
        Some(last) => format!(
            "Token/s · recent samples · last {} · max {}",
            oc::fmt_speed(last.tok_per_s),
            oc::fmt_speed(speed_max)
        ),
        None => "Token/s · recent samples".to_string(),
    };
    let speed_label_rc = RECT {
        left,
        top: y,
        right,
        bottom: y + charts.label_h,
    };
    draw_text(
        hdc,
        &speed_label,
        ui.font_header,
        ui.palette.muted,
        speed_label_rc,
        cell_flags,
    );
    y += charts.label_h;
    let plot_top = y;
    let baseline = y + charts.speed_h - 1;
    let grid = RECT {
        left,
        top: plot_top,
        right,
        bottom: plot_top + 1,
    };
    FillRect(hdc, &grid, ui.grid_brush);
    let axis = RECT {
        left,
        top: baseline,
        right,
        bottom: baseline + 1,
    };
    FillRect(hdc, &axis, ui.line_brush);
    if view.history_speed.len() >= 2 {
        let max_speed = speed_max.max(1.0);
        let usable_h = (charts.speed_h - 4).max(1) as f64;
        let points: Vec<POINT> = view
            .history_speed
            .iter()
            .enumerate()
            .map(|(index, point)| {
                let x = left
                    + (plot_w as f64 * index as f64 / (view.history_speed.len() - 1) as f64).round()
                        as i32;
                let y = baseline - ((point.tok_per_s / max_speed) * usable_h).round() as i32;
                POINT { x, y }
            })
            .collect();
        let pen_width = ((1.5 * ui.scale).round() as i32).max(1);
        let pen = CreatePen(PS_SOLID, pen_width, ui.palette.accent);
        if !pen.is_null() {
            let old = SelectObject(hdc, pen);
            Polyline(hdc, points.as_ptr(), points.len() as i32);
            SelectObject(hdc, old);
            DeleteObject(pen);
        }
    } else {
        let note_rc = RECT {
            left: left + 8,
            top: plot_top,
            right,
            bottom: baseline,
        };
        draw_text(
            hdc,
            "Collecting speed samples…",
            ui.font_body,
            ui.palette.muted,
            note_rc,
            cell_flags,
        );
    }
    y += charts.speed_h;
    let axis_rc = RECT {
        left,
        top: y,
        right,
        bottom: y + charts.speed_axis_h,
    };
    draw_text(
        hdc,
        &time_axis_label(view.history_speed.first().map(|point| point.at_ms)),
        ui.font_header,
        ui.palette.muted,
        axis_rc,
        cell_flags,
    );
    draw_text(
        hdc,
        &time_axis_label(view.history_speed.last().map(|point| point.at_ms)),
        ui.font_header,
        ui.palette.muted,
        axis_rc,
        DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_RIGHT | DT_NOPREFIX,
    );
    y + charts.speed_axis_h
}

fn day_axis_label(date: Option<&str>) -> String {
    let Some(date) = date else {
        return String::new();
    };
    NaiveDate::parse_from_str(date, "%Y-%m-%d")
        .map(|parsed| parsed.format("%b %-d").to_string())
        .unwrap_or_else(|_| date.to_string())
}

fn time_axis_label(ms: Option<i64>) -> String {
    ms.and_then(|ms| Local.timestamp_millis_opt(ms).single())
        .map(|datetime| datetime.format("%H:%M").to_string())
        .unwrap_or_default()
}

unsafe fn draw_scrollbar(
    hdc: windows_sys::Win32::Graphics::Gdi::HDC,
    ui: &ReportUi,
    width: i32,
    height: i32,
    toolbar_h: i32,
    scroll: i32,
    max_scroll: i32,
) {
    let s = ui.scale;
    let bar_w = ((8.0 * s).round() as i32).max(4);
    let x = width - bar_w - ((6.0 * s).round() as i32).max(3);
    let top = toolbar_h + ((6.0 * s).round() as i32).max(2);
    let bottom = height - ((6.0 * s).round() as i32).max(2);
    let track_h = bottom - top;
    if track_h <= 0 {
        return;
    }
    let track = RECT {
        left: x,
        top,
        right: x + bar_w,
        bottom,
    };
    FillRect(hdc, &track, ui.track_brush);

    let viewport = (height - toolbar_h).max(1) as f64;
    let content = viewport + max_scroll as f64;
    let thumb_h = ((track_h as f64) * (viewport / content).clamp(0.0, 1.0))
        .round()
        .max((24.0 * s).round())
        .min(track_h as f64) as i32;
    let travel = (track_h - thumb_h).max(1) as f64;
    let frac = if max_scroll > 0 {
        (scroll as f64 / max_scroll as f64).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let thumb_top = top + (frac * travel).round() as i32;
    let thumb = RECT {
        left: x,
        top: thumb_top,
        right: x + bar_w,
        bottom: thumb_top + thumb_h,
    };
    FillRect(hdc, &thumb, ui.thumb_brush);
}

unsafe fn draw_section_heading(
    hdc: windows_sys::Win32::Graphics::Gdi::HDC,
    ui: &ReportUi,
    title: &str,
    subtitle: &str,
    left: i32,
    right: i32,
    mut y: i32,
) -> i32 {
    let l = Layout::for_scale(ui.scale);
    let title_rc = RECT {
        left,
        top: y,
        right,
        bottom: y + l.section_h,
    };
    draw_text(
        hdc,
        title,
        ui.font_section,
        ui.palette.text,
        title_rc,
        DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX,
    );
    y += l.section_h;
    let subtitle_rc = RECT {
        left,
        top: y,
        right,
        bottom: y + l.sub_h,
    };
    draw_text(
        hdc,
        subtitle,
        ui.font_body,
        ui.palette.muted,
        subtitle_rc,
        DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX,
    );
    y + l.sub_h
}

#[allow(clippy::too_many_arguments)]
unsafe fn draw_table_header<S: AsRef<str>>(
    hdc: windows_sys::Win32::Graphics::Gdi::HDC,
    ui: &ReportUi,
    left: i32,
    content_w: i32,
    y: i32,
    cols: &[f64],
    labels: &[S],
    right_align: &[bool],
) {
    let l = Layout::for_scale(ui.scale);
    let pad = ((8.0 * ui.scale).round() as i32).max(2);
    for (index, label) in labels.iter().enumerate() {
        let align_right = right_align.get(index).copied().unwrap_or(false);
        draw_cell(
            hdc,
            ui,
            label.as_ref(),
            ui.font_header,
            ui.palette.muted,
            left,
            content_w,
            cols,
            index,
            y,
            l.header_h,
            pad,
            align_right,
        );
    }
}

fn cell_rect(
    left: i32,
    content_w: i32,
    cols: &[f64],
    index: usize,
    top: i32,
    height: i32,
    pad: i32,
) -> RECT {
    if index + 1 >= cols.len() {
        return RECT {
            left,
            top,
            right: left,
            bottom: top + height,
        };
    }
    let x0 = left + (content_w as f64 * cols[index]).round() as i32;
    let x1 = left + (content_w as f64 * cols[index + 1]).round() as i32;
    RECT {
        left: x0 + pad,
        top,
        right: (x1 - pad).max(x0 + pad + 1),
        bottom: top + height,
    }
}

#[allow(clippy::too_many_arguments)]
unsafe fn draw_cell(
    hdc: windows_sys::Win32::Graphics::Gdi::HDC,
    _ui: &ReportUi,
    text: &str,
    font: HFONT,
    color: COLORREF,
    left: i32,
    content_w: i32,
    cols: &[f64],
    index: usize,
    top: i32,
    height: i32,
    pad: i32,
    right_align: bool,
) {
    let rect = cell_rect(left, content_w, cols, index, top, height, pad);
    let mut flags = DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX;
    if right_align {
        flags |= DT_RIGHT;
    }
    draw_text(hdc, text, font, color, rect, flags);
}

unsafe fn draw_separator(
    hdc: windows_sys::Win32::Graphics::Gdi::HDC,
    ui: &ReportUi,
    left: i32,
    right: i32,
    y: i32,
) {
    let rc = RECT {
        left,
        top: y - 1,
        right,
        bottom: y,
    };
    FillRect(hdc, &rc, ui.line_brush);
}

unsafe fn draw_text(
    hdc: windows_sys::Win32::Graphics::Gdi::HDC,
    text: &str,
    font: HFONT,
    color: COLORREF,
    mut rect: RECT,
    flags: u32,
) {
    if text.is_empty() || font.is_null() {
        return;
    }
    let wide_text = wide(text);
    let old = SelectObject(hdc, font);
    SetBkMode(hdc, TRANSPARENT as i32);
    SetTextColor(hdc, color);
    DrawTextW(
        hdc,
        wide_text.as_ptr(),
        wide_text.len() as i32 - 1,
        &mut rect,
        flags,
    );
    SelectObject(hdc, old);
}

unsafe fn make_font(px: i32, weight: i32) -> HFONT {
    let mut logfont: LOGFONTW = std::mem::zeroed();
    logfont.lfHeight = -px.clamp(8, 72);
    logfont.lfWeight = weight;
    logfont.lfCharSet = DEFAULT_CHARSET;
    logfont.lfQuality = CLEARTYPE_QUALITY;
    let mut face = [0u16; 32];
    for (index, unit) in FONT_FACE.encode_utf16().take(31).enumerate() {
        face[index] = unit;
    }
    logfont.lfFaceName = face;
    CreateFontIndirectW(&logfont)
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::oc::{
        ModelRef, ModelSpeed, ModelUsage, PeriodUsage, Stats, Tokens, ToolSummary, ToolTotals,
    };

    fn stats(tokens_output: u64, cost: f64, sessions: u64, steps: u64) -> Stats {
        Stats {
            sessions,
            steps,
            tokens: Tokens {
                output: tokens_output,
                ..Default::default()
            },
            cost,
            tools: ToolSummary {
                totals: ToolTotals {
                    calls: 10,
                    succeeded: 9,
                    failed: 1,
                    unfinished: 0,
                },
            },
            ..Default::default()
        }
    }

    fn model_usage(
        provider: &str,
        id: &str,
        variant: Option<&str>,
        tokens: u64,
        cost: f64,
        steps: u64,
    ) -> ModelUsage {
        ModelUsage {
            model: ModelRef {
                id: id.to_string(),
                provider_id: provider.to_string(),
                variant: variant.map(str::to_string),
            },
            steps,
            tokens: Tokens {
                input: tokens,
                ..Default::default()
            },
            cost,
        }
    }

    fn sample_report() -> oc::StatsReport {
        let mut day = stats(10_000, 0.05, 1, 2);
        day.models = vec![model_usage(
            "opencode-go",
            "glm-5.3",
            Some("default"),
            10_000,
            0.05,
            2,
        )];
        let mut year = stats(50_000, 0.25, 4, 9);
        year.models = vec![
            model_usage("opencode-go", "glm-5.3", Some("default"), 30_000, 0.15, 5),
            model_usage("opencode", "deepseek-v4.1-flash", None, 20_000, 0.10, 4),
        ];
        oc::StatsReport {
            periods: vec![
                PeriodUsage {
                    label: "Day",
                    stats: Some(day),
                    error: None,
                },
                PeriodUsage {
                    label: "Week",
                    stats: Some(stats(0, 0.0, 0, 0)),
                    error: None,
                },
                PeriodUsage {
                    label: "Month",
                    stats: None,
                    error: Some("boom".into()),
                },
                PeriodUsage {
                    label: "Year",
                    stats: Some(year),
                    error: None,
                },
            ],
            speeds: vec![ModelSpeed {
                model: ModelRef {
                    id: "glm-5.3".into(),
                    provider_id: "opencode-go".into(),
                    variant: Some("default".into()),
                },
                tokens_per_s: 103.4,
            }],
            speed_error: None,
            error: None,
        }
    }

    #[test]
    fn view_summarizes_speed_periods_cost_tools_and_models() {
        let mut history = History::default();
        let today = Local::now().date_naive();
        let history_report = crate::oc::StatsReport {
            periods: Vec::new(),
            speeds: Vec::new(),
            speed_error: None,
            error: None,
        };
        let view = build_view(&history_report, &history);
        assert_eq!(view.history_days.len(), 30);
        assert_eq!(
            view.history_days.last().unwrap().0,
            today.format("%Y-%m-%d").to_string()
        );

        let report = sample_report();
        let view = build_view(&report, &history);
        assert!(view.error.is_none());
        assert_eq!(view.speeds.len(), 1);
        assert!((view.speeds[0].tokens_per_s - 103.4).abs() < 0.001);
        assert_eq!(view.periods.len(), 4);
        assert_eq!(view.periods[0].tokens, 10_000);
        assert_eq!(view.periods[0].tools.as_ref().unwrap().calls, 10);
        assert!(!view.periods[2].available);
        assert_eq!(view.warnings.len(), 1);
        assert!(view.warnings[0].starts_with("Month:"));

        // Models carry per-period tokens, cost, steps, and speed.
        let glm = view
            .models
            .iter()
            .find(|model| model.model == "glm-5.3")
            .unwrap();
        assert_eq!(glm.tokens, [10_000, 0, 0, 30_000]);
        assert!((glm.cost[0] - 0.05).abs() < 1e-9);
        assert!((glm.cost[3] - 0.15).abs() < 1e-9);
        assert_eq!(glm.steps, [2, 0, 0, 5]);
        assert_eq!(glm.speed, Some(103.4));
        let deepseek = view
            .models
            .iter()
            .find(|model| model.model == "deepseek-v4.1-flash")
            .unwrap();
        assert!(deepseek.speed.is_none());
        // The report day total overwrites the history entry for today.
        assert_eq!(view.history_days.last().unwrap().1, 10_000);
        history.record(&Local::now(), Some(&stats(1, 0.0, 1, 1)), Some(50.0));
        assert_eq!(history.speed.len(), 1);
    }

    #[test]
    fn view_shows_offline_error_and_empty_speed_note() {
        let report = oc::StatsReport {
            periods: Vec::new(),
            speeds: Vec::new(),
            speed_error: None,
            error: Some("OpenCode service offline".into()),
        };
        let view = build_view(&report, &History::default());
        assert_eq!(view.error.as_deref(), Some("OpenCode service offline"));

        let report = oc::StatsReport {
            error: None,
            ..report
        };
        let view = build_view(&report, &History::default());
        assert!(view.error.is_none());
        assert!(view
            .speed_note
            .as_deref()
            .unwrap()
            .contains("No completed assistant steps"));
    }

    #[test]
    fn sorting_speed_and_usage_rows() {
        let view = build_view(&sample_report(), &History::default());
        let by_speed = sorted_speed_rows(&view, SpeedCol::Speed, true);
        assert_eq!(by_speed, vec![0]);
        let by_model = sorted_speed_rows(&view, SpeedCol::Model, false);
        assert_eq!(by_model, vec![0]);

        let by_year = sorted_usage_rows(&view, 3, UsageCol::Tokens, true);
        assert_eq!(view.models[by_year[0]].model, "glm-5.3");
        let by_cost_asc = sorted_usage_rows(&view, 3, UsageCol::Cost, false);
        assert_eq!(view.models[by_cost_asc[0]].model, "deepseek-v4.1-flash");
        let by_steps = sorted_usage_rows(&view, 3, UsageCol::Steps, true);
        assert_eq!(view.models[by_steps[0]].model, "glm-5.3");
        let day_only = sorted_usage_rows(&view, 0, UsageCol::Tokens, true);
        assert_eq!(day_only.len(), 1);
        assert_eq!(view.models[day_only[0]].model, "glm-5.3");
    }

    #[test]
    fn exports_include_sections_raw_values_and_csv_quoting() {
        let mut view = build_view(&sample_report(), &History::default());
        let glm = view
            .models
            .iter_mut()
            .find(|model| model.model == "glm-5.3")
            .unwrap();
        glm.model = "glm,5.3".to_string();
        let tsv = export_tsv(&view);
        assert!(tsv.contains("Token speed by model\nModel\tProvider\tToken/s"));
        assert!(tsv.contains("glm-5.3\topencode-go\t103.40"));
        assert!(tsv.contains("Day\t10000\t0.050000\t1\t2\t10\t9\t1\t0"));
        assert!(tsv.contains("Usage by model"));
        assert!(tsv.contains("Daily token history\nDate\tTokens"));
        assert!(tsv.contains("Warnings"));

        let csv = export_csv_text(&view);
        assert!(csv.contains("\"glm,5.3\",opencode-go,Year,30000,0.150000,5,103.40"));
        assert!(csv.contains("\r\n"));
    }

    #[test]
    fn window_state_round_trips() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!(
            "oc-usage-tray-report-test-{}-{nanos}.json",
            std::process::id()
        ));
        let state = WindowState {
            x: Some(100),
            y: Some(80),
            width: Some(900),
            height: Some(700),
            scroll: Some(120),
        };
        save_window_state_to(&state, &path).unwrap();
        assert_eq!(load_window_state_from(&path).unwrap(), state);
        let _ = fs::remove_file(path);
    }
}
