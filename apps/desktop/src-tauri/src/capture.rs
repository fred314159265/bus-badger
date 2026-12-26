//! Listing devices and running captures.

use crate::log::append_desktop_log;
use crate::state::{ActiveCapture, DesktopState};
use bus_badger_core::{
    default_spool_dir, disk_available_bytes, host_memory_info, recommended_capture_budget_bytes,
    recommended_disk_spool_budget_bytes, CaptureStore, TriggerSpec,
};
use bus_badger_driver_api::{CaptureConfig, CaptureMode, CaptureProgress, DeviceInfo};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use tauri::{AppHandle, Emitter, State};

#[derive(Debug, Clone, Serialize)]
pub struct HostMemorySnapshot {
    pub total_bytes: u64,
    pub available_bytes: u64,
    pub recommended_budget_bytes: u64,
    pub available_disk_bytes: u64,
    pub recommended_disk_budget_bytes: u64,
}

#[tauri::command]
pub(crate) fn get_host_memory_info() -> HostMemorySnapshot {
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
    /// Non-fatal problems the user should see: what a loaded file was missing (assumed
    /// sample rate, skipped analog channels, ...) or what the driver reported about a
    /// capture (capped pre-trigger, the USB error that cut a capture short, ...).
    #[serde(default)]
    pub warnings: Vec<String>,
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
    /// How long to wait for the trigger; `0` waits until the user stops the capture.
    /// `None` leaves the driver's own default in place.
    #[serde(default)]
    pub trigger_timeout_ms: Option<u64>,
    /// Names this one acquisition in progress events and for `stop_capture`.
    #[serde(default)]
    pub capture_id: Option<String>,
}

pub(crate) fn summarize_capture(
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
        warnings: store
            .load_warnings()
            .iter()
            .map(ToString::to_string)
            .collect(),
    }
}

#[tauri::command]
pub(crate) async fn list_devices(state: State<'_, DesktopState>) -> Result<Vec<DeviceInfo>, String> {
    Ok(state.drivers.scan_all().await)
}

#[derive(Debug, Clone, Serialize)]
pub struct CaptureProgressEvent {
    pub session_id: String,
    /// `capture_id` of the request this belongs to.
    pub capture_id: Option<String>,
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
pub(crate) fn stop_capture(
    state: State<'_, DesktopState>,
    session_id: String,
    capture_id: Option<String>,
) -> bool {
    stop_capture_core(&state, &session_id, capture_id.as_deref())
}

/// Stop the capture of `session_id`, or every capture if that is empty. With a `capture_id`,
/// only that acquisition: commands may arrive in another order than they were sent.
pub(crate) fn stop_capture_core(state: &DesktopState, session_id: &str, capture_id: Option<&str>) -> bool {
    let Ok(map) = state.active_captures.lock() else {
        return false;
    };
    if session_id.is_empty() {
        let mut any = false;
        for active in map.values() {
            active.cancel.store(true, Ordering::Relaxed);
            any = true;
        }
        return any;
    }
    match map.get(session_id) {
        Some(active) if capture_id.is_none() || active.capture_id.as_deref() == capture_id => {
            active.cancel.store(true, Ordering::Relaxed);
            true
        }
        _ => false,
    }
}

/// What a capture that was stopped before it kept any data reports. The frontend matches on
/// this text to tell a user's Stop from a failure.
pub(crate) const CAPTURE_CANCELLED: &str = "Capture cancelled by user";

/// Registration of a requested capture in `active_captures`, removed again when the capture
/// ends in any way. Held from the moment the request arrives, so Stop and closing the tab
/// also reach a capture that is still waiting for, or opening, its device.
struct CaptureToken<'a> {
    state: &'a DesktopState,
    session_id: String,
    cancel: Arc<AtomicBool>,
}

impl<'a> CaptureToken<'a> {
    fn register(state: &'a DesktopState, session_id: &str, capture_id: Option<String>) -> Self {
        let cancel = Arc::new(AtomicBool::new(false));
        if let Ok(mut map) = state.active_captures.lock() {
            let active = ActiveCapture {
                capture_id,
                cancel: Arc::clone(&cancel),
            };
            map.insert(session_id.to_string(), active);
        }
        Self {
            state,
            session_id: session_id.to_string(),
            cancel,
        }
    }

    fn check(&self) -> Result<(), String> {
        if self.cancel.load(Ordering::Relaxed) {
            append_desktop_log("INFO", "backend:run_capture", CAPTURE_CANCELLED);
            return Err(CAPTURE_CANCELLED.to_string());
        }
        Ok(())
    }
}

impl Drop for CaptureToken<'_> {
    fn drop(&mut self) {
        if let Ok(mut map) = self.state.active_captures.lock() {
            // A newer capture of the same tab may have taken the entry over.
            if map
                .get(&self.session_id)
                .is_some_and(|active| Arc::ptr_eq(&active.cancel, &self.cancel))
            {
                map.remove(&self.session_id);
            }
        }
    }
}

pub(crate) type CaptureProgressSink = Arc<dyn Fn(CaptureProgressEvent) + Send + Sync>;

/// Close a tab's backend session: cancels any in-flight capture, stops the tab's JS file
/// watchers and frees its capture stores and cached decoder output.
#[tauri::command]
pub(crate) fn close_session(state: State<'_, DesktopState>, session_id: String) -> bool {
    let existed = state.close_session(&session_id);
    append_desktop_log(
        "INFO",
        "backend:close_session",
        &format!("session={session_id} existed={existed}"),
    );
    existed
}

