//! OpenCode service discovery, HTTP API access, and the usage snapshot model.
//!
//! Discovery mirrors what the `opencode api` CLI does:
//! - The background service registers itself in
//!   `~/.local/state/opencode/service.json` with its URL and password.
//! - The API requires HTTP Basic auth with user `opencode` and that password.
//! - `OPENCODE_SERVER` / `OPENCODE_PASSWORD` environment variables override the
//!   registration file (useful for `opencode serve` instances).
//!
//! Subscription meters (5h/weekly/monthly) come from the console status API
//! when the account key is present in `~/.local/share/opencode/auth.json`;
//! the local service's experimental limits endpoint is the fallback.

use chrono::{DateTime, Datelike, Local, NaiveDate, NaiveTime, TimeZone};
use serde::Deserialize;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

const BASIC_USER: &str = "opencode";

/// Shared HTTP agent: reuses connections and TLS sessions across polls.
fn http_agent() -> &'static ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT.get_or_init(|| {
        ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(8)))
            .build()
            .into()
    })
}

// ---------------------------------------------------------------------------
// Service registration
// ---------------------------------------------------------------------------

pub struct Registration {
    pub url: String,
    pub password: Option<String>,
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
}

fn registration_path() -> Option<PathBuf> {
    home_dir().map(|h| {
        h.join(".local")
            .join("state")
            .join("opencode")
            .join("service.json")
    })
}

#[derive(Deserialize)]
struct RegistrationFile {
    #[serde(default)]
    url: String,
    #[serde(default)]
    password: Option<String>,
}

/// Read the running service's registration (URL + auth password), if present.
pub fn read_registration() -> Option<Registration> {
    let file: Option<RegistrationFile> = registration_path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|raw| serde_json::from_str(&raw).ok());

    let url = std::env::var("OPENCODE_SERVER")
        .ok()
        .or_else(|| file.as_ref().map(|f| f.url.clone()))?;
    if url.is_empty() {
        return None;
    }

    let password = std::env::var("OPENCODE_PASSWORD")
        .ok()
        .or_else(|| file.as_ref().and_then(|f| f.password.clone()));
    Some(Registration {
        url: url.trim_end_matches('/').to_string(),
        password,
    })
}

/// Spawn `opencode service start` detached, without a console window.
pub fn spawn_start_service() {
    let mut cmd = if cfg!(windows) {
        // npm shims are .cmd files, which `Command::new` cannot resolve
        // directly on Windows; go through cmd.exe instead.
        let mut cmd = std::process::Command::new("cmd");
        cmd.arg("/C").arg("opencode").arg("service").arg("start");
        cmd
    } else {
        let mut cmd = std::process::Command::new("opencode");
        cmd.arg("service").arg("start");
        cmd
    };
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let _ = cmd
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
}

/// Block for up to `timeout` waiting for the service to register itself.
pub fn wait_for_registration(timeout: Duration) -> Option<Registration> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(reg) = read_registration() {
            return Some(reg);
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

// ---------------------------------------------------------------------------
// API response models
// ---------------------------------------------------------------------------

#[derive(Deserialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
#[allow(dead_code)] // wire models keep fields we don't display yet
pub struct UsageLimits {
    #[serde(default)]
    pub workspace: Workspace,
    #[serde(default)]
    pub go: Option<Go>,
    #[serde(default)]
    pub budgets: Vec<Budget>,
}

impl UsageLimits {
    pub fn usage_url(&self) -> Option<String> {
        self.workspace.usage_url.clone()
    }
}

#[derive(Deserialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
#[allow(dead_code)] // wire models keep fields we don't display yet
pub struct Workspace {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(rename = "usageURL", default)]
    pub usage_url: Option<String>,
}

#[derive(Deserialize, Clone, Default)]
#[allow(dead_code)] // wire models keep fields we don't display yet
pub struct Go {
    #[serde(default)]
    pub rolling: Option<Meter>,
    #[serde(default)]
    pub weekly: Option<Meter>,
    #[serde(default)]
    pub monthly: Option<Meter>,
}

#[derive(Deserialize, Clone, Default)]
#[allow(dead_code)] // wire models keep fields we don't display yet
pub struct Meter {
    #[serde(default)]
    pub percent: f64,
    #[serde(default)]
    pub limited: bool,
    #[serde(rename = "resetsAt", default)]
    pub resets_at: Option<f64>,
}

#[derive(Deserialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
#[allow(dead_code)] // wire models keep fields we don't display yet
pub struct Budget {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub limit: f64,
    #[serde(default)]
    pub spent: f64,
    #[serde(default)]
    pub resets_at: Option<f64>,
    #[serde(default)]
    pub picked: bool,
}

#[derive(Deserialize, Clone, Default, Debug)]
#[allow(dead_code)] // wire models keep fields we don't display yet
pub struct Stats {
    #[serde(default)]
    pub sessions: u64,
    #[serde(default)]
    pub prompts: u64,
    #[serde(default)]
    pub steps: u64,
    #[serde(default)]
    pub tokens: Tokens,
    #[serde(default)]
    pub cost: f64,
    #[serde(default)]
    pub tools: ToolSummary,
    #[serde(default)]
    pub models: Vec<ModelUsage>,
}

#[derive(Deserialize, Clone, Default, Debug)]
pub struct ToolSummary {
    #[serde(default)]
    pub totals: ToolTotals,
}

#[derive(Deserialize, Clone, Default, Debug)]
pub struct ToolTotals {
    #[serde(default)]
    pub calls: u64,
    #[serde(default)]
    pub succeeded: u64,
    #[serde(default)]
    pub failed: u64,
    #[serde(default)]
    pub unfinished: u64,
}

impl Stats {
    pub fn total_tokens(&self) -> u64 {
        self.tokens.total()
    }
}

#[derive(Deserialize, Clone, Default, Debug)]
#[allow(dead_code)] // wire models keep fields we don't display yet
pub struct Tokens {
    #[serde(default)]
    pub input: u64,
    #[serde(default)]
    pub output: u64,
    #[serde(default)]
    pub reasoning: u64,
    #[serde(default)]
    pub cache: CacheTokens,
}

impl Tokens {
    pub fn total(&self) -> u64 {
        self.input + self.output + self.reasoning + self.cache.read
    }
}

#[derive(Deserialize, Clone, Default, Debug)]
#[allow(dead_code)] // wire models keep fields we don't display yet
pub struct CacheTokens {
    #[serde(default)]
    pub read: u64,
    #[serde(default)]
    pub write: u64,
}

#[derive(Deserialize, Clone, Default, Debug, PartialEq, Eq, Hash)]
#[serde(rename_all = "camelCase")]
pub struct ModelRef {
    #[serde(default)]
    pub id: String,
    #[serde(rename = "providerID", default)]
    pub provider_id: String,
    #[serde(default)]
    pub variant: Option<String>,
}

