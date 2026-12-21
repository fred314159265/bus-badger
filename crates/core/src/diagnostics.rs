//! Privacy-safe diagnostics: sanitized logs, crash reports, and diagnostic bundles.
//!
//! Everything that leaves the machine (shared logs, crash reports, diagnostic ZIPs,
//! sliced session sidecars) passes through [`sanitize_diagnostic_text`] /
//! [`sanitize_json_value`] first so home-directory paths, usernames, device serials,
//! URL credentials, and bearer/API tokens are scrubbed before sharing.

use crate::error::Result;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::cell::Cell;
use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

const MAX_CRASH_FILES: usize = 20;
const MAX_CRASH_REPORT_BYTES: u64 = 128 * 1024;
const MAX_CRASH_MESSAGE_CHARS: usize = 4096;
const MAX_CRASH_BACKTRACE_CHARS: usize = 16_384;
const MAX_CRASH_CONTEXT_ENTRIES: usize = 16;
const MAX_CRASH_CONTEXT_VALUE_CHARS: usize = 512;
const MAX_LOG_TAIL_IN_BUNDLE: usize = 256 * 1024;

static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

fn truncate_bytes_on_char_boundary(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

/// Default per-user diagnostics directory (`bus-badger` under the platform state dir).
pub fn default_diagnostics_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        for var in ["LOCALAPPDATA", "APPDATA"] {
            if let Ok(value) = std::env::var(var) {
                let value = value.trim();
                if !value.is_empty() {
                    return Some(PathBuf::from(value).join("bus-badger"));
                }
            }
        }
        None
    }
    #[cfg(not(windows))]
    {
        if let Ok(value) = std::env::var("XDG_STATE_HOME") {
            let value = value.trim();
            if !value.is_empty() {
                return Some(PathBuf::from(value).join("bus-badger"));
            }
        }
        if let Ok(value) = std::env::var("HOME") {
            let value = value.trim();
            if !value.is_empty() {
                return Some(
                    PathBuf::from(value)
                        .join(".local")
                        .join("share")
                        .join("bus-badger"),
                );
            }
        }
        None
    }
}

/// Default directory holding pending crash reports.
pub fn default_crashes_dir() -> Option<PathBuf> {
    default_diagnostics_dir().map(|d| d.join("crashes"))
}

/// Default desktop log path.
pub fn default_desktop_log_path() -> Option<PathBuf> {
    default_diagnostics_dir().map(|d| d.join("desktop.log"))
}

// ---------------------------------------------------------------------------
// Text sanitization
// ---------------------------------------------------------------------------

fn is_token_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '-'
}

fn replace_case_insensitive(input: &str, needle: &str, replacement: &str) -> String {
    if needle.is_empty() {
        return input.to_string();
    }
    let lower_input = input.to_ascii_lowercase();
    let lower_needle = needle.to_ascii_lowercase();
    let mut out = String::with_capacity(input.len());
    let mut idx = 0usize;
    while idx < input.len() {
        if idx + lower_needle.len() <= lower_input.len()
            && lower_input[idx..].starts_with(lower_needle.as_str())
        {
            out.push_str(replacement);
            idx += lower_needle.len();
        } else {
            let ch = input[idx..].chars().next().unwrap_or('\0');
            out.push(ch);
            idx += ch.len_utf8();
        }
    }
    out
}

fn slash_variants(value: &str) -> Vec<String> {
    let mut variants = Vec::new();
    let push_variant = |v: &str, variants: &mut Vec<String>| {
        if !v.is_empty() && !variants.iter().any(|x| x == v) {
            variants.push(v.to_string());
        }
    };
    let trimmed = value.trim_end_matches(['/', '\\']);
    for base in [value, trimmed] {
        push_variant(base, &mut variants);
        let back = base.replace('/', "\\");
        push_variant(&back.clone(), &mut variants);
        let fwd = base.replace('\\', "/");
        push_variant(&fwd.clone(), &mut variants);
    }
    variants
}

fn env_dir_replacements() -> Vec<(String, String)> {
    const NAMES: &[(&str, &str)] = &[
        ("HOME", "<HOME>"),
        ("USERPROFILE", "<HOME>"),
        ("LOCALAPPDATA", "<LOCALAPPDATA>"),
        ("APPDATA", "<APPDATA>"),
        ("XDG_STATE_HOME", "<XDG_STATE_HOME>"),
        ("XDG_CONFIG_HOME", "<XDG_CONFIG_HOME>"),
        ("XDG_DATA_HOME", "<XDG_DATA_HOME>"),
        ("TEMP", "<TEMP>"),
        ("TMP", "<TEMP>"),
    ];
    let mut pairs: Vec<(String, String)> = Vec::new();
    for &(name, placeholder) in NAMES {
        if let Ok(value) = std::env::var(name) {
            let value = value.trim();
            if !value.is_empty() {
                pairs.push((value.to_string(), placeholder.to_string()));
            }
        }
    }
    pairs.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then_with(|| a.1.cmp(&b.1)));
    pairs.dedup();
    pairs
}

fn replace_env_dir_paths(input: &str, pairs: &[(String, String)]) -> String {
    let mut out = input.to_string();
    for (value, placeholder) in pairs {
        for variant in slash_variants(value) {
            out = replace_case_insensitive(&out, &variant, placeholder);
        }
    }
    out
}

fn redact_url_userinfo(input: &str) -> String {
    let lower = input.to_ascii_lowercase();
    let mut out = String::with_capacity(input.len());
    let mut idx = 0usize;
    loop {
        let rest_lower = &lower[idx..];
        let http_pos = rest_lower.find("http://").map(|p| idx + p);
        let https_pos = rest_lower.find("https://").map(|p| idx + p);
        let (pos, scheme_len) = match (https_pos, http_pos) {
            (Some(h), Some(t)) => {
                if h <= t {
                    (h, "https://".len())
                } else {
                    (t, "http://".len())
                }
            }
            (Some(h), None) => (h, "https://".len()),
            (None, Some(t)) => (t, "http://".len()),
            (None, None) => break,
        };
        out.push_str(&input[idx..pos + scheme_len]);
        let after = &input[pos + scheme_len..];
        let authority_end = after
            .find(|c: char| c == '/' || c == '?' || c == '#' || c.is_whitespace())
            .unwrap_or(after.len());
        let authority = &after[..authority_end];
        if let Some(at) = authority.find('@') {
            if at > 0 {
                out.push_str("[REDACTED]@");
                idx = pos + scheme_len + at + 1;
                continue;
            }
        }
        idx = pos + scheme_len;
    }
    out.push_str(&input[idx..]);
    out
}

