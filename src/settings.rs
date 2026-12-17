//! Persisted user settings (refresh interval, Windows startup).
//!
//! Stored as JSON under `%APPDATA%\oc-usage-tray\settings.json`. On Windows
//! the "start with Windows" flag is backed by a value under
//! `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`, which is the actual
//! mechanism; the JSON copy is a fallback for other platforms.

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Refresh intervals offered in the context menu, in seconds. Short intervals
/// (5/10/30 sec) make token/s update almost live; the worker also polls at the
/// 5-second minimum while a session is active.
pub const REFRESH_SECONDS: [u64; 9] = [5, 10, 30, 60, 300, 600, 900, 1200, 1800];

pub fn format_interval(seconds: u64) -> String {
    if seconds >= 60 && seconds.is_multiple_of(60) {
        format!("{} min", seconds / 60)
    } else {
        format!("{seconds} sec")
    }
}

/// What the taskbar label shows. `Cycle` rotates through the individual
/// views every few seconds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TaskbarMetric {
    #[default]
    LimitsAndSpeed,
    Limits,
    Speed,
    Tokens,
    Cost,
    Cycle,
}

impl TaskbarMetric {
    pub const ALL: [TaskbarMetric; 6] = [
        TaskbarMetric::LimitsAndSpeed,
        TaskbarMetric::Limits,
        TaskbarMetric::Speed,
        TaskbarMetric::Tokens,
        TaskbarMetric::Cost,
        TaskbarMetric::Cycle,
    ];

    /// Views visited while `Cycle` is selected.
    pub const CYCLE: [TaskbarMetric; 4] = [
        TaskbarMetric::Limits,
        TaskbarMetric::Speed,
        TaskbarMetric::Tokens,
        TaskbarMetric::Cost,
    ];

    pub fn menu_label(self) -> &'static str {
        match self {
            TaskbarMetric::LimitsAndSpeed => "Limits + token/s",
            TaskbarMetric::Limits => "Limits only",
            TaskbarMetric::Speed => "Token/s only",
            TaskbarMetric::Tokens => "Today's tokens",
            TaskbarMetric::Cost => "Today's cost",
            TaskbarMetric::Cycle => "Cycle all",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Settings {
    pub refresh_seconds: u64,
    pub start_with_windows: bool,
    pub taskbar_metric: TaskbarMetric,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            refresh_seconds: 60,
            start_with_windows: false,
            taskbar_metric: TaskbarMetric::LimitsAndSpeed,
        }
    }
}

impl Settings {
    /// Load settings from disk. Missing or malformed files fall back to the
    /// defaults; unsupported intervals are reset to the default. Loading has
    /// no side effects: the registry is only read, never rewritten.
    pub fn load() -> Self {
        let mut settings = config_path()
            .as_deref()
            .and_then(load_from_path)
            .unwrap_or_default();
        if !REFRESH_SECONDS.contains(&settings.refresh_seconds) {
            settings.refresh_seconds = Settings::default().refresh_seconds;
        }
        #[cfg(windows)]
        {
            settings.start_with_windows = start_with_windows_enabled();
        }
        settings
    }

    /// Persist settings best-effort; the caller logs failures.
    pub fn save(&self) {
        let Some(path) = config_path() else {
            return;
        };
        if let Err(error) = self.save_to(&path) {
            crate::log_error(&format!(
                "could not save settings to {}: {error}",
                path.display()
            ));
        }
    }

    /// Write atomically: a temp file is written first, then renamed over the
    /// destination so a crash mid-write cannot leave a truncated file.
    fn save_to(&self, path: &Path) -> Result<(), String> {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        let stored = Stored {
            refresh_seconds: Some(self.refresh_seconds),
            refresh_minutes: None,
            start_with_windows: Some(self.start_with_windows),
            taskbar_metric: Some(self.taskbar_metric),
        };
        let text = serde_json::to_string_pretty(&stored).map_err(|e| e.to_string())?;
        let temp = path.with_extension("json.tmp");
        fs::write(&temp, text).map_err(|e| e.to_string())?;
        if let Err(error) = fs::rename(&temp, path) {
            let _ = fs::remove_file(&temp);
            return Err(error.to_string());
        }
        Ok(())
    }
}

