//! Telemetry consent, crash reports and the diagnostics bundle.

use crate::log::{append_desktop_log, default_desktop_log_path, log_err, truncate_chars};
use crate::state::DesktopState;
use crate::telemetry;
use bus_badger_core::{
    default_crashes_dir, is_valid_crash_id, mark_crash_report_telemetry_sent,
    sanitize_diagnostic_text, sanitize_json_value, sanitize_session_json_for_slice,
    save_sr_bytes_with_session, write_crash_report, write_diagnostic_bundle_zip, CrashReport,
    DiagnosticBundleInput, DiagnosticBundleResult,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
use tauri::State;

static FRONTEND_CRASH_SEQ: AtomicU64 = AtomicU64::new(0);

async fn build_sanitized_doctor_summary(state: &DesktopState) -> Value {
    let drivers = state.drivers.list_drivers();
    let devices = state.drivers.scan_all().await;
    let decoder_metas = state.decoders.list();
    let native_decoder_ids: Vec<String> =
        decoder_metas.iter().map(|d| d.id.clone()).collect();
    let script_decoder_ids: Vec<String> = state
        .scripts
        .lock()
        .map(|guard| {
            let mut ids: Vec<String> = guard.keys().cloned().collect();
            ids.sort();
            ids
        })
        .unwrap_or_default();

    let dslogic_bitstreams: Vec<Value> =
        bus_badger_drivers::dslogic::profiles::DSLOGIC_PROFILES
            .iter()
            .map(|p| {
                let loaded =
                    bus_badger_drivers::dslogic::profiles::load_bitstream(p.fpga_bitstream);
                serde_json::json!({
                    "vid_pid": format!("{:04x}:{:04x}", p.vid, p.pid),
                    "vendor": p.vendor,
                    "model": format!("{} ({})", p.model, p.revision),
                    "bitstream": p.fpga_bitstream,
                    "available": loaded.is_ok(),
                    "size_bytes": loaded.as_ref().map(|b| b.len()).unwrap_or(0)
                })
            })
            .collect();

    let fx2_status = bus_badger_drivers::fx2lafw::firmware::fx2lafw_firmware_status();
    let fx2_profiles =
        serde_json::to_value(&fx2_status.profiles).unwrap_or_else(|_| serde_json::json!([]));
    let fx2_firmware_status = serde_json::to_value(&fx2_status).unwrap_or(Value::Null);

    let usb_hint = if cfg!(target_os = "windows") {
        "Windows: nusb requires WinUSB bound to DSLogic/FX2LP devices (use Zadig if DSView's legacy libusbK/libusb-win32 driver is installed)."
    } else if cfg!(target_os = "linux") {
        "Linux: add udev rules granting user access to VID 2a0e (DSLogic) and 0925/1d50/04b4 (FX2LP)."
    } else {
        "macOS: native IOKit USB access via nusb requires no extra kernel extensions."
    };

    let all_bitstreams_ok = dslogic_bitstreams
        .iter()
        .all(|b| b.get("available").and_then(Value::as_bool) == Some(true));

    let mut val = serde_json::json!({
        "ok": all_bitstreams_ok,
        "version": env!("CARGO_PKG_VERSION"),
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "allow_live_hardware_capture": bus_badger_mcp::is_live_hardware_capture_allowed(),
        "drivers": drivers,
        "native_decoders": native_decoder_ids,
        "native_decoder_details": decoder_metas,
        "script_decoders": script_decoder_ids,
        "dslogic_bitstreams": dslogic_bitstreams,
        "fx2lafw_profiles": fx2_profiles,
        "fx2lafw_firmware_status": fx2_firmware_status,
        "detected_devices": devices,
        "usb_hint": usb_hint,
    });
    sanitize_json_value(&mut val);
    val
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExportDiagnosticsRequest {
    pub dest_path: String,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub slice_start: Option<u64>,
    #[serde(default)]
    pub slice_end: Option<u64>,
    #[serde(default)]
    pub session_json: Option<String>,
    #[serde(default)]
    pub include_js_source: bool,
}

#[tauri::command]
pub(crate) fn get_telemetry_status(state: State<'_, DesktopState>) -> telemetry::TelemetryStatus {
    state.telemetry.status()
}

#[tauri::command]
pub(crate) fn set_telemetry_decision(
    state: State<'_, DesktopState>,
    decision: telemetry::TelemetryDecision,
) -> Result<telemetry::TelemetryStatus, String> {
    let res = state.telemetry.set_decision(decision);
    log_err("backend:set_telemetry_decision", res)
}

#[tauri::command]
pub(crate) fn preview_telemetry_sample(state: State<'_, DesktopState>) -> String {
    state.telemetry.preview_sample_event()
}

#[tauri::command]
pub(crate) fn list_pending_crash_reports() -> Vec<CrashReport> {
    match default_crashes_dir() {
        Some(dir) => bus_badger_core::diagnostics::list_pending_crash_reports(&dir),
        None => Vec::new(),
    }
}

#[tauri::command]
pub(crate) fn dismiss_crash_report(id: String) -> Result<bool, String> {
    let dir = default_crashes_dir()
        .ok_or_else(|| "diagnostics directory unavailable".to_string())?;
    let res = bus_badger_core::diagnostics::dismiss_crash_report(&dir, &id)
        .map_err(|e| e.to_string());
    log_err("backend:dismiss_crash_report", res)
}

#[tauri::command]
pub(crate) fn report_frontend_crash(
    state: State<'_, DesktopState>,
    kind: String,
    source: String,
    message: String,
    backtrace: Option<String>,
) -> Result<CrashReport, String> {
    let timestamp_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let seq = FRONTEND_CRASH_SEQ.fetch_add(1, Ordering::Relaxed);
    let kind_clean = {
        let cleaned = truncate_chars(&sanitize_diagnostic_text(&kind), 64);
        if cleaned.is_empty() {
            "frontend-crash".to_string()
        } else {
            cleaned
        }
    };
    let mut report = CrashReport {
        schema: "bus-badger-crash/v1".to_string(),
        id: format!("fe-{timestamp_ms}-{}-{seq}", std::process::id()),
        timestamp_ms,
        app: "bus-badger-desktop".to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        os: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
        kind: kind_clean,
        source: truncate_chars(&sanitize_diagnostic_text(&source), 4096),
        message: truncate_chars(&sanitize_diagnostic_text(&message), 4096),
        backtrace: backtrace
            .map(|b| truncate_chars(&sanitize_diagnostic_text(&b), 16_384)),
        context: BTreeMap::new(),
        telemetry_sent: false,
    };
    let dir = default_crashes_dir()
        .ok_or_else(|| "diagnostics directory unavailable".to_string())?;
    write_crash_report(&dir, &report).map_err(|e| e.to_string())?;
    append_desktop_log("FATAL", "frontend:crash", &report.message);
    if state.telemetry.upload_crash_report(&report)
        && mark_crash_report_telemetry_sent(&dir, &report.id).is_ok()
    {
        report.telemetry_sent = true;
    }
    Ok(report)
}

#[tauri::command]
pub(crate) fn send_crash_report_telemetry(
    state: State<'_, DesktopState>,
    id: String,
) -> Result<bool, String> {
    if !is_valid_crash_id(&id) {
        return Err("invalid crash report id".to_string());
    }
    let dir = default_crashes_dir()
        .ok_or_else(|| "diagnostics directory unavailable".to_string())?;
    let path = dir.join(format!("{id}.json"));
    let meta = std::fs::metadata(&path).map_err(|e| e.to_string())?;
    if meta.len() > 128 * 1024 {
        return Err("crash report exceeds maximum allowed size".to_string());
    }
    let bytes = std::fs::read(&path).map_err(|e| e.to_string())?;
    let report: CrashReport =
        serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    let sent = state.telemetry.upload_crash_report(&report);
    if sent {
        mark_crash_report_telemetry_sent(&dir, &id).map_err(|e| e.to_string())?;
    }
    Ok(sent)
}

#[tauri::command]
pub(crate) async fn get_sanitized_doctor_summary(
    state: State<'_, DesktopState>,
) -> Result<Value, String> {
    Ok(build_sanitized_doctor_summary(&state).await)
}

#[tauri::command]
pub(crate) async fn export_diagnostics_bundle(
    state: State<'_, DesktopState>,
    req: ExportDiagnosticsRequest,
) -> Result<DiagnosticBundleResult, String> {
    let doctor_json = build_sanitized_doctor_summary(&state).await;
    let session_arc = match (&req.session_id, req.slice_start, req.slice_end) {
        (Some(sid), Some(_), Some(_)) => Some(state.get_session(sid)?),
        _ => None,
    };
    let dest_path = req.dest_path.clone();
    let session_json = req.session_json.clone();
    let slice_start = req.slice_start;
    let slice_end = req.slice_end;
    let include_js_source = req.include_js_source;
    let res = tokio::task::spawn_blocking(move || -> Result<DiagnosticBundleResult, String> {
        let reproducer_sr_bytes = if let (Some(session), Some(start), Some(end)) =
            (session_arc, slice_start, slice_end)
        {
            let end_clamped = end.min(start.saturating_add(2_000_000));
            let slice_len = end_clamped.saturating_sub(start);
            let sanitized_session = session_json
                .as_deref()
                .and_then(|sj| {
                    sanitize_session_json_for_slice(sj, start, slice_len, include_js_source)
                });
            let sliced = {
                let store = session
                    .read()
                    .map_err(|_| "session lock poisoned".to_string())?;
                store.slice(start, end_clamped).map_err(|e| e.to_string())?
            };
            Some(
                save_sr_bytes_with_session(&sliced, sanitized_session.as_deref())
                    .map_err(|e| e.to_string())?,
            )
        } else {
            None
        };
        let reproducer_note = if reproducer_sr_bytes.is_some() {
            Some(format!(
                "Sliced capture samples {}..{}",
                slice_start.unwrap_or_default(),
                slice_end.unwrap_or_default()
            ))
        } else {
            None
        };
        write_diagnostic_bundle_zip(
            Path::new(&dest_path),
            &DiagnosticBundleInput {
                app: "bus-badger-desktop".to_string(),
                version: env!("CARGO_PKG_VERSION").to_string(),
                doctor_json,
                desktop_log_path: default_desktop_log_path(),
                crashes_dir: default_crashes_dir(),
                reproducer_sr_bytes,
                reproducer_note,
            },
        )
        .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| format!("diagnostics bundle worker failed: {e}"))?;
    log_err("backend:export_diagnostics_bundle", res)
}

#[tauri::command]
pub(crate) fn open_github_issue_url(url: String) -> Result<(), String> {
    let res = telemetry::open_validated_github_url(&url);
    log_err("backend:open_github_issue_url", res)
}