fn redact_bearer_tokens(input: &str) -> String {
    let lower = input.to_ascii_lowercase();
    let mut out = String::with_capacity(input.len());
    let mut idx = 0usize;
    loop {
        let Some(rel) = lower[idx..].find("bearer") else {
            out.push_str(&input[idx..]);
            break;
        };
        let pos = idx + rel;
        let after = &input[pos + "bearer".len()..];
        let prev_ok = input[..pos]
            .chars()
            .next_back()
            .is_none_or(|c| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'));
        let ws_len = after.len() - after.trim_start_matches([' ', '\t']).len();
        let token_src = &after[ws_len..];
        let token_len = token_src
            .chars()
            .take_while(|&c| {
                c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_' | '~' | '+' | '/' | '=')
            })
            .map(char::len_utf8)
            .sum::<usize>();
        if prev_ok && ws_len > 0 && token_len > 0 {
            out.push_str(&input[idx..pos]);
            out.push_str("Bearer [REDACTED]");
            idx = pos + "bearer".len() + ws_len + token_len;
        } else {
            let next = pos + "bearer".len();
            out.push_str(&input[idx..next]);
            idx = next;
        }
    }
    out
}

fn redact_token_patterns(input: &str) -> String {
    const PREFIXES: &[&str] = &["github_pat_", "ghp_", "gho_", "ghu_", "ghs_", "ghr_", "sk-"];
    let mut out = String::with_capacity(input.len());
    let mut idx = 0usize;
    loop {
        let mut best: Option<(usize, &str)> = None;
        for prefix in PREFIXES {
            if let Some(rel) = input[idx..].find(prefix) {
                let pos = idx + rel;
                if best.is_none_or(|(b, _)| pos < b) {
                    best = Some((pos, prefix));
                }
            }
        }
        let Some((pos, prefix)) = best else {
            out.push_str(&input[idx..]);
            break;
        };
        let token_start = pos + prefix.len();
        let token_len: usize = input[token_start..]
            .chars()
            .take_while(|&c| is_token_char(c))
            .map(char::len_utf8)
            .sum();
        if token_len >= 8 {
            out.push_str(&input[idx..pos]);
            out.push_str("[REDACTED]");
            idx = token_start + token_len;
        } else {
            out.push_str(&input[idx..token_start]);
            idx = token_start;
        }
    }
    out
}

fn match_user_prefix_at(text: &str) -> Option<usize> {
    for (prefix, case_insensitive) in [("\\Users\\", true), ("/Users/", true), ("/home/", false)] {
        if text.len() < prefix.len() {
            continue;
        }
        let head = text.get(..prefix.len())?;
        let matches = if case_insensitive {
            head.eq_ignore_ascii_case(prefix)
        } else {
            head == prefix
        };
        if matches {
            return Some(prefix.len());
        }
    }
    None
}

fn replace_username_path_segments(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut idx = 0usize;
    while idx < input.len() {
        if let Some(prefix_len) = match_user_prefix_at(&input[idx..]) {
            let seg_start = idx + prefix_len;
            let mut seg_end = seg_start;
            let mut terminator: Option<char> = None;
            for (off, ch) in input[seg_start..].char_indices() {
                if ch == '/' || ch == '\\' {
                    seg_end = seg_start + off;
                    terminator = Some(ch);
                    break;
                }
                seg_end = seg_start + off + ch.len_utf8();
            }
            if seg_end > seg_start {
                if let Some(term) = terminator {
                    out.push_str(&input[idx..seg_start]);
                    out.push_str("<USER>");
                    out.push(term);
                    idx = seg_end + term.len_utf8();
                    continue;
                }
            }
        }
        let ch = input[idx..].chars().next().unwrap_or('\0');
        out.push(ch);
        idx += ch.len_utf8();
    }
    out
}

fn is_username_boundary(c: char) -> bool {
    c.is_whitespace()
        || matches!(
            c,
            '/' | '\\' | ':' | '\'' | '"' | '(' | ')' | '[' | ']' | ',' | ';'
        )
}

fn replace_standalone_username(input: &str, username: &str) -> String {
    if username.len() < 3 || username.is_empty() {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    let mut idx = 0usize;
    while let Some(rel) = input[idx..].find(username) {
        let pos = idx + rel;
        let prev_ok = input[..pos]
            .chars()
            .next_back()
            .is_none_or(is_username_boundary);
        let end = pos + username.len();
        let next_ok = input[end..].chars().next().is_none_or(is_username_boundary);
        out.push_str(&input[idx..pos]);
        if prev_ok && next_ok {
            out.push_str("<USER>");
        } else {
            out.push_str(username);
        }
        idx = end;
    }
    out.push_str(&input[idx..]);
    out
}

/// Scrub a diagnostic string: home/AppData/temp directory paths, username path
/// segments and standalone usernames, URL userinfo, bearer/API tokens, and ASCII
/// control characters (except `\n` and `\t`) are replaced or stripped.
pub fn sanitize_diagnostic_text(input: &str) -> String {
    let mut out = redact_url_userinfo(input);
    out = redact_bearer_tokens(&out);
    out = redact_token_patterns(&out);
    out = replace_env_dir_paths(&out, &env_dir_replacements());
    out = replace_username_path_segments(&out);
    for var in ["USER", "USERNAME"] {
        if let Ok(value) = std::env::var(var) {
            let value = value.trim();
            if value.len() >= 3 {
                out = replace_standalone_username(&out, value);
            }
        }
    }
    out.chars()
        .filter(|&c| !((c < '\u{20}' && c != '\n' && c != '\t') || c == '\u{7f}'))
        .collect()
}

/// Recursively sanitize a JSON value: `serial`/`serial_number` become `null`,
/// `filePath`/`file_path` keys are removed, and every string value is scrubbed
/// with [`sanitize_diagnostic_text`] (including `resolved_path`).
pub fn sanitize_json_value(val: &mut Value) {
    match val {
        Value::Object(map) => {
            map.remove("filePath");
            map.remove("file_path");
            for key in ["serial", "serial_number"] {
                if let Some(v) = map.get_mut(key) {
                    *v = Value::Null;
                }
            }
            for (_key, v) in map.iter_mut() {
                sanitize_json_value(v);
            }
        }
        Value::Array(items) => {
            for item in items.iter_mut() {
                sanitize_json_value(item);
            }
        }
        Value::String(s) => {
            *s = sanitize_diagnostic_text(s);
        }
        _ => {}
    }
}

/// Rewrite a Bus Badger session JSON sidecar for a sliced capture: trigger, cursors,
/// and markers are shifted into slice coordinates, sample count is updated, and
/// analyzer file paths / (optionally) JS sources are stripped. Returns `None` when
/// the input is not a JSON object.
pub fn sanitize_session_json_for_slice(
    session_json: &str,
    slice_start: u64,
    slice_len: u64,
    include_js_source: bool,
) -> Option<String> {
    let mut parsed: Value = serde_json::from_str(session_json).ok()?;
    let obj = parsed.as_object_mut()?;

    if let Some(v) = obj.get_mut("triggerSample") {
        let shifted = v.as_u64().and_then(|t| {
            if t >= slice_start && t < slice_start.saturating_add(slice_len) {
                Some(t - slice_start)
            } else {
                None
            }
        });
        *v = shifted.map_or(Value::Null, Value::from);
    }

    if let Some(v) = obj.get_mut("sampleCount") {
        *v = Value::from(slice_len);
    }

    if let Some(cursors) = obj.get_mut("cursors").and_then(Value::as_object_mut) {
        for key in ["a", "b"] {
            if let Some(v) = cursors.get_mut(key) {
                if let Some(n) = v.as_u64() {
                    *v = Value::from(n.saturating_sub(slice_start).min(slice_len));
                }
            }
        }
    }

    let slice_end = slice_start.saturating_add(slice_len);
    if let Some(markers) = obj.get_mut("markers").and_then(Value::as_array_mut) {
        markers.retain(|item| {
            item.get("sample")
                .and_then(Value::as_u64)
                .is_some_and(|s| s >= slice_start && s <= slice_end)
        });
        for item in markers.iter_mut() {
            if let Some(sample) = item.get("sample").and_then(Value::as_u64) {
                if let Some(map) = item.as_object_mut() {
                    map.insert("sample".to_string(), Value::from(sample - slice_start));
                }
            }
        }
    }

    if let Some(analyzers) = obj.get_mut("analyzers").and_then(Value::as_array_mut) {
        for item in analyzers.iter_mut() {
            if let Some(map) = item.as_object_mut() {
                map.remove("filePath");
                if !include_js_source {
                    map.remove("source");
                }
            }
        }
    }

    sanitize_json_value(&mut parsed);
    serde_json::to_string_pretty(&parsed).ok()
}

// ---------------------------------------------------------------------------
// Atomic writes
// ---------------------------------------------------------------------------

/// Write `bytes` to `dest` atomically: parent directories are created, data is
/// written to a unique sibling temp file and synced, then renamed into place
/// (with a backup-and-restore fallback when the target already exists, as
/// `rename` will not overwrite on Windows).
pub fn atomic_write_bytes(dest: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let file_name = dest
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid destination path")
        })?
        .to_string();
    let dir: PathBuf = match dest.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => {
            std::fs::create_dir_all(parent)?;
            parent.to_path_buf()
        }
        _ => PathBuf::from("."),
    };
    let seq = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let tmp = dir.join(format!(".{file_name}.{pid}.{seq}.tmp"));
    {
        let mut file = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
        if let Err(e) = file.write_all(bytes).and_then(|()| file.sync_all()) {
            drop(file);
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
    }
    match std::fs::rename(&tmp, dest) {
        Ok(()) => Ok(()),
        Err(rename_err) => {
            if dest.exists() {
                let backup = dir.join(format!(".{file_name}.{pid}.{seq}.bak"));
                if std::fs::rename(dest, &backup).is_ok() {
                    match std::fs::rename(&tmp, dest) {
                        Ok(()) => {
                            let _ = std::fs::remove_file(&backup);
                            return Ok(());
                        }
                        Err(e) => {
                            let _ = std::fs::rename(&backup, dest);
                            let _ = std::fs::remove_file(&tmp);
                            return Err(e);
                        }
                    }
                }
            }
            let _ = std::fs::remove_file(&tmp);
            Err(rename_err)
        }
    }
}

