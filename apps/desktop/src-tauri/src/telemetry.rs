//! Opt-in, privacy-preserving Sentry-compatible telemetry for the desktop app.
//!
//! The endpoint is compile-time only (`BUS_BADGER_SENTRY_DSN` via `option_env!`):
//! it is never read from IPC, runtime environment variables, config files, capture
//! files, or JavaScript. Payloads are strictly allowlisted and sanitized, events
//! are deduplicated and rate-limited, and dispatch is non-blocking.

use bus_badger_core::diagnostics::{
    atomic_write_bytes, default_diagnostics_dir, sanitize_diagnostic_text,
};
use bus_badger_core::CrashReport;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};
use std::hash::BuildHasher;
use std::io::Read;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{sync_channel, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Build-time Sentry DSN (compile-time only; never from IPC/env/config/JS).
const BUILD_TIME_SENTRY_DSN: Option<&str> = option_env!("BUS_BADGER_SENTRY_DSN");

pub const MAX_ENVELOPE_BYTES: usize = 32 * 1024;
pub const MAX_BREADCRUMBS: usize = 20;
pub const MAX_BREADCRUMB_CHARS: usize = 256;
pub const MAX_MESSAGE_CHARS: usize = 4096;
pub const MAX_EVENTS_PER_WINDOW: usize = 10;
pub const WINDOW_SECS: u64 = 600;
pub const MAX_EVENTS_PER_SESSION: u32 = 30;
pub const DEDUP_COOLDOWN_SECS: u64 = 300;
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
pub const GLOBAL_TIMEOUT: Duration = Duration::from_secs(5);
pub const MAX_RESPONSE_DRAIN_BYTES: u64 = 1024;

const MAX_SOURCE_CHARS: usize = 128;
const MAX_COMPONENT_CHARS: usize = 64;
const MAX_BACKTRACE_CHARS: usize = 16_384;
const MAX_BACKTRACE_FRAMES: usize = 50;
const MAX_DRIVER_CHARS: usize = 64;
const QUEUE_CAPACITY: usize = 16;

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

fn sanitized_truncated(input: &str, max_chars: usize) -> String {
    truncate_chars(&sanitize_diagnostic_text(input), max_chars)
}

fn hex_first_16_bytes(digest: &[u8]) -> String {
    let mut out = String::with_capacity(32);
    for byte in digest.iter().take(16) {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// ISO-8601 UTC timestamp (`YYYY-MM-DDTHH:MM:SSZ`) from epoch milliseconds.
fn iso8601_from_ms(ms: u64) -> String {
    let secs = (ms / 1000) as i64;
    let days = secs.div_euclid(86_400);
    let day_secs = secs.rem_euclid(86_400);
    let (hour, minute, second) = (day_secs / 3600, (day_secs % 3600) / 60, day_secs % 60);
    // Civil-from-days algorithm (Howard Hinnant).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let mut year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    if month <= 2 {
        year += 1;
    }
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TelemetryDecision {
    Undecided,
    Enabled,
    Disabled,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TelemetryStatus {
    pub decision: TelemetryDecision,
    pub effective_enabled: bool,
    pub endpoint_configured: bool,
    pub env_disabled: bool,
    pub env_disabled_reason: Option<String>,
    pub events_sent_this_session: u32,
    pub events_dropped_rate_limit: u32,
}

/// A validated, public `https://` Sentry/GlitchTip DSN.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedSentryDsn {
    pub public_key: String,
    pub host_port: String,
    pub path_prefix: String,
    pub project_id: String,
    pub envelope_url: String,
}

fn parse_port(raw: &str) -> Result<u16, String> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return Err("invalid DSN port".to_string());
    }
    let port: u32 = raw
        .parse()
        .map_err(|_| "invalid DSN port".to_string())?;
    if !(1..=65_535).contains(&port) {
        return Err("DSN port out of range".to_string());
    }
    Ok(port as u16)
}

fn is_safe_path_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn reject_ip_host(host: &str) -> Result<(), String> {
    let Ok(ip) = host.parse::<IpAddr>() else {
        return Ok(());
    };
    match ip {
        IpAddr::V4(v4) => {
            let octets = v4.octets();
            let cgnat = octets[0] == 100 && (64..=127).contains(&octets[1]);
            if v4.is_loopback()
                || v4.is_unspecified()
                || v4.is_multicast()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_broadcast()
                || v4.is_documentation()
                || cgnat
            {
                return Err("DSN host is a non-public IP address".to_string());
            }
        }
        IpAddr::V6(v6) => {
            let seg0 = v6.segments()[0];
            if v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (seg0 & 0xfe00) == 0xfc00
                || (seg0 & 0xffc0) == 0xfe80
            {
                return Err("DSN host is a non-public IP address".to_string());
            }
        }
    }
    Ok(())
}

fn validate_hostname(host: &str) -> Result<(), String> {
    if host.is_empty() || host.len() > 253 {
        return Err("invalid DSN host".to_string());
    }
    let lower = host.to_ascii_lowercase();
    if lower == "localhost"
        || lower.ends_with(".localhost")
        || lower.ends_with(".local")
        || lower.ends_with(".internal")
    {
        return Err("DSN host is a local name".to_string());
    }
    for label in host.split('.') {
        if label.is_empty()
            || label.len() > 63
            || label.starts_with('-')
            || label.ends_with('-')
            || !label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return Err("invalid DSN host".to_string());
        }
    }
    reject_ip_host(host)
}

impl ParsedSentryDsn {
    pub fn parse(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err("empty DSN".to_string());
        }
        if trimmed
            .chars()
            .any(|c| c.is_whitespace() || c.is_control())
        {
            return Err("DSN contains whitespace or control characters".to_string());
        }
        if trimmed.contains('?') || trimmed.contains('#') || trimmed.contains("..") {
            return Err("DSN contains a forbidden sequence".to_string());
        }
        let rest = trimmed
            .strip_prefix("https://")
            .ok_or_else(|| "DSN must use https://".to_string())?;

        let (auth, host_and_path) = rest
            .split_once('@')
            .ok_or_else(|| "DSN is missing its public key".to_string())?;
        if host_and_path.contains('@') {
            return Err("DSN host contains '@'".to_string());
        }
        if !(8..=128).contains(&auth.len())
            || !auth.bytes().all(|b| b.is_ascii_alphanumeric())
        {
            return Err("DSN public key must be 8..=128 alphanumeric characters".to_string());
        }

