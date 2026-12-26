//! The desktop log file, and passing errors on to it and to telemetry.

use crate::state::DesktopState;
use crate::telemetry;
use bus_badger_core::sanitize_diagnostic_text;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};
use tauri::State;

const MAX_DESKTOP_LOG_BYTES: u64 = 2 * 1024 * 1024;

pub(crate) static TELEMETRY_MANAGER: OnceLock<Arc<telemetry::TelemetryManager>> = OnceLock::new();

fn telemetry_manager() -> Option<Arc<telemetry::TelemetryManager>> {
    TELEMETRY_MANAGER.get().cloned()
}

pub(crate) fn truncate_chars(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

/// Log any `Err` from a Tauri command into `desktop.log` before returning it,
/// and forward a sanitized copy to telemetry when initialized.
pub(crate) fn log_err<T>(source: &str, result: Result<T, String>) -> Result<T, String> {
    if let Err(ref err) = result {
        append_desktop_log("ERROR", source, err);
        if let Some(manager) = telemetry_manager() {
            manager.enqueue_error("backend", source, "error", err, None, None);
        }
    }
    result
}

/// Platform-standard path for persistent Bus Badger desktop diagnostics (`desktop.log`).
pub fn default_desktop_log_path() -> Option<PathBuf> {
    bus_badger_core::diagnostics::default_desktop_log_path()
}

/// Append a single timestamped diagnostic line to `desktop.log` (auto-truncating past 2 MB).
pub fn append_desktop_log(level: &str, source: &str, message: &str) {
    let ts_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let clean = sanitize_diagnostic_text(message).replace(['\r', '\n'], " | ");
    let clean_source = sanitize_diagnostic_text(source).replace(['\r', '\n'], " | ");
    let line = format!("[{ts_ms}] [{level}] [{clean_source}] {clean}\n");
    eprint!("{line}");

    if let Some(manager) = telemetry_manager() {
        manager.record_breadcrumb(level, &clean_source, &clean);
    }

    let Some(path) = default_desktop_log_path() else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(meta) = std::fs::metadata(&path) {
        if meta.len() > MAX_DESKTOP_LOG_BYTES {
            let backup = path.with_extension("log.1");
            let _ = std::fs::rename(&path, backup);
        }
    }
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(&path) {
        let _ = file.write_all(line.as_bytes());
    }
}

#[tauri::command]
pub(crate) fn log_frontend_event(
    state: State<'_, DesktopState>,
    level: String,
    source: String,
    message: String,
) {
    let level_upper = level.to_ascii_uppercase();
    let level_norm = match level_upper.as_str() {
        "INFO" | "WARN" | "ERROR" | "FATAL" => level_upper.as_str(),
        _ => "INFO",
    };
    let source_capped = truncate_chars(&source, 128);
    let message_capped = truncate_chars(&message, 8192);
    append_desktop_log(level_norm, &source_capped, &message_capped);
    if level_norm == "ERROR" || level_norm == "FATAL" {
        state.telemetry.enqueue_error(
            "frontend",
            &source_capped,
            &level_norm.to_ascii_lowercase(),
            &message_capped,
            None,
            None,
        );
    }
}

#[tauri::command]
pub(crate) fn get_desktop_log_path() -> Option<String> {
    default_desktop_log_path().map(|p| p.to_string_lossy().to_string())
}
