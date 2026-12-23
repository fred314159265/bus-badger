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

/// File name of the live-capture policy inside [`user_state_dir`].
const POLICY_FILE_NAME: &str = "mcp-policy.json";
/// File name of the activity log inside [`user_state_dir`].
const ACTIVITY_FILE_NAME: &str = "mcp-activity.ndjson";
/// Names used by releases up to 0.5.1, which kept both files directly in the shared
/// temporary directory.
const LEGACY_POLICY_FILE_NAME: &str = "bus-badger-mcp-policy.json";
const LEGACY_ACTIVITY_FILE_NAME: &str = "bus-badger-mcp-activity.ndjson";

/// Per-user Bus Badger state directory for `os` (a `std::env::consts::OS` value), resolved
/// through `env` so the rules can be tested for every platform from one host.
///
/// * Windows: `%LOCALAPPDATA%\bus-badger` (falling back to `%APPDATA%`)
/// * macOS: `~/Library/Application Support/bus-badger`
/// * elsewhere: `$XDG_STATE_HOME/bus-badger`, or `~/.local/state/bus-badger`
///
/// Returns `None` when the needed environment variables are missing or relative.
fn user_state_dir_for(
    os: &str,
    env: &dyn Fn(&str) -> Option<std::ffi::OsString>,
) -> Option<PathBuf> {
    let absolute = |name: &str| {
        env(name)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
    };
    let base = match os {
        "windows" => absolute("LOCALAPPDATA").or_else(|| absolute("APPDATA")),
        "macos" => absolute("HOME").map(|h| h.join("Library").join("Application Support")),
        _ => absolute("XDG_STATE_HOME")
            .or_else(|| absolute("HOME").map(|h| h.join(".local").join("state"))),
    };
    base.map(|dir| dir.join("bus-badger"))
}

/// Per-user directory holding the MCP policy and activity files. Unlike the temporary
/// directory used by earlier releases, other local users cannot write here.
pub fn user_state_dir() -> Option<PathBuf> {
    user_state_dir_for(std::env::consts::OS, &|name| std::env::var_os(name))
}

/// Where releases up to 0.5.1 kept the policy file (the shared temporary directory).
pub fn legacy_policy_path() -> PathBuf {
    std::env::temp_dir().join(LEGACY_POLICY_FILE_NAME)
}

/// Resolve the NDJSON file path used for MCP-to-Desktop activity streaming.
///
/// Defaults to `mcp-activity.ndjson` in [`user_state_dir`]. Set
/// `BUS_BADGER_MCP_ACTIVITY_LOG=none` to disable activity logging, or point it at a custom
/// path (e.g. in tests). Only if no per-user directory can be determined (no home
/// directory in the environment) does it fall back to the temporary directory.
pub fn default_activity_log_path() -> Option<PathBuf> {
    if let Ok(val) = std::env::var("BUS_BADGER_MCP_ACTIVITY_LOG") {
        let trimmed = val.trim();
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("none") {
            return None;
        }
        return Some(PathBuf::from(trimmed));
    }
    Some(match user_state_dir() {
        Some(dir) => dir.join(ACTIVITY_FILE_NAME),
        None => std::env::temp_dir().join(LEGACY_ACTIVITY_FILE_NAME),
    })
}

fn policy_path_override() -> Option<PathBuf> {
    let val = std::env::var("BUS_BADGER_MCP_POLICY_PATH").ok()?;
    let trimmed = val.trim();
    (!trimmed.is_empty()).then(|| PathBuf::from(trimmed))
}

/// Resolve the JSON policy file path used to gate live hardware capture from MCP.
///
/// Defaults to `mcp-policy.json` in [`user_state_dir`]; override with
/// `BUS_BADGER_MCP_POLICY_PATH` in tests or unusual setups. Only if no per-user directory
/// can be determined does it fall back to the temporary directory.
pub fn default_policy_path() -> PathBuf {
    if let Some(path) = policy_path_override() {
        return path;
    }
    match user_state_dir() {
        Some(dir) => dir.join(POLICY_FILE_NAME),
        None => legacy_policy_path(),
    }
}