        let (host_port, path) = host_and_path
            .split_once('/')
            .ok_or_else(|| "DSN is missing a project id".to_string())?;
        let segments: Vec<&str> = path.split('/').collect();
        if segments.iter().any(|s| s.is_empty()) {
            return Err("DSN path contains an empty segment".to_string());
        }
        let Some(project_id) = segments.last() else {
            return Err("DSN is missing a project id".to_string());
        };
        if project_id.is_empty()
            || project_id.len() > 20
            || !project_id.bytes().all(|b| b.is_ascii_digit())
        {
            return Err("DSN project id must be 1..=20 digits".to_string());
        }
        let prefix_segments = &segments[..segments.len() - 1];
        if !prefix_segments.iter().all(|s| is_safe_path_segment(s)) {
            return Err("DSN path prefix contains an unsafe segment".to_string());
        }
        let path_prefix = if prefix_segments.is_empty() {
            String::new()
        } else {
            format!("/{}", prefix_segments.join("/"))
        };

        if let Some(bracketed) = host_port.strip_prefix('[') {
            let (host, after) = bracketed
                .split_once(']')
                .ok_or_else(|| "DSN IPv6 host is not bracketed correctly".to_string())?;
            if !after.is_empty() {
                let port_raw = after
                    .strip_prefix(':')
                    .ok_or_else(|| "DSN IPv6 host has trailing data".to_string())?;
                parse_port(port_raw)?;
            }
            // Bracketed form is for literal IPs; reject non-public ones.
            if host.parse::<IpAddr>().is_err() {
                return Err("DSN IPv6 host is invalid".to_string());
            }
            reject_ip_host(host)?;
        } else {
            if host_port.matches(':').count() > 1 {
                return Err("DSN host contains too many ':'".to_string());
            }
            let host = match host_port.split_once(':') {
                Some((host, port_raw)) => {
                    parse_port(port_raw)?;
                    host
                }
                None => host_port,
            };
            validate_hostname(host)?;
        }

        let envelope_url =
            format!("https://{host_port}{path_prefix}/api/{project_id}/envelope/");
        Ok(Self {
            public_key: auth.to_string(),
            host_port: host_port.to_string(),
            path_prefix,
            project_id: (*project_id).to_string(),
            envelope_url,
        })
    }

    pub fn auth_header(&self, version: &str) -> String {
        format!(
            "Sentry sentry_version=7, sentry_client=bus-badger-desktop/{version}, sentry_key={}",
            self.public_key
        )
    }
}

fn env_truthy(value: Option<&str>) -> bool {
    value.is_some_and(|v| {
        let v = v.trim();
        v.eq_ignore_ascii_case("1") || v.eq_ignore_ascii_case("true")
    })
}

pub fn is_env_blocked_from_values(
    dnt: Option<&str>,
    no_tel: Option<&str>,
) -> Option<&'static str> {
    if env_truthy(dnt) {
        Some("DO_NOT_TRACK")
    } else if env_truthy(no_tel) {
        Some("BUS_BADGER_NO_TELEMETRY")
    } else {
        None
    }
}

pub fn is_env_telemetry_blocked() -> Option<&'static str> {
    is_env_blocked_from_values(
        std::env::var("DO_NOT_TRACK").ok().as_deref(),
        std::env::var("BUS_BADGER_NO_TELEMETRY").ok().as_deref(),
    )
}