impl ModelRef {
    /// Model name for tables: the id, plus the variant when it is not the
    /// default one (the stats API groups some models by variant).
    pub fn display_name(&self) -> String {
        match self.variant.as_deref() {
            Some(variant) if !variant.is_empty() && variant != "default" => {
                format!("{} ({variant})", self.id)
            }
            _ => self.id.clone(),
        }
    }
}

#[derive(Deserialize, Clone, Default, Debug)]
#[allow(dead_code)] // wire model keeps fields we don't display yet
pub struct ModelUsage {
    #[serde(default)]
    pub model: ModelRef,
    #[serde(default)]
    pub steps: u64,
    #[serde(default)]
    pub tokens: Tokens,
    #[serde(default)]
    pub cost: f64,
}

impl ModelUsage {
    pub fn total_tokens(&self) -> u64 {
        self.tokens.total()
    }
}

// ---------------------------------------------------------------------------
// Console status API
// ---------------------------------------------------------------------------

const CONSOLE_STATUS_URL: &str = "https://opencode.ai/console/api/go/status";
const CONSOLE_USAGE_URL: &str = "https://opencode.ai/console";
const AUTH_PROVIDER: &str = "opencode";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ConsoleStatus {
    #[serde(default)]
    access: Option<ConsoleAccess>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ConsoleAccess {
    #[serde(default)]
    meters: Option<ConsoleMeters>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct ConsoleMeters {
    #[serde(default)]
    five_hour: Option<ConsoleMeter>,
    #[serde(default)]
    week: Option<ConsoleMeter>,
    #[serde(default)]
    month: Option<ConsoleMeter>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ConsoleMeter {
    #[serde(default)]
    limit_micro_cents: String,
    #[serde(default)]
    used_micro_cents: String,
    #[serde(default)]
    resets_at: Option<String>,
}

impl ConsoleMeter {
    /// `usedMicroCents / limitMicroCents` → percent, plus the ISO-8601 reset
    /// time as epoch milliseconds (the unit the local API uses).
    fn to_meter(&self) -> Option<Meter> {
        let limit: f64 = self.limit_micro_cents.trim().parse().ok()?;
        if limit <= 0.0 {
            return None;
        }
        let used: f64 = self.used_micro_cents.trim().parse().unwrap_or(0.0);
        let percent = (used / limit * 100.0).clamp(0.0, 100.0);
        let resets_at = self
            .resets_at
            .as_deref()
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|d| d.timestamp_millis() as f64);
        Some(Meter {
            percent,
            limited: percent >= 100.0,
            resets_at,
        })
    }
}

impl ConsoleMeters {
    fn into_go(self) -> Go {
        Go {
            rolling: self.five_hour.as_ref().and_then(ConsoleMeter::to_meter),
            weekly: self.week.as_ref().and_then(ConsoleMeter::to_meter),
            monthly: self.month.as_ref().and_then(ConsoleMeter::to_meter),
        }
    }
}

impl Go {
    fn is_empty(&self) -> bool {
        self.rolling.is_none() && self.weekly.is_none() && self.monthly.is_none()
    }
}

struct ConsoleLimits {
    go: Go,
    usage_url: Option<String>,
}

fn auth_path() -> Option<PathBuf> {
    home_dir().map(|h| {
        h.join(".local")
            .join("share")
            .join("opencode")
            .join("auth.json")
    })
}

/// Account key used by the console API. The `opencode-go` inference key is
/// rejected there; the `opencode` provider entry is the console credential.
fn console_api_key() -> Option<String> {
    #[derive(Deserialize)]
    struct Entry {
        #[serde(default)]
        key: String,
    }

    let raw = std::fs::read_to_string(auth_path()?).ok()?;
    let entries: std::collections::HashMap<String, Entry> = serde_json::from_str(&raw).ok()?;
    let key = entries.get(AUTH_PROVIDER)?.key.trim();
    if key.is_empty() {
        None
    } else {
        Some(key.to_string())
    }
}

/// Fetch the 5h/weekly/monthly meters from the console status API.
/// `Ok(None)` means no account key is configured (no warning is warranted).
fn console_limits() -> Result<Option<ConsoleLimits>, String> {
    let Some(key) = console_api_key() else {
        return Ok(None);
    };
    let mut response = http_agent()
        .get(CONSOLE_STATUS_URL)
        .header("Authorization", &format!("Bearer {key}"))
        .call()
        .map_err(|e| e.to_string())?;
    let status: ConsoleStatus = response
        .body_mut()
        .read_json()
        .map_err(|e| format!("invalid console response: {e}"))?;
    let Some(meters) = status.access.and_then(|a| a.meters) else {
        return Ok(None);
    };
    let go = meters.into_go();
    if go.is_empty() {
        return Ok(None);
    }
    Ok(Some(ConsoleLimits {
        go,
        usage_url: Some(CONSOLE_USAGE_URL.to_string()),
    }))
}

// ---------------------------------------------------------------------------
// HTTP client
// ---------------------------------------------------------------------------

struct Client {
    url: String,
    auth: Option<String>,
    location: String,
}

impl Client {
    fn new(reg: &Registration, location_dir: &str) -> Self {
        let auth = reg.password.as_ref().map(|p| {
            use base64::Engine as _;
            let raw = format!("{BASIC_USER}:{p}");
            format!(
                "Basic {}",
                base64::engine::general_purpose::STANDARD.encode(raw)
            )
        });
        Client {
            url: reg.url.clone(),
            auth,
            location: percent_encode(location_dir),
        }
    }

    fn get_json<T: serde::de::DeserializeOwned>(&self, path: &str) -> Result<T, String> {
        let full = format!("{}{path}", self.url);
        let mut request = http_agent().get(full.as_str());
        if let Some(auth) = &self.auth {
            request = request.header("Authorization", auth);
        }
        let mut response = request.call().map_err(|e| e.to_string())?;
        response
            .body_mut()
            .read_json::<T>()
            .map_err(|e| format!("invalid response: {e}"))
    }

    fn limits(&self) -> Result<Option<UsageLimits>, String> {
        #[derive(Deserialize)]
        struct Wrap {
            #[serde(default)]
            data: Option<UsageLimits>,
        }
        let path = format!(
            "/api/experimental/usage/limits?location%5Bdirectory%5D={}",
            self.location
        );
        Ok(self.get_json::<Wrap>(&path)?.data)
    }

    fn stats_since(&self, from_ms: i64) -> Result<Stats, String> {
        #[derive(Deserialize)]
        struct Wrap {
            #[serde(default)]
            data: Option<Stats>,
        }
        let path = format!("/api/experimental/session/stats?from={from_ms}");
        self.get_json::<Wrap>(&path)?
            .data
            .ok_or_else(|| "empty stats response".to_string())
    }

    /// Newest sessions first.
    fn sessions(&self, limit: usize) -> Result<Vec<SessionSummary>, String> {
        let path = format!("/api/session?limit={limit}&order=desc");
        Ok(self.get_json::<SessionsWrap>(&path)?.data)
    }

    /// True while any session's agent is running on the service.
    fn active(&self) -> Result<bool, String> {
        #[derive(Deserialize)]
        struct Wrap {
            #[serde(default)]
            data: serde_json::Value,
        }
        let wrap: Wrap = self.get_json("/api/session/active")?;
        Ok(wrap
            .data
            .as_object()
            .is_some_and(|sessions| !sessions.is_empty()))
    }

    fn assistant_messages(
        &self,
        session_id: &str,
        limit: usize,
    ) -> Result<Vec<AssistantMessage>, String> {
        let id = percent_encode(session_id);
        let path = format!("/api/session/{id}/message?type=assistant&order=desc&limit={limit}");
        Ok(self.get_json::<MessagesWrap>(&path)?.data)
    }

    /// Generation speed of the most recent completed assistant step, found by
    /// walking the newest sessions in reverse order.
    fn latest_speed(&self) -> Result<Option<f64>, String> {
        for session in self.sessions(5)? {
            if session.id.is_empty() {
                continue;
            }
            let Ok(messages) = self.assistant_messages(&session.id, 10) else {
                continue;
            };
            for message in messages {
                if let Some(speed) = message_speed(&message) {
                    return Ok(Some(speed));
                }
            }
        }
        Ok(None)
    }

    /// Weighted average generation speed for every model, aggregated over
    /// completed assistant steps in the newest sessions.
    fn model_speeds(&self) -> Result<Vec<ModelSpeed>, String> {
        let sessions: Vec<SessionSummary> = self
            .sessions(200)?
            .into_iter()
            .filter(|session| !session.id.is_empty())
            .collect();
        if sessions.is_empty() {
            return Ok(Vec::new());
        }

        let workers = sessions.len().clamp(1, 8);
        let chunk_size = sessions.len().div_ceil(workers);
        let client: &Client = self;
        let partials: Vec<Vec<(ModelRef, f64, f64)>> = std::thread::scope(|scope| {
            let mut handles = Vec::new();
            for chunk in sessions.chunks(chunk_size) {
                handles.push(scope.spawn(move || {
                    let mut out = Vec::new();
                    for session in chunk {
                        let Ok(messages) = client.assistant_messages(&session.id, 100) else {
                            continue;
                        };
                        for message in messages {
                            if message.model.id.is_empty() {
                                continue;
                            }
                            if let Some((tokens, seconds)) = message_speed_parts(&message) {
                                out.push((message.model.clone(), tokens, seconds));
                            }
                        }
                    }
                    out
                }));
            }
            handles
                .into_iter()
                .filter_map(|handle| handle.join().ok())
                .collect()
        });

        struct SpeedTotal {
            model: ModelRef,
            tokens: f64,
            seconds: f64,
        }
        type ModelKey = (String, String, Option<String>);
        let mut totals: HashMap<ModelKey, SpeedTotal> = HashMap::new();
        for (model, tokens, seconds) in partials.into_iter().flatten() {
            let key = (
                model.provider_id.clone(),
                model.id.clone(),
                model.variant.clone(),
            );
            let entry = totals.entry(key).or_insert_with(|| SpeedTotal {
                model,
                tokens: 0.0,
                seconds: 0.0,
            });
            entry.tokens += tokens;
            entry.seconds += seconds;
        }
        let mut speeds: Vec<ModelSpeed> = totals
            .into_values()
            .filter(|total| total.seconds > 0.0)
            .map(|total| ModelSpeed {
                model: total.model,
                tokens_per_s: total.tokens / total.seconds,
            })
            .collect();
        speeds.sort_by(|a, b| {
            b.tokens_per_s
                .partial_cmp(&a.tokens_per_s)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.model.id.cmp(&b.model.id))
        });
        Ok(speeds)
    }
}

#[derive(Deserialize)]
struct SessionsWrap {
    #[serde(default)]
    data: Vec<SessionSummary>,
}

#[derive(Deserialize)]
struct SessionSummary {
    #[serde(default)]
    id: String,
}

#[derive(Deserialize)]
struct MessagesWrap {
    #[serde(default)]
    data: Vec<AssistantMessage>,
}

#[derive(Deserialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
struct AssistantMessage {
    #[serde(default)]
    model: ModelRef,
    #[serde(default)]
    time: MessageTime,
    #[serde(default)]
    tokens: Option<Tokens>,
}

#[derive(Deserialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
struct MessageTime {
    #[serde(default)]
    created: Option<f64>,
    #[serde(default)]
    first_token: Option<f64>,
    #[serde(default)]
    streamed: Option<f64>,
    #[serde(default)]
    completed: Option<f64>,
}

/// Generated tokens (output + reasoning) and the streaming duration in seconds
/// for a completed assistant step. Steps still streaming carry no token counts
/// yet, so they are skipped.
fn message_speed_parts(message: &AssistantMessage) -> Option<(f64, f64)> {
    let tokens = message.tokens.as_ref()?;
    let generated = tokens.output + tokens.reasoning;
    if generated == 0 {
        return None;
    }
    let start = message.time.first_token.or(message.time.created)?;
    let end = [message.time.streamed, message.time.completed]
        .into_iter()
        .flatten()
        .find(|&end| end > start)?;
    let seconds = (end - start) / 1000.0;
    if seconds <= 0.0 {
        return None;
    }
    Some((generated as f64, seconds))
}

fn message_speed(message: &AssistantMessage) -> Option<f64> {
    let (tokens, seconds) = message_speed_parts(message)?;
    Some(tokens / seconds)
}

#[derive(Clone, Debug)]
pub struct ModelSpeed {
    pub model: ModelRef,
    pub tokens_per_s: f64,
}

#[derive(Clone, Debug)]
pub struct PeriodUsage {
    pub label: &'static str,
    pub stats: Option<Stats>,
    pub error: Option<String>,
}

/// Data for the token-speed and usage report window.
#[derive(Clone, Debug)]
pub struct StatsReport {
    /// Day / Week / Month / Year totals, starting at local midnight.
    pub periods: Vec<PeriodUsage>,
    pub speeds: Vec<ModelSpeed>,
    pub speed_error: Option<String>,
    /// Fatal: the OpenCode service could not be reached.
    pub error: Option<String>,
}

/// Start-of-period timestamps (Unix milliseconds) for the current local day,
/// week (Monday), month, and year.
fn period_starts(now: DateTime<Local>) -> [(&'static str, i64); 4] {
    let date = now.date_naive();
    let week_start = date
        .checked_sub_days(chrono::Days::new(
            now.weekday().num_days_from_monday() as u64
        ))
        .unwrap_or(date);
    let month_start = date.with_day(1).unwrap_or(date);
    let year_start = NaiveDate::from_ymd_opt(now.year(), 1, 1).unwrap_or(date);
    let fallback = now.timestamp_millis();
    [
        ("Day", local_midnight_ms(date, fallback)),
        ("Week", local_midnight_ms(week_start, fallback)),
        ("Month", local_midnight_ms(month_start, fallback)),
        ("Year", local_midnight_ms(year_start, fallback)),
    ]
}

fn local_midnight_ms(date: NaiveDate, fallback_ms: i64) -> i64 {
    let naive = date.and_time(NaiveTime::MIN);
    Local
        .from_local_datetime(&naive)
        .earliest()
        .map(|datetime| datetime.timestamp_millis())
        .unwrap_or(fallback_ms)
}

/// Fetch the token-speed-per-model and day/week/month/year usage report.
pub fn fetch_report(location_dir: &str) -> StatsReport {
    let now = Local::now();
    let mut report = StatsReport {
        periods: Vec::new(),
        speeds: Vec::new(),
        speed_error: None,
        error: None,
    };
    let Some(registration) = read_registration() else {
        report.error = Some("OpenCode service offline".to_string());
        return report;
    };
    let client = Client::new(&registration, location_dir);
    let starts = period_starts(now);
    let client_ref: &Client = &client;
    type StatsResult = Result<Stats, String>;
    type SpeedsResult = Result<Vec<ModelSpeed>, String>;
    let (stats_results, speed_result): (Vec<StatsResult>, SpeedsResult) =
        std::thread::scope(|scope| {
            let speed_handle = scope.spawn(move || client_ref.model_speeds());
            let handles: Vec<_> = starts
                .iter()
                .map(|&(_, start)| scope.spawn(move || client_ref.stats_since(start)))
                .collect();
            let stats: Vec<StatsResult> = handles
                .into_iter()
                .map(|handle| {
                    handle
                        .join()
                        .unwrap_or_else(|_| Err("stats request thread failed".to_string()))
                })
                .collect();
            let speed: SpeedsResult = speed_handle
                .join()
                .unwrap_or_else(|_| Err("speed request thread failed".to_string()));
            (stats, speed)
        });

    for ((label, _), result) in starts.iter().zip(stats_results) {
        let label = *label;
        match result {
            Ok(stats) => report.periods.push(PeriodUsage {
                label,
                stats: Some(stats),
                error: None,
            }),
            Err(error) => report.periods.push(PeriodUsage {
                label,
                stats: None,
                error: Some(truncate_chars(&error, 100)),
            }),
        }
    }
    match speed_result {
        Ok(speeds) => report.speeds = speeds,
        Err(error) => report.speed_error = Some(truncate_chars(&error, 100)),
    }
    report
}

// ---------------------------------------------------------------------------
// Snapshot
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct Snapshot {
    pub at: DateTime<Local>,
    /// Subscription meters (5h/weekly/monthly). `None` when no usage limits
    /// were reported for this account.
    pub go: Option<Go>,
    pub budgets: Vec<Budget>,
    pub usage_url: Option<String>,
    /// Usage since local midnight.
    pub today: Option<Stats>,
    /// Generation speed (tokens per second) of the latest completed assistant
    /// step, when one could be measured.
    pub speed: Option<f64>,
    /// True while at least one OpenCode session is actively running.
    pub active: bool,
    /// Fatal: could not reach the service at all.
    pub error: Option<String>,
    /// One of the two endpoints failed; the rest of the data is usable.
    pub warning: Option<String>,
}

impl Snapshot {
    fn offline(message: impl Into<String>) -> Self {
        Snapshot {
            at: Local::now(),
            go: None,
            budgets: Vec::new(),
            usage_url: None,
            today: None,
            speed: None,
            active: false,
            error: Some(truncate_chars(&message.into(), 90)),
            warning: None,
        }
    }

    pub fn is_offline(&self) -> bool {
        self.error.is_some()
    }

    pub fn meters(&self) -> Vec<(&'static str, &Meter)> {
        let Some(go) = &self.go else {
            return Vec::new();
        };
        let mut meters = Vec::new();
        if let Some(m) = &go.rolling {
            meters.push(("rolling", m));
        }
        if let Some(m) = &go.weekly {
            meters.push(("weekly", m));
        }
        if let Some(m) = &go.monthly {
            meters.push(("monthly", m));
        }
        meters
    }

    /// The percent the dot should show: the highest of whatever meters exist,
    /// so a nearly exhausted weekly/monthly allowance is never masked by a
    /// low 5h meter.
    pub fn headline_pct(&self) -> Option<f64> {
        self.go.as_ref()?;
        self.meters()
            .iter()
            .map(|(_, m)| m.percent)
            .reduce(f64::max)
    }

    pub fn limited(&self) -> bool {
        self.meters().iter().any(|(_, m)| m.limited)
    }

    /// When the subscription cycle renews: the monthly meter's reset time.
    /// `None` when no monthly meter was reported.
    pub fn renew_at(&self) -> Option<f64> {
        self.go.as_ref()?.monthly.as_ref()?.resets_at
    }

    pub fn budget_totals(&self) -> Option<(f64, f64)> {
        if self.budgets.is_empty() {
            return None;
        }
        let spent: f64 = self.budgets.iter().map(|b| b.spent).sum();
        let limit: f64 = self.budgets.iter().map(|b| b.limit).sum();
        Some((spent, limit))
    }

    /// Info lines for the tray menu: the subscription renewal date, then
    /// the usage summary.
    pub fn menu_texts(&self) -> (String, String, String, String) {
        if let Some(error) = &self.error {
            return (
                error.clone(),
                "Start the service from this menu".into(),
                "—".into(),
                "—".into(),
            );
        }

        let renew_line = match self.renew_at() {
            Some(ms) => format!("Renews {}", fmt_renew_date(ms)),
            None => "—".to_string(),
        };

        let meters = self.meters();
        let rolling = meters.iter().find(|(k, _)| *k == "rolling").map(|(_, m)| m);
        let weekly = meters
            .iter()
            .find(|(k, _)| *k == "weekly")
            .map(|(_, m)| m.percent);
        let monthly = meters
            .iter()
            .find(|(k, _)| *k == "monthly")
            .map(|(_, m)| m.percent);

        let mut line1 = match rolling {
            Some(meter) => format!("5h {}%{}", fmt_pct(meter.percent), reset_suffix(meter)),
            None => match meters.first() {
                Some((_, meter)) => {
                    format!("Usage {}%{}", fmt_pct(meter.percent), reset_suffix(meter))
                }
                None => "No usage limits reported".to_string(),
            },
        };
        if self.limited() {
            line1 = format!("LIMITED · {line1}");
        }

        let mut line2 = "—".to_string();
        if let (Some(w), Some(mo)) = (weekly, monthly) {
            line2 = format!("Weekly {}% · Monthly {}%", fmt_pct(w), fmt_pct(mo));
        } else if let Some((spent, limit)) = self.budget_totals() {
            line2 = format!("Budgets: {} of {}", fmt_money(spent), fmt_money(limit));
        }

        let speed_suffix = self
            .speed
            .map(|speed| format!(" · {}", fmt_speed(speed)))
            .unwrap_or_default();
        let line3 = match (&self.today, &self.warning) {
            (Some(stats), warning) => {
                let today = format!(
                    "Today: {} · {} tokens · {} sessions{speed_suffix}",
                    fmt_money(stats.cost),
                    fmt_tokens(stats.total_tokens()),
                    stats.sessions
                );
                match warning {
                    Some(warning) => format!("{today} · {}", truncate_chars(warning, 30)),
                    None => today,
                }
            }
            (None, Some(warning)) => format!("{}{speed_suffix}", truncate_chars(warning, 60)),
            (None, None) => match self.speed {
                Some(speed) => fmt_speed(speed),
                None => "—".into(),
            },
        };
        (renew_line, line1, line2, line3)
    }

    /// Multi-line report used by `--once`.
    pub fn report(&self) -> String {
        let mut out = format!("OpenCode usage — {}\n", self.at.format("%Y-%m-%d %H:%M"));
        if let Some(error) = &self.error {
            out.push_str(&format!("  error: {error}\n"));
            return out;
        }
        for (kind, meter) in self.meters() {
            let label = if kind == "rolling" { "5h" } else { kind };
            out.push_str(&format!(
                "  {label}: {}%{}{}\n",
                fmt_pct(meter.percent),
                reset_suffix(meter),
                if meter.limited { " LIMITED" } else { "" }
            ));
        }
        if self.meters().is_empty() {
            out.push_str("  no usage limits reported\n");
        }
        if let Some(ms) = self.renew_at() {
            out.push_str(&format!("  renews: {}\n", fmt_renew_date(ms)));
        }
        if let Some((spent, limit)) = self.budget_totals() {
            out.push_str(&format!(
                "  budgets: {} of {}\n",
                fmt_money(spent),
                fmt_money(limit)
            ));
            for budget in self.budgets.iter().take(5) {
                out.push_str(&format!(
                    "    {} — {} of {}\n",
                    budget.id,
                    fmt_money(budget.spent),
                    fmt_money(budget.limit)
                ));
            }
        }
        if let Some(stats) = &self.today {
            out.push_str(&format!(
                "  today: {} · {} tokens · {} sessions · {} steps\n",
                fmt_money(stats.cost),
                fmt_tokens(stats.total_tokens()),
                stats.sessions,
                stats.steps
            ));
        }
        if let Some(speed) = self.speed {
            out.push_str(&format!("  speed: {}\n", fmt_speed(speed)));
        }
        if let Some(warning) = &self.warning {
            out.push_str(&format!("  warning: {warning}\n"));
        }
        if let Some(url) = &self.usage_url {
            out.push_str(&format!("  usage page: {url}\n"));
        }
        out
    }
}

/// Data gathered from the local OpenCode service during one poll.
#[derive(Default)]
struct LocalSnapshot {
    go: Option<Go>,
    budgets: Vec<Budget>,
    usage_url: Option<String>,
    today: Option<Stats>,
    speed: Option<f64>,
    active: bool,
    warning: Option<String>,
    /// True when the service was registered and at least one API call
    /// succeeded. A reachable service with no data is *degraded*, not offline.
    reachable: bool,
}

/// Append a warning without discarding earlier ones (e.g. a failed console
/// call must stay visible even when today's stats load fine).
fn push_warning(warning: &mut Option<String>, message: impl AsRef<str>) {
    let message = truncate_chars(message.as_ref(), 80);
    match warning {
        Some(existing) => {
            existing.push_str(" · ");
            existing.push_str(&message);
        }
        None => *warning = Some(message),
    }
}

fn fetch_local(
    location_dir: &str,
    auto_start: bool,
    last_start: &mut Option<Instant>,
) -> LocalSnapshot {
    let registration = match read_registration() {
        Some(reg) => Some(reg),
        None => {
            let fresh = last_start.is_none_or(|t| t.elapsed() >= Duration::from_secs(300));
            if auto_start && fresh {
                *last_start = Some(Instant::now());
                spawn_start_service();
                wait_for_registration(Duration::from_secs(20))
            } else {
                None
            }
        }
    };

    let mut local = LocalSnapshot::default();
    let Some(registration) = registration else {
        local.warning = Some("OpenCode service offline".to_string());
        return local;
    };

    let client = Client::new(&registration, location_dir);
    let client_ref: &Client = &client;
    let (limits, stats, speed, active) = std::thread::scope(|scope| {
        let limits = scope.spawn(move || client_ref.limits());
        let stats = scope.spawn(move || client_ref.stats_since(midnight_ms()));
        let speed = scope.spawn(move || client_ref.latest_speed());
        let active = scope.spawn(move || client_ref.active());
        let limits = limits
            .join()
            .unwrap_or_else(|_| Err("limits request thread failed".to_string()));
        let stats = stats
            .join()
            .unwrap_or_else(|_| Err("stats request thread failed".to_string()));
        let speed = speed
            .join()
            .unwrap_or_else(|_| Err("speed request thread failed".to_string()));
        let active = active
            .join()
            .unwrap_or_else(|_| Err("active request thread failed".to_string()));
        (limits, stats, speed, active)
    });

    match limits {
        Ok(maybe_usage) => {
            local.reachable = true;
            if let Some(usage) = maybe_usage {
                local.usage_url = usage.usage_url();
                local.go = usage.go;
                local.budgets = usage.budgets;
            }
        }
        Err(error) => push_warning(&mut local.warning, error),
    }
    match stats {
        Ok(stats) => {
            local.reachable = true;
            local.today = Some(stats);
        }
        Err(error) => push_warning(&mut local.warning, error),
    }
    if let Ok(speed) = speed {
        local.speed = speed;
    }
    if let Ok(active) = active {
        local.active = active;
    }
    local
}

/// Combine the console and local results into a snapshot.
/// Console meters are authoritative (5h/weekly/monthly); the local service
/// provides today's cost, budgets, and a fallback for the meters.
fn assemble_snapshot(
    console: Result<Option<ConsoleLimits>, String>,
    local: LocalSnapshot,
) -> Snapshot {
    let LocalSnapshot {
        go: local_go,
        budgets,
        usage_url: local_url,
        today,
        speed,
        active,
        mut warning,
        reachable,
    } = local;

    let mut go = None;
    let mut usage_url = None;
    match console {
        Ok(Some(console)) => {
            go = Some(console.go);
            usage_url = console.usage_url;
        }
        Ok(None) => {}
        Err(error) => push_warning(&mut warning, format!("console: {error}")),
    }
    if go.is_none() {
        go = local_go;
    }
    if usage_url.is_none() {
        usage_url = local_url;
    }

    if go.is_none() && today.is_none() {
        if !reachable {
            let message = warning.unwrap_or_else(|| "no usage data reported".to_string());
            return Snapshot::offline(format!("API error: {message}"));
        }
        // The service answered, but reported neither meters nor stats.
        if warning.is_none() {
            warning = Some("no usage data reported".to_string());
        }
    }

    Snapshot {
        at: Local::now(),
        go,
        budgets,
        usage_url,
        today,
        speed,
        active,
        error: None,
        warning,
    }
}

/// Fetch one usage snapshot. `last_start` rate-limits `--auto-start` attempts
/// to at most one service start every 5 minutes.
pub fn fetch_snapshot(
    location_dir: &str,
    auto_start: bool,
    last_start: &mut Option<Instant>,
) -> Snapshot {
    let (console, local) = std::thread::scope(|scope| {
        let console = scope.spawn(console_limits);
        let local = fetch_local(location_dir, auto_start, last_start);
        let console = match console.join() {
            Ok(result) => result,
            Err(_) => Err("console request thread failed".to_string()),
        };
        (console, local)
    });
    assemble_snapshot(console, local)
}

// ---------------------------------------------------------------------------
// Formatting helpers
// ---------------------------------------------------------------------------

pub fn fmt_pct(value: f64) -> String {
    format!("{}", value.clamp(0.0, 100.0).round() as i64)
}

pub fn fmt_money(value: f64) -> String {
    if value.abs() >= 1000.0 {
        format!("${:.1}k", value / 1000.0)
    } else {
        format!("${value:.2}")
    }
}

pub fn fmt_tokens(n: u64) -> String {
    if n >= 1_000_000_000 {
        format!("{:.1}B", n as f64 / 1e9)
    } else if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1e6)
    } else if n >= 10_000 {
        format!("{:.0}K", n as f64 / 1e3)
    } else {
        format!("{n}")
    }
}

