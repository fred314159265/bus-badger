use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static EVENT_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Structured record emitted by `bus-badger-mcp` on each `tools/call` invocation
/// and tailed by the Bus Badger desktop UI for live MCP observability.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct McpActivityEvent {
    pub id: String,
    pub timestamp: String,
    pub tool: String,
    pub summary: String,
    pub elapsed_ms: f64,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jump_sample: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub script_id: Option<String>,
}

/// Shared MCP runtime policy persisted by the Desktop Control Center (or CLI/env)
/// so headless MCP clients respect the user's live hardware capture safety switch.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct McpPolicy {
    pub allow_live_hardware_capture: bool,
}

impl Default for McpPolicy {
    fn default() -> Self {
        Self {
            allow_live_hardware_capture: true,
        }
    }
}

/// Resolve the NDJSON file path used for MCP-to-Desktop activity streaming.
///
/// Set `BUS_BADGER_MCP_ACTIVITY_LOG=none` to disable activity logging,
/// or point it at a custom path (e.g. in tests or multi-user setups).
pub fn default_activity_log_path() -> Option<PathBuf> {
    if let Ok(val) = std::env::var("BUS_BADGER_MCP_ACTIVITY_LOG") {
        let trimmed = val.trim();
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("none") {
            return None;
        }
        return Some(PathBuf::from(trimmed));
    }
    Some(std::env::temp_dir().join("bus-badger-mcp-activity.ndjson"))
}

/// Resolve the JSON policy file path used to gate live hardware capture from MCP.
///
/// Override with `BUS_BADGER_MCP_POLICY_PATH` in tests or multi-user setups.
pub fn default_policy_path() -> PathBuf {
    if let Ok(val) = std::env::var("BUS_BADGER_MCP_POLICY_PATH") {
        let trimmed = val.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    std::env::temp_dir().join("bus-badger-mcp-policy.json")
}

/// Check whether MCP is currently permitted to arm physical USB hardware analyzers.
///
/// Precedence:
/// 1. `BUS_BADGER_MCP_ALLOW_LIVE_CAPTURE` env var (`1`/`true`/`yes`/`on` vs `0`/`false`/`no`/`off`)
/// 2. `default_policy_path()` JSON file written by the Desktop MCP Control Center
/// 3. Defaults to `true` when running standalone/headless with no policy file present.
pub fn is_live_hardware_capture_allowed() -> bool {
    if let Ok(val) = std::env::var("BUS_BADGER_MCP_ALLOW_LIVE_CAPTURE") {
        match val.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => return true,
            "0" | "false" | "no" | "off" => return false,
            _ => {}
        }
    }
    let path = default_policy_path();
    if let Ok(raw) = std::fs::read_to_string(&path) {
        if let Ok(policy) = serde_json::from_str::<McpPolicy>(&raw) {
            return policy.allow_live_hardware_capture;
        }
    }
    true
}

/// Persist the live hardware capture safety policy to `default_policy_path()`.
pub fn write_live_hardware_capture_policy(allow: bool) -> std::io::Result<()> {
    write_policy_to_path(&default_policy_path(), allow)
}

/// Persist the live hardware capture safety policy to an explicit path.
pub fn write_policy_to_path(path: &Path, allow: bool) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let payload = serde_json::to_string_pretty(&McpPolicy {
        allow_live_hardware_capture: allow,
    })
    .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    std::fs::write(path, payload)
}

fn format_utc_hms() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let s = secs % 60;
    let m = (secs / 60) % 60;
    let h = (secs / 3600) % 24;
    format!("{h:02}:{m:02}:{s:02}")
}

/// Build a concise human-readable `McpActivityEvent` from a tool invocation result.
pub fn build_activity_event(
    tool: &str,
    args: &Value,
    result: &std::result::Result<Value, String>,
    elapsed_ms: f64,
) -> McpActivityEvent {
    let seq = EVENT_COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let id = format!("mcp-{pid}-{seq}");
    let timestamp = format_utc_hms();
    let rounded_ms = (elapsed_ms * 100.0).round() / 100.0;

    match result {
        Ok(payload) => {
            let (summary, jump_sample, script_id) = summarize_tool_ok(tool, args, payload);
            McpActivityEvent {
                id,
                timestamp,
                tool: tool.to_string(),
                summary,
                elapsed_ms: rounded_ms,
                status: "ok".to_string(),
                jump_sample,
                script_id,
            }
        }
        Err(err) => McpActivityEvent {
            id,
            timestamp,
            tool: tool.to_string(),
            summary: format!("Error: {err}"),
            elapsed_ms: rounded_ms,
            status: "error".to_string(),
            jump_sample: None,
            script_id: None,
        },
    }
}

fn first_frame_start(val: &Value) -> Option<u64> {
    val.get("frames")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .and_then(|f| {
            f.get("start_sample")
                .and_then(Value::as_u64)
                .or_else(|| f.as_array().and_then(|row| row.first()).and_then(Value::as_u64))
        })
}