/// Build the telemetry HTTP agent with the `ring` Rustls crypto provider,
/// short timeouts, and redirects completely disabled.
pub fn build_telemetry_agent() -> ureq::Agent {
    // Use `ring` rather than `aws-lc-rs` so cross-compilation requires no
    // CMake/NASM build toolchain (mirrors the fx2lafw firmware downloader).
    #[allow(deprecated)]
    let crypto_provider = rustls::crypto::ring::default_provider();
    let tls_config = ureq::tls::TlsConfig::builder()
        .unversioned_rustls_crypto_provider(Arc::new(crypto_provider))
        .build();
    let config = ureq::Agent::config_builder()
        .timeout_connect(Some(CONNECT_TIMEOUT))
        .timeout_global(Some(GLOBAL_TIMEOUT))
        .max_redirects(0)
        .tls_config(tls_config)
        .build();
    config.into()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SanitizedBreadcrumb {
    pub timestamp_ms: u64,
    pub level: String,
    pub source: String,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedTelemetryConfig {
    schema: u32,
    decision: TelemetryDecision,
    install_id: Option<String>,
    updated_at_ms: u64,
}

struct Inner {
    decision: TelemetryDecision,
    install_id: Option<String>,
    updated_at_ms: u64,
    events_sent_this_session: u32,
    events_dropped_rate_limit: u32,
    window: VecDeque<Instant>,
    dedup: HashMap<String, Instant>,
    breadcrumbs: VecDeque<SanitizedBreadcrumb>,
    dry_run_envelopes: Vec<Vec<u8>>,
    install_counter: u64,
    event_seq: u64,
}

struct SendJob {
    envelope: Vec<u8>,
    url: String,
    auth_header: String,
}

pub struct TelemetryManager {
    config_path: PathBuf,
    dsn: Option<ParsedSentryDsn>,
    env_override: Option<Option<&'static str>>,
    dry_run: bool,
    inner: Mutex<Inner>,
    sender: Mutex<Option<SyncSender<SendJob>>>,
    started_at: Instant,
}

fn load_persisted(path: &Path) -> (TelemetryDecision, Option<String>, u64) {
    let Ok(bytes) = std::fs::read(path) else {
        return (TelemetryDecision::Undecided, None, 0);
    };
    let Ok(parsed) = serde_json::from_slice::<PersistedTelemetryConfig>(&bytes) else {
        return (TelemetryDecision::Undecided, None, 0);
    };
    if parsed.schema != 1 {
        return (TelemetryDecision::Undecided, None, 0);
    }
    let install_id = parsed.install_id.filter(|id| {
        id.len() == 32
            && id.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    });
    (parsed.decision, install_id, parsed.updated_at_ms)
}

fn generate_install_id(counter: u64) -> String {
    let now = now_ms();
    let random_hash = std::collections::hash_map::RandomState::new()
        .hash_one((now, std::process::id(), counter, Instant::now()));
    let mut hasher = Sha256::new();
    hasher.update(now.to_le_bytes());
    hasher.update(random_hash.to_le_bytes());
    hasher.update(std::process::id().to_le_bytes());
    hasher.update(counter.to_le_bytes());
    hasher.update(std::env::consts::OS.as_bytes());
    hasher.update(std::env::consts::ARCH.as_bytes());
    hex_first_16_bytes(&hasher.finalize())
}

fn normalize_digits(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut in_run = false;
    for c in input.chars() {
        if c.is_ascii_digit() {
            if !in_run {
                out.push('#');
            }
            in_run = true;
        } else {
            out.push(c);
            in_run = false;
        }
    }
    out
}

fn fingerprint(source: &str, sanitized_message: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(source.as_bytes());
    hasher.update(b"\0");
    hasher.update(normalize_digits(sanitized_message).as_bytes());
    let mut out = String::with_capacity(64);
    for byte in hasher.finalize() {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

fn prepare_backtrace_frames(backtrace: Option<&str>) -> Vec<String> {
    let Some(raw) = backtrace else {
        return Vec::new();
    };
    let cleaned = sanitized_truncated(raw, MAX_BACKTRACE_CHARS);
    cleaned
        .lines()
        .map(|line| sanitized_truncated(line.trim(), MAX_BREADCRUMB_CHARS))
        .filter(|line| !line.is_empty())
        .take(MAX_BACKTRACE_FRAMES)
        .collect()
}

#[derive(Debug, Clone, Copy)]
struct EventText<'a> {
    component: &'a str,
    source: &'a str,
    level: &'a str,
    message: &'a str,
}

#[derive(Debug, Clone, Copy)]
struct EventContext<'a> {
    install_id: &'a Option<String>,
    uptime_sec: u64,
    event_id: &'a str,
    timestamp_ms: u64,
}

fn build_event_value(
    text: EventText<'_>,
    backtrace_frames: &[String],
    driver_id: Option<&str>,
    breadcrumbs: &[SanitizedBreadcrumb],
    ctx: &EventContext<'_>,
) -> Value {
    let mut tags = json!({
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "component": text.component,
        "source": text.source,
    });
    if let Some(driver) = driver_id {
        if let Some(map) = tags.as_object_mut() {
            map.insert("driver_id".to_string(), json!(driver));
        }
    }
    let mut exception_value = json!({
        "type": "Error",
        "value": text.message,
    });
    if !backtrace_frames.is_empty() {
        let frames: Vec<Value> = backtrace_frames
            .iter()
            .map(|line| json!({ "filename": "<backtrace>", "function": line }))
            .collect();
        if let Some(map) = exception_value.as_object_mut() {
            map.insert("stacktrace".to_string(), json!({ "frames": frames }));
        }
    }
    let breadcrumb_values: Vec<Value> = breadcrumbs
        .iter()
        .map(|b| {
            json!({
                "timestamp": b.timestamp_ms as f64 / 1000.0,
                "category": b.source,
                "message": b.message,
                "level": b.level,
            })
        })
        .collect();
    let platform = if text.component.eq_ignore_ascii_case("frontend") {
        "javascript"
    } else {
        "rust"
    };
    let mut event = json!({
        "event_id": ctx.event_id,
        "timestamp": ctx.timestamp_ms as f64 / 1000.0,
        "platform": platform,
        "level": text.level,
        "release": format!("bus-badger@{}", env!("CARGO_PKG_VERSION")),
        "environment": "production",
        "tags": tags,
        "exception": { "values": [exception_value] },
        "breadcrumbs": { "values": breadcrumb_values },
        "extra": {
            "app_version": env!("CARGO_PKG_VERSION"),
            "uptime_sec": ctx.uptime_sec,
        },
    });
    if let (Some(id), Some(map)) = (ctx.install_id.as_deref(), event.as_object_mut()) {
        map.insert("user".to_string(), json!({ "id": id }));
    }
    event
}

fn assemble_envelope(event_id: &str, timestamp_ms: u64, event: &Value) -> Vec<u8> {
    let event_json = serde_json::to_vec(event).unwrap_or_default();
    let header = json!({
        "event_id": event_id,
        "sent_at": iso8601_from_ms(timestamp_ms),
    });
    let item_header = json!({ "type": "event", "length": event_json.len() });
    let mut out = Vec::with_capacity(event_json.len() + 128);
    out.extend_from_slice(serde_json::to_string(&header).unwrap_or_default().as_bytes());
    out.push(b'\n');
    out.extend_from_slice(
        serde_json::to_string(&item_header)
            .unwrap_or_default()
            .as_bytes(),
    );
    out.push(b'\n');
    out.extend_from_slice(&event_json);
    out.push(b'\n');
    out
}

fn build_envelope_bytes(
    text: EventText<'_>,
    backtrace_frames: Vec<String>,
    driver_id: Option<&str>,
    breadcrumbs: Vec<SanitizedBreadcrumb>,
    ctx: &EventContext<'_>,
) -> Result<Vec<u8>, String> {
    let mut breadcrumbs = breadcrumbs;
    let mut frames = backtrace_frames;
    let mut message = text.message.to_string();
    for _ in 0..128 {
        let current = EventText {
            message: &message,
            ..text
        };
        let event = build_event_value(current, &frames, driver_id, &breadcrumbs, ctx);
        let bytes = assemble_envelope(ctx.event_id, ctx.timestamp_ms, &event);
        if bytes.len() <= MAX_ENVELOPE_BYTES {
            return Ok(bytes);
        }
        if !breadcrumbs.is_empty() {
            breadcrumbs.remove(0);
        } else if !frames.is_empty() {
            frames.pop();
        } else if message.chars().count() > 32 {
            let keep = message.chars().count() / 2;
            message = truncate_chars(&message, keep);
        } else {
            break;
        }
    }
    Err("telemetry envelope exceeds maximum size".to_string())
}

fn send_job(agent: &ureq::Agent, job: &SendJob) {
    let result = agent
        .post(&job.url)
        .header("Content-Type", "application/x-sentry-envelope")
        .header(
            "User-Agent",
            format!("bus-badger-desktop/{}", env!("CARGO_PKG_VERSION")),
        )
        .header("X-Sentry-Auth", job.auth_header.as_str())
        .send(job.envelope.as_slice());
    match result {
        Ok(mut response) => {
            let status = response.status().as_u16();
            let mut drain = Vec::new();
            let _ = response
                .body_mut()
                .as_reader()
                .take(MAX_RESPONSE_DRAIN_BYTES)
                .read_to_end(&mut drain);
            if status >= 400 {
                crate::append_desktop_log(
                    "WARN",
                    "telemetry:send",
                    &format!("Sentry ingest returned HTTP {status}"),
                );
            }
        }
        Err(err) => {
            let msg = match err {
                ureq::Error::StatusCode(code) => {
                    format!("Sentry ingest returned HTTP {code}")
                }
                other => format!("Sentry upload failed: {other}"),
            };
            crate::append_desktop_log("WARN", "telemetry:send", &msg);
        }
    }
}

impl TelemetryManager {
    pub fn new() -> Self {
        let dir = default_diagnostics_dir()
            .unwrap_or_else(|| std::env::temp_dir().join("bus-badger"));
        let dsn = BUILD_TIME_SENTRY_DSN.and_then(|raw| ParsedSentryDsn::parse(raw).ok());
        Self::assemble(dir, dsn, None, false)
    }

    /// Test constructor: deterministic DSN/env and dry-run dispatch (records
    /// envelopes in memory; never touches the network).
    #[allow(dead_code)]
    pub fn with_config_dir_and_dsn(
        dir: PathBuf,
        dsn: Option<ParsedSentryDsn>,
        env_override: Option<Option<&'static str>>,
    ) -> Self {
        Self::assemble(dir, dsn, env_override, true)
    }

    fn assemble(
        dir: PathBuf,
        dsn: Option<ParsedSentryDsn>,
        env_override: Option<Option<&'static str>>,
        dry_run: bool,
    ) -> Self {
        let config_path = dir.join("telemetry.json");
        let (decision, install_id, updated_at_ms) = load_persisted(&config_path);
        Self {
            config_path,
            dsn,
            env_override,
            dry_run,
            inner: Mutex::new(Inner {
                decision,
                install_id,
                updated_at_ms,
                events_sent_this_session: 0,
                events_dropped_rate_limit: 0,
                window: VecDeque::new(),
                dedup: HashMap::new(),
                breadcrumbs: VecDeque::new(),
                dry_run_envelopes: Vec::new(),
                install_counter: 0,
                event_seq: 0,
            }),
            sender: Mutex::new(None),
            started_at: Instant::now(),
        }
    }

    fn lock_inner(&self) -> MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn env_reason(&self) -> Option<&'static str> {
        match self.env_override {
            Some(reason) => reason,
            None => is_env_telemetry_blocked(),
        }
    }

    pub fn status(&self) -> TelemetryStatus {
        let reason = self.env_reason();
        let inner = self.lock_inner();
        TelemetryStatus {
            decision: inner.decision,
            effective_enabled: inner.decision == TelemetryDecision::Enabled
                && self.dsn.is_some()
                && reason.is_none(),
            endpoint_configured: self.dsn.is_some(),
            env_disabled: reason.is_some(),
            env_disabled_reason: reason.map(str::to_string),
            events_sent_this_session: inner.events_sent_this_session,
            events_dropped_rate_limit: inner.events_dropped_rate_limit,
        }
    }

    pub fn is_effectively_enabled(&self) -> bool {
        if self.env_reason().is_some() || self.dsn.is_none() {
            return false;
        }
        self.lock_inner().decision == TelemetryDecision::Enabled
    }

    pub fn set_decision(
        &self,
        decision: TelemetryDecision,
    ) -> Result<TelemetryStatus, String> {
        let updated_at_ms = now_ms();
        let (new_install_id, bytes) = {
            let inner = self.lock_inner();
            let new_install_id = match decision {
                TelemetryDecision::Enabled => match inner.install_id.clone() {
                    Some(existing) => Some(existing),
                    None => Some(generate_install_id(inner.install_counter)),
                },
                TelemetryDecision::Disabled | TelemetryDecision::Undecided => None,
            };
            let persisted = PersistedTelemetryConfig {
                schema: 1,
                decision,
                install_id: new_install_id.clone(),
                updated_at_ms,
            };
            let bytes = serde_json::to_vec_pretty(&persisted)
                .map_err(|e| format!("failed to serialize telemetry config: {e}"))?;
            (new_install_id, bytes)
        };
        atomic_write_bytes(&self.config_path, &bytes)
            .map_err(|e| format!("failed to persist telemetry config: {e}"))?;
        {
            let mut inner = self.lock_inner();
            inner.decision = decision;
            inner.install_id = new_install_id;
            inner.updated_at_ms = updated_at_ms;
            if matches!(decision, TelemetryDecision::Enabled) {
                inner.install_counter = inner.install_counter.wrapping_add(1);
            }
        }
        Ok(self.status())
    }

    pub fn record_breadcrumb(&self, level: &str, source: &str, message: &str) {
        let breadcrumb = SanitizedBreadcrumb {
            timestamp_ms: now_ms(),
            level: sanitized_truncated(level, 32).to_ascii_lowercase(),
            source: sanitized_truncated(source, MAX_SOURCE_CHARS),
            message: sanitized_truncated(message, MAX_BREADCRUMB_CHARS),
        };
        let mut inner = self.lock_inner();
        inner.breadcrumbs.push_back(breadcrumb);
        while inner.breadcrumbs.len() > MAX_BREADCRUMBS {
            inner.breadcrumbs.pop_front();
        }
    }

    fn snapshot(&self) -> (Option<String>, Vec<SanitizedBreadcrumb>, u64, u64) {
        let mut inner = self.lock_inner();
        inner.event_seq = inner.event_seq.wrapping_add(1);
        let seq = inner.event_seq;
        (
            inner.install_id.clone(),
            inner.breadcrumbs.iter().cloned().collect(),
            seq,
            self.started_at.elapsed().as_secs(),
        )
    }

    pub fn preview_sample_event(&self) -> String {
        let (install_id, breadcrumbs, seq, uptime_sec) = self.snapshot();
        let timestamp_ms = now_ms();
        let message = sanitized_truncated(
            "Example scrubbed error message",
            MAX_MESSAGE_CHARS,
        );
        let event_id = {
            let mut hasher = Sha256::new();
            hasher.update(b"preview\0");
            hasher.update(seq.to_le_bytes());
            hasher.update(timestamp_ms.to_le_bytes());
            hex_first_16_bytes(&hasher.finalize())
        };
        let event = build_event_value(
            EventText {
                component: "backend",
                source: "preview",
                level: "error",
                message: &message,
            },
            &[],
            None,
            &breadcrumbs,
            &EventContext {
                install_id: &install_id,
                uptime_sec,
                event_id: &event_id,
                timestamp_ms,
            },
        );
        serde_json::to_string_pretty(&event).unwrap_or_else(|_| "{}".to_string())
    }

    pub fn build_sentry_envelope(
        &self,
        component: &str,
        source: &str,
        level: &str,
        message: &str,
        backtrace: Option<&str>,
        driver_id: Option<&str>,
    ) -> Result<Vec<u8>, String> {
        let component = sanitized_truncated(component, MAX_COMPONENT_CHARS);
        let source = sanitized_truncated(source, MAX_SOURCE_CHARS);
        let level = {
            let cleaned = sanitized_truncated(level, 32).to_ascii_lowercase();
            if cleaned.is_empty() {
                "error".to_string()
            } else {
                cleaned
            }
        };
        let message = sanitized_truncated(message, MAX_MESSAGE_CHARS);
        let driver_id = driver_id.map(|d| sanitized_truncated(d, MAX_DRIVER_CHARS));
        let frames = prepare_backtrace_frames(backtrace);
        let (install_id, breadcrumbs, seq, uptime_sec) = self.snapshot();
        let timestamp_ms = now_ms();
        let event_id = {
            let mut hasher = Sha256::new();
            hasher.update(seq.to_le_bytes());
            hasher.update(timestamp_ms.to_le_bytes());
            hasher.update(std::process::id().to_le_bytes());
            hasher.update(source.as_bytes());
            hasher.update(b"\0");
            hasher.update(message.as_bytes());
            hex_first_16_bytes(&hasher.finalize())
        };
        build_envelope_bytes(
            EventText {
                component: &component,
                source: &source,
                level: &level,
                message: &message,
            },
            frames,
            driver_id.as_deref(),
            breadcrumbs,
            &EventContext {
                install_id: &install_id,
                uptime_sec,
                event_id: &event_id,
                timestamp_ms,
            },
        )
    }

    fn sender_clone_or_spawn(&self) -> SyncSender<SendJob> {
        let mut guard = self
            .sender
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(sender) = guard.as_ref() {
            return sender.clone();
        }
        let (tx, rx) = sync_channel::<SendJob>(QUEUE_CAPACITY);
        std::thread::spawn(move || {
            let agent = build_telemetry_agent();
            while let Ok(job) = rx.recv() {
                send_job(&agent, &job);
            }
        });
        *guard = Some(tx.clone());
        tx
    }

    pub fn enqueue_error(
        &self,
        component: &str,
        source: &str,
        level: &str,
        message: &str,
        backtrace: Option<&str>,
        driver_id: Option<&str>,
    ) -> bool {
        if !self.is_effectively_enabled() {
            return false;
        }
        let level_lower = level.trim().to_ascii_lowercase();
        if level_lower != "error" && level_lower != "fatal" {
            return false;
        }
        let clean_source = sanitized_truncated(source, MAX_SOURCE_CHARS);
        let clean_message = sanitized_truncated(message, MAX_MESSAGE_CHARS);
        let fp = fingerprint(&clean_source, &clean_message);
        let now = Instant::now();

        // Phase 1: dedup / rate checks and a snapshot for envelope building.
        {
            let mut inner = self.lock_inner();
            if let Some(seen_at) = inner.dedup.get(&fp) {
                if now.duration_since(*seen_at) < Duration::from_secs(DEDUP_COOLDOWN_SECS) {
                    return false;
                }
            }
            prune_window(&mut inner, now);
            if inner.window.len() >= MAX_EVENTS_PER_WINDOW
                || inner.events_sent_this_session >= MAX_EVENTS_PER_SESSION
            {
                inner.events_dropped_rate_limit =
                    inner.events_dropped_rate_limit.saturating_add(1);
                return false;
            }
        }

        let Ok(envelope) = self.build_sentry_envelope(
            component,
            source,
            &level_lower,
            message,
            backtrace,
            driver_id,
        ) else {
            return false;
        };
        let Some(dsn) = self.dsn.clone() else {
            return false;
        };

        // Phase 2: reserve counters and dispatch without ever blocking.
        let mut inner = self.lock_inner();
        if inner.decision != TelemetryDecision::Enabled || self.env_reason().is_some() {
            return false;
        }
        if let Some(seen_at) = inner.dedup.get(&fp) {
            if now.duration_since(*seen_at) < Duration::from_secs(DEDUP_COOLDOWN_SECS) {
                return false;
            }
        }
        prune_window(&mut inner, now);
        if inner.window.len() >= MAX_EVENTS_PER_WINDOW
            || inner.events_sent_this_session >= MAX_EVENTS_PER_SESSION
        {
            inner.events_dropped_rate_limit =
                inner.events_dropped_rate_limit.saturating_add(1);
            return false;
        }
        inner.events_sent_this_session = inner.events_sent_this_session.saturating_add(1);
        inner.window.push_back(now);
        inner.dedup.insert(fp.clone(), now);

        if self.dry_run {
            inner.dry_run_envelopes.push(envelope);
            return true;
        }
        let sender = self.sender_clone_or_spawn();
        let job = SendJob {
            envelope,
            url: dsn.envelope_url.clone(),
            auth_header: dsn.auth_header(env!("CARGO_PKG_VERSION")),
        };
        match sender.try_send(job) {
            Ok(()) => true,
            Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_)) => {
                inner.events_sent_this_session =
                    inner.events_sent_this_session.saturating_sub(1);
                inner.window.pop_back();
                inner.dedup.remove(&fp);
                inner.events_dropped_rate_limit =
                    inner.events_dropped_rate_limit.saturating_add(1);
                false
            }
        }
    }

    pub fn upload_crash_report(&self, crash: &CrashReport) -> bool {
        self.enqueue_error(
            "crash",
            &crash.source,
            "fatal",
            &crash.message,
            crash.backtrace.as_deref(),
            None,
        )
    }

    /// Envelopes recorded by dry-run (test) dispatch.
    #[allow(dead_code)]
    pub fn dry_run_envelopes(&self) -> Vec<Vec<u8>> {
        self.lock_inner().dry_run_envelopes.clone()
    }
}

