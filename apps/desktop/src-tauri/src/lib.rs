use bus_badger_core::{
    cleanup_stale_spool_files, default_crashes_dir, default_spool_dir, disk_available_bytes,
    export_csv, export_vcd, host_memory_info, is_valid_crash_id,
    load_sr_bytes_with_session_progress, load_sr_with_session_progress, mark_crash_report_telemetry_sent,
    pack_bins, recommended_capture_budget_bytes, recommended_disk_spool_budget_bytes,
    sanitize_diagnostic_text, sanitize_json_value, sanitize_session_json_for_slice,
    save_sr_bytes_with_session, save_sr_with_session, write_crash_report, write_diagnostic_bundle_zip,
    CaptureStore, ChannelActivityBounds, ChannelStats, CrashReport, DecodedFrame,
    DiagnosticBundleInput, DiagnosticBundleResult, Edge, GlitchMode, GlitchPulse,
    PulseMeasurement, SrLoadProgress, TriggerSpec,
};
mod telemetry;
use bus_badger_decoders::{DecodeRequest, DecoderMeta, DecoderRegistry};
use bus_badger_driver_api::{
    CaptureConfig, CaptureMode, CaptureProgress, DeviceInfo, DriverRegistry,
};
use bus_badger_script_runtime::{ScriptDecoder, ScriptDecoderKind, ScriptDiagnostic};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::hash_map::DefaultHasher;
use std::collections::{BTreeMap, HashMap};
use std::fs::OpenOptions;
use std::hash::{Hash, Hasher};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Emitter, Manager, State};
use tokio::task::JoinHandle;

const MAX_DESKTOP_LOG_BYTES: u64 = 2 * 1024 * 1024;

static TELEMETRY_MANAGER: OnceLock<Arc<telemetry::TelemetryManager>> = OnceLock::new();
static FRONTEND_CRASH_SEQ: AtomicU64 = AtomicU64::new(0);