/// Generation speed label, e.g. `103 tok/s`.
pub fn fmt_speed(value: f64) -> String {
    if !value.is_finite() || value <= 0.0 {
        return "—".to_string();
    }
    if value >= 100.0 {
        format!("{value:.0} tok/s")
    } else {
        format!("{value:.1} tok/s")
    }
}

/// Local date like `Dec 21, 2026` for an epoch-milliseconds instant.
pub fn fmt_renew_date(ms: f64) -> String {
    Local
        .timestamp_millis_opt(ms as i64)
        .single()
        .map(|date| date.format("%b %-d, %Y").to_string())
        .unwrap_or_else(|| "unknown".into())
}

fn now_ms() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as f64)
        .unwrap_or(0.0)
}

fn reset_suffix(meter: &Meter) -> String {
    match meter.resets_at {
        Some(ms) => format!(" · resets in {}", fmt_reset_ms(ms)),
        None => String::new(),
    }
}

pub fn fmt_reset_ms(resets_at: f64) -> String {
    let secs = ((resets_at - now_ms()) / 1000.0).round() as i64;
    if secs <= 0 {
        return "now".into();
    }
    let days = secs / 86_400;
    let hours = (secs % 86_400) / 3_600;
    let minutes = (secs % 3_600) / 60;
    if days > 0 {
        format!("{days}d {hours}h")
    } else if hours > 0 {
        format!("{hours}h {minutes}m")
    } else {
        format!("{minutes}m")
    }
}