fn prune_window(inner: &mut Inner, now: Instant) {
    let cutoff = now.checked_sub(Duration::from_secs(WINDOW_SECS));
    while let Some(front) = inner.window.front() {
        match cutoff {
            Some(cutoff) if *front < cutoff => {
                inner.window.pop_front();
            }
            _ => break,
        }
    }
}

impl Default for TelemetryManager {
    fn default() -> Self {
        Self::new()
    }
}

// ---------------------------------------------------------------------------
// Safe external URL opener
// ---------------------------------------------------------------------------

pub fn validate_github_issue_url(url: &str) -> Result<(), String> {
    const PREFIX: &str = "https://github.com/fred314159265/bus-badger/issues";
    if url.len() > 4096 {
        return Err("URL exceeds 4096 bytes".to_string());
    }
    if !url.starts_with(PREFIX) {
        return Err("URL is not a bus-badger GitHub issues URL".to_string());
    }
    let rest = &url[PREFIX.len()..];
    if !rest.is_empty() && !rest.starts_with(['/', '?', '#']) {
        return Err("URL is not a bus-badger GitHub issues URL".to_string());
    }
    if !url.bytes().all(|b| b.is_ascii_graphic()) {
        return Err("URL contains non-graphic or non-ASCII characters".to_string());
    }
    Ok(())
}

