//! Small local usage history persisted between runs.
//!
//! The OpenCode API only exposes current ranges, so the worker records each
//! poll here: the current day's cumulative totals (overwritten as the day
//! progresses) and one token-speed sample per minute. The report window reads
//! this file to draw trend charts.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Days, Local, NaiveDate};
use serde::{Deserialize, Serialize};

const MAX_DAYS: usize = 366;
const SPEED_WINDOW_MS: i64 = 24 * 60 * 60 * 1000;
const MAX_SPEED_POINTS: usize = 1440;

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct DayEntry {
    pub tokens: u64,
    pub cost: f64,
    pub sessions: u64,
    pub steps: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct SpeedPoint {
    pub at_ms: i64,
    pub tok_per_s: f64,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct History {
    /// Daily cumulative totals keyed by local date (`YYYY-MM-DD`).
    #[serde(default)]
    pub days: BTreeMap<String, DayEntry>,
    /// One speed sample per minute, oldest first, bounded to the last 24 h.
    #[serde(default)]
    pub speed: Vec<SpeedPoint>,
}

impl History {
    pub fn load() -> Self {
        history_path()
            .and_then(|path| Self::load_from(&path).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) {
        let Some(path) = history_path() else {
            return;
        };
        if let Err(error) = self.save_to(&path) {
            crate::log_error(&format!(
                "could not save usage history to {}: {error}",
                path.display()
            ));
        }
    }

    /// Fold one polling snapshot into the history.
    pub fn record_snapshot(&mut self, snapshot: &crate::oc::Snapshot) {
        self.record(&snapshot.at, snapshot.today.as_ref(), snapshot.speed);
    }

    pub fn record(
        &mut self,
        at: &DateTime<Local>,
        today: Option<&crate::oc::Stats>,
        speed: Option<f64>,
    ) {
        let at_ms = at.timestamp_millis();
        if let Some(stats) = today {
            let key = at.format("%Y-%m-%d").to_string();
            self.days.insert(
                key,
                DayEntry {
                    tokens: stats.total_tokens(),
                    cost: stats.cost,
                    sessions: stats.sessions,
                    steps: stats.steps,
                },
            );
        }
        if let Some(speed) = speed.filter(|speed| speed.is_finite() && *speed > 0.0) {
            let minute = at_ms.div_euclid(60_000);
            match self.speed.last_mut() {
                Some(last) if last.at_ms.div_euclid(60_000) == minute => {
                    last.at_ms = at_ms;
                    last.tok_per_s = speed;
                }
                Some(last) if at_ms < last.at_ms => {}
                _ => self.speed.push(SpeedPoint {
                    at_ms,
                    tok_per_s: speed,
                }),
            }
        }

        let cutoff = at
            .date_naive()
            .checked_sub_days(Days::new(MAX_DAYS as u64))
            .unwrap_or(at.date_naive())
            .format("%Y-%m-%d")
            .to_string();
        self.days.retain(|date, _| date.as_str() >= cutoff.as_str());
        self.speed
            .retain(|point| point.at_ms >= at_ms - SPEED_WINDOW_MS);
        if self.speed.len() > MAX_SPEED_POINTS {
            let excess = self.speed.len() - MAX_SPEED_POINTS;
            self.speed.drain(..excess);
        }
    }

    /// Oldest-to-newest tokens for the `days` calendar days ending on `today`,
    /// with missing days filled as zero.
    pub fn daily_tokens(&self, today: NaiveDate, days: usize) -> Vec<(String, u64)> {
        let mut out = Vec::with_capacity(days);
        for offset in (0..days).rev() {
            let date = today
                .checked_sub_days(Days::new(offset as u64))
                .unwrap_or(today);
            let key = date.format("%Y-%m-%d").to_string();
            let tokens = self.days.get(&key).map(|entry| entry.tokens).unwrap_or(0);
            out.push((key, tokens));
        }
        out
    }

    /// The most recent `limit` speed samples, oldest first.
    pub fn recent_speed(&self, limit: usize) -> Vec<SpeedPoint> {
        if self.speed.len() <= limit {
            return self.speed.clone();
        }
        self.speed[self.speed.len() - limit..].to_vec()
    }

    fn load_from(path: &Path) -> Result<Self, String> {
        let text = fs::read_to_string(path).map_err(|e| e.to_string())?;
        serde_json::from_str(&text).map_err(|e| e.to_string())
    }

    fn save_to(&self, path: &Path) -> Result<(), String> {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        let text = serde_json::to_string(self).map_err(|e| e.to_string())?;
        let temp = path.with_extension("json.tmp");
        fs::write(&temp, text).map_err(|e| e.to_string())?;
        if let Err(error) = fs::rename(&temp, path) {
            let _ = fs::remove_file(&temp);
            return Err(error.to_string());
        }
        Ok(())
    }
}

fn history_path() -> Option<PathBuf> {
    let base = std::env::var_os("LOCALAPPDATA").or_else(|| std::env::var_os("APPDATA"))?;
    Some(
        PathBuf::from(base)
            .join("oc-usage-tray")
            .join("history.json"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::oc::{Stats, Tokens};

    fn temp_path(name: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        std::env::temp_dir().join(format!(
            "oc-usage-tray-history-test-{}-{name}-{nanos}.json",
            std::process::id()
        ))
    }

    fn local_time(year: i32, month: u32, day: u32, hour: u32, minute: u32) -> DateTime<Local> {
        use chrono::TimeZone;
        Local
            .with_ymd_and_hms(year, month, day, hour, minute, 0)
            .single()
            .unwrap()
    }

    fn stats(tokens: u64, cost: f64, sessions: u64, steps: u64) -> Stats {
        Stats {
            sessions,
            prompts: 0,
            steps,
            tokens: Tokens {
                output: tokens,
                ..Default::default()
            },
            cost,
            ..Default::default()
        }
    }

    #[test]
    fn record_overwrites_today_and_buckets_speed_per_minute() {
        let mut history = History::default();
        let at = local_time(2026, 12, 18, 10, 0);
        history.record(&at, Some(&stats(1_000, 0.1, 1, 2)), Some(80.0));
        let at2 = local_time(2026, 12, 18, 10, 0);
        history.record(&at2, Some(&stats(2_500, 0.25, 2, 5)), Some(95.0));
        assert_eq!(history.days["2026-12-18"].tokens, 2_500);
        assert_eq!(history.days["2026-12-18"].sessions, 2);
        assert_eq!(history.speed.len(), 1);
        assert_eq!(history.speed[0].tok_per_s, 95.0);

        let later = local_time(2026, 12, 18, 10, 1);
        history.record(&later, None, Some(110.0));
        assert_eq!(history.speed.len(), 2);
        assert_eq!(history.speed[1].tok_per_s, 110.0);
    }

    #[test]
    fn prune_drops_old_days_and_speed_samples() {
        let mut history = History::default();
        let old = local_time(2024, 1, 1, 0, 0);
        history.record(&old, Some(&stats(10, 0.0, 1, 1)), Some(50.0));
        assert_eq!(history.days.len(), 1);
        assert_eq!(history.speed.len(), 1);

        let recent = local_time(2026, 12, 18, 0, 0);
        history.record(&recent, Some(&stats(20, 0.0, 1, 1)), Some(100.0));
        assert!(!history.days.contains_key("2024-01-01"));
        assert_eq!(history.days.len(), 1);
        assert_eq!(history.speed.len(), 1);
        assert_eq!(history.speed[0].tok_per_s, 100.0);
    }

    #[test]
    fn daily_tokens_fills_missing_days_oldest_first() {
        let mut history = History::default();
        let at = local_time(2026, 12, 18, 9, 0);
        history.record(&at, Some(&stats(500, 0.0, 1, 1)), None);
        let series = history.daily_tokens(NaiveDate::from_ymd_opt(2026, 12, 18).unwrap(), 3);
        assert_eq!(series.len(), 3);
        assert_eq!(series[0], ("2026-12-16".to_string(), 0));
        assert_eq!(series[1], ("2026-12-17".to_string(), 0));
        assert_eq!(series[2], ("2026-12-18".to_string(), 500));
    }

    #[test]
    fn save_then_load_round_trips_and_recent_speed_slices() {
        let path = temp_path("roundtrip");
        let mut history = History::default();
        let at = local_time(2026, 12, 18, 9, 0);
        history.record(&at, Some(&stats(500, 0.5, 1, 1)), Some(75.0));
        history.save_to(&path).unwrap();
        let loaded = History::load_from(&path).unwrap();
        assert_eq!(loaded, history);
        assert_eq!(loaded.recent_speed(10).len(), 1);
        assert_eq!(loaded.recent_speed(0).len(), 0);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn corrupt_file_falls_back_to_empty_history() {
        let path = temp_path("corrupt");
        fs::write(&path, "{ not json").unwrap();
        assert!(History::load_from(&path).is_err());
        let _ = fs::remove_file(path);
    }
}