fn load_from_path(path: &Path) -> Option<Settings> {
    let text = fs::read_to_string(path).ok()?;
    let stored: Stored = serde_json::from_str(&text).ok()?;
    let defaults = Settings::default();
    // Older files only have `refresh_minutes`; migrate them to seconds.
    let refresh_seconds = stored
        .refresh_seconds
        .or_else(|| {
            stored
                .refresh_minutes
                .map(|minutes| minutes.saturating_mul(60))
        })
        .unwrap_or(defaults.refresh_seconds);
    let mut settings = Settings {
        refresh_seconds,
        start_with_windows: stored
            .start_with_windows
            .unwrap_or(defaults.start_with_windows),
        taskbar_metric: stored.taskbar_metric.unwrap_or(defaults.taskbar_metric),
    };
    if !REFRESH_SECONDS.contains(&settings.refresh_seconds) {
        settings.refresh_seconds = defaults.refresh_seconds;
    }
    Some(settings)
}

#[derive(Serialize, Deserialize)]
struct Stored {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    refresh_seconds: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    refresh_minutes: Option<u64>,
    start_with_windows: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    taskbar_metric: Option<TaskbarMetric>,
}

fn config_path() -> Option<PathBuf> {
    let base = std::env::var_os("APPDATA").or_else(|| std::env::var_os("LOCALAPPDATA"))?;
    Some(
        PathBuf::from(base)
            .join("oc-usage-tray")
            .join("settings.json"),
    )
}

// WINDOWS STARTUP -------------------------------------------------------------

#[cfg(windows)]
const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
#[cfg(windows)]
const RUN_VALUE: &str = "oc-usage-tray";

#[cfg(windows)]
fn run_command_for_current_exe() -> Option<String> {
    let exe = std::env::current_exe().ok()?;
    Some(format!("\"{}\"", exe.display()))
}

/// Read the Run value as a string, if present.
#[cfg(windows)]
fn query_run_value() -> Option<String> {
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY_CURRENT_USER, KEY_QUERY_VALUE, REG_SZ,
    };

    let mut key = std::ptr::null_mut();
    let status = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            wide(RUN_KEY).as_ptr(),
            0,
            KEY_QUERY_VALUE,
            &mut key,
        )
    };
    if status != 0 {
        return None;
    }
    let name = wide(RUN_VALUE);
    let mut value_type: u32 = 0;
    let mut size: u32 = 0;
    let status = unsafe {
        RegQueryValueExW(
            key,
            name.as_ptr(),
            std::ptr::null(),
            &mut value_type,
            std::ptr::null_mut(),
            &mut size,
        )
    };
    if status != 0 || value_type != REG_SZ || size < 2 {
        unsafe { RegCloseKey(key) };
        return None;
    }
    let mut data: Vec<u16> = vec![0; (size as usize).div_ceil(2)];
    let status = unsafe {
        RegQueryValueExW(
            key,
            name.as_ptr(),
            std::ptr::null(),
            &mut value_type,
            data.as_mut_ptr() as *mut u8,
            &mut size,
        )
    };
    unsafe { RegCloseKey(key) };
    if status != 0 {
        return None;
    }
    let len = (size as usize / 2).min(data.len());
    let end = data[..len].iter().position(|&c| c == 0).unwrap_or(len);
    String::from_utf16(&data[..end]).ok()
}

/// True only when the Run entry exists *and* points at the current
/// executable. A stale entry (e.g. the exe was moved) reads as disabled
/// instead of silently counting as enabled.
#[cfg(windows)]
pub fn start_with_windows_enabled() -> bool {
    let Some(actual) = query_run_value() else {
        return false;
    };
    let Some(expected) = run_command_for_current_exe() else {
        return false;
    };
    actual.trim().eq_ignore_ascii_case(expected.trim())
}