pub fn open_validated_github_url(url: &str) -> Result<(), String> {
    validate_github_issue_url(url)?;
    #[cfg(target_os = "windows")]
    {
        use std::ffi::c_void;
        #[link(name = "shell32")]
        extern "system" {
            fn ShellExecuteW(
                hwnd: *mut c_void,
                operation: *const u16,
                file: *const u16,
                parameters: *const u16,
                directory: *const u16,
                show_cmd: i32,
            ) -> isize;
        }
        let wide = |s: &str| -> Vec<u16> {
            s.encode_utf16().chain(std::iter::once(0)).collect()
        };
        let operation = wide("open");
        let file = wide(url);
        let result = unsafe {
            ShellExecuteW(
                std::ptr::null_mut(),
                operation.as_ptr(),
                file.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                1, // SW_SHOWNORMAL
            )
        };
        if result <= 32 {
            return Err(format!("ShellExecuteW failed with result {result}"));
        }
        return Ok(());
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg(url)
            .spawn()
            .map_err(|e| format!("failed to launch opener: {e}"))?;
        return Ok(());
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        std::process::Command::new("xdg-open")
            .arg(url)
            .spawn()
            .map_err(|e| format!("failed to launch opener: {e}"))?;
        return Ok(());
    }
    #[allow(unreachable_code)]
    Err("opening URLs is not supported on this platform".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(tag: &str) -> PathBuf {
        let seq = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "bus_badger_telemetry_test_{}_{}_{}_{}",
            tag,
            std::process::id(),
            now_ms(),
            seq
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn valid_dsn() -> ParsedSentryDsn {
        ParsedSentryDsn::parse("https://publickey123@o123.ingest.sentry.io/4567").unwrap()
    }

    fn manager(tag: &str) -> (TelemetryManager, PathBuf) {
        let dir = temp_dir(tag);
        let manager =
            TelemetryManager::with_config_dir_and_dsn(dir.clone(), Some(valid_dsn()), Some(None));
        (manager, dir)
    }

    fn enabled_manager(tag: &str) -> (TelemetryManager, PathBuf) {
        let (manager, dir) = manager(tag);
        manager.set_decision(TelemetryDecision::Enabled).unwrap();
        (manager, dir)
    }

    #[test]
    fn parse_accepts_sentry_and_glitchtip_dsns() {
        let sentry = ParsedSentryDsn::parse(
            "https://abc123def456@o123.ingest.sentry.io/4567",
        )
        .unwrap();
        assert_eq!(
            sentry.envelope_url,
            "https://o123.ingest.sentry.io/api/4567/envelope/"
        );
        assert_eq!(
            sentry.auth_header("0.5.0"),
            "Sentry sentry_version=7, sentry_client=bus-badger-desktop/0.5.0, sentry_key=abc123def456"
        );

        let prefixed = ParsedSentryDsn::parse(
            "https://publickey123@glitchtip.example.com:8443/prefix/42",
        )
        .unwrap();
        assert_eq!(
            prefixed.envelope_url,
            "https://glitchtip.example.com:8443/prefix/api/42/envelope/"
        );

        let trimmed =
            ParsedSentryDsn::parse("  https://publickey123@example.com/1  ").unwrap();
        assert_eq!(trimmed.project_id, "1");

        assert!(ParsedSentryDsn::parse(
            "https://publickey123@[2606:4700:4700::1111]/123"
        )
        .is_ok());
        assert!(ParsedSentryDsn::parse(
            "https://publickey123@100.128.0.1/123"
        )
        .is_ok());
    }

    #[test]
    fn parse_rejects_unsafe_dsns() {
        let rejected = [
            "",
            "http://publickey123@example.com/123",
            "ftp://publickey123@example.com/123",
            "https://publickey123@localhost/123",
            "https://publickey123@LOCALHOST/123",
            "https://publickey123@foo.localhost/123",
            "https://publickey123@127.0.0.1/123",
            "https://publickey123@[::1]/123",
            "https://publickey123@10.0.0.1/123",
            "https://publickey123@192.168.1.5/123",
            "https://publickey123@169.254.169.254/123",
            "https://publickey123@foo.local/123",
            "https://publickey123@foo.internal/123",
            "https://publickey123@100.64.0.1/123",
            "https://publickey123@100.127.0.1/123",
            "https://publickey123@8.8.8.8/123?query=1",
            "https://publickey123@example.com/123#frag",
            "https://publickey123@example.com/../123",
            "https://publickey123@example.com/abc",
            "https://publickey123@example.com/123456789012345678901",
            "https://:secret@example.com/123",
            "https://short@example.com/123",
            "https://publickey123@example.com:0/123",
            "https://publickey123@example.com:70000/123",
            "https://publickey123@example.com:notaport/123",
            "https://publickey123@example.com/",
            "https://publickey123@example.com/prefix//123",
            "https://publickey123@example.com/123/",
            "https://publickey123@[fd00::1]/123",
            "https://publickey123@[fe80::1]/123",
            "https://publickey123@0.0.0.0/123",
            "https://publickey123@224.0.0.1/123",
            "https://publickey 123@example.com/123",
            "https://publickey123@example.com/1 23",
        ];
        for raw in rejected {
            assert!(
                ParsedSentryDsn::parse(raw).is_err(),
                "expected rejection: {raw:?}"
            );
        }
    }

    #[test]
    fn env_block_helper_matches_spec() {
        assert_eq!(
            is_env_blocked_from_values(Some("1"), None),
            Some("DO_NOT_TRACK")
        );
        assert_eq!(
            is_env_blocked_from_values(Some("TRUE"), None),
            Some("DO_NOT_TRACK")
        );
        assert_eq!(
            is_env_blocked_from_values(None, Some("true")),
            Some("BUS_BADGER_NO_TELEMETRY")
        );
        assert_eq!(
            is_env_blocked_from_values(Some("0"), Some("false")),
            None
        );
        assert_eq!(is_env_blocked_from_values(None, None), None);
        // DO_NOT_TRACK takes precedence.
        assert_eq!(
            is_env_blocked_from_values(Some("1"), Some("1")),
            Some("DO_NOT_TRACK")
        );
    }

    #[test]
    fn undecided_and_disabled_never_enqueue() {
        let (manager, dir) = manager("undecided_disabled");
        assert_eq!(manager.status().decision, TelemetryDecision::Undecided);
        assert!(!manager.is_effectively_enabled());
        assert!(!manager.enqueue_error("backend", "test", "error", "boom", None, None));
        assert!(manager.dry_run_envelopes().is_empty());

        manager.set_decision(TelemetryDecision::Enabled).unwrap();
        assert!(manager.is_effectively_enabled());
        manager.set_decision(TelemetryDecision::Disabled).unwrap();
        assert!(!manager.is_effectively_enabled());
        assert!(!manager.enqueue_error("backend", "test", "error", "boom", None, None));
        assert!(manager.dry_run_envelopes().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn env_disabled_forces_ineffective_even_when_enabled() {
        for reason in ["DO_NOT_TRACK", "BUS_BADGER_NO_TELEMETRY"] {
            let dir = temp_dir(&format!("env_{reason}"));
            let manager = TelemetryManager::with_config_dir_and_dsn(
                dir.clone(),
                Some(valid_dsn()),
                Some(Some(match reason {
                    "DO_NOT_TRACK" => "DO_NOT_TRACK",
                    _ => "BUS_BADGER_NO_TELEMETRY",
                })),
            );
            let status = manager.set_decision(TelemetryDecision::Enabled).unwrap();
            assert!(status.env_disabled);
            assert_eq!(status.env_disabled_reason.as_deref(), Some(reason));
            assert!(!status.effective_enabled);
            assert!(!manager.enqueue_error("backend", "test", "error", "boom", None, None));
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn disabling_wipes_install_id_and_reenabling_mints_a_fresh_one() {
        let (manager, dir) = enabled_manager("install_rotate");
        let preview_id = |m: &TelemetryManager| -> Option<String> {
            let value: Value = serde_json::from_str(&m.preview_sample_event()).unwrap();
            value["user"]["id"].as_str().map(str::to_string)
        };
        let first = preview_id(&manager).expect("install id after enable");
        assert_eq!(first.len(), 32);
        assert!(first.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)));

        manager.set_decision(TelemetryDecision::Disabled).unwrap();
        assert_eq!(preview_id(&manager), None);

        manager.set_decision(TelemetryDecision::Enabled).unwrap();
        let second = preview_id(&manager).expect("install id after re-enable");
        assert_ne!(first, second);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn decision_persists_across_managers() {
        let (manager, dir) = manager("persist");
        manager.set_decision(TelemetryDecision::Enabled).unwrap();
        let reloaded = TelemetryManager::with_config_dir_and_dsn(
            dir.clone(),
            Some(valid_dsn()),
            Some(None),
        );
        assert_eq!(reloaded.status().decision, TelemetryDecision::Enabled);
        assert!(reloaded.is_effectively_enabled());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dedup_suppresses_duplicates_within_cooldown() {
        let (manager, dir) = enabled_manager("dedup");
        assert!(manager.enqueue_error("backend", "test:src", "error", "failed 123 times", None, None));
        assert!(!manager.enqueue_error("backend", "test:src", "error", "failed 9999 times", None, None));
        assert!(!manager.enqueue_error("backend", "test:src", "error", "failed 123 times", None, None));
        assert_eq!(manager.dry_run_envelopes().len(), 1);
        assert!(manager.enqueue_error("backend", "test:src", "error", "a different failure", None, None));
        assert_eq!(manager.dry_run_envelopes().len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn non_error_levels_are_ignored() {
        let (manager, dir) = enabled_manager("levels");
        assert!(!manager.enqueue_error("backend", "test", "info", "hello", None, None));
        assert!(!manager.enqueue_error("backend", "test", "warn", "hello", None, None));
        assert!(manager.enqueue_error("backend", "test", "fatal", "hello", None, None));
        assert_eq!(manager.dry_run_envelopes().len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn window_rate_limiter_drops_beyond_ten() {
        let (manager, dir) = enabled_manager("window");
        for i in 0..MAX_EVENTS_PER_WINDOW {
            assert!(
                manager.enqueue_error(
                    "backend",
                    "test:win",
                    "error",
                    &format!("failure {}", "x".repeat(i + 1)),
                    None,
                    None
                ),
                "event {i} should be accepted"
            );
        }
        assert!(!manager.enqueue_error("backend", "test:win", "error", "failure overflow", None, None));
        let status = manager.status();
        assert_eq!(status.events_sent_this_session as usize, MAX_EVENTS_PER_WINDOW);
        assert!(status.events_dropped_rate_limit >= 1);
        assert_eq!(manager.dry_run_envelopes().len(), MAX_EVENTS_PER_WINDOW);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn session_cap_drops_beyond_thirty() {
        let (manager, dir) = enabled_manager("session_cap");
        {
            let mut inner = manager.lock_inner();
            inner.events_sent_this_session = MAX_EVENTS_PER_SESSION - 1;
        }
        assert!(manager.enqueue_error("backend", "test:cap", "error", "last allowed", None, None));
        assert!(!manager.enqueue_error("backend", "test:cap", "error", "one too many", None, None));
        assert!(manager.status().events_dropped_rate_limit >= 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn envelope_is_capped_and_sanitized_with_huge_inputs() {
        let (manager, dir) = enabled_manager("envelope");
        let huge_message = format!(
            "{} {} {}",
            "x".repeat(100_000),
            r"C:\Users\alice\secret.txt",
            "ghp_1234567890ABCDEF"
        );
        let huge_backtrace = "line ".repeat(20_000)
            + r" at C:\Users\alice\mod.rs https://user:pass@example.com/"
            + " ghp_1234567890ABCDEF";
        let envelope = manager
            .build_sentry_envelope(
                "backend",
                "test:src",
                "error",
                &huge_message,
                Some(&huge_backtrace),
                None,
            )
            .unwrap();
        assert!(envelope.len() <= MAX_ENVELOPE_BYTES, "len={}", envelope.len());
        let text = String::from_utf8_lossy(&envelope).into_owned();
        assert!(!text.contains("alice"), "username path leaked: {text}");
        assert!(!text.contains("ghp_1234567890"), "token leaked: {text}");
        assert!(!text.contains("user:pass"), "url credentials leaked: {text}");
        // Envelope format: header \n item header \n event \n
        let lines: Vec<&str> = text.lines().collect();
        assert!(lines.len() >= 3);
        let header: Value = serde_json::from_str(lines[0]).unwrap();
        assert!(header.get("event_id").is_some());
        let item: Value = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(item["type"], "event");
        assert_eq!(
            item["length"].as_u64().unwrap() as usize,
            lines[2].len()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn breadcrumbs_are_capped_and_truncated() {
        let (manager, dir) = enabled_manager("breadcrumbs");
        for i in 0..(MAX_BREADCRUMBS + 5) {
            manager.record_breadcrumb("info", "test", &format!("message {i}"));
        }
        manager.record_breadcrumb("info", "test", &"y".repeat(1000));
        let preview: Value = serde_json::from_str(&manager.preview_sample_event()).unwrap();
        let crumbs = preview["breadcrumbs"]["values"].as_array().unwrap();
        assert_eq!(crumbs.len(), MAX_BREADCRUMBS);
        let last = crumbs.last().unwrap()["message"].as_str().unwrap();
        assert!(last.chars().count() <= MAX_BREADCRUMB_CHARS);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn preview_sample_has_allowlisted_shape() {
        let (manager, dir) = enabled_manager("preview");
        manager.record_breadcrumb("info", "test", "hello");
        let preview: Value = serde_json::from_str(&manager.preview_sample_event()).unwrap();
        for key in [
            "event_id",
            "timestamp",
            "platform",
            "level",
            "release",
            "environment",
            "user",
            "tags",
            "exception",
            "breadcrumbs",
            "extra",
        ] {
            assert!(preview.get(key).is_some(), "missing {key} in {preview}");
        }
        assert_eq!(preview["extra"]["app_version"], env!("CARGO_PKG_VERSION"));
        assert!(preview["user"]["id"].is_string());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn telemetry_agent_has_ring_timeouts_and_no_redirects() {
        let agent = build_telemetry_agent();
        let config = agent.config();
        assert_eq!(config.max_redirects(), 0);
        let timeouts = config.timeouts();
        assert_eq!(timeouts.connect, Some(CONNECT_TIMEOUT));
        assert_eq!(timeouts.global, Some(GLOBAL_TIMEOUT));
    }

    #[test]
    fn github_url_validation() {
        assert!(validate_github_issue_url(
            "https://github.com/fred314159265/bus-badger/issues"
        )
        .is_ok());
        assert!(validate_github_issue_url(
            "https://github.com/fred314159265/bus-badger/issues/new?title=Bug&body=details"
        )
        .is_ok());
        let rejected = [
            "http://github.com/fred314159265/bus-badger/issues/new",
            "https://github.com/other/repo/issues/new",
            "https://github.com/fred314159265/other/issues/new",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "https://github.com/fred314159265/bus-badger/issues/new?title=a b",
            "https://github.com/fred314159265/bus-badger/issues/new\n",
            "https://github.com/fred314159265/bus-badger/issues-evil",
            "https://example.com/fred314159265/bus-badger/issues",
        ];
        for raw in rejected {
            assert!(validate_github_issue_url(raw).is_err(), "expected rejection: {raw:?}");
        }
        let too_long = format!(
            "https://github.com/fred314159265/bus-badger/issues/new?x={}",
            "a".repeat(4100)
        );
        assert!(validate_github_issue_url(&too_long).is_err());
    }

    #[test]
    fn upload_crash_report_enqueues_fatal() {
        let (manager, dir) = enabled_manager("crash_upload");
        let report = CrashReport {
            schema: "bus-badger-crash/v1".to_string(),
            id: "panic-1".to_string(),
            timestamp_ms: 1,
            app: "bus-badger-desktop".to_string(),
            version: "0.5.0".to_string(),
            os: "windows".to_string(),
            arch: "x86_64".to_string(),
            kind: "panic".to_string(),
            source: "test:panic".to_string(),
            message: "panicked badly".to_string(),
            backtrace: Some("frame at somewhere".to_string()),
            context: std::collections::BTreeMap::new(),
            telemetry_sent: false,
        };
        assert!(manager.upload_crash_report(&report));
        assert_eq!(manager.dry_run_envelopes().len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn envelope_includes_driver_id_tag_when_provided() {
        let (manager, dir) = enabled_manager("driver_tag");
        let envelope = manager
            .build_sentry_envelope(
                "backend",
                "backend:run_capture",
                "error",
                "hardware I/O error: endpoint stalled",
                None,
                Some("dslogic"),
            )
            .unwrap();
        let text = String::from_utf8_lossy(&envelope);
        let event_line = text.lines().nth(2).unwrap();
        let event: Value = serde_json::from_str(event_line).unwrap();
        assert_eq!(event["tags"]["driver_id"], "dslogic");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn iso8601_epoch_conversion() {
        assert_eq!(iso8601_from_ms(0), "1970-01-01T00:00:00Z");
        assert_eq!(iso8601_from_ms(1_700_000_000_000), "2023-11-14T22:13:20Z");
    }
}