fn telemetry_manager() -> Option<Arc<telemetry::TelemetryManager>> {
    TELEMETRY_MANAGER.get().cloned()
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

/// Log any `Err` from a Tauri command into `desktop.log` before returning it,
/// and forward a sanitized copy to telemetry when initialized.
fn log_err<T>(source: &str, result: Result<T, String>) -> Result<T, String> {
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
fn get_fx2_firmware_status() -> bus_badger_drivers::fx2lafw::firmware::Fx2FirmwareStatus {
    bus_badger_drivers::fx2lafw::firmware::fx2lafw_firmware_status()
}

#[tauri::command]
async fn install_fx2_firmware(
) -> Result<bus_badger_drivers::fx2lafw::firmware::Fx2FirmwareInstallResult, String> {
    append_desktop_log(
        "INFO",
        "backend:install_fx2_firmware",
        "Downloading and verifying official sigrok-firmware-fx2lafw package",
    );
    let res = bus_badger_drivers::fx2lafw::firmware::download_and_install_fx2lafw_firmware(None)
        .await
        .map_err(|e| e.to_string());
    if let Ok(ref ok) = res {
        append_desktop_log(
            "INFO",
            "backend:install_fx2_firmware",
            &format!(
                "Installed {} fx2lafw files into {}",
                ok.installed_files.len(),
                ok.install_dir
            ),
        );
    }
    log_err("backend:install_fx2_firmware", res)
}

#[tauri::command]
async fn import_fx2_firmware_file(
    path: String,
    target_filename: Option<String>,
) -> Result<bus_badger_drivers::fx2lafw::firmware::Fx2FirmwareInstallResult, String> {
    let path_for_log = path.clone();
    let res = tokio::task::spawn_blocking(move || {
        bus_badger_drivers::fx2lafw::firmware::import_local_fx2lafw_firmware(
            Path::new(&path),
            target_filename.as_deref(),
            None,
        )
        .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| format!("firmware import task panicked: {e}"))?;
    if let Ok(ref ok) = res {
        append_desktop_log(
            "INFO",
            "backend:import_fx2_firmware_file",
            &format!(
                "Imported {} fx2lafw file(s) from '{}' into {}",
                ok.installed_files.len(),
                path_for_log,
                ok.install_dir
            ),
        );
    }
    log_err("backend:import_fx2_firmware_file", res)
}

#[tauri::command]
fn log_frontend_event(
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
fn get_desktop_log_path() -> Option<String> {
    default_desktop_log_path().map(|p| p.to_string_lossy().to_string())
}

pub struct DesktopState {
    telemetry: Arc<telemetry::TelemetryManager>,
    drivers: DriverRegistry,
    decoders: Arc<DecoderRegistry>,
    sessions: RwLock<HashMap<String, Arc<RwLock<CaptureStore>>>>,
    scripts: Arc<Mutex<HashMap<String, ScriptDecoder>>>,
    watchers: Mutex<HashMap<String, JoinHandle<()>>>,
    active_captures: Mutex<HashMap<String, Arc<AtomicBool>>>,
    hardware_lock: tokio::sync::Mutex<()>,
}

impl Default for DesktopState {
    fn default() -> Self {
        Self::new()
    }
}

impl DesktopState {
    pub fn new() -> Self {
        // Best-effort cleanup of any orphaned temporary spool files left behind by a prior crash.
        cleanup_stale_spool_files();
        let telemetry = TELEMETRY_MANAGER
            .get_or_init(|| Arc::new(telemetry::TelemetryManager::new()))
            .clone();
        Self {
            telemetry,
            drivers: bus_badger_drivers::default_registry(),
            decoders: Arc::new(bus_badger_decoders::default_registry()),
            sessions: RwLock::new(HashMap::new()),
            scripts: Arc::new(Mutex::new(HashMap::new())),
            watchers: Mutex::new(HashMap::new()),
            active_captures: Mutex::new(HashMap::new()),
            hardware_lock: tokio::sync::Mutex::new(()),
        }
    }

    fn get_session(&self, session_id: &str) -> Result<Arc<RwLock<CaptureStore>>, String> {
        let sessions = self
            .sessions
            .read()
            .map_err(|_| "session lock poisoned".to_string())?;
        sessions
            .get(session_id)
            .cloned()
            .ok_or_else(|| format!("unknown session '{session_id}'"))
    }

    fn insert_session(&self, session_id: String, store: CaptureStore) -> Result<(), String> {
        let mut sessions = self
            .sessions
            .write()
            .map_err(|_| "session lock poisoned".to_string())?;
        sessions.insert(session_id, Arc::new(RwLock::new(store)));
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct HostMemorySnapshot {
    pub total_bytes: u64,
    pub available_bytes: u64,
    pub recommended_budget_bytes: u64,
    pub available_disk_bytes: u64,
    pub recommended_disk_budget_bytes: u64,
}

#[tauri::command]
fn get_host_memory_info() -> HostMemorySnapshot {
    let info = host_memory_info();
    let spool_dir = default_spool_dir();
    HostMemorySnapshot {
        total_bytes: info.total_bytes,
        available_bytes: info.available_bytes,
        recommended_budget_bytes: recommended_capture_budget_bytes(info),
        available_disk_bytes: disk_available_bytes(&spool_dir).unwrap_or(0),
        recommended_disk_budget_bytes: recommended_disk_spool_budget_bytes(&spool_dir),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CaptureSessionInfo {
    pub session_id: String,
    pub sample_rate: u64,
    pub sample_count: u64,
    pub duration_ms: f64,
    pub trigger_sample: Option<u64>,
    pub stop_reason: Option<String>,
    pub channels: Vec<ChannelDescriptor>,
    pub memory_bytes: u64,
    pub disk_bytes: u64,
    pub compression_ratio: f32,
    pub session_json: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChannelDescriptor {
    pub index: usize,
    pub name: String,
    pub initial_level: u8,
    pub final_level: u8,
    pub edge_count: u64,
    pub stuck_level: Option<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunCaptureRequest {
    pub session_id: String,
    pub device: String,
    pub sample_rate: u64,
    pub sample_count: u64,
    #[serde(default)]
    pub mode: Option<CaptureMode>,
    #[serde(default)]
    pub continuous: bool,
    #[serde(default)]
    pub memory_limit_bytes: Option<u64>,
    #[serde(default)]
    pub allow_disk_spool: Option<bool>,
    #[serde(default)]
    pub disk_spool_limit_bytes: Option<u64>,
    #[serde(default)]
    pub rle_enabled: bool,
    #[serde(default)]
    pub voltage_threshold_v: Option<f32>,
    #[serde(default)]
    pub enabled_channels: Vec<usize>,
    #[serde(default)]
    pub trigger: Option<TriggerSpec>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NativeDecodeResponse {
    pub frames: Vec<DecodedFrame>,
    pub elapsed_ms: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScriptDecodeRequest {
    pub session_id: String,
    pub source: String,
    #[serde(default)]
    pub channels: BTreeMap<String, usize>,
    #[serde(default)]
    pub options: BTreeMap<String, Value>,
    #[serde(default)]
    pub input_channels: BTreeMap<String, usize>,
    #[serde(default)]
    pub input_options: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScriptDecodeResponse {
    pub ok: bool,
    pub frames: Vec<DecodedFrame>,
    pub logs: Vec<String>,
    pub upstream_frames: Vec<DecodedFrame>,
    pub elapsed_ms: f64,
    pub diagnostic: Option<ScriptDiagnostic>,
}

fn summarize_capture(
    session_id: String,
    store: &CaptureStore,
    session_json: Option<String>,
) -> CaptureSessionInfo {
    let mut channels = Vec::with_capacity(store.num_channels());
    for ch in store.channels() {
        let (initial_level, final_level, edge_count) = store
            .quick_channel_summary(ch.index)
            .unwrap_or((0, 0, 0));
        let stuck_level = if store.sample_count() > 0 && edge_count == 0 {
            Some(initial_level)
        } else {
            None
        };
        channels.push(ChannelDescriptor {
            index: ch.index,
            name: ch.name.clone(),
            initial_level,
            final_level,
            edge_count,
            stuck_level,
        });
    }
    let storage = store.storage_stats();
    let duration_ms = if store.sample_rate() > 0 {
        (store.sample_count() as f64 / store.sample_rate() as f64) * 1000.0
    } else {
        0.0
    };
    CaptureSessionInfo {
        session_id,
        sample_rate: store.sample_rate(),
        sample_count: store.sample_count(),
        duration_ms,
        trigger_sample: store.trigger_sample(),
        stop_reason: store.stop_reason().map(ToOwned::to_owned),
        channels,
        memory_bytes: storage.ram_bytes,
        disk_bytes: storage.disk_bytes,
        compression_ratio: storage.compression_ratio,
        session_json,
    }
}

#[tauri::command]
async fn list_devices(state: State<'_, DesktopState>) -> Result<Vec<DeviceInfo>, String> {
    Ok(state.drivers.scan_all().await)
}

#[tauri::command]
fn list_native_decoders(state: State<'_, DesktopState>) -> Vec<DecoderMeta> {
    state.decoders.list()
}

#[derive(Debug, Clone, Serialize)]
pub struct CaptureProgressEvent {
    pub session_id: String,
    pub phase: String,
    pub sample_rate: u64,
    pub samples_captured: u64,
    pub target_samples: u64,
    pub percent: u8,
    pub continuous: bool,
    pub memory_bytes: u64,
    pub memory_limit_bytes: u64,
    pub disk_bytes: u64,
    pub compression_ratio: f32,
}

#[tauri::command]
fn stop_capture(state: State<'_, DesktopState>, session_id: String) -> bool {
    let Ok(map) = state.active_captures.lock() else {
        return false;
    };
    if session_id.is_empty() {
        let mut any = false;
        for flag in map.values() {
            flag.store(true, Ordering::Relaxed);
            any = true;
        }
        return any;
    }
    if let Some(flag) = map.get(&session_id) {
        flag.store(true, Ordering::Relaxed);
        true
    } else {
        false
    }
}

#[tauri::command]
async fn run_capture(
    app: AppHandle,
    state: State<'_, DesktopState>,
    request: RunCaptureRequest,
) -> Result<CaptureSessionInfo, String> {
    append_desktop_log(
        "INFO",
        "backend:run_capture",
        &format!(
            "device={} rate={} samples={} mode={:?} continuous={} mem_limit={:?} rle={} vth={:?} chs={} trig={}",
            request.device,
            request.sample_rate,
            request.sample_count,
            request.mode,
            request.continuous,
            request.memory_limit_bytes,
            request.rle_enabled,
            request.voltage_threshold_v,
            request.enabled_channels.len(),
            request.trigger.is_some()
        ),
    );
    let is_demo = request.device == "demo" || request.device == "demo:default";
    let driver_id = request.device.split(':').next().unwrap_or(&request.device);
    // For physical USB devices, cancel any lingering capture and serialize access via
    // `hardware_lock` so rapid Space / Force-Trigger actions never collide on WinUSB.
    let _hw_guard = if !is_demo {
        if let Ok(map) = state.active_captures.lock() {
            for flag in map.values() {
                flag.store(true, Ordering::Relaxed);
            }
        }
        Some(state.hardware_lock.lock().await)
    } else {
        None
    };

    let mut dev = state
        .drivers
        .open_device(&request.device)
        .await
        .map_err(|e| match e {
            bus_badger_driver_api::DriverError::FirmwareRequired {
                driver_id,
                model,
                filename,
                hint,
            } => {
                let payload = serde_json::json!({
                    "driverId": driver_id,
                    "model": model,
                    "filename": filename,
                    "hint": hint,
                    "installDir": bus_badger_drivers::fx2lafw::profiles::default_user_firmware_dir()
                        .map(|p| p.to_string_lossy().into_owned()),
                    "releaseVersion": bus_badger_drivers::fx2lafw::firmware::FX2LAFW_RELEASE_VERSION,
                    "releaseUrl": bus_badger_drivers::fx2lafw::firmware::FX2LAFW_RELEASE_URL,
                    "license": bus_badger_drivers::fx2lafw::firmware::FX2LAFW_LICENSE,
                });
                let msg = format!("FIRMWARE_REQUIRED:{payload}");
                append_desktop_log("WARN", "backend:open_device", &msg);
                msg
            }
            other => {
                let msg = other.to_string();
                append_desktop_log("ERROR", "backend:open_device", &msg);
                state.telemetry.enqueue_error(
                    "backend",
                    "backend:open_device",
                    "error",
                    &msg,
                    None,
                    Some(driver_id),
                );
                msg
            }
        })?;
    let mode = request.mode.unwrap_or(CaptureMode::Stream);
    let allow_disk_spool = request
        .allow_disk_spool
        .unwrap_or(mode == CaptureMode::Stream && request.memory_limit_bytes.is_none());
    let mut cfg = CaptureConfig {
        sample_rate: request.sample_rate,
        sample_count: request.sample_count,
        enabled_channels: request.enabled_channels,
        mode,
        continuous: request.continuous,
        memory_limit_bytes: request.memory_limit_bytes,
        compress_stream: true,
        allow_disk_spool,
        disk_spool_limit_bytes: request.disk_spool_limit_bytes,
        voltage_threshold: request.voltage_threshold_v,
        rle_compression: request.rle_enabled,
        trigger: request.trigger,
        options: BTreeMap::new(),
    };
    if cfg.sample_rate == 0 {
        cfg.sample_rate = 1_000_000;
    }

    let session_id = request.session_id.clone();
    let cancel = Arc::new(AtomicBool::new(false));
    if let Ok(mut map) = state.active_captures.lock() {
        map.insert(session_id.clone(), cancel.clone());
    }

    // Create and publish a shared live CaptureStore immediately so the desktop viewport
    // can query and display incoming waveforms in real time during USB streaming.
    let initial_ch_count = if cfg.enabled_channels.is_empty() {
        dev.info().capabilities.max_channels.max(1)
    } else {
        cfg.enabled_channels.len()
    };
    let live_store = Arc::new(RwLock::new(
        CaptureStore::with_default_channels(cfg.sample_rate, initial_ch_count)
            .map_err(|e| e.to_string())?,
    ));
    if let Ok(mut sessions) = state.sessions.write() {
        sessions.insert(session_id.clone(), live_store.clone());
    }

    let app_for_cb = app.clone();
    let sid_for_cb = session_id.clone();
    let progress_cb = Arc::new(move |p: CaptureProgress| {
        let _ = app_for_cb.emit(
            "capture-progress",
            CaptureProgressEvent {
                session_id: sid_for_cb.clone(),
                phase: p.phase,
                sample_rate: p.sample_rate,
                samples_captured: p.samples_captured,
                target_samples: p.target_samples,
                percent: p.percent,
                continuous: p.continuous,
                memory_bytes: p.memory_bytes,
                memory_limit_bytes: p.memory_limit_bytes,
                disk_bytes: p.disk_bytes,
                compression_ratio: p.compression_ratio,
            },
        );
    });

    let capture_res = dev
        .capture_streaming(&cfg, Some(live_store), cancel, Some(progress_cb))
        .await;

    if let Ok(mut map) = state.active_captures.lock() {
        map.remove(&session_id);
    }

    let store = capture_res.map_err(|e| {
        let msg = e.to_string();
        if msg.contains("Capture cancelled by user") {
            append_desktop_log("INFO", "backend:run_capture", &msg);
        } else {
            append_desktop_log("ERROR", "backend:run_capture", &msg);
            state.telemetry.enqueue_error(
                "backend",
                "backend:run_capture",
                "error",
                &msg,
                None,
                Some(driver_id),
            );
        }
        msg
    })?;
    drop(dev);
    drop(_hw_guard);
    let sid_for_summary = session_id.clone();
    let (store, info) = tokio::task::spawn_blocking(move || {
        let mut store = store;
        store.build_pyramids();
        let info = summarize_capture(sid_for_summary, &store, None);
        (store, info)
    })
    .await
    .map_err(|e| {
        let msg = format!("capture worker failed: {e}");
        append_desktop_log("ERROR", "backend:run_capture", &msg);
        state.telemetry.enqueue_error(
            "backend",
            "backend:run_capture",
            "error",
            &msg,
            None,
            Some(driver_id),
        );
        msg
    })?;
    state
        .insert_session(session_id.clone(), store)
        .inspect_err(|msg| {
            append_desktop_log("ERROR", "backend:run_capture", msg);
            state.telemetry.enqueue_error(
                "backend",
                "backend:run_capture",
                "error",
                msg,
                None,
                Some(driver_id),
            );
        })?;
    let _ = app.emit(
        "capture-progress",
        CaptureProgressEvent {
            session_id,
            phase: "done".into(),
            sample_rate: info.sample_rate,
            samples_captured: info.sample_count,
            target_samples: info.sample_count,
            percent: 100,
            continuous: request.continuous,
            memory_bytes: info.memory_bytes,
            memory_limit_bytes: 0,
            disk_bytes: info.disk_bytes,
            compression_ratio: info.compression_ratio,
        },
    );
    Ok(info)
}

#[derive(Debug, Clone, Serialize)]
pub struct SrLoadProgressEvent {
    pub session_id: String,
    pub phase: String,
    pub chunks_done: usize,
    pub chunks_total: usize,
    pub percent: u8,
}

fn emit_sr_progress(app: &AppHandle, session_id: &str, p: SrLoadProgress) {
    let _ = app.emit(
        "sr-load-progress",
        SrLoadProgressEvent {
            session_id: session_id.to_string(),
            phase: p.phase.to_string(),
            chunks_done: p.chunks_done,
            chunks_total: p.chunks_total,
            percent: p.percent,
        },
    );
}

#[tauri::command]
async fn load_sr_file(
    app: AppHandle,
    state: State<'_, DesktopState>,
    session_id: String,
    path: String,
) -> Result<CaptureSessionInfo, String> {
    let sid_clone = session_id.clone();
    let app_clone = app.clone();
    let (store, info) = log_err(
        "backend:load_sr_file",
        tokio::task::spawn_blocking(move || -> Result<_, String> {
            let mut last_chunks_total = 0usize;
            let (mut store, session_json) = load_sr_with_session_progress(&path, |p| {
                last_chunks_total = p.chunks_total;
                emit_sr_progress(&app_clone, &sid_clone, p);
            })
            .map_err(|e| e.to_string())?;
            let _ = app_clone.emit(
                "sr-load-progress",
                SrLoadProgressEvent {
                    session_id: sid_clone.clone(),
                    phase: "indexing".to_string(),
                    chunks_done: last_chunks_total,
                    chunks_total: last_chunks_total,
                    percent: 84,
                },
            );
            store.build_pyramids();
            let _ = app_clone.emit(
                "sr-load-progress",
                SrLoadProgressEvent {
                    session_id: sid_clone.clone(),
                    phase: "done".to_string(),
                    chunks_done: last_chunks_total,
                    chunks_total: last_chunks_total,
                    percent: 100,
                },
            );
            let info = summarize_capture(sid_clone, &store, session_json);
            Ok((store, info))
        })
        .await
        .map_err(|e| format!("load_sr_file worker failed: {e}"))
        .and_then(|r| r),
    )?;
    log_err("backend:load_sr_file", state.insert_session(session_id, store))?;
    Ok(info)
}

#[tauri::command]
async fn load_sr_bytes(
    app: AppHandle,
    state: State<'_, DesktopState>,
    session_id: String,
    bytes: Vec<u8>,
) -> Result<CaptureSessionInfo, String> {
    let sid_clone = session_id.clone();
    let app_clone = app.clone();
    let (store, info) = log_err(
        "backend:load_sr_bytes",
        tokio::task::spawn_blocking(move || -> Result<_, String> {
            let mut last_chunks_total = 0usize;
            let (mut store, session_json) = load_sr_bytes_with_session_progress(&bytes, |p| {
                last_chunks_total = p.chunks_total;
                emit_sr_progress(&app_clone, &sid_clone, p);
            })
            .map_err(|e| e.to_string())?;
            let _ = app_clone.emit(
                "sr-load-progress",
                SrLoadProgressEvent {
                    session_id: sid_clone.clone(),
                    phase: "indexing".to_string(),
                    chunks_done: last_chunks_total,
                    chunks_total: last_chunks_total,
                    percent: 84,
                },
            );
            store.build_pyramids();
            let _ = app_clone.emit(
                "sr-load-progress",
                SrLoadProgressEvent {
                    session_id: sid_clone.clone(),
                    phase: "done".to_string(),
                    chunks_done: last_chunks_total,
                    chunks_total: last_chunks_total,
                    percent: 100,
                },
            );
            let info = summarize_capture(sid_clone, &store, session_json);
            Ok((store, info))
        })
        .await
        .map_err(|e| format!("load_sr_bytes worker failed: {e}"))
        .and_then(|r| r),
    )?;
    log_err("backend:load_sr_bytes", state.insert_session(session_id, store))?;
    Ok(info)
}

#[tauri::command]
fn rename_channel(
    state: State<'_, DesktopState>,
    session_id: String,
    channel: usize,
    name: String,
) -> Result<(), String> {
    if let Ok(session) = state.get_session(&session_id) {
        let mut store = session
            .write()
            .map_err(|_| "session lock poisoned".to_string())?;
        store
            .set_channel_name(channel, name)
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[tauri::command]
async fn save_sr_file(
    state: State<'_, DesktopState>,
    session_id: String,
    path: String,
    session_json: Option<String>,
) -> Result<(), String> {
    let session = log_err("backend:save_sr_file", state.get_session(&session_id))?;
    let res = tokio::task::spawn_blocking(move || {
        let store = session
            .read()
            .map_err(|_| "session lock poisoned".to_string())?;
        save_sr_with_session(&store, &path, session_json.as_deref()).map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| format!("save_sr_file worker failed: {e}"))
    .and_then(|r| r);
    log_err("backend:save_sr_file", res)
}

#[tauri::command]
async fn export_capture_file(
    state: State<'_, DesktopState>,
    session_id: String,
    format: String,
    path: String,
) -> Result<(), String> {
    let session = log_err("backend:export_capture_file", state.get_session(&session_id))?;
    let res = tokio::task::spawn_blocking(move || {
        let store = session
            .read()
            .map_err(|_| "session lock poisoned".to_string())?;
        match format.as_str() {
            "vcd" => export_vcd(&store, &path).map_err(|e| e.to_string()),
            "csv" => export_csv(&store, &path).map_err(|e| e.to_string()),
            other => Err(format!("unsupported export format '{other}'")),
        }
    })
    .await
    .map_err(|e| format!("export_capture_file worker failed: {e}"))
    .and_then(|r| r);
    log_err("backend:export_capture_file", res)
}

#[tauri::command]
async fn query_waveform_bins(
    state: State<'_, DesktopState>,
    session_id: String,
    channel: usize,
    start_sample: u64,
    end_sample: u64,
    num_bins: usize,
) -> Result<Vec<u8>, String> {
    let session = state.get_session(&session_id)?;
    tokio::task::spawn_blocking(move || {
        let store = session
            .read()
            .map_err(|_| "session lock poisoned".to_string())?;
        let bins = store
            .query_bins_readonly(channel, start_sample, end_sample, num_bins.max(1))
            .map_err(|e| e.to_string())?;
        Ok(pack_bins(&bins))
    })
    .await
    .map_err(|e| format!("query_waveform_bins worker failed: {e}"))?
}

fn pack_bins_batch(
    store: &CaptureStore,
    channels: &[usize],
    start_sample: u64,
    end_sample: u64,
    num_bins: usize,
) -> Result<Vec<u8>, String> {
    let target_bins = num_bins.max(1);
    let mut out = Vec::with_capacity(4 + channels.len() * (8 + target_bins * 4));
    out.extend_from_slice(&(channels.len() as u32).to_le_bytes());
    for &ch in channels {
        let bins = store
            .query_bins_readonly(ch, start_sample, end_sample, target_bins)
            .map_err(|e| e.to_string())?;
        let packed = pack_bins(&bins);
        out.extend_from_slice(&(ch as u32).to_le_bytes());
        out.extend_from_slice(&(bins.len() as u32).to_le_bytes());
        out.extend_from_slice(&packed);
    }
    Ok(out)
}

#[tauri::command]
async fn query_waveform_bins_batch(
    state: State<'_, DesktopState>,
    session_id: String,
    channels: Vec<usize>,
    start_sample: u64,
    end_sample: u64,
    num_bins: usize,
) -> Result<tauri::ipc::Response, String> {
    let session = state.get_session(&session_id)?;
    let payload = tokio::task::spawn_blocking(move || {
        let store = session
            .read()
            .map_err(|_| "session lock poisoned".to_string())?;
        pack_bins_batch(&store, &channels, start_sample, end_sample, num_bins)
    })
    .await
    .map_err(|e| format!("query_waveform_bins_batch worker failed: {e}"))??;
    Ok(tauri::ipc::Response::new(payload))
}

#[tauri::command]
async fn query_edges(
    state: State<'_, DesktopState>,
    session_id: String,
    channel: usize,
    start_sample: u64,
    end_sample: u64,
    max_edges: Option<usize>,
) -> Result<Vec<Edge>, String> {
    let session = state.get_session(&session_id)?;
    tokio::task::spawn_blocking(move || {
        let store = session
            .read()
            .map_err(|_| "session lock poisoned".to_string())?;
        store
            .edges_in_range(channel, start_sample, end_sample, max_edges)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| format!("query_edges worker failed: {e}"))?
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct NearestEdgeResult {
    channel: usize,
    sample: u64,
    level: u8,
}

fn find_nearest_edge_in_store(
    store: &CaptureStore,
    channels: &[usize],
    sample: u64,
    tolerance: u64,
) -> Option<NearestEdgeResult> {
    let min_sample = sample.saturating_sub(tolerance);
    let max_sample = sample.saturating_add(tolerance);
    let channel_count = store.num_channels();
    let mut best: Option<NearestEdgeResult> = None;
    for &ch in channels {
        if ch >= channel_count {
            continue;
        }
        let candidates = [
            store.find_prev_edge(ch, sample).ok().flatten(),
            store.find_next_edge(ch, sample).ok().flatten(),
        ];
        for edge in candidates.into_iter().flatten() {
            if edge.sample < min_sample || edge.sample > max_sample {
                continue;
            }
            let dist = edge.sample.abs_diff(sample);
            let replace = match &best {
                None => true,
                Some(current) => {
                    let best_dist = current.sample.abs_diff(sample);
                    dist < best_dist || (dist == best_dist && edge.sample > current.sample)
                }
            };
            if replace {
                best = Some(NearestEdgeResult {
                    channel: ch,
                    sample: edge.sample,
                    level: edge.level,
                });
            }
        }
    }
    best
}

#[tauri::command]
async fn find_nearest_edge(
    state: State<'_, DesktopState>,
    session_id: String,
    channels: Vec<usize>,
    sample: u64,
    tolerance: u64,
) -> Result<Option<NearestEdgeResult>, String> {
    let session = state.get_session(&session_id)?;
    tokio::task::spawn_blocking(move || {
        let store = session
            .read()
            .map_err(|_| "session lock poisoned".to_string())?;
        Ok(find_nearest_edge_in_store(
            &store, &channels, sample, tolerance,
        ))
    })
    .await
    .map_err(|e| format!("find_nearest_edge worker failed: {e}"))?
}

#[tauri::command]
async fn inspect_pulse_at(
    state: State<'_, DesktopState>,
    session_id: String,
    channel: usize,
    sample: u64,
) -> Result<Option<PulseMeasurement>, String> {
    let session = state.get_session(&session_id)?;
    tokio::task::spawn_blocking(move || {
        let store = session
            .read()
            .map_err(|_| "session lock poisoned".to_string())?;
        store
            .inspect_pulse_at(channel, sample)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| format!("inspect_pulse_at worker failed: {e}"))?
}

#[tauri::command]
async fn query_channel_activity(
    state: State<'_, DesktopState>,
    session_id: String,
    channels: Vec<usize>,
    start_sample: u64,
    end_sample: u64,
) -> Result<Vec<ChannelActivityBounds>, String> {
    if state
        .active_captures
        .lock()
        .map(|m| m.contains_key(&session_id))
        .unwrap_or(false)
    {
        return Ok(Vec::new());
    }
    let session = state.get_session(&session_id)?;
    tokio::task::spawn_blocking(move || {
        let store = session
            .read()
            .map_err(|_| "session lock poisoned".to_string())?;
        store
            .channel_viewport_activity(&channels, start_sample, end_sample)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| format!("query_channel_activity worker failed: {e}"))?
}

#[tauri::command]
async fn find_glitches(
    state: State<'_, DesktopState>,
    session_id: String,
    channels: Vec<usize>,
    mode: GlitchMode,
    max_results: usize,
) -> Result<Vec<GlitchPulse>, String> {
    let session = state.get_session(&session_id)?;
    tokio::task::spawn_blocking(move || {
        let store = session
            .read()
            .map_err(|_| "session lock poisoned".to_string())?;
        store
            .find_glitches(&channels, mode, max_results)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| format!("find_glitches worker failed: {e}"))?
}

#[tauri::command]
async fn channel_stats(
    state: State<'_, DesktopState>,
    session_id: String,
    channel: usize,
) -> Result<ChannelStats, String> {
    let session = state.get_session(&session_id)?;
    tokio::task::spawn_blocking(move || {
        let store = session
            .read()
            .map_err(|_| "session lock poisoned".to_string())?;
        store.channel_stats(channel).map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| format!("channel_stats worker failed: {e}"))?
}

#[tauri::command]
async fn run_native_decoder(
    state: State<'_, DesktopState>,
    session_id: String,
    decoder_id: String,
    channels: BTreeMap<String, usize>,
    options: BTreeMap<String, Value>,
) -> Result<NativeDecodeResponse, String> {
    let session = log_err("backend:run_native_decoder", state.get_session(&session_id))?;
    let decoders = Arc::clone(&state.decoders);
    let res = tokio::task::spawn_blocking(move || {
        let store = session
            .read()
            .map_err(|_| "session lock poisoned".to_string())?;
        let dec = decoders
            .get(&decoder_id)
            .ok_or_else(|| format!("unknown decoder '{decoder_id}'"))?;
        let t0 = Instant::now();
        let req = DecodeRequest {
            channels,
            options,
            start_sample: None,
            end_sample: None,
        };
        let frames = dec.decode(&store, &req).map_err(|e| e.to_string())?;
        Ok(NativeDecodeResponse {
            frames,
            elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
        })
    })
    .await
    .map_err(|e| format!("run_native_decoder worker failed: {e}"))
    .and_then(|r| r);
    log_err("backend:run_native_decoder", res)
}

#[tauri::command]
async fn run_script_decoder(
    state: State<'_, DesktopState>,
    request: ScriptDecodeRequest,
) -> Result<ScriptDecodeResponse, String> {
    let session = state.get_session(&request.session_id)?;
    let decoders = Arc::clone(&state.decoders);
    let scripts = Arc::clone(&state.scripts);
    tokio::task::spawn_blocking(move || {
        let store = session
            .read()
            .map_err(|_| "session lock poisoned".to_string())?;

        let t0 = Instant::now();
        let script = match ScriptDecoder::compile(&request.source) {
            Ok(s) => s,
            Err(err) => {
                return Ok(ScriptDecodeResponse {
                    ok: false,
                    frames: Vec::new(),
                    logs: Vec::new(),
                    upstream_frames: Vec::new(),
                    elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
                    diagnostic: Some(err.diagnostic()),
                });
            }
        };

        let mut upstream_frames = Vec::new();
        if script.meta.kind == ScriptDecoderKind::Hla {
            if let Some(ref input_id) = script.meta.input_decoder {
                if let Some(native) = decoders.get(input_id) {
                    let req = DecodeRequest {
                        channels: request.input_channels.clone(),
                        options: request.input_options.clone(),
                        start_sample: None,
                        end_sample: None,
                    };
                    upstream_frames = native.decode(&store, &req).map_err(|e| e.to_string())?;
                }
            }
        }

        match script.run(&store, &request.channels, &request.options, &upstream_frames) {
            Ok(out) => {
                if let Ok(mut guard) = scripts.lock() {
                    guard.insert(script.meta.id.clone(), script);
                }
                Ok(ScriptDecodeResponse {
                    ok: true,
                    frames: out.frames,
                    logs: out.logs,
                    upstream_frames,
                    elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
                    diagnostic: None,
                })
            }
            Err(err) => Ok(ScriptDecodeResponse {
                ok: false,
                frames: Vec::new(),
                logs: Vec::new(),
                upstream_frames,
                elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
                diagnostic: Some(err.diagnostic()),
            }),
        }
    })
    .await
    .map_err(|e| format!("run_script_decoder worker failed: {e}"))?
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsFileChangedEvent {
    pub analyzer_id: String,
    pub path: String,
    pub source: String,
}

fn hash_str(s: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    s.hash(&mut hasher);
    hasher.finish()
}

fn file_meta_stamp(path: &Path) -> Option<(Option<SystemTime>, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.modified().ok(), meta.len()))
}

fn spawn_file_watcher<F>(
    path: PathBuf,
    initial_source: String,
    poll_interval: Duration,
    mut on_change: F,
) -> JoinHandle<()>
where
    F: FnMut(String) + Send + 'static,
{
    tokio::spawn(async move {
        let mut last_hash = hash_str(&initial_source);
        let mut last_stamp = file_meta_stamp(&path);
        let mut ticks: u64 = 0;

        loop {
            tokio::time::sleep(poll_interval).await;
            ticks = ticks.wrapping_add(1);

            let current_stamp = file_meta_stamp(&path);
            let stamp_changed = current_stamp.is_some() && current_stamp != last_stamp;
            // Periodically verify content hash as well to catch same-size edits within 1s mtime granularity.
            if !stamp_changed && !ticks.is_multiple_of(4) {
                continue;
            }
            if let Ok(contents) = std::fs::read_to_string(&path) {
                let h = hash_str(&contents);
                if h != last_hash {
                    last_hash = h;
                    last_stamp = current_stamp;
                    on_change(contents);
                } else if stamp_changed {
                    last_stamp = current_stamp;
                }
            }
        }
    })
}

#[tauri::command]
fn read_text_file(path: String) -> Result<String, String> {
    std::fs::read_to_string(&path).map_err(|e| format!("failed to read '{path}': {e}"))
}

#[tauri::command]
fn write_text_file(path: String, contents: String) -> Result<(), String> {
    std::fs::write(&path, contents).map_err(|e| format!("failed to write '{path}': {e}"))
}

#[tauri::command]
async fn watch_js_file(
    app: AppHandle,
    state: State<'_, DesktopState>,
    analyzer_id: String,
    path: String,
) -> Result<String, String> {
    let source =
        std::fs::read_to_string(&path).map_err(|e| format!("failed to read '{path}': {e}"))?;

    let mut watchers = state
        .watchers
        .lock()
        .map_err(|_| "watchers lock poisoned".to_string())?;
    if let Some(prev) = watchers.remove(&analyzer_id) {
        prev.abort();
    }

    let aid = analyzer_id.clone();
    let watched_path = path.clone();
    let handle = spawn_file_watcher(
        PathBuf::from(&path),
        source.clone(),
        Duration::from_millis(250),
        move |next_source| {
            let _ = app.emit(
                "js-script-changed",
                JsFileChangedEvent {
                    analyzer_id: aid.clone(),
                    path: watched_path.clone(),
                    source: next_source,
                },
            );
        },
    );
    watchers.insert(analyzer_id, handle);
    Ok(source)
}

#[tauri::command]
fn unwatch_js_file(state: State<'_, DesktopState>, analyzer_id: String) -> Result<(), String> {
    let mut watchers = state
        .watchers
        .lock()
        .map_err(|_| "watchers lock poisoned".to_string())?;
    if let Some(prev) = watchers.remove(&analyzer_id) {
        prev.abort();
    }
    Ok(())
}

#[tauri::command]
fn get_recent_mcp_activity(limit: Option<usize>) -> Vec<bus_badger_mcp::McpActivityEvent> {
    let Some(path) = bus_badger_mcp::activity::default_activity_log_path() else {
        return Vec::new();
    };
    let (events, _) = bus_badger_mcp::activity::read_recent_activity(&path, limit.unwrap_or(20));
    events
}

#[tauri::command]
fn get_mcp_allow_live_capture() -> bool {
    bus_badger_mcp::is_live_hardware_capture_allowed()
}

#[tauri::command]
fn set_mcp_allow_live_capture(allow: bool) -> Result<bool, String> {
    bus_badger_mcp::write_live_hardware_capture_policy(allow)
        .map_err(|e| format!("failed to persist MCP policy: {e}"))?;
    Ok(allow)
}

/// Append a genuine `get_capture_info` activity event to the shared NDJSON log so
/// the "Test Tool Call" button exercises the live tailer end-to-end in Tauri.
#[tauri::command]
fn record_test_mcp_activity() -> Result<bool, String> {
    let Some(path) = bus_badger_mcp::activity::default_activity_log_path() else {
        return Ok(false);
    };
    let event = bus_badger_mcp::activity::build_activity_event(
        "get_capture_info",
        &serde_json::json!({}),
        &Ok(serde_json::json!({
            "sample_rate": 1_000_000u64,
            "sample_count": 40_000u64,
            "source": "desktop-test-tool-call",
        })),
        0.42,
    );
    bus_badger_mcp::activity::append_activity_event(&path, &event)
        .map_err(|e| format!("failed to record test MCP activity: {e}"))?;
    Ok(true)
}

async fn run_mcp_activity_tailer<F>(
    path: PathBuf,
    initial_offset: u64,
    poll_interval: Duration,
    mut on_event: F,
) where
    F: FnMut(bus_badger_mcp::McpActivityEvent) + Send + 'static,
{
    let mut offset = initial_offset;
    loop {
        tokio::time::sleep(poll_interval).await;
        let (events, next_offset) =
            bus_badger_mcp::activity::read_activity_since(&path, offset);
        offset = next_offset;
        for ev in events {
            on_event(ev);
        }
    }
}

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
fn get_telemetry_status(state: State<'_, DesktopState>) -> telemetry::TelemetryStatus {
    state.telemetry.status()
}

#[tauri::command]
fn set_telemetry_decision(
    state: State<'_, DesktopState>,
    decision: telemetry::TelemetryDecision,
) -> Result<telemetry::TelemetryStatus, String> {
    let res = state.telemetry.set_decision(decision);
    log_err("backend:set_telemetry_decision", res)
}

#[tauri::command]
fn preview_telemetry_sample(state: State<'_, DesktopState>) -> String {
    state.telemetry.preview_sample_event()
}

#[tauri::command]
fn list_pending_crash_reports() -> Vec<CrashReport> {
    match default_crashes_dir() {
        Some(dir) => bus_badger_core::diagnostics::list_pending_crash_reports(&dir),
        None => Vec::new(),
    }
}

#[tauri::command]
fn dismiss_crash_report(id: String) -> Result<bool, String> {
    let dir = default_crashes_dir()
        .ok_or_else(|| "diagnostics directory unavailable".to_string())?;
    let res = bus_badger_core::diagnostics::dismiss_crash_report(&dir, &id)
        .map_err(|e| e.to_string());
    log_err("backend:dismiss_crash_report", res)
}

#[tauri::command]
fn report_frontend_crash(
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
fn send_crash_report_telemetry(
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
async fn get_sanitized_doctor_summary(
    state: State<'_, DesktopState>,
) -> Result<Value, String> {
    Ok(build_sanitized_doctor_summary(&state).await)
}

#[tauri::command]
async fn export_diagnostics_bundle(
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
fn open_github_issue_url(url: String) -> Result<(), String> {
    let res = telemetry::open_validated_github_url(&url);
    log_err("backend:open_github_issue_url", res)
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    bus_badger_core::diagnostics::install_panic_hook(
        "bus-badger-desktop",
        env!("CARGO_PKG_VERSION"),
        default_desktop_log_path(),
    );
    append_desktop_log("INFO", "backend:startup", "Bus Badger Desktop started");
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .manage(DesktopState::new())
        .setup(|app| {
            {
                let state = app.state::<DesktopState>();
                if state.telemetry.is_effectively_enabled() {
                    if let Some(crashes_dir) = default_crashes_dir() {
                        let telemetry = state.telemetry.clone();
                        tauri::async_runtime::spawn(async move {
                            let reports =
                                bus_badger_core::diagnostics::list_pending_crash_reports(
                                    &crashes_dir,
                                );
                            for report in reports
                                .into_iter()
                                .filter(|report| report.kind == "panic")
                            {
                                if telemetry.upload_crash_report(&report) {
                                    let _ = mark_crash_report_telemetry_sent(
                                        &crashes_dir,
                                        &report.id,
                                    );
                                }
                            }
                        });
                    }
                }
            }
            if let Some(log_path) = bus_badger_mcp::activity::default_activity_log_path() {
                let initial_offset = std::fs::metadata(&log_path).map(|m| m.len()).unwrap_or(0);
                let handle = app.handle().clone();
                tauri::async_runtime::spawn(run_mcp_activity_tailer(
                    log_path,
                    initial_offset,
                    Duration::from_millis(300),
                    move |ev| {
                        let _ = handle.emit("mcp-activity", ev);
                    },
                ));
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            list_devices,
            list_native_decoders,
            get_host_memory_info,
            run_capture,
            stop_capture,
            load_sr_file,
            load_sr_bytes,
            rename_channel,
            save_sr_file,
            export_capture_file,
            query_waveform_bins,
            query_waveform_bins_batch,
            query_edges,
            find_nearest_edge,
            inspect_pulse_at,
            query_channel_activity,
            find_glitches,
            channel_stats,
            run_native_decoder,
            run_script_decoder,
            read_text_file,
            write_text_file,
            watch_js_file,
            unwatch_js_file,
            get_recent_mcp_activity,
            get_mcp_allow_live_capture,
            set_mcp_allow_live_capture,
            record_test_mcp_activity,
            log_frontend_event,
            get_desktop_log_path,
            get_fx2_firmware_status,
            install_fx2_firmware,
            import_fx2_firmware_file,
            get_telemetry_status,
            set_telemetry_decision,
            preview_telemetry_sample,
            list_pending_crash_reports,
            dismiss_crash_report,
            report_frontend_crash,
            send_crash_report_telemetry,
            get_sanitized_doctor_summary,
            export_diagnostics_bundle,
            open_github_issue_url,
        ])
        .run(tauri::generate_context!())
        .expect("error while running Bus Badger desktop application");
}

#[cfg(test)]
mod tests {
    use super::*;
    use bus_badger_core::load_sr_with_session;

    #[tokio::test]
    async fn desktop_state_initializes_with_default_drivers_and_decoders() {
        let state = DesktopState::new();
        let driver_ids: Vec<String> = state
            .drivers
            .list_drivers()
            .into_iter()
            .map(|d| d.id)
            .collect();
        assert!(driver_ids.iter().any(|id| id == "demo"));
        assert!(driver_ids.iter().any(|id| id == "dslogic"));
        assert!(driver_ids.iter().any(|id| id == "fx2lafw"));

        let devices = state.drivers.scan_all().await;
        assert!(!devices.is_empty());
        let decoders = state.decoders.list();
        assert!(decoders.iter().any(|d| d.id == "uart"));
        assert!(decoders.iter().any(|d| d.id == "spi"));
        assert!(decoders.iter().any(|d| d.id == "i2c"));
        assert!(decoders.iter().any(|d| d.id == "can"));
        assert!(decoders.iter().any(|d| d.id == "onewire"));
    }

    #[tokio::test]
    async fn mcp_activity_tailer_streams_new_events_live() {
        let path = std::env::temp_dir().join(format!(
            "bus_badger_tauri_mcp_tail_{}.ndjson",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let handle = tokio::spawn(run_mcp_activity_tailer(
            path.clone(),
            0,
            Duration::from_millis(25),
            move |ev| {
                let _ = tx.send(ev);
            },
        ));

        let ev = bus_badger_mcp::activity::build_activity_event(
            "find_glitches",
            &serde_json::json!({}),
            &Ok(serde_json::json!({ "glitches": [{ "start_sample": 12345 }] })),
            0.42,
        );
        bus_badger_mcp::activity::append_activity_event(&path, &ev).unwrap();

        let received = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("tailer should stream appended MCP activity")
            .unwrap();
        assert_eq!(received.tool, "find_glitches");
        assert_eq!(received.jump_sample, Some(12345));

        handle.abort();
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn desktop_backend_capture_summarize_glitches_and_sr_session_roundtrip() {
        let state = DesktopState::new();
        let mut dev = state.drivers.open_device("demo").await.unwrap();
        let mut store = dev.capture(&CaptureConfig::default()).await.unwrap();
        store.build_pyramids();
        let info = summarize_capture("tab-1".into(), &store, None);
        assert_eq!(info.channels.len(), 8);
        assert_eq!(info.sample_rate, 1_000_000);

        let bins = store.query_bins(0, 0, store.sample_count(), 64).unwrap();
        assert_eq!(pack_bins(&bins).len(), 64 * 4);

        // Verify pulse inspection and viewport activity bounds on the demo capture
        let activity = store
            .channel_viewport_activity(&[0, 1], 0, (store.sample_count() / 4).max(1))
            .unwrap();
        assert_eq!(activity.len(), 2);
        if let Some(first_edge) = activity[0].first_visible_edge {
            let pulse = store.inspect_pulse_at(0, first_edge).unwrap().unwrap();
            assert_eq!(pulse.start_sample, first_edge);
            assert!(pulse.width_samples > 0);
        }

        let glitches = store
            .find_glitches(&[7], GlitchMode::SingleSample, 20)
            .unwrap();
        assert!(!glitches.is_empty());

        let tmp = std::env::temp_dir().join(format!(
            "bus_badger_tauri_roundtrip_{}.sr",
            std::process::id()
        ));
        let session_meta = r#"{"markers":[{"label":"M1","sample":1234}]}"#;
        save_sr_with_session(&store, &tmp, Some(session_meta)).unwrap();
        let (reloaded, loaded_meta) = load_sr_with_session(&tmp).unwrap();
        assert_eq!(reloaded.sample_count(), store.sample_count());
        assert_eq!(loaded_meta.as_deref(), Some(session_meta));
        let _ = std::fs::remove_file(&tmp);
    }

    #[tokio::test]
    async fn js_file_watcher_detects_in_place_and_atomic_rename_edits() {
        let dir = std::env::temp_dir().join(format!(
            "bus_badger_js_watch_test_{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let file = dir.join("decoder.js");
        let initial = "// v1\nexport const decoder = { id: 't', name: 'T', kind: 'hla', input: 'i2c', decode() {} };\n";
        write_text_file(file.to_string_lossy().into_owned(), initial.to_string()).unwrap();
        assert_eq!(
            read_text_file(file.to_string_lossy().into_owned()).unwrap(),
            initial
        );

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let handle = spawn_file_watcher(
            file.clone(),
            initial.to_string(),
            Duration::from_millis(25),
            move |next| {
                let _ = tx.send(next);
            },
        );

        // 1. In-place edit (same length as initial to test hash detection)
        let v2 = "// v2\nexport const decoder = { id: 't', name: 'T', kind: 'hla', input: 'i2c', decode() {} };\n";
        std::fs::write(&file, v2).unwrap();
        let got_v2 = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("watcher should detect v2 edit")
            .unwrap();
        assert_eq!(got_v2, v2);

        // 2. Atomic write-and-rename edit (common in VS Code / Vim / Claude Code)
        let v3 = "// v3 atomic\nexport const decoder = { id: 't', name: 'T', kind: 'hla', input: 'spi', decode() {} };\n";
        let staging = dir.join("decoder.js.tmp");
        std::fs::write(&staging, v3).unwrap();
        std::fs::rename(&staging, &file).unwrap();
        let got_v3 = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("watcher should detect atomic rename edit")
            .unwrap();
        assert_eq!(got_v3, v3);

        handle.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pack_bins_batch_encodes_multiple_channels_compactly() {
        let mut store = CaptureStore::new(
            1_000_000,
            vec![
                bus_badger_core::ChannelInfo::new(0, "CH0"),
                bus_badger_core::ChannelInfo::new(1, "CH1"),
            ],
        )
        .unwrap();
        for (i, &word) in [0x01u8, 0x02, 0x03, 0x00].iter().enumerate() {
            store.set_sample(0, i as u64, (word & 1) != 0).unwrap();
            store.set_sample(1, i as u64, (word & 2) != 0).unwrap();
        }
        store.build_pyramids();

        let bytes = pack_bins_batch(&store, &[0, 1], 0, 4, 64).unwrap();
        // Header: 4 bytes channel count + 2 * (8 bytes ch/len + 4 * 4 bytes bins) = 52 bytes
        assert_eq!(bytes.len(), 4 + 2 * (8 + 4 * 4));
        assert_eq!(u32::from_le_bytes(bytes[0..4].try_into().unwrap()), 2);
        assert_eq!(u32::from_le_bytes(bytes[4..8].try_into().unwrap()), 0);
        assert_eq!(u32::from_le_bytes(bytes[8..12].try_into().unwrap()), 4);
        assert_eq!(u32::from_le_bytes(bytes[28..32].try_into().unwrap()), 1);
        assert_eq!(u32::from_le_bytes(bytes[32..36].try_into().unwrap()), 4);
    }

    fn nearest_edge_store() -> CaptureStore {
        let mut store = CaptureStore::new(
            1_000_000,
            vec![
                bus_badger_core::ChannelInfo::new(0, "CH0"),
                bus_badger_core::ChannelInfo::new(1, "CH1"),
            ],
        )
        .unwrap();
        // CH0 edges: 50 (level 1), 100 (level 0)
        store.fill_range(0, 0, 200, false).unwrap();
        store.fill_range(0, 50, 100, true).unwrap();
        // CH1 edges: 80 (level 1), 130 (level 0)
        store.fill_range(1, 0, 200, false).unwrap();
        store.fill_range(1, 80, 130, true).unwrap();
        store.build_pyramids();
        store
    }

    #[test]
    fn find_nearest_edge_single_channel_picks_nearest_prev_or_next() {
        let store = nearest_edge_store();
        // Closer to the previous edge (50) than the next edge (100).
        assert_eq!(
            find_nearest_edge_in_store(&store, &[0], 70, 100),
            Some(NearestEdgeResult {
                channel: 0,
                sample: 50,
                level: 1,
            })
        );
        // Closer to the next edge (100) than the previous edge (50).
        assert_eq!(
            find_nearest_edge_in_store(&store, &[0], 85, 100),
            Some(NearestEdgeResult {
                channel: 0,
                sample: 100,
                level: 0,
            })
        );
        // Equidistant: the tiebreaker prefers the higher sample.
        assert_eq!(
            find_nearest_edge_in_store(&store, &[0], 75, 100),
            Some(NearestEdgeResult {
                channel: 0,
                sample: 100,
                level: 0,
            })
        );
    }

    #[test]
    fn find_nearest_edge_multi_channel_picks_closest_across_channels() {
        let store = nearest_edge_store();
        // CH0's nearest is 50 (dist 20); CH1's next edge 80 is dist 10.
        assert_eq!(
            find_nearest_edge_in_store(&store, &[0, 1], 70, 100),
            Some(NearestEdgeResult {
                channel: 1,
                sample: 80,
                level: 1,
            })
        );
    }

    #[test]
    fn find_nearest_edge_exact_hit_on_edge_sample() {
        let store = nearest_edge_store();
        assert_eq!(
            find_nearest_edge_in_store(&store, &[0, 1], 80, 0),
            Some(NearestEdgeResult {
                channel: 1,
                sample: 80,
                level: 1,
            })
        );
    }

    #[test]
    fn find_nearest_edge_out_of_tolerance_returns_none() {
        let store = nearest_edge_store();
        // Both CH0 edges (50, 100) lie outside [60, 80].
        assert_eq!(find_nearest_edge_in_store(&store, &[0], 70, 10), None);
        // No edge within tolerance of the tail, and no next edge exists.
        assert_eq!(find_nearest_edge_in_store(&store, &[0, 1], 180, 10), None);
    }

    #[test]
    fn find_nearest_edge_skips_out_of_range_channel() {
        let store = nearest_edge_store();
        assert_eq!(find_nearest_edge_in_store(&store, &[99], 70, 100), None);
        // Out-of-range channels are skipped; valid ones still resolve.
        assert_eq!(
            find_nearest_edge_in_store(&store, &[99, 0], 70, 100),
            Some(NearestEdgeResult {
                channel: 0,
                sample: 50,
                level: 1,
            })
        );
    }
}