// ---------------------------------------------------------------------------
// Crash reports
// ---------------------------------------------------------------------------

/// Structured, sanitized crash report persisted as `<id>.json`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CrashReport {
    pub schema: String,
    pub id: String,
    pub timestamp_ms: u64,
    pub app: String,
    pub version: String,
    pub os: String,
    pub arch: String,
    pub kind: String,
    pub source: String,
    pub message: String,
    pub backtrace: Option<String>,
    pub context: BTreeMap<String, String>,
    #[serde(default)]
    pub telemetry_sent: bool,
}

/// A crash-report ID is 1..=64 bytes of ASCII alphanumerics, `-`, or `_`
/// (safe as a single filename component on every platform).
pub fn is_valid_crash_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn invalid_input(message: &'static str) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidInput, message)
}

fn sanitize_crash_report(report: &CrashReport) -> CrashReport {
    let mut sanitized = report.clone();
    sanitized.source = truncate_chars(
        &sanitize_diagnostic_text(&report.source),
        MAX_CRASH_MESSAGE_CHARS,
    );
    sanitized.message = truncate_chars(
        &sanitize_diagnostic_text(&report.message),
        MAX_CRASH_MESSAGE_CHARS,
    );
    sanitized.backtrace = report
        .backtrace
        .as_ref()
        .map(|bt| truncate_chars(&sanitize_diagnostic_text(bt), MAX_CRASH_BACKTRACE_CHARS));
    sanitized.context = report
        .context
        .iter()
        .take(MAX_CRASH_CONTEXT_ENTRIES)
        .map(|(k, v)| {
            (
                truncate_chars(&sanitize_diagnostic_text(k), MAX_CRASH_CONTEXT_VALUE_CHARS),
                truncate_chars(&sanitize_diagnostic_text(v), MAX_CRASH_CONTEXT_VALUE_CHARS),
            )
        })
        .collect();
    sanitized
}

fn parsed_timestamp_ms(path: &Path) -> u64 {
    let Ok(bytes) = std::fs::read(path) else {
        return 0;
    };
    if bytes.len() as u64 > MAX_CRASH_REPORT_BYTES {
        return 0;
    }
    serde_json::from_slice::<Value>(&bytes)
        .ok()
        .and_then(|v| v.get("timestamp_ms").and_then(Value::as_u64))
        .unwrap_or(0)
}

fn prune_crash_reports(crashes_dir: &Path) {
    let Ok(entries) = std::fs::read_dir(crashes_dir) else {
        return;
    };
    let mut files: Vec<(u64, std::time::SystemTime, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let modified = entry
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(std::time::UNIX_EPOCH);
        files.push((parsed_timestamp_ms(&path), modified, path));
    }
    if files.len() <= MAX_CRASH_FILES {
        return;
    }
    files.sort();
    let excess = files.len() - MAX_CRASH_FILES;
    for (_ts, _modified, path) in files.into_iter().take(excess) {
        let _ = std::fs::remove_file(path);
    }
}