fn summarize_tool_ok(
    tool: &str,
    args: &Value,
    payload: &Value,
) -> (String, Option<u64>, Option<String>) {
    match tool {
        "list_devices" => {
            let drivers = payload
                .get("drivers")
                .and_then(Value::as_array)
                .map(|a| a.len())
                .unwrap_or(0);
            let devices = payload
                .get("devices")
                .and_then(Value::as_array)
                .map(|a| a.len())
                .unwrap_or(0);
            (
                format!("Listed {devices} device(s) across {drivers} driver(s)"),
                None,
                None,
            )
        }
        "doctor" => {
            let ok = payload.get("ok").and_then(Value::as_bool).unwrap_or(false);
            let devices = payload
                .get("detected_devices")
                .and_then(Value::as_array)
                .map(|a| a.len())
                .unwrap_or(0);
            (
                format!(
                    "Hardware doctor ({}, {devices} device(s))",
                    if ok { "OK" } else { "check warnings" }
                ),
                None,
                None,
            )
        }
        "capture" => {
            let dev = args.get("device").and_then(Value::as_str).unwrap_or("demo");
            let samples = payload
                .get("sample_count")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let rate = payload
                .get("sample_rate")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            (
                format!("Captured {samples} samples @ {rate} Hz on {dev}"),
                payload.get("trigger_sample").and_then(Value::as_u64),
                None,
            )
        }
        "load_capture" => {
            let path = args
                .get("path")
                .and_then(Value::as_str)
                .unwrap_or("capture.sr");
            let samples = payload
                .get("sample_count")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            (format!("Loaded {path} ({samples} samples)"), None, None)
        }
        "save_capture" => {
            let path = payload
                .get("saved")
                .and_then(Value::as_str)
                .unwrap_or("capture.sr");
            let fmt = payload
                .get("format")
                .and_then(Value::as_str)
                .unwrap_or("sr");
            (format!("Saved {fmt} archive to {path}"), None, None)
        }
        "get_capture_info" => {
            let samples = payload
                .get("sample_count")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let chs = payload
                .get("num_channels")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let rate = payload
                .get("sample_rate")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            (
                format!("Inspected capture ({chs}ch, {samples} samples @ {rate} Hz)"),
                None,
                None,
            )
        }
        "query_waveform_bins" => {
            let ch = payload
                .get("channel")
                .and_then(Value::as_u64)
                .or_else(|| args.get("channel").and_then(Value::as_u64))
                .unwrap_or(0);
            let bins = payload
                .get("num_bins")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let start = payload.get("start_sample").and_then(Value::as_u64);
            (format!("Queried D{ch} pyramid ({bins} bins)"), start, None)
        }
        "run_decoder" => {
            let dec = args
                .get("decoder")
                .and_then(Value::as_str)
                .unwrap_or("decoder");
            let total = payload
                .get("total_frames")
                .and_then(Value::as_u64)
                .or_else(|| {
                    payload
                        .get("frames")
                        .and_then(Value::as_array)
                        .map(|a| a.len() as u64)
                })
                .unwrap_or(0);
            let first_sample = first_frame_start(payload);
            (format!("Decoded {dec} → {total} frame(s)"), first_sample, None)
        }
        "export_decoded" => {
            let dec = args
                .get("decoder")
                .and_then(Value::as_str)
                .unwrap_or("decoder");
            let total = payload
                .get("total_frames")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let fmt = payload
                .get("format")
                .and_then(Value::as_str)
                .unwrap_or("csv");
            (
                format!("Exported {total} {dec} frame(s) as {fmt}"),
                None,
                None,
            )
        }
        "load_script_decoder" => {
            let id = payload
                .get("loaded")
                .and_then(|m| m.get("id"))
                .and_then(Value::as_str)
                .or_else(|| {
                    payload
                        .get("meta")
                        .and_then(|m| m.get("id"))
                        .and_then(Value::as_str)
                })
                .unwrap_or("script");
            let result_val = payload.get("result");
            let count = result_val.and_then(|r| {
                r.get("total_frames")
                    .and_then(Value::as_u64)
                    .or_else(|| r.get("frames").and_then(Value::as_array).map(|a| a.len() as u64))
            });
            let first_sample = result_val.and_then(first_frame_start);
            let summary = match count {
                Some(n) => format!("Loaded & ran JS decoder '{id}' → {n} frame(s)"),
                None => format!("Loaded JS decoder '{id}'"),
            };
            (summary, first_sample, Some(id.to_string()))
        }
        "delete_script_decoder" => {
            let id = payload
                .get("id")
                .and_then(Value::as_str)
                .or_else(|| args.get("id").and_then(Value::as_str))
                .unwrap_or("script");
            let removed = payload
                .get("removed")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let summary = if removed {
                format!("Deleted JS decoder '{id}'")
            } else {
                format!("JS decoder '{id}' not found")
            };
            (summary, None, None)
        }
        "list_decoders" => {
            let native = payload
                .get("native_rust")
                .and_then(Value::as_array)
                .map(|a| a.len())
                .unwrap_or(0);
            let js = payload
                .get("script_js")
                .and_then(Value::as_array)
                .map(|a| a.len())
                .unwrap_or(0);
            (
                format!("Listed {native} native + {js} JS decoder(s)"),
                None,
                None,
            )
        }
        "find_glitches" => {
            let total = payload
                .get("total_matches")
                .and_then(Value::as_u64)
                .or_else(|| {
                    payload
                        .get("glitches")
                        .and_then(Value::as_array)
                        .map(|a| a.len() as u64)
                })
                .unwrap_or(0);
            let first_sample = payload
                .get("glitches")
                .and_then(Value::as_array)
                .and_then(|a| a.first())
                .and_then(|g| g.get("start_sample"))
                .and_then(Value::as_u64);
            (
                format!("Glitch scan found {total} pulse(s)"),
                first_sample,
                None,
            )
        }
        "inspect_edges" => {
            let ch = args.get("channel").and_then(Value::as_u64).unwrap_or(0);
            let count = payload
                .get("edges")
                .and_then(Value::as_array)
                .map(|a| a.len())
                .unwrap_or(0);
            let first_sample = payload
                .get("edges")
                .and_then(Value::as_array)
                .and_then(|a| a.first())
                .and_then(|e| e.get("sample"))
                .and_then(Value::as_u64);
            (
                format!("Inspected D{ch} → {count} edge(s)"),
                first_sample,
                None,
            )
        }
        "inspect_bus" => {
            let events = payload
                .get("events")
                .and_then(Value::as_array)
                .map(|a| a.len())
                .unwrap_or(0);
            let first_sample = payload
                .get("events")
                .and_then(Value::as_array)
                .and_then(|a| a.first())
                .and_then(|e| e.get("sample"))
                .and_then(Value::as_u64);
            (
                format!("Inspected multi-channel bus → {events} transition(s)"),
                first_sample,
                None,
            )
        }
        "measure_timing" => {
            let mode = args
                .get("mode")
                .and_then(Value::as_str)
                .unwrap_or("timing");
            let jump = payload
                .get("start_sample")
                .and_then(Value::as_u64)
                .or_else(|| payload.get("sample").and_then(Value::as_u64))
                .or_else(|| payload.get("sample_a").and_then(Value::as_u64));
            (format!("Measured timing ({mode})"), jump, None)
        }
        "manage_session" => {
            let action = args
                .get("action")
                .and_then(Value::as_str)
                .unwrap_or("action");
            let jump = payload
                .get("marker")
                .and_then(|m| m.get("sample"))
                .and_then(Value::as_u64);
            (format!("Session action: {action}"), jump, None)
        }
        _ => (format!("Completed {tool}"), None, None),
    }
}

