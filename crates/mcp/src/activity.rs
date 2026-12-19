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
            let (summary, jump_sample) = summarize_tool_ok(tool, args, payload);
            McpActivityEvent {
                id,
                timestamp,
                tool: tool.to_string(),
                summary,
                elapsed_ms: rounded_ms,
                status: "ok".to_string(),
                jump_sample,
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
        },
    }
}

fn summarize_tool_ok(tool: &str, args: &Value, payload: &Value) -> (String, Option<u64>) {
    match tool {
        "capture" => {
            let dev = args.get("device").and_then(Value::as_str).unwrap_or("demo");
            let samples = payload.get("sample_count").and_then(Value::as_u64).unwrap_or(0);
            let rate = payload.get("sample_rate").and_then(Value::as_u64).unwrap_or(0);
            (format!("Captured {samples} samples @ {rate} Hz on {dev}"), None)
        }
        "load_capture" => {
            let path = args.get("path").and_then(Value::as_str).unwrap_or("capture.sr");
            let samples = payload.get("sample_count").and_then(Value::as_u64).unwrap_or(0);
            (format!("Loaded {path} ({samples} samples)"), None)
        }
        "save_capture" => {
            let path = payload.get("saved").and_then(Value::as_str).unwrap_or("capture.sr");
            let fmt = payload.get("format").and_then(Value::as_str).unwrap_or("sr");
            (format!("Saved {fmt} archive to {path}"), None)
        }
        "run_decoder" => {
            let dec = args.get("decoder").and_then(Value::as_str).unwrap_or("decoder");
            let count = payload
                .get("frames")
                .and_then(Value::as_array)
                .map(|a| a.len())
                .unwrap_or(0);
            let first_sample = payload
                .get("frames")
                .and_then(Value::as_array)
                .and_then(|a| a.first())
                .and_then(|f| f.get("start_sample"))
                .and_then(Value::as_u64);
            (format!("Decoded {dec} → {count} frame(s)"), first_sample)
        }
        "load_script_decoder" => {
            let id = payload
                .get("meta")
                .and_then(|m| m.get("id"))
                .and_then(Value::as_str)
                .unwrap_or("script");
            let count = payload
                .get("result")
                .and_then(|r| r.get("frames"))
                .and_then(Value::as_array)
                .map(|a| a.len());
            let summary = match count {
                Some(n) => format!("Loaded & ran JS decoder '{id}' → {n} frame(s)"),
                None => format!("Loaded JS decoder '{id}'"),
            };
            (summary, None)
        }
        "find_glitches" => {
            let count = payload
                .get("glitches")
                .and_then(Value::as_array)
                .map(|a| a.len())
                .unwrap_or(0);
            let first_sample = payload
                .get("glitches")
                .and_then(Value::as_array)
                .and_then(|a| a.first())
                .and_then(|g| g.get("start_sample"))
                .and_then(Value::as_u64);
            (format!("Glitch scan found {count} pulse(s)"), first_sample)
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
            (format!("Inspected D{ch} → {count} edge(s)"), first_sample)
        }
        _ => (format!("Completed {tool}"), None),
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