fn read_policy_file(path: &Path) -> Option<McpPolicy> {
    let raw = std::fs::read_to_string(path).ok()?;
    serde_json::from_str::<McpPolicy>(&raw).ok()
}

/// The decision behind [`is_live_hardware_capture_allowed`], with every input explicit.
///
/// `legacy_policy` is the pre-0.5.2 file in the shared temporary directory. It is only
/// honoured when it *forbids* live capture: a user who switched the safety off with an
/// older release stays protected until the desktop app rewrites the policy in the per-user
/// location, while a legacy file that *allows* capture carries no weight, because other
/// local users may be able to write to that directory.
fn resolve_live_capture_allowed(
    env_override: Option<&str>,
    policy: &Path,
    legacy_policy: Option<&Path>,
) -> bool {
    if let Some(val) = env_override {
        match val.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => return true,
            "0" | "false" | "no" | "off" => return false,
            _ => {}
        }
    }
    if let Some(policy) = read_policy_file(policy) {
        return policy.allow_live_hardware_capture;
    }
    if let Some(legacy) = legacy_policy.and_then(read_policy_file) {
        if !legacy.allow_live_hardware_capture {
            return false;
        }
    }
    true
}

/// Check whether MCP is currently permitted to arm physical USB hardware analyzers.
///
/// Precedence:
/// 1. `BUS_BADGER_MCP_ALLOW_LIVE_CAPTURE` env var (`1`/`true`/`yes`/`on` vs `0`/`false`/`no`/`off`)
/// 2. `default_policy_path()` JSON file written by the Desktop MCP Control Center
/// 3. A policy file left in the temporary directory by a release up to 0.5.1, but only if
///    it forbids live capture (ignored when `BUS_BADGER_MCP_POLICY_PATH` is set)
/// 4. Defaults to `true` when running standalone/headless with no policy file present.
pub fn is_live_hardware_capture_allowed() -> bool {
    let env_override = std::env::var("BUS_BADGER_MCP_ALLOW_LIVE_CAPTURE").ok();
    let policy = default_policy_path();
    let legacy = legacy_policy_path();
    let legacy = (policy_path_override().is_none() && legacy != policy).then_some(legacy);
    resolve_live_capture_allowed(env_override.as_deref(), &policy, legacy.as_deref())
}

/// Persist the live hardware capture safety policy to `default_policy_path()`.
pub fn write_live_hardware_capture_policy(allow: bool) -> std::io::Result<()> {
    write_policy_to_path(&default_policy_path(), allow)
}

/// Create `dir` and any missing parents. On Unix, directories created here are private to
/// the user (`0700`); directories that already exist keep their permissions.
fn create_private_dir_all(dir: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir)
}