/// Append a single JSON line for `event` to `path`.
pub fn append_activity_event(path: &Path, event: &McpActivityEvent) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let mut line = serde_json::to_string(event)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    line.push('\n');
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    file.write_all(line.as_bytes())?;
    file.flush()
}

/// Read complete NDJSON activity events appended to `path` starting at `byte_offset`.
/// Returns `(events, next_byte_offset)`. Handles missing files, truncation, and partial writes.
pub fn read_activity_since(path: &Path, byte_offset: u64) -> (Vec<McpActivityEvent>, u64) {
    let mut file = match File::open(path) {
        Ok(f) => f,
        Err(_) => return (Vec::new(), 0),
    };
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    let start = if len < byte_offset { 0 } else { byte_offset };
    if start >= len {
        return (Vec::new(), start);
    }
    if file.seek(SeekFrom::Start(start)).is_err() {
        return (Vec::new(), start);
    }
    let mut buf = Vec::new();
    if file.read_to_end(&mut buf).is_err() {
        return (Vec::new(), start);
    }

    // Only consume up to the last complete '\n' so an in-flight append is never half-parsed.
    let Some(last_nl) = buf.iter().rposition(|&b| b == b'\n') else {
        return (Vec::new(), start);
    };
    let consumed = (last_nl + 1) as u64;
    let chunk = String::from_utf8_lossy(&buf[..=last_nl]);
    let mut events = Vec::new();
    for line in chunk.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(ev) = serde_json::from_str::<McpActivityEvent>(trimmed) {
            events.push(ev);
        }
    }
    (events, start + consumed)
}

/// Read the last `limit` events from the activity log (most recent first).
pub fn read_recent_activity(path: &Path, limit: usize) -> (Vec<McpActivityEvent>, u64) {
    let (mut events, offset) = read_activity_since(path, 0);
    if events.len() > limit {
        events.drain(0..(events.len() - limit));
    }
    events.reverse();
    (events, offset)
}