#[tauri::command]
pub(crate) async fn run_capture(
    app: AppHandle,
    state: State<'_, DesktopState>,
    request: RunCaptureRequest,
) -> Result<CaptureSessionInfo, String> {
    let sink: CaptureProgressSink = Arc::new(move |event: CaptureProgressEvent| {
        let _ = app.emit("capture-progress", event);
    });
    run_capture_core(&state, request, sink).await
}

/// Acquire a capture for `request.session_id`.
///
/// The acquisition fills a fresh store that is published only as the session's *live*
/// view. The capture the tab already holds stays committed until the new one finishes,
/// so a failed or cancelled acquisition leaves the previous capture (and everything the
/// frontend derived from it) fully intact.
pub(crate) async fn run_capture_core(
    state: &DesktopState,
    request: RunCaptureRequest,
    emit_progress: CaptureProgressSink,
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
    if !is_demo {
        if let Ok(map) = state.active_captures.lock() {
            for active in map.values() {
                active.cancel.store(true, Ordering::Relaxed);
            }
        }
    }
    let token = CaptureToken::register(state, &request.session_id, request.capture_id.clone());
    let _hw_guard = if !is_demo {
        Some(state.hardware_lock.lock().await)
    } else {
        None
    };
    token.check()?;

    let opened = state.drivers.open_device(&request.device).await;
    // Opening can take seconds (firmware upload); a Stop from that time counts, whether or
    // not the device opened.
    token.check()?;
    let mut dev = opened.map_err(|e| match e {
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
    if let (true, Some(ms)) = (cfg.trigger.is_some(), request.trigger_timeout_ms) {
        cfg.options.insert("trigger_timeout_ms".into(), ms.into());
    }
    if cfg.sample_rate == 0 {
        cfg.sample_rate = 1_000_000;
    }

    let session_id = request.session_id.clone();

    // Publish a shared live CaptureStore so the desktop viewport can display incoming
    // waveforms in real time during USB streaming. It is only the session's *live* view:
    // the previously committed capture is untouched until this acquisition succeeds.
    let initial_ch_count = if cfg.enabled_channels.is_empty() {
        dev.info().capabilities.max_channels.max(1)
    } else {
        cfg.enabled_channels.len()
    };
    let live_store = Arc::new(RwLock::new(
        CaptureStore::with_default_channels(cfg.sample_rate, initial_ch_count)
            .map_err(|e| e.to_string())?,
    ));
    let live_has_data = state.begin_live_capture(&session_id, Arc::clone(&live_store))?;
    // Closing the tab cancels first and removes the session second, so a close that raced
    // with publishing the live store is always seen here and leaves no session behind.
    if let Err(msg) = token.check() {
        let _ = state.finish_live_capture(&session_id, &live_store, None);
        return Err(msg);
    }

    let sink_for_cb = Arc::clone(&emit_progress);
    let sid_for_cb = session_id.clone();
    let capture_id_for_cb = request.capture_id.clone();
    let progress_cb = Arc::new(move |p: CaptureProgress| {
        if p.samples_captured > 0 {
            // From here on the waveform follows the new acquisition.
            live_has_data.store(true, Ordering::Relaxed);
        }
        sink_for_cb(CaptureProgressEvent {
            session_id: sid_for_cb.clone(),
            capture_id: capture_id_for_cb.clone(),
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
        });
    });

    let capture_res = dev
        .capture_streaming(
            &cfg,
            Some(Arc::clone(&live_store)),
            Arc::clone(&token.cancel),
            Some(progress_cb),
        )
        .await;

    drop(token);

    let store = match capture_res {
        Ok(store) => store,
        Err(e) => {
            // Drop the partial acquisition; the previous capture is still committed.
            let _ = state.finish_live_capture(&session_id, &live_store, None);
            let msg = e.to_string();
            if msg.contains(CAPTURE_CANCELLED) {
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
            return Err(msg);
        }
    };
    // What the driver had to say about this capture (capped pre-trigger, the USB error that
    // cut it short, ...). Must be drained before the device handle is released.
    let driver_warnings = dev.take_capture_warnings();
    for warning in &driver_warnings {
        append_desktop_log("WARN", "backend:run_capture", warning);
    }
    drop(dev);
    drop(_hw_guard);
    let sid_for_summary = session_id.clone();
    let finalized = tokio::task::spawn_blocking(move || {
        let mut store = store;
        store.build_pyramids();
        let mut info = summarize_capture(sid_for_summary, &store, None);
        info.warnings.extend(driver_warnings);
        (store, info)
    })
    .await;
    let (store, info) = match finalized {
        Ok(pair) => pair,
        Err(e) => {
            let _ = state.finish_live_capture(&session_id, &live_store, None);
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
            return Err(msg);
        }
    };
    let committed = state
        .finish_live_capture(&session_id, &live_store, Some(store))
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
    if !committed {
        // The tab was closed (or a newer acquisition took over) while this one ran.
        let msg = format!("capture for session '{session_id}' was discarded: session closed");
        append_desktop_log("INFO", "backend:run_capture", &msg);
        return Err(msg);
    }
    emit_progress(CaptureProgressEvent {
        session_id,
        capture_id: request.capture_id,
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
    });
    Ok(info)
}