/// Add or remove the Run registry value. Returns whether it succeeded.
#[cfg(windows)]
pub fn set_start_with_windows(enabled: bool) -> bool {
    use windows_sys::Win32::Foundation::ERROR_FILE_NOT_FOUND;
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegSetValueExW, HKEY_CURRENT_USER,
        KEY_SET_VALUE, REG_SZ,
    };

    let mut key = std::ptr::null_mut();
    let status = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            wide(RUN_KEY).as_ptr(),
            0,
            KEY_SET_VALUE,
            &mut key,
        )
    };
    if status != 0 {
        return false;
    }
    let name = wide(RUN_VALUE);
    let status = unsafe {
        let result = if enabled {
            let Some(command) = run_command_for_current_exe() else {
                RegCloseKey(key);
                return false;
            };
            let data = wide(&command);
            let bytes = data.len() * std::mem::size_of::<u16>();
            RegSetValueExW(
                key,
                name.as_ptr(),
                0,
                REG_SZ,
                data.as_ptr() as *const u8,
                bytes as u32,
            )
        } else {
            RegDeleteValueW(key, name.as_ptr())
        };
        RegCloseKey(key);
        result
    };
    if enabled {
        status == 0
    } else {
        // Already absent is also success.
        status == 0 || status == ERROR_FILE_NOT_FOUND
    }
}

#[cfg(not(windows))]
pub fn start_with_windows_enabled() -> bool {
    false
}

#[cfg(not(windows))]
pub fn set_start_with_windows(_enabled: bool) -> bool {
    false
}

#[cfg(windows)]
fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_path(name: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        std::env::temp_dir().join(format!(
            "oc-usage-tray-test-{}-{name}-{nanos}.json",
            std::process::id()
        ))
    }

    #[test]
    fn default_interval_is_supported() {
        assert!(REFRESH_SECONDS.contains(&Settings::default().refresh_seconds));
        assert_eq!(format_interval(5), "5 sec");
        assert_eq!(format_interval(30), "30 sec");
        assert_eq!(format_interval(60), "1 min");
        assert_eq!(format_interval(900), "15 min");
    }

    #[test]
    fn stored_round_trips() {
        let stored = Stored {
            refresh_seconds: Some(30),
            refresh_minutes: None,
            start_with_windows: Some(true),
            taskbar_metric: Some(TaskbarMetric::Speed),
        };
        let text = serde_json::to_string(&stored).unwrap();
        assert!(!text.contains("refresh_minutes"));
        let parsed: Stored = serde_json::from_str(&text).unwrap();
        assert_eq!(parsed.refresh_seconds, Some(30));
        assert_eq!(parsed.start_with_windows, Some(true));
        assert_eq!(parsed.taskbar_metric, Some(TaskbarMetric::Speed));
    }

    #[test]
    fn save_then_load_round_trips() {
        let path = temp_path("roundtrip");
        let settings = Settings {
            refresh_seconds: 10,
            start_with_windows: true,
            taskbar_metric: TaskbarMetric::Tokens,
        };
        settings.save_to(&path).unwrap();
        assert_eq!(load_from_path(&path), Some(settings));
        let _ = fs::remove_file(path);
    }

    #[test]
    fn missing_or_corrupt_file_falls_back_to_defaults() {
        let missing = temp_path("missing");
        assert_eq!(load_from_path(&missing), None);

        let corrupt = temp_path("corrupt");
        fs::write(&corrupt, "{ not json").unwrap();
        assert_eq!(load_from_path(&corrupt), None);
        let _ = fs::remove_file(corrupt);
    }

    #[test]
    fn unsupported_interval_is_reset_and_old_minutes_migrate() {
        let path = temp_path("unsupported");
        fs::write(
            &path,
            r#"{"refresh_seconds": 999, "start_with_windows": true}"#,
        )
        .unwrap();
        let loaded = load_from_path(&path).unwrap();
        assert_eq!(loaded.refresh_seconds, Settings::default().refresh_seconds);
        assert!(loaded.start_with_windows);

        fs::write(
            &path,
            r#"{"refresh_minutes": 15, "start_with_windows": false}"#,
        )
        .unwrap();
        let loaded = load_from_path(&path).unwrap();
        assert_eq!(loaded.refresh_seconds, 900);

        fs::write(&path, "{}").unwrap();
        let loaded = load_from_path(&path).unwrap();
        assert_eq!(loaded, Settings::default());
        assert_eq!(loaded.taskbar_metric, TaskbarMetric::LimitsAndSpeed);
        let _ = fs::remove_file(path);
    }
}