/// Sanitize a crash report and atomically write `<id>.json`, pruning the oldest
/// reports beyond [`MAX_CRASH_FILES`]. Invalid report IDs are rejected.
pub fn write_crash_report(crashes_dir: &Path, report: &CrashReport) -> std::io::Result<PathBuf> {
    if !is_valid_crash_id(&report.id) {
        return Err(invalid_input("invalid crash report id"));
    }
    let sanitized = sanitize_crash_report(report);
    let bytes = serde_json::to_string_pretty(&sanitized)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    let dest = crashes_dir.join(format!("{}.json", sanitized.id));
    atomic_write_bytes(&dest, bytes.as_bytes())?;
    prune_crash_reports(crashes_dir);
    Ok(dest)
}

/// List pending (not-yet-telemetry-sent) crash reports, newest first
/// (`timestamp_ms` descending, then `id` descending). Oversized files,
/// invalid JSON, and invalid IDs are skipped.
pub fn list_pending_crash_reports(crashes_dir: &Path) -> Vec<CrashReport> {
    let Ok(entries) = std::fs::read_dir(crashes_dir) else {
        return Vec::new();
    };
    let mut reports = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() || meta.len() > MAX_CRASH_REPORT_BYTES {
            continue;
        }
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let Ok(report) = serde_json::from_slice::<CrashReport>(&bytes) else {
            continue;
        };
        if !is_valid_crash_id(&report.id) || report.telemetry_sent {
            continue;
        }
        reports.push(report);
    }
    reports.sort_by(|a, b| {
        b.timestamp_ms
            .cmp(&a.timestamp_ms)
            .then_with(|| b.id.cmp(&a.id))
    });
    reports
}

/// Remove `<id>.json`; returns whether a report was removed.
pub fn dismiss_crash_report(crashes_dir: &Path, id: &str) -> std::io::Result<bool> {
    if !is_valid_crash_id(id) {
        return Err(invalid_input("invalid crash report id"));
    }
    match std::fs::remove_file(crashes_dir.join(format!("{id}.json"))) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// Mark `<id>.json` as telemetry-sent and atomically rewrite it.
pub fn mark_crash_report_telemetry_sent(crashes_dir: &Path, id: &str) -> std::io::Result<bool> {
    if !is_valid_crash_id(id) {
        return Err(invalid_input("invalid crash report id"));
    }
    let path = crashes_dir.join(format!("{id}.json"));
    let meta = match std::fs::metadata(&path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    if meta.len() > MAX_CRASH_REPORT_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "crash report exceeds maximum size",
        ));
    }
    let bytes = std::fs::read(&path)?;
    let mut report: CrashReport = serde_json::from_slice(&bytes)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    report.telemetry_sent = true;
    let out = serde_json::to_string_pretty(&report)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    atomic_write_bytes(&path, out.as_bytes())?;
    Ok(true)
}

thread_local! {
    static PANIC_HOOK_ACTIVE: Cell<bool> = const { Cell::new(false) };
}

/// Install a panic hook that persists a sanitized crash report (and optionally
/// appends a line to the desktop log) before delegating to the previous hook.
pub fn install_panic_hook(
    app_name: &'static str,
    version: &'static str,
    desktop_log_path: Option<PathBuf>,
) {
    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let already_active = PANIC_HOOK_ACTIVE.with(|active| active.replace(true));
        if !already_active {
            let message = if let Some(s) = info.payload().downcast_ref::<&str>() {
                (*s).to_string()
            } else if let Some(s) = info.payload().downcast_ref::<String>() {
                s.clone()
            } else {
                "panic occurred".to_string()
            };
            let location = info
                .location()
                .map(|loc| format!("{}:{}:{}", loc.file(), loc.line(), loc.column()));
            let backtrace = truncate_bytes_on_char_boundary(
                &std::backtrace::Backtrace::force_capture().to_string(),
                16 * 1024,
            );
            let ts = now_ms();
            let mut context = BTreeMap::new();
            if let Some(loc) = &location {
                context.insert("location".to_string(), loc.clone());
            }
            if let Some(thread) = std::thread::current().name() {
                context.insert("thread".to_string(), thread.to_string());
            }
            let report = CrashReport {
                schema: "bus-badger-crash/v1".to_string(),
                id: format!("panic-{ts}-{}", std::process::id()),
                timestamp_ms: ts,
                app: app_name.to_string(),
                version: version.to_string(),
                os: std::env::consts::OS.to_string(),
                arch: std::env::consts::ARCH.to_string(),
                kind: "panic".to_string(),
                source: location.clone().unwrap_or_else(|| "panic".to_string()),
                message,
                backtrace: Some(backtrace),
                context,
                telemetry_sent: false,
            };
            if let Some(dir) = default_crashes_dir() {
                let _ = write_crash_report(&dir, &report);
            }
            if let Some(log_path) = &desktop_log_path {
                let line = format!(
                    "[{ts}] [FATAL] [panic] {} at {}",
                    report.message,
                    location.as_deref().unwrap_or("unknown location")
                );
                let sanitized = sanitize_diagnostic_text(&line);
                if let Some(parent) = log_path.parent() {
                    if !parent.as_os_str().is_empty() {
                        let _ = std::fs::create_dir_all(parent);
                    }
                }
                if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(log_path) {
                    let _ = writeln!(file, "{sanitized}");
                }
            }
            PANIC_HOOK_ACTIVE.with(|active| active.set(false));
        }
        prev_hook(info);
    }));
}

/// Read the last `max_bytes` of a log file, trimming any partial leading UTF-8
/// sequence and sanitizing the result. `None` when the file cannot be opened.
pub fn read_sanitized_log_tail(log_path: &Path, max_bytes: usize) -> Option<String> {
    let mut file = std::fs::File::open(log_path).ok()?;
    let len = file.metadata().ok()?.len();
    let start = len.saturating_sub(max_bytes as u64);
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut bytes = Vec::new();
    file.take(max_bytes as u64).read_to_end(&mut bytes).ok()?;
    // Drop leading UTF-8 continuation bytes left by the seek landing mid-character.
    let mut drop = 0usize;
    while drop < bytes.len() && (bytes[drop] & 0xC0) == 0x80 {
        drop += 1;
    }
    let slice = &bytes[drop..];
    let text = match std::str::from_utf8(slice) {
        Ok(s) => s.to_string(),
        Err(e) => {
            let valid_up_to = e.valid_up_to();
            if e.error_len().is_none() {
                // Incomplete multi-byte sequence at the end of the tail.
                String::from_utf8_lossy(&slice[..valid_up_to]).into_owned()
            } else if valid_up_to == 0 {
                // First bytes are still not valid UTF-8; drop the offending
                // sequence and retry once on the remainder.
                let skip = e.error_len().unwrap_or(1).min(slice.len());
                match std::str::from_utf8(&slice[skip..]) {
                    Ok(s) => s.to_string(),
                    Err(_) => String::from_utf8_lossy(&slice[skip..]).into_owned(),
                }
            } else {
                String::from_utf8_lossy(slice).into_owned()
            }
        }
    };
    Some(sanitize_diagnostic_text(&text))
}