pub fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut cut: String = text.chars().take(max.saturating_sub(1)).collect();
    cut.push('…');
    cut
}

fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

fn midnight_ms() -> i64 {
    let now = Local::now();
    let midnight = now.date_naive().and_time(NaiveTime::MIN);
    Local
        .from_local_datetime(&midnight)
        .single()
        .unwrap_or(now)
        .timestamp_millis()
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_formatting() {
        assert_eq!(fmt_tokens(0), "0");
        assert_eq!(fmt_tokens(9_999), "9999");
        assert_eq!(fmt_tokens(10_000), "10K");
        assert_eq!(fmt_tokens(1_540_000), "1.5M");
        assert_eq!(fmt_tokens(2_300_000_000), "2.3B");
    }

    #[test]
    fn money_formatting() {
        assert_eq!(fmt_money(0.0), "$0.00");
        assert_eq!(fmt_money(0.198), "$0.20");
        assert_eq!(fmt_money(1234.5), "$1.2k");
    }

    #[test]
    fn speed_formatting() {
        assert_eq!(fmt_speed(103.4), "103 tok/s");
        assert_eq!(fmt_speed(42.26), "42.3 tok/s");
        assert_eq!(fmt_speed(9.99), "10.0 tok/s");
        assert_eq!(fmt_speed(0.0), "—");
        assert_eq!(fmt_speed(-1.0), "—");
        assert_eq!(fmt_speed(f64::NAN), "—");
    }

    #[test]
    fn model_display_name_keeps_non_default_variant() {
        let mut model = ModelRef {
            id: "glm-5.3".into(),
            provider_id: "opencode-go".into(),
            variant: Some("default".into()),
        };
        assert_eq!(model.display_name(), "glm-5.3");
        model.variant = Some("her".into());
        assert_eq!(model.display_name(), "glm-5.3 (her)");
        model.variant = None;
        assert_eq!(model.display_name(), "glm-5.3");
    }

    #[test]
    fn stats_parses_model_breakdown() {
        let json = r#"{
            "sessions": 2,
            "prompts": 3,
            "steps": 7,
            "tokens": {"input": 100, "output": 20, "reasoning": 5, "cache": {"read": 300, "write": 0}},
            "cost": 0.25,
            "tools": {"mode": "summary", "totals": {"calls": 12, "succeeded": 10, "failed": 1, "unfinished": 1}},
            "models": [{
                "model": {"id": "glm-5.3", "providerID": "opencode-go", "variant": "default"},
                "steps": 4,
                "tokens": {"input": 10, "output": 2, "reasoning": 1, "cache": {"read": 30, "write": 0}},
                "cost": 0.01
            }]
        }"#;
        let stats: Stats = serde_json::from_str(json).unwrap();
        assert_eq!(stats.total_tokens(), 425);
        assert_eq!(stats.tools.totals.calls, 12);
        assert_eq!(stats.tools.totals.succeeded, 10);
        assert_eq!(stats.tools.totals.failed, 1);
        assert_eq!(stats.tools.totals.unfinished, 1);
        assert_eq!(stats.models.len(), 1);
        assert_eq!(stats.models[0].model.display_name(), "glm-5.3");
        assert_eq!(stats.models[0].model.provider_id, "opencode-go");
        assert_eq!(stats.models[0].total_tokens(), 43);
    }

    #[test]
    fn message_speed_uses_generation_tokens_and_stream_time() {
        let message = |first_token, streamed, completed, output, reasoning| AssistantMessage {
            model: ModelRef::default(),
            time: MessageTime {
                created: Some(500.0),
                first_token,
                streamed,
                completed,
            },
            tokens: Some(Tokens {
                output,
                reasoning,
                ..Default::default()
            }),
        };
        // 300 output + 100 reasoning over 4 s.
        let complete = message(Some(1_000.0), Some(5_000.0), Some(5_400.0), 300, 100);
        assert_eq!(message_speed_parts(&complete), Some((400.0, 4.0)));
        assert_eq!(message_speed(&complete), Some(100.0));
        // Fall back to `completed` when `streamed` is absent.
        let fallback = message(Some(1_000.0), None, Some(3_000.0), 100, 0);
        assert_eq!(message_speed(&fallback), Some(50.0));
        // Streaming messages carry no tokens yet / zero-length timing is ignored.
        let incomplete = AssistantMessage {
            tokens: None,
            ..complete.clone()
        };
        assert_eq!(message_speed(&incomplete), None);
        let zero_len = message(Some(5_000.0), Some(5_000.0), None, 10, 0);
        assert_eq!(message_speed(&zero_len), None);
        let no_tokens = message(Some(1_000.0), Some(2_000.0), None, 0, 0);
        assert_eq!(message_speed(&no_tokens), None);
    }

    #[test]
    fn period_starts_cover_local_day_week_month_year() {
        let now = Local
            .with_ymd_and_hms(2026, 12, 18, 15, 30, 0)
            .single()
            .unwrap();
        let starts = period_starts(now);
        assert_eq!(
            starts.map(|(label, _)| label),
            ["Day", "Week", "Month", "Year"]
        );
        let dates: Vec<String> = starts
            .iter()
            .map(|(_, ms)| {
                Local
                    .timestamp_millis_opt(*ms)
                    .single()
                    .unwrap()
                    .format("%Y-%m-%d %H:%M")
                    .to_string()
            })
            .collect();
        assert_eq!(dates[0], "2026-12-18 00:00");
        assert_eq!(dates[1], "2026-12-14 00:00");
        assert_eq!(dates[2], "2026-12-01 00:00");
        assert_eq!(dates[3], "2026-01-01 00:00");
    }

    #[test]
    fn snapshot_speed_appears_in_menu_line() {
        let snapshot = Snapshot {
            at: Local::now(),
            go: None,
            budgets: Vec::new(),
            usage_url: None,
            today: Some(Stats::default()),
            speed: Some(103.4),
            active: false,
            error: None,
            warning: None,
        };
        let (_, _, _, line3) = snapshot.menu_texts();
        assert!(line3.ends_with("103 tok/s"), "{line3}");
        assert!(snapshot.report().contains("speed: 103 tok/s"));

        let assembled = assemble_snapshot(
            Ok(None),
            LocalSnapshot {
                reachable: true,
                today: Some(Stats::default()),
                speed: Some(42.0),
                ..Default::default()
            },
        );
        assert_eq!(assembled.speed, Some(42.0));
        assert!(assembled.menu_texts().3.contains("42.0 tok/s"));
    }

    #[test]
    fn percent_encoding_windows_path() {
        assert_eq!(
            percent_encode("D:\\Projects\\oc-jb"),
            "D%3A%5CProjects%5Coc-jb"
        );
    }

    #[test]
    fn truncation_is_char_safe() {
        assert_eq!(truncate_chars("abcdef", 3), "ab…");
        assert_eq!(truncate_chars("ab", 5), "ab");
    }

    #[test]
    fn offline_snapshot_lines() {
        let snapshot = Snapshot::offline("OpenCode service unreachable");
        assert!(snapshot.is_offline());
        let (line1, _, _, _) = snapshot.menu_texts();
        assert_eq!(line1, "OpenCode service unreachable");
    }

    #[test]
    fn meters_snapshot_lines() {
        let snapshot = Snapshot {
            at: Local::now(),
            go: Some(Go {
                rolling: Some(Meter {
                    percent: 42.0,
                    limited: false,
                    resets_at: Some(now_ms() + 7_200_000.0),
                }),
                weekly: Some(Meter {
                    percent: 12.0,
                    limited: false,
                    resets_at: Some(now_ms() + 86_400_000.0),
                }),
                monthly: Some(Meter {
                    percent: 5.0,
                    limited: false,
                    resets_at: Some(now_ms() + 900_000_000.0),
                }),
            }),
            budgets: vec![Budget {
                id: "b1".into(),
                limit: 10.0,
                spent: 3.2,
                resets_at: None,
                picked: true,
            }],
            usage_url: Some("https://example.com/usage".into()),
            today: Some(Stats {
                sessions: 3,
                prompts: 7,
                steps: 33,
                tokens: Tokens {
                    input: 100_000,
                    output: 6_000,
                    reasoning: 45_000,
                    cache: CacheTokens {
                        read: 600_000,
                        write: 0,
                    },
                },
                cost: 0.0,
                tools: Default::default(),
                models: Vec::new(),
            }),
            speed: None,
            active: false,
            error: None,
            warning: None,
        };
        assert!(!snapshot.is_offline());
        assert_eq!(snapshot.headline_pct(), Some(42.0));
        assert!(!snapshot.limited());
        assert_eq!(
            snapshot.renew_at(),
            snapshot
                .go
                .as_ref()
                .unwrap()
                .monthly
                .as_ref()
                .unwrap()
                .resets_at
        );
        let (renew_line, line1, line2, line3) = snapshot.menu_texts();
        assert!(renew_line.starts_with("Renews "), "{renew_line}");
        assert!(line1.starts_with("5h 42%"), "{line1}");
        assert!(line2.starts_with("Weekly 12%"), "{line2}");
        assert!(line3.starts_with("Today: $0.00 · 751K tokens"), "{line3}");
    }

    #[test]
    fn renew_line_uses_monthly_reset() {
        let snapshot = Snapshot {
            at: Local::now(),
            go: Some(Go {
                rolling: Some(Meter {
                    percent: 1.0,
                    limited: false,
                    resets_at: None,
                }),
                weekly: None,
                monthly: Some(Meter {
                    percent: 2.0,
                    limited: false,
                    resets_at: Some(now_ms() + 900_000_000.0),
                }),
            }),
            budgets: Vec::new(),
            usage_url: None,
            today: Some(Stats::default()),
            speed: None,
            active: false,
            error: None,
            warning: None,
        };
        let text = fmt_renew_date(snapshot.renew_at().unwrap());
        // Shape check ("Mmm D, YYYY") rather than a fixed date: the reset
        // time is relative to now, so the exact date varies by day and
        // timezone.
        let cleaned = text.replace(',', "");
        let parts: Vec<&str> = cleaned.split(' ').collect();
        assert_eq!(parts.len(), 3, "{text}");
        assert!(parts[0].chars().all(|c| c.is_ascii_alphabetic()), "{text}");
        assert!(parts[1].chars().all(|c| c.is_ascii_digit()), "{text}");
        assert_eq!(parts[2].len(), 4, "{text}");
        let (renew_line, _, _, _) = snapshot.menu_texts();
        assert_eq!(renew_line, format!("Renews {text}"));
    }

    #[test]
    fn renew_line_hidden_without_monthly_meter() {
        // Only a 5h meter: its reset is not the subscription renewal, so the
        // renewal line stays blank.
        let snapshot = Snapshot {
            at: Local::now(),
            go: Some(Go {
                rolling: Some(Meter {
                    percent: 1.0,
                    limited: false,
                    resets_at: Some(now_ms() + 3_600_000.0),
                }),
                weekly: None,
                monthly: None,
            }),
            budgets: Vec::new(),
            usage_url: None,
            today: Some(Stats::default()),
            speed: None,
            active: false,
            error: None,
            warning: None,
        };
        assert_eq!(snapshot.renew_at(), None);
        let (renew_line, _, _, _) = snapshot.menu_texts();
        assert_eq!(renew_line, "—");
    }

    /// RFC-3339 timestamp `seconds` from now, so the fixture never goes stale.
    fn iso_in(seconds: i64) -> String {
        use chrono::{Duration, Utc};
        (Utc::now() + Duration::seconds(seconds)).to_rfc3339()
    }

    #[test]
    fn console_status_parses_microcent_meters() {
        let json = r#"{
            "subscriberUserId": "acc_test",
            "access": {
                "meters": {
                    "fiveHour": {
                        "startsAt": "{FIVE_HOUR_START}",
                        "resetsAt": "{FIVE_HOUR_RESET}",
                        "limitMicroCents": "1200000000",
                        "usedMicroCents": "203580808"
                    },
                    "week": {
                        "resetsAt": "{WEEK_RESET}",
                        "limitMicroCents": "3000000000",
                        "usedMicroCents": "271926659"
                    },
                    "month": {
                        "resetsAt": "{MONTH_RESET}",
                        "limitMicroCents": "6000000000",
                        "usedMicroCents": "271926659"
                    }
                }
            }
        }"#
        .replace("{FIVE_HOUR_START}", &iso_in(-5 * 3600))
        .replace("{FIVE_HOUR_RESET}", &iso_in(5 * 3600))
        .replace("{WEEK_RESET}", &iso_in(5 * 86_400))
        .replace("{MONTH_RESET}", &iso_in(20 * 86_400));
        let status: ConsoleStatus = serde_json::from_str(&json).unwrap();
        let go = status.access.and_then(|a| a.meters).unwrap().into_go();
        assert!(!go.is_empty());

        let five_hour = go.rolling.unwrap();
        assert!(
            (five_hour.percent - 16.965).abs() < 0.01,
            "{}",
            five_hour.percent
        );
        assert!(!five_hour.limited);
        assert!(
            five_hour.resets_at.unwrap() > now_ms(),
            "reset should be in the future"
        );

        let week = go.weekly.unwrap();
        assert!((week.percent - 9.064).abs() < 0.01, "{}", week.percent);

        let month = go.monthly.unwrap();
        assert!((month.percent - 4.532).abs() < 0.01, "{}", month.percent);
    }

    #[test]
    fn console_meter_without_limit_is_skipped() {
        let json = r#"{"fiveHour": {"limitMicroCents": "0", "usedMicroCents": "5"}}"#;
        let meters: ConsoleMeters = serde_json::from_str(json).unwrap();
        assert!(meters.into_go().is_empty());
    }

    #[test]
    fn console_meter_at_limit_is_limited() {
        let json = r#"{"fiveHour": {"limitMicroCents": "100", "usedMicroCents": "150"}}"#;
        let meters: ConsoleMeters = serde_json::from_str(json).unwrap();
        let go = meters.into_go();
        let five_hour = go.rolling.unwrap();
        assert_eq!(five_hour.percent, 100.0);
        assert!(five_hour.limited);
    }

    fn console_with(go: Go) -> Result<Option<ConsoleLimits>, String> {
        Ok(Some(ConsoleLimits {
            go,
            usage_url: Some(CONSOLE_USAGE_URL.to_string()),
        }))
    }

    fn meter(percent: f64) -> Meter {
        Meter {
            percent,
            limited: percent >= 100.0,
            resets_at: None,
        }
    }

    #[test]
    fn headline_uses_max_of_all_meters() {
        let snapshot = Snapshot {
            at: Local::now(),
            go: Some(Go {
                rolling: Some(meter(10.0)),
                weekly: Some(meter(95.0)),
                monthly: Some(meter(20.0)),
            }),
            budgets: Vec::new(),
            usage_url: None,
            today: None,
            speed: None,
            active: false,
            error: None,
            warning: None,
        };
        assert_eq!(snapshot.headline_pct(), Some(95.0));
    }

    #[test]
    fn reachable_service_without_data_is_degraded_not_offline() {
        let snapshot = assemble_snapshot(
            Ok(None),
            LocalSnapshot {
                reachable: true,
                ..Default::default()
            },
        );
        assert!(!snapshot.is_offline());
        assert!(snapshot.go.is_none());
        assert_eq!(snapshot.warning.as_deref(), Some("no usage data reported"));
        let (_, line1, _, line3) = snapshot.menu_texts();
        assert_eq!(line1, "No usage limits reported");
        assert_eq!(line3, "no usage data reported");
    }

    #[test]
    fn service_unreachable_without_data_is_offline() {
        let snapshot = assemble_snapshot(
            Ok(None),
            LocalSnapshot {
                warning: Some("connection refused".into()),
                ..Default::default()
            },
        );
        assert!(snapshot.is_offline());
        assert!(snapshot
            .menu_texts()
            .0
            .starts_with("API error: connection refused"));
    }

    #[test]
    fn console_warning_survives_successful_stats() {
        let snapshot = assemble_snapshot(
            Err("401 unauthorized".into()),
            LocalSnapshot {
                reachable: true,
                today: Some(Stats::default()),
                ..Default::default()
            },
        );
        assert!(!snapshot.is_offline());
        let warning = snapshot.warning.as_deref().unwrap();
        assert!(warning.contains("console: 401 unauthorized"), "{warning}");
        let (_, _, _, line3) = snapshot.menu_texts();
        assert!(line3.starts_with("Today:"), "{line3}");
        assert!(line3.contains("console: 401 unauthorized"), "{line3}");
        assert!(snapshot.report().contains("console: 401 unauthorized"));
    }

    #[test]
    fn console_meters_override_local_meters_but_local_fills_gaps() {
        let console = console_with(Go {
            rolling: Some(meter(12.0)),
            weekly: None,
            monthly: None,
        });
        let local = LocalSnapshot {
            reachable: true,
            go: Some(Go {
                rolling: Some(meter(90.0)),
                weekly: Some(meter(33.0)),
                monthly: None,
            }),
            budgets: vec![Budget {
                id: "b".into(),
                limit: 10.0,
                spent: 1.0,
                resets_at: None,
                picked: true,
            }],
            usage_url: Some("http://local/usage".into()),
            today: None,
            speed: None,
            active: false,
            warning: None,
        };
        let snapshot = assemble_snapshot(console, local);
        let go = snapshot.go.as_ref().unwrap();
        assert_eq!(go.rolling.as_ref().unwrap().percent, 12.0);
        assert!(go.weekly.is_none());
        assert_eq!(snapshot.budgets.len(), 1);
        assert_eq!(snapshot.usage_url.as_deref(), Some(CONSOLE_USAGE_URL));

        let snapshot = assemble_snapshot(
            Ok(None),
            LocalSnapshot {
                reachable: true,
                go: Some(Go {
                    rolling: None,
                    weekly: Some(meter(33.0)),
                    monthly: None,
                }),
                usage_url: Some("http://local/usage".into()),
                ..Default::default()
            },
        );
        assert_eq!(snapshot.headline_pct(), Some(33.0));
        assert_eq!(snapshot.usage_url.as_deref(), Some("http://local/usage"));
    }
}