/// Persist the live hardware capture safety policy to an explicit path.
pub fn write_policy_to_path(path: &Path, allow: bool) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        let _ = create_private_dir_all(parent);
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
        let _ = create_private_dir_all(parent);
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    fn env_of(vars: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<OsString> {
        move |name| {
            vars.iter()
                .find(|(k, _)| *k == name)
                .map(|(_, v)| OsString::from(v))
        }
    }

    #[test]
    fn policy_and_activity_files_live_in_a_per_user_directory_on_every_platform() {
        // `Path::is_absolute` follows the host's rules, so each platform's rule is asserted
        // with paths that are absolute on the host running the test.
        #[cfg(unix)]
        {
            assert_eq!(
                user_state_dir_for("macos", &env_of(&[("HOME", "/Users/ada")])),
                Some(PathBuf::from("/Users/ada/Library/Application Support/bus-badger"))
            );
            assert_eq!(
                user_state_dir_for("linux", &env_of(&[("HOME", "/home/ada")])),
                Some(PathBuf::from("/home/ada/.local/state/bus-badger"))
            );
            assert_eq!(
                user_state_dir_for(
                    "linux",
                    &env_of(&[("HOME", "/home/ada"), ("XDG_STATE_HOME", "/var/state/ada")])
                ),
                Some(PathBuf::from("/var/state/ada/bus-badger"))
            );
            // A relative XDG_STATE_HOME is invalid per the XDG spec and is skipped.
            assert_eq!(
                user_state_dir_for(
                    "linux",
                    &env_of(&[("HOME", "/home/ada"), ("XDG_STATE_HOME", "state")])
                ),
                Some(PathBuf::from("/home/ada/.local/state/bus-badger"))
            );
        }
        #[cfg(windows)]
        {
            assert_eq!(
                user_state_dir_for(
                    "windows",
                    &env_of(&[
                        ("LOCALAPPDATA", r"C:\Users\ada\AppData\Local"),
                        ("APPDATA", r"C:\Users\ada\AppData\Roaming"),
                    ])
                ),
                Some(PathBuf::from(r"C:\Users\ada\AppData\Local\bus-badger"))
            );
            assert_eq!(
                user_state_dir_for(
                    "windows",
                    &env_of(&[("APPDATA", r"C:\Users\ada\AppData\Roaming")])
                ),
                Some(PathBuf::from(r"C:\Users\ada\AppData\Roaming\bus-badger"))
            );
        }
        // Nothing to go on: the caller falls back to the temporary directory.
        assert_eq!(user_state_dir_for("linux", &env_of(&[])), None);
        assert_eq!(user_state_dir_for("macos", &env_of(&[("HOME", "")])), None);
        assert_eq!(user_state_dir_for("windows", &env_of(&[])), None);

        // On this host the defaults are no longer directly inside the shared temp dir
        // (unless an override or a missing home directory says otherwise).
        if std::env::var_os("BUS_BADGER_MCP_POLICY_PATH").is_none() {
            if let Some(dir) = user_state_dir() {
                assert_eq!(default_policy_path(), dir.join("mcp-policy.json"));
                assert_ne!(default_policy_path(), legacy_policy_path());
            }
        }
    }

    fn policy_file(dir: &Path, name: &str, allow: bool) -> PathBuf {
        let path = dir.join(name);
        write_policy_to_path(&path, allow).unwrap();
        path
    }

    #[test]
    fn live_capture_policy_precedence_and_legacy_location() {
        let dir = std::env::temp_dir().join(format!(
            "bus_badger_mcp_policy_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let missing = dir.join("missing.json");
        let allow = policy_file(&dir, "allow.json", true);
        let deny = policy_file(&dir, "deny.json", false);

        // No policy anywhere: live capture stays allowed (unchanged default).
        assert!(resolve_live_capture_allowed(None, &missing, None));
        assert!(resolve_live_capture_allowed(None, &missing, Some(&missing)));

        // The per-user policy file decides.
        assert!(!resolve_live_capture_allowed(None, &deny, None));
        assert!(resolve_live_capture_allowed(None, &allow, None));

        // A legacy temp-dir policy still protects a user who switched live capture off...
        assert!(!resolve_live_capture_allowed(None, &missing, Some(&deny)));
        // ...but never overrides the per-user file, in either direction.
        assert!(resolve_live_capture_allowed(None, &allow, Some(&deny)));
        assert!(!resolve_live_capture_allowed(None, &deny, Some(&allow)));
        // A legacy "allow" carries no weight of its own (same result as no file).
        assert!(resolve_live_capture_allowed(None, &missing, Some(&allow)));

        // The environment variable wins over every file; unknown values are ignored.
        assert!(resolve_live_capture_allowed(Some("1"), &deny, Some(&deny)));
        assert!(!resolve_live_capture_allowed(Some(" OFF "), &allow, None));
        assert!(!resolve_live_capture_allowed(Some("maybe"), &deny, None));

        // An unreadable (corrupt) policy file is treated like a missing one.
        let corrupt = dir.join("corrupt.json");
        std::fs::write(&corrupt, "{ not json").unwrap();
        assert!(resolve_live_capture_allowed(None, &corrupt, None));
        assert!(!resolve_live_capture_allowed(None, &corrupt, Some(&deny)));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn directories_created_for_state_files_are_private_to_the_user() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!(
            "bus_badger_mcp_private_dir_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let nested = root.join("bus-badger");
        write_policy_to_path(&nested.join("mcp-policy.json"), false).unwrap();
        for dir in [&root, &nested] {
            let mode = std::fs::metadata(dir).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode & 0o077, 0, "{} is accessible to others ({mode:o})", dir.display());
        }
        let _ = std::fs::remove_dir_all(&root);
    }
}