// ---------------------------------------------------------------------------
// Diagnostic bundles
// ---------------------------------------------------------------------------

/// Inputs for [`write_diagnostic_bundle_zip`].
pub struct DiagnosticBundleInput {
    pub app: String,
    pub version: String,
    pub doctor_json: Value,
    pub desktop_log_path: Option<PathBuf>,
    pub crashes_dir: Option<PathBuf>,
    pub reproducer_sr_bytes: Option<Vec<u8>>,
    pub reproducer_note: Option<String>,
}

/// Summary returned after writing a diagnostic bundle ZIP.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiagnosticBundleResult {
    pub path: String,
    pub size_bytes: u64,
    pub entries: Vec<String>,
    pub crash_count: usize,
    pub included_log: bool,
    pub included_reproducer: bool,
}

fn write_bundle_entry<W: Write + Seek>(
    zip: &mut ZipWriter<W>,
    name: &str,
    bytes: &[u8],
) -> Result<()> {
    let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
    zip.start_file(name, opts)?;
    zip.write_all(bytes)?;
    Ok(())
}

/// Write a shareable diagnostic bundle ZIP: sanitized `doctor.json`, the sanitized
/// desktop-log tail (when available), pending sanitized crash reports, an optional
/// reproducer `.sr`, and a `manifest.json`.
pub fn write_diagnostic_bundle_zip(
    dest_path: &Path,
    input: &DiagnosticBundleInput,
) -> Result<DiagnosticBundleResult> {
    if let Some(parent) = dest_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }

    let mut doctor_json = input.doctor_json.clone();
    sanitize_json_value(&mut doctor_json);

    let log_tail = input
        .desktop_log_path
        .as_deref()
        .and_then(|p| read_sanitized_log_tail(p, MAX_LOG_TAIL_IN_BUNDLE));
    let included_log = log_tail.is_some();

    let crashes: Vec<CrashReport> = input
        .crashes_dir
        .as_deref()
        .map(list_pending_crash_reports)
        .unwrap_or_default()
        .iter()
        .map(sanitize_crash_report)
        .collect();
    let crash_count = crashes.len();

    let included_reproducer = input.reproducer_sr_bytes.is_some();

    let mut entries: Vec<String> = vec!["doctor.json".to_string()];
    if included_log {
        entries.push("desktop.log".to_string());
    }
    for report in &crashes {
        entries.push(format!("crashes/{}.json", report.id));
    }
    if included_reproducer {
        entries.push("reproducer.sr".to_string());
    }
    entries.push("manifest.json".to_string());

    let manifest = serde_json::json!({
        "schema": "bus-badger-diagnostics/v1",
        "app": input.app,
        "version": input.version,
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "created_at_ms": now_ms(),
        "entries": entries.clone(),
        "crash_count": crash_count,
        "included_log": included_log,
        "included_reproducer": included_reproducer,
        "reproducer_note": input.reproducer_note.as_deref().map(sanitize_diagnostic_text),
    });

    let serialize_json = |value: &Value| {
        serde_json::to_string_pretty(value).map_err(|e| {
            crate::error::CoreError::Io(std::io::Error::new(std::io::ErrorKind::InvalidData, e))
        })
    };
    let doctor_text = serialize_json(&doctor_json)?;
    let manifest_text = serialize_json(&manifest)?;
    let crash_texts: Vec<String> = crashes
        .iter()
        .map(|report| {
            serde_json::to_string_pretty(report).map_err(|e| {
                crate::error::CoreError::Io(std::io::Error::new(std::io::ErrorKind::InvalidData, e))
            })
        })
        .collect::<std::result::Result<Vec<_>, _>>()?;

    let file = std::fs::File::create(dest_path)?;
    let mut zip = ZipWriter::new(file);
    write_bundle_entry(&mut zip, "doctor.json", doctor_text.as_bytes())?;
    if let Some(log) = &log_tail {
        write_bundle_entry(&mut zip, "desktop.log", log.as_bytes())?;
    }
    for (report, text) in crashes.iter().zip(crash_texts.iter()) {
        let name = format!("crashes/{}.json", report.id);
        write_bundle_entry(&mut zip, &name, text.as_bytes())?;
    }
    if let Some(bytes) = &input.reproducer_sr_bytes {
        write_bundle_entry(&mut zip, "reproducer.sr", bytes)?;
    }
    write_bundle_entry(&mut zip, "manifest.json", manifest_text.as_bytes())?;
    zip.finish()?;

    let size_bytes = std::fs::metadata(dest_path).map(|m| m.len()).unwrap_or(0);
    Ok(DiagnosticBundleResult {
        path: dest_path.to_string_lossy().into_owned(),
        size_bytes,
        entries,
        crash_count,
        included_log,
        included_reproducer,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CaptureStore;

    fn temp_test_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "bus_badger_diag_test_{}_{}_{}",
            tag,
            std::process::id(),
            now_ms()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn make_report(id: &str, timestamp_ms: u64, message: &str) -> CrashReport {
        CrashReport {
            schema: "bus-badger-crash/v1".to_string(),
            id: id.to_string(),
            timestamp_ms,
            app: "bus-badger-cli".to_string(),
            version: "0.0.0-test".to_string(),
            os: std::env::consts::OS.to_string(),
            arch: std::env::consts::ARCH.to_string(),
            kind: "panic".to_string(),
            source: "test".to_string(),
            message: message.to_string(),
            backtrace: None,
            context: BTreeMap::new(),
            telemetry_sent: false,
        }
    }

    fn zip_entry_text(zip_path: &Path, name: &str) -> String {
        let file = std::fs::File::open(zip_path).unwrap();
        let mut archive = zip::ZipArchive::new(file).unwrap();
        let mut entry = archive.by_name(name).unwrap();
        let mut text = String::new();
        entry.read_to_string(&mut text).unwrap();
        text
    }

    fn zip_entry_names(zip_path: &Path) -> Vec<String> {
        let file = std::fs::File::open(zip_path).unwrap();
        let mut archive = zip::ZipArchive::new(file).unwrap();
        (0..archive.len())
            .map(|i| archive.by_index_raw(i).unwrap().name().to_string())
            .collect()
    }

    #[test]
    fn sanitize_scrubs_windows_macos_and_linux_user_paths() {
        assert_eq!(
            sanitize_diagnostic_text(r"C:\Users\alice\projects\file.txt"),
            r"C:\Users\<USER>\projects\file.txt"
        );
        assert_eq!(
            sanitize_diagnostic_text("C:/Users/alice/projects/file.txt"),
            "C:/Users/<USER>/projects/file.txt"
        );
        assert_eq!(
            sanitize_diagnostic_text("/Users/alice/work/file.txt"),
            "/Users/<USER>/work/file.txt"
        );
        assert_eq!(
            sanitize_diagnostic_text("/home/alice/docs/file.txt"),
            "/home/<USER>/docs/file.txt"
        );
        // `\Users\` prefix matching is case-insensitive while preserving the input casing.
        assert_eq!(
            sanitize_diagnostic_text(r"c:\users\alice\file.txt"),
            r"c:\users\<USER>\file.txt"
        );
        assert_eq!(
            sanitize_diagnostic_text("/USERS/alice/file.txt"),
            "/USERS/<USER>/file.txt"
        );
    }

    #[test]
    fn sanitize_replaces_env_dir_paths_in_both_slash_styles() {
        let pairs = env_dir_replacements();
        assert!(
            !pairs.is_empty(),
            "expected at least one env dir on this host"
        );
        for (value, placeholder) in &pairs {
            let converted = if value.contains('\\') {
                value.replace('\\', "/")
            } else if value.contains('/') {
                value.replace('/', "\\")
            } else {
                value.clone()
            };
            let sep = if converted.contains('\\') { '\\' } else { '/' };
            let input = format!("{converted}{sep}subdir{sep}file.txt");
            let out = sanitize_diagnostic_text(&input);
            assert!(
                out.contains(placeholder.as_str()),
                "expected {placeholder} in output for {value}: {out}"
            );
            assert!(
                !out.contains(converted.trim_end_matches(['/', '\\']))
                    || converted.trim_end_matches(['/', '\\']).is_empty(),
                "env path {converted} leaked into output: {out}"
            );
        }
    }

    #[test]
    fn sanitize_standalone_username_respects_token_boundaries() {
        let Some(name) = ["USER", "USERNAME"]
            .iter()
            .find_map(|v| std::env::var(v).ok().filter(|s| s.trim().len() >= 3))
        else {
            return;
        };
        let name = name.trim().to_string();
        let input = format!("user {name} logged in; {name}xyz stays; pre{name} stays; ({name})");
        let out = sanitize_diagnostic_text(&input);
        assert!(out.contains("user <USER> logged in"), "out: {out}");
        assert!(out.contains(&format!("{name}xyz")), "out: {out}");
        assert!(out.contains(&format!("pre{name}")), "out: {out}");
        assert!(out.contains("(<USER>)"), "out: {out}");
    }

    #[test]
    fn sanitize_redacts_urls_tokens_bearer_and_controls() {
        let input = "fetch https://user:secretpass@example.com/path and http://bob@example.com/x \
                     ghp_1234567890ABCDEF github_pat_11ABCDEFGH12345678 \
                     sk-1234567890abcdef Authorization: Bearer tok123456789 \
                     bad\u{1}\u{7f}line\tkeep\nnext\u{0}end ghp_short";
        let out = sanitize_diagnostic_text(input);
        assert!(!out.contains("secretpass"), "out: {out}");
        assert!(!out.contains("bob@"), "out: {out}");
        assert!(
            out.contains("https://[REDACTED]@example.com/path"),
            "out: {out}"
        );
        assert!(
            out.contains("http://[REDACTED]@example.com/x"),
            "out: {out}"
        );
        assert!(!out.contains("ghp_1234567890ABCDEF"), "out: {out}");
        assert!(!out.contains("ABCDEFGH12345678"), "out: {out}");
        assert!(!out.contains("sk-1234567890abcdef"), "out: {out}");
        assert!(!out.contains("tok123456789"), "out: {out}");
        assert!(out.contains("Bearer [REDACTED]"), "out: {out}");
        assert!(out.contains("badline\tkeep\nnextend"), "out: {:?}", out);
        // Too-short token suffixes are not treated as credentials.
        assert!(out.contains("ghp_short"), "out: {out}");
    }

    #[test]
    fn sanitize_json_value_nulls_serials_removes_file_paths_and_scrubs_strings() {
        let mut value = serde_json::json!({
            "serial": "ABC123",
            "filePath": r"C:\Users\alice\decoder.js",
            "file_path": "/home/alice/decoder.js",
            "resolved_path": r"C:\Users\alice\cache\fw.bin",
            "nested": {
                "serial_number": "XYZ789",
                "items": [{"serial": "S1"}, {"note": "token ghp_1234567890ABCDEF"}]
            }
        });
        sanitize_json_value(&mut value);
        let obj = value.as_object().unwrap();
        assert_eq!(obj["serial"], Value::Null);
        assert!(!obj.contains_key("filePath"));
        assert!(!obj.contains_key("file_path"));
        let resolved = obj["resolved_path"].as_str().unwrap();
        assert!(resolved.contains("<USER>"), "resolved: {resolved}");
        assert!(!resolved.contains("alice"), "resolved: {resolved}");
        assert_eq!(obj["nested"]["serial_number"], Value::Null);
        assert_eq!(obj["nested"]["items"][0]["serial"], Value::Null);
        let note = obj["nested"]["items"][1]["note"].as_str().unwrap();
        assert!(!note.contains("ghp_1234567890"), "note: {note}");
        assert!(note.contains("[REDACTED]"), "note: {note}");
    }

    #[test]
    fn crash_id_validation_rejects_traversal_and_oversized_ids() {
        assert!(is_valid_crash_id("panic-1700000000000-4242"));
        assert!(is_valid_crash_id("a"));
        assert!(is_valid_crash_id(&"a".repeat(64)));
        assert!(is_valid_crash_id("Crash_Report-01"));
        assert!(!is_valid_crash_id(""));
        assert!(!is_valid_crash_id("../etc"));
        assert!(!is_valid_crash_id("a/b"));
        assert!(!is_valid_crash_id(r"a\b"));
        assert!(!is_valid_crash_id("a b"));
        assert!(!is_valid_crash_id("a.json"));
        assert!(!is_valid_crash_id(&"a".repeat(65)));
        assert!(!is_valid_crash_id("café"));
    }

    #[test]
    fn crash_report_write_list_mark_sent_dismiss_and_invalid_files() {
        let dir = temp_test_dir("crash_lifecycle");
        let report = make_report(
            "crash-001",
            100,
            r"boom at C:\Users\alice\app with ghp_1234567890ABCDEF",
        );
        let path = write_crash_report(&dir, &report).unwrap();
        assert_eq!(path, dir.join("crash-001.json"));
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(!raw.contains("alice"), "raw: {raw}");
        assert!(!raw.contains("ghp_1234567890"), "raw: {raw}");
        assert!(raw.contains("<USER>"), "raw: {raw}");

        // Invalid IDs are rejected on write and dismiss.
        let bad = make_report("../etc", 101, "nope");
        assert_eq!(
            write_crash_report(&dir, &bad).unwrap_err().kind(),
            std::io::ErrorKind::InvalidInput
        );
        assert_eq!(
            dismiss_crash_report(&dir, "../etc").unwrap_err().kind(),
            std::io::ErrorKind::InvalidInput
        );

        // Invalid JSON and invalid-ID files are ignored by listing.
        std::fs::write(dir.join("broken.json"), "not json").unwrap();
        let bad_id = make_report("../evil", 102, "x");
        std::fs::write(
            dir.join("bad-id.json"),
            serde_json::to_string(&bad_id).unwrap(),
        )
        .unwrap();
        let pending = list_pending_crash_reports(&dir);
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].id, "crash-001");

        // Marking sent removes it from the pending list but keeps the file.
        assert!(mark_crash_report_telemetry_sent(&dir, "crash-001").unwrap());
        assert!(list_pending_crash_reports(&dir).is_empty());
        let stored: CrashReport =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(stored.telemetry_sent);
        assert!(!mark_crash_report_telemetry_sent(&dir, "crash-missing").unwrap());

        // Dismiss removes the file exactly once.
        assert!(dismiss_crash_report(&dir, "crash-001").unwrap());
        assert!(!path.exists());
        assert!(!dismiss_crash_report(&dir, "crash-001").unwrap());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn crash_report_pruning_keeps_newest_twenty() {
        let dir = temp_test_dir("crash_prune");
        for i in 0..25u64 {
            write_crash_report(
                &dir,
                &make_report(&format!("crash-{i:02}"), 1000 + i, "boom"),
            )
            .unwrap();
        }
        let count = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
            .count();
        assert_eq!(count, MAX_CRASH_FILES);
        let pending = list_pending_crash_reports(&dir);
        assert_eq!(pending.len(), MAX_CRASH_FILES);
        assert_eq!(pending[0].id, "crash-24");
        assert!(!dir.join("crash-00.json").exists());
        assert!(dir.join("crash-24.json").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn capture_store_slice_shifts_trigger_and_clamps_bounds() {
        let mut store = CaptureStore::with_default_channels(1_000_000, 2).unwrap();
        let samples: Vec<u64> = (0..1000).map(|i| i % 4).collect();
        store.push_interleaved_samples(&samples);
        store.set_trigger_sample(Some(500));

        let sliced = store.slice(100, 200).unwrap();
        assert_eq!(sliced.sample_count(), 100);
        assert_eq!(sliced.trigger_sample(), None);
        assert_eq!(sliced.sample_mask_at(0), 100 % 4);
        assert_eq!(sliced.sample_mask_at(99), 199 % 4);

        let with_trigger = store.slice(400, 600).unwrap();
        assert_eq!(with_trigger.sample_count(), 200);
        assert_eq!(with_trigger.trigger_sample(), Some(100));
        assert_eq!(with_trigger.sample_mask_at(0), 400 % 4);
        assert_eq!(with_trigger.sample_mask_at(199), 599 % 4);

        let clamped = store.slice(400, 999_999).unwrap();
        assert_eq!(clamped.sample_count(), 600);
        assert_eq!(clamped.trigger_sample(), Some(100));

        let outside = store.slice(600, 700).unwrap();
        assert_eq!(outside.sample_count(), 100);
        assert_eq!(outside.trigger_sample(), None);

        let empty = store.slice(50, 50).unwrap();
        assert_eq!(empty.sample_count(), 0);
        assert_eq!(empty.trigger_sample(), None);

        let reversed = store.slice(200, 100).unwrap();
        assert_eq!(reversed.sample_count(), 0);

        let beyond = store.slice(900, 999_999).unwrap();
        assert_eq!(beyond.sample_count(), 100);
        assert_eq!(beyond.sample_mask_at(0), 900 % 4);
    }

    #[test]
    fn sanitize_session_json_for_slice_shifts_and_filters() {
        let session = serde_json::json!({
            "version": 1,
            "sampleCount": 10000,
            "triggerSample": 500,
            "cursors": {"a": 50, "b": 9950},
            "markers": [
                {"id": "before", "sample": 50},
                {"id": "start", "sample": 100},
                {"id": "mid", "sample": 500},
                {"id": "end-inclusive", "sample": 1000},
                {"id": "after", "sample": 1001}
            ],
            "analyzers": [
                {"id": "a1", "filePath": r"C:\Users\alice\a.js", "source": "let secret = 1;", "serial": "ABC"},
                {"id": "a2", "filePath": "/home/alice/b.js", "source": "keep me"}
            ]
        })
        .to_string();

        let stripped_raw = sanitize_session_json_for_slice(&session, 100, 900, false).unwrap();
        let stripped: Value = serde_json::from_str(&stripped_raw).unwrap();
        assert_eq!(stripped["sampleCount"], 900);
        assert_eq!(stripped["triggerSample"], 400);
        assert_eq!(stripped["cursors"]["a"], 0);
        assert_eq!(stripped["cursors"]["b"], 900);
        let marker_samples: Vec<u64> = stripped["markers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["sample"].as_u64().unwrap())
            .collect();
        assert_eq!(marker_samples, vec![0, 400, 900]);
        let analyzers = stripped["analyzers"].as_array().unwrap();
        assert!(!analyzers[0].as_object().unwrap().contains_key("filePath"));
        assert!(!analyzers[0].as_object().unwrap().contains_key("source"));
        assert_eq!(analyzers[0]["serial"], Value::Null);
        assert!(!analyzers[1].as_object().unwrap().contains_key("source"));

        let kept_raw = sanitize_session_json_for_slice(&session, 100, 900, true).unwrap();
        let kept: Value = serde_json::from_str(&kept_raw).unwrap();
        assert_eq!(kept["analyzers"][0]["source"], "let secret = 1;");
        assert_eq!(kept["analyzers"][1]["source"], "keep me");
        assert!(!kept["analyzers"].as_array().unwrap()[0]
            .as_object()
            .unwrap()
            .contains_key("filePath"));

        // Trigger outside the slice becomes null; invalid shapes return None.
        let outside_raw = sanitize_session_json_for_slice(&session, 600, 100, false).unwrap();
        let outside: Value = serde_json::from_str(&outside_raw).unwrap();
        assert_eq!(outside["triggerSample"], Value::Null);
        assert!(sanitize_session_json_for_slice("not json", 0, 10, false).is_none());
        assert!(sanitize_session_json_for_slice("[1,2,3]", 0, 10, false).is_none());
    }

    #[test]
    fn read_sanitized_log_tail_trims_partial_utf8_and_sanitizes() {
        let dir = temp_test_dir("log_tail");
        let log_path = dir.join("desktop.log");
        let mut content = String::new();
        for _ in 0..200 {
            content.push_str("café line with C:\\Users\\alice\\x.txt ghp_1234567890ABCDEF\n");
        }
        std::fs::write(&log_path, &content).unwrap();
        let tail = read_sanitized_log_tail(&log_path, 63).unwrap();
        assert!(!tail.contains('\u{fffd}'), "tail: {tail:?}");
        assert!(!tail.contains("alice"), "tail: {tail}");
        assert!(!tail.contains("ghp_1234567890"), "tail: {tail}");
        assert!(read_sanitized_log_tail(&dir.join("missing.log"), 128).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn diagnostic_bundle_zip_contains_sanitized_entries() {
        let dir = temp_test_dir("bundle");
        let crashes_dir = dir.join("crashes");
        write_crash_report(
            &crashes_dir,
            &make_report("crash-001", 100, r"boom in C:\Users\alice\app"),
        )
        .unwrap();
        let mut sent = make_report("crash-sent", 200, "already sent");
        sent.telemetry_sent = true;
        std::fs::create_dir_all(&crashes_dir).unwrap();
        std::fs::write(
            crashes_dir.join("crash-sent.json"),
            serde_json::to_string_pretty(&sent).unwrap(),
        )
        .unwrap();

        let log_path = dir.join("desktop.log");
        std::fs::write(
            &log_path,
            "started\nfailed at C:\\Users\\alice\\app with ghp_1234567890ABCDEF\n",
        )
        .unwrap();

        let dest = dir.join("nested").join("bundle.zip");
        let input = DiagnosticBundleInput {
            app: "bus-badger-cli".to_string(),
            version: "0.0.0-test".to_string(),
            doctor_json: serde_json::json!({
                "version": "0.0.0-test",
                "os": std::env::consts::OS,
                "arch": std::env::consts::ARCH,
                "serial": "ABC123",
                "profiles": [{"resolved_path": r"C:\Users\alice\fw.bin", "serial_number": "XYZ"}]
            }),
            desktop_log_path: Some(log_path),
            crashes_dir: Some(crashes_dir),
            reproducer_sr_bytes: Some(b"fake-sr-bytes".to_vec()),
            reproducer_note: Some(r"from C:\Users\alice\case".to_string()),
        };
        let result = write_diagnostic_bundle_zip(&dest, &input).unwrap();
        assert_eq!(result.path, dest.to_string_lossy());
        assert_eq!(result.size_bytes, std::fs::metadata(&dest).unwrap().len());
        assert_eq!(result.crash_count, 1);
        assert!(result.included_log);
        assert!(result.included_reproducer);
        for expected in [
            "doctor.json",
            "desktop.log",
            "crashes/crash-001.json",
            "reproducer.sr",
            "manifest.json",
        ] {
            assert!(result.entries.iter().any(|e| e == expected), "{expected}");
        }
        assert_eq!(zip_entry_names(&dest), result.entries);

        let doctor: Value = serde_json::from_str(&zip_entry_text(&dest, "doctor.json")).unwrap();
        assert_eq!(doctor["version"], "0.0.0-test");
        assert_eq!(doctor["serial"], Value::Null);
        assert_eq!(doctor["profiles"][0]["serial_number"], Value::Null);
        let resolved = doctor["profiles"][0]["resolved_path"].as_str().unwrap();
        assert!(!resolved.contains("alice"), "resolved: {resolved}");
        assert!(resolved.contains("<USER>"), "resolved: {resolved}");

        let manifest: Value =
            serde_json::from_str(&zip_entry_text(&dest, "manifest.json")).unwrap();
        assert_eq!(manifest["schema"], "bus-badger-diagnostics/v1");
        assert_eq!(manifest["crash_count"], 1);
        assert_eq!(manifest["included_log"], true);
        assert_eq!(manifest["included_reproducer"], true);
        assert_eq!(
            manifest["entries"],
            serde_json::to_value(&result.entries).unwrap()
        );
        let note = manifest["reproducer_note"].as_str().unwrap();
        assert!(!note.contains("alice"), "note: {note}");

        let log = zip_entry_text(&dest, "desktop.log");
        assert!(!log.contains("alice"), "log: {log}");
        assert!(!log.contains("ghp_1234567890"), "log: {log}");

        let crash_text = zip_entry_text(&dest, "crashes/crash-001.json");
        assert!(!crash_text.contains("alice"), "crash: {crash_text}");

        let file = std::fs::File::open(&dest).unwrap();
        let mut archive = zip::ZipArchive::new(file).unwrap();
        let mut reproducer = archive.by_name("reproducer.sr").unwrap();
        let mut bytes = Vec::new();
        reproducer.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, b"fake-sr-bytes");

        // Minimal bundle: no log, crashes, or reproducer.
        let minimal_dest = dir.join("minimal.zip");
        let minimal = DiagnosticBundleInput {
            app: "bus-badger-cli".to_string(),
            version: "0.0.0-test".to_string(),
            doctor_json: serde_json::json!({"version": "0.0.0-test"}),
            desktop_log_path: None,
            crashes_dir: None,
            reproducer_sr_bytes: None,
            reproducer_note: None,
        };
        let minimal_result = write_diagnostic_bundle_zip(&minimal_dest, &minimal).unwrap();
        assert_eq!(
            minimal_result.entries,
            vec!["doctor.json".to_string(), "manifest.json".to_string()]
        );
        assert_eq!(minimal_result.crash_count, 0);
        assert!(!minimal_result.included_log);
        assert!(!minimal_result.included_reproducer);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_sr_bytes_with_session_roundtrips_and_slice_encodes() {
        let mut store = CaptureStore::with_default_channels(1_000_000, 2).unwrap();
        store.push_interleaved_samples(&[0b00, 0b01, 0b11, 0b10]);
        store.set_trigger_sample(Some(1));

        let bytes = crate::save_sr_bytes_with_session(&store, Some(r#"{"x":1}"#)).unwrap();
        let (loaded, session) = crate::load_sr_bytes_with_session(&bytes).unwrap();
        assert_eq!(loaded.sample_count(), 4);
        assert_eq!(session.as_deref(), Some(r#"{"x":1}"#));

        let sliced = store.slice(1, 3).unwrap();
        let sliced_bytes = crate::save_sr_bytes_with_session(&sliced, None).unwrap();
        let (loaded_slice, _) = crate::load_sr_bytes_with_session(&sliced_bytes).unwrap();
        assert_eq!(loaded_slice.sample_count(), 2);
        assert_eq!(loaded_slice.sample_mask_at(0), 0b01);
        assert_eq!(loaded_slice.sample_mask_at(1), 0b11);
    }

    #[test]
    fn atomic_write_bytes_overwrites_existing_file() {
        let dir = temp_test_dir("atomic");
        let dest = dir.join("out.json");
        atomic_write_bytes(&dest, b"first").unwrap();
        atomic_write_bytes(&dest, b"second-longer").unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), b"second-longer");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
