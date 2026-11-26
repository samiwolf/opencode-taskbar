//! Persisted user settings (refresh interval, Windows startup).
//!
//! Stored as JSON under `%APPDATA%\oc-usage-tray\settings.json`. On Windows
//! the "start with Windows" flag is backed by a value under
//! `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`, which is the actual
//! mechanism; the JSON copy is a fallback for other platforms.

use std::fs;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// Refresh intervals offered in the context menu, in minutes.
pub const REFRESH_MINUTES: [u64; 6] = [1, 5, 10, 15, 20, 30];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Settings {
    pub refresh_minutes: u64,
    pub start_with_windows: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            refresh_minutes: 1,
            start_with_windows: false,
        }
    }
}

impl Settings {
    /// Load settings from disk. Missing or malformed files fall back to the
    /// defaults; unsupported intervals are reset to the default.
    pub fn load() -> Self {
        let stored = config_path()
            .and_then(|path| fs::read_to_string(path).ok())
            .and_then(|text| serde_json::from_str::<Stored>(&text).ok());
        let mut settings = match stored {
            Some(stored) => Settings {
                refresh_minutes: stored.refresh_minutes.unwrap_or(1),
                start_with_windows: stored.start_with_windows.unwrap_or(false),
            },
            None => Settings::default(),
        };
        if !REFRESH_MINUTES.contains(&settings.refresh_minutes) {
            settings.refresh_minutes = 1;
        }
        #[cfg(windows)]
        {
            // The registry is the source of truth for the startup flag.
            settings.start_with_windows = start_with_windows_enabled();
            if settings.start_with_windows {
                // Keep the entry pointing at the current executable.
                set_start_with_windows(true);
            }
        }
        settings
    }

    /// Persist settings best-effort; a failure is reported but not fatal.
    pub fn save(&self) {
        let Some(path) = config_path() else {
            return;
        };
        if let Some(dir) = path.parent() {
            let _ = fs::create_dir_all(dir);
        }
        let stored = Stored {
            refresh_minutes: Some(self.refresh_minutes),
            start_with_windows: Some(self.start_with_windows),
        };
        match serde_json::to_string_pretty(&stored) {
            Ok(text) => {
                if let Err(error) = fs::write(&path, text) {
                    eprintln!("could not save settings to {}: {error}", path.display());
                }
            }
            Err(error) => eprintln!("could not encode settings: {error}"),
        }
    }
}

#[derive(Serialize, Deserialize)]
struct Stored {
    refresh_minutes: Option<u64>,
    start_with_windows: Option<bool>,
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
pub fn start_with_windows_enabled() -> bool {
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY_CURRENT_USER, KEY_QUERY_VALUE,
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
        return false;
    }
    let name = wide(RUN_VALUE);
    let mut size: u32 = 0;
    let status;
    unsafe {
        status = RegQueryValueExW(
            key,
            name.as_ptr(),
            std::ptr::null(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut size,
        );
        RegCloseKey(key);
    }
    status == 0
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
            let exe = std::env::current_exe().unwrap_or_default();
            let command = format!("\"{}\"", exe.display());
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

    #[test]
    fn default_interval_is_supported() {
        assert!(REFRESH_MINUTES.contains(&Settings::default().refresh_minutes));
    }

    #[test]
    fn stored_round_trips() {
        let stored = Stored {
            refresh_minutes: Some(15),
            start_with_windows: Some(true),
        };
        let text = serde_json::to_string(&stored).unwrap();
        let parsed: Stored = serde_json::from_str(&text).unwrap();
        assert_eq!(parsed.refresh_minutes, Some(15));
        assert_eq!(parsed.start_with_windows, Some(true));
    }
}
