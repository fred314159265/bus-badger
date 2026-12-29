use bus_badger_core::{
    export_csv, export_vcd, load_sr_with_session, save_sr_with_session, CaptureStore, ChannelStats,
    DecodedFrame, Edge, FrameSeverity, GlitchChannelCount, GlitchMode, GlitchPulse, GlitchScan,
    PulseMeasurement, SummaryBin,
};
use bus_badger_decoders::{
    DecodeControl, DecodeProgress, DecodeRequest, DecoderMeta, DecoderRegistry, ProtocolDecoder,
    StopReason,
};
use bus_badger_driver_api::{
    stop_reason, AccessStatus, CaptureConfig, DeviceDiagnostic, DeviceInfo, DriverDiagnostics,
    DriverRegistry, DriverSummary, ScanFailure,
};
use bus_badger_script_runtime::{
    ScriptDecoder, ScriptDecoderKind, ScriptDecoderMeta, ScriptDiagnostic,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use thiserror::Error;

pub const DEFAULT_CAPTURE_SLOT: &str = "default";

/// Default cap on how many captures one session keeps in memory at once.
pub const DEFAULT_MAX_CAPTURE_SLOTS: usize = 16;

/// How many distinct decode results the session keeps for paging.
const DECODE_CACHE_MAX_ENTRIES: usize = 8;
/// Total decoded frames kept across cached results. The most recent result is always kept
/// (it was just materialised anyway); older ones are dropped until the total fits.
const DECODE_CACHE_MAX_FRAMES: usize = 2_000_000;
/// Most frames with a wire trace a cached result may hold. A traced CAN FD frame takes on
/// the order of 100 KB, hundreds of times what a plain one does, so a larger result is
/// decoded again for each page instead of being kept.
const DECODE_CACHE_MAX_TRACED_FRAMES: usize = 32;
/// Large per-frame wire traces excluded from text search and bounded in the cache.
pub(crate) const TRACE_FIELDS: [&str; 3] = ["can_trace", "uart_trace", "clock_trace"];

#[derive(Debug, Error)]
pub enum SessionError {
    #[error("no active capture loaded; run `capture` or `load_capture` first")]
    NoActiveCapture,

    #[error("capture slot '{0}' not found")]
    SlotNotFound(String),

    #[error("decoder '{0}' not found in native Rust or loaded script decoders")]
    DecoderNotFound(String),

    #[error("core error: {0}")]
    Core(#[from] bus_badger_core::CoreError),

    #[error("driver error: {0}")]
    Driver(#[from] bus_badger_driver_api::DriverError),

    #[error("decoder error: {0}")]
    Decoder(#[from] bus_badger_decoders::DecoderError),

    #[error("script error: {0}")]
    Script(#[from] bus_badger_script_runtime::ScriptError),

    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    #[error("invalid request: {0}")]
    InvalidRequest(String),

    /// A save or export was asked not to replace an existing file, and one is in the way.
    #[error("refusing to overwrite existing file '{}'", .0.display())]
    FileExists(std::path::PathBuf),
}

impl SessionError {
    /// Format a rich error string, including structured diagnostics and captured `ctx.log()`
    /// lines when a Tier-2 JS script fails at compile or run time.
    pub fn to_mcp_error_string(&self) -> String {
        match self {
            SessionError::Script(err) => {
                let diag: ScriptDiagnostic = err.diagnostic();
                let logs = err.logs();
                let mut payload = json!({
                    "error": err.to_string(),
                    "diagnostic": diag,
                });
                if !logs.is_empty() {
                    payload["logs"] = json!(logs);
                }
                serde_json::to_string_pretty(&payload).unwrap_or_else(|_| self.to_string())
            }
            SessionError::FileExists(_) => format!(
                "{self}: choose a different path, or pass `overwrite: true` to replace it"
            ),
            other => other.to_string(),
        }
    }
}

pub type Result<T> = std::result::Result<T, SessionError>;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SessionMarker {
    pub id: String,
    pub label: String,
    pub sample: u64,
    pub time_us: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChannelActivitySummary {
    pub channel: usize,
    pub first_edge_sample: Option<u64>,
    pub last_edge_sample: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CaptureSummary {
    #[serde(default = "default_slot_name")]
    pub slot: String,
    pub sample_rate: u64,
    pub sample_count: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger_sample: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<String>,
    pub duration_seconds: f64,
    #[serde(default)]
    pub duration_us: f64,
    pub num_channels: usize,
    #[serde(default)]
    pub memory_bytes: u64,
    #[serde(default)]
    pub disk_bytes: u64,
    #[serde(default)]
    pub compression_ratio: f32,
    pub channels: Vec<ChannelStats>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub channel_activity: Vec<ChannelActivitySummary>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub markers: Vec<SessionMarker>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

fn default_slot_name() -> String {
    DEFAULT_CAPTURE_SLOT.to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CaptureSlotInfo {
    pub slot: String,
    pub active: bool,
    pub source: String,
    pub sample_rate: u64,
    pub sample_count: u64,
    pub num_channels: usize,
    pub duration_us: f64,
    pub marker_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TimedEdge {
    pub sample: u64,
    pub time_us: f64,
    pub level: u8,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EdgePageResult {
    pub channel: usize,
    pub channel_name: String,
    pub sample_rate: u64,
    pub start_sample: u64,
    pub end_sample: u64,
    pub initial_level: u8,
    pub total_in_range: usize,
    pub offset: usize,
    pub count: usize,
    pub truncated: bool,
    pub edges: Vec<TimedEdge>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TimedGlitchPulse {
    pub channel: usize,
    pub channel_name: String,
    pub start_sample: u64,
    pub end_sample: u64,
    pub start_us: f64,
    pub width_samples: u64,
    pub width_us: f64,
    pub level: u8,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GlitchPageResult {
    pub start_sample: u64,
    pub end_sample: u64,
    /// Sum of `per_channel_counts`; a lower bound if `lower_bound_channels` is not empty.
    pub total_matches: usize,
    /// How many matches can be reached by paging (`offset` below this). Smaller than
    /// `total_matches` when `truncated_channels` is not empty.
    pub pageable_matches: usize,
    pub offset: usize,
    pub count: usize,
    /// Whether there are matches after this page, or ones no page can reach.
    pub truncated: bool,
    /// Matches per channel (channels without any are left out).
    pub per_channel_counts: BTreeMap<usize, usize>,
    /// Channels with more matches than paging can reach: only their earliest are listed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub truncated_channels: Vec<usize>,
    /// Channels whose count stopped early, so they have more matches than counted.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lower_bound_channels: Vec<usize>,
    pub glitches: Vec<TimedGlitchPulse>,
}

#[derive(Debug, Clone, Default)]
pub struct DecodeQuery {
    pub decoder_id: String,
    pub channels: BTreeMap<String, usize>,
    pub options: BTreeMap<String, Value>,
    pub input_decoder: Option<String>,
    pub input_channels: Option<BTreeMap<String, usize>>,
    pub input_options: Option<BTreeMap<String, Value>>,
    pub start_sample: Option<u64>,
    pub end_sample: Option<u64>,
    pub frame_type: Option<String>,
    pub severities: Option<Vec<FrameSeverity>>,
    pub query: Option<String>,
    pub offset: usize,
    pub limit: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DecodeRunResult {
    pub decoder_id: String,
    #[serde(default)]
    pub sample_rate: u64,
    pub total_frames: usize,
    pub returned_frames: usize,
    #[serde(default)]
    pub offset: usize,
    #[serde(default)]
    pub has_more: bool,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub frame_type_counts: BTreeMap<String, usize>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub severity_counts: BTreeMap<String, usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uart_text: Option<String>,
    /// Window-level estimate, available even on filtered or empty pages.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uart_auto_baud: Option<Value>,
    /// Window-level bus observations before filtering or pagination.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bus_summary: Option<Value>,
    /// `true` when the decoder stopped before the end of the requested range, so the frames
    /// and counts cover only part of it. `truncation` says why and how far it got.
    #[serde(default)]
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub truncation: Option<DecodeTruncation>,
    pub frames: Vec<DecodedFrame>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub logs: Vec<String>,
}

/// [`DecodeTruncation::reason`] when the decoder reached the frame cap.
pub const TRUNCATION_FRAME_LIMIT: &str = "frame_limit";
/// [`DecodeTruncation::reason`] when the run was cancelled.
pub const TRUNCATION_CANCELLED: &str = "cancelled";

/// Why a decode result does not cover the whole requested range, and how far it got.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecodeTruncation {
    /// [`TRUNCATION_FRAME_LIMIT`] or [`TRUNCATION_CANCELLED`].
    pub reason: String,
    /// The frame cap in force, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_frames: Option<usize>,
    /// Frames the decoder had produced when it stopped (before filtering and paging).
    pub decoded_frames: usize,
    /// The decoder got as far as this sample...
    pub decoded_until_sample: u64,
    /// ...of a range that ends at this one.
    pub range_end_sample: u64,
    /// The same in words, with what to do about it.
    pub message: String,
}

impl DecodeTruncation {
    pub fn is_cancelled(&self) -> bool {
        self.reason == TRUNCATION_CANCELLED
    }
}

/// How one decode run may be stopped early, and observed while it runs.
#[derive(Default)]
pub struct DecodeRunControl {
    /// Checked by native decoders as they go; setting it stops the run. The result then
    /// holds the frames decoded so far, is marked [`TRUNCATION_CANCELLED`], and is not
    /// cached.
    pub cancel: Option<Arc<AtomicBool>>,
    /// Stop a native decoder after this many frames (counted before filtering and paging).
    /// The result is then marked [`TRUNCATION_FRAME_LIMIT`].
    pub max_frames: Option<usize>,
    /// Called on the decoding thread as a native decoder advances through its range.
    pub progress: Option<Box<dyn FnMut(DecodeProgress) + Send>>,
}

impl std::fmt::Debug for DecodeRunControl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DecodeRunControl")
            .field("cancel", &self.cancel)
            .field("max_frames", &self.max_frames)
            .field("progress", &self.progress.as_ref().map(|_| "<callback>"))
            .finish()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NativeDecoderInfo {
    #[serde(flatten)]
    pub meta: DecoderMeta,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub emitted_frame_types: Vec<String>,
}

impl std::ops::Deref for NativeDecoderInfo {
    type Target = DecoderMeta;

    fn deref(&self) -> &Self::Target {
        &self.meta
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AllDecodersInfo {
    pub native_rust: Vec<NativeDecoderInfo>,
    pub script_js: Vec<ScriptDecoderMeta>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BusChange {
    pub channel: usize,
    pub name: String,
    pub level: u8,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BusTransitionEvent {
    pub sample: u64,
    pub time_us: f64,
    pub bus_value: u64,
    pub bus_hex: String,
    pub changes: Vec<BusChange>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BusInspectionResult {
    pub sample_rate: u64,
    pub start_sample: u64,
    pub end_sample: u64,
    pub channels: Vec<BusChannelRef>,
    pub initial_bus_value: u64,
    pub initial_bus_hex: String,
    pub initial_levels: BTreeMap<usize, u8>,
    pub total_events: usize,
    pub count: usize,
    pub truncated: bool,
    pub events: Vec<BusTransitionEvent>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ascii_diagram: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BusChannelRef {
    pub channel: usize,
    pub name: String,
}

/// One thing `doctor` found wrong, with the single action that fixes it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DoctorIssue {
    pub driver_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_id: Option<String>,
    /// `"scan_error"`, `"host_check"`, or a device access status such as
    /// `"permission_denied"`, `"busy"`, `"wrong_os_driver"`, `"firmware_missing"`, `"other"`.
    pub kind: String,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fix: Option<String>,
}

/// What every registered driver reported about its own health, folded into one verdict.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DoctorDiagnosis {
    /// `true` only when every driver could scan, every host-side prerequisite is present
    /// and every detected device could be opened and claimed.
    pub ok: bool,
    pub drivers: Vec<DriverDiagnostics>,
    pub scan_errors: Vec<ScanFailure>,
    pub device_checks: Vec<DeviceDiagnostic>,
    pub issues: Vec<DoctorIssue>,
}

impl DoctorDiagnosis {
    /// Fold per-driver diagnostics into the overall verdict and a flat list of issues.
    pub fn from_drivers(drivers: Vec<DriverDiagnostics>) -> Self {
        let mut scan_errors = Vec::new();
        let mut device_checks = Vec::new();
        let mut issues = Vec::new();
        for d in &drivers {
            if let Some(err) = &d.scan_error {
                scan_errors.push(ScanFailure {
                    driver_id: d.driver_id.clone(),
                    error: err.clone(),
                });
                issues.push(DoctorIssue {
                    driver_id: d.driver_id.clone(),
                    device_id: None,
                    kind: "scan_error".into(),
                    summary: format!(
                        "The {} driver could not look for devices: {err}",
                        d.driver_name
                    ),
                    fix: Some(scan_error_fix().to_string()),
                });
            }
            for check in d.checks.iter().filter(|c| !c.ok) {
                issues.push(DoctorIssue {
                    driver_id: d.driver_id.clone(),
                    device_id: None,
                    kind: "host_check".into(),
                    summary: check.detail.clone(),
                    fix: check.fix.clone(),
                });
            }
            for dev in &d.devices {
                device_checks.push(dev.clone());
                if dev.status != AccessStatus::Ok {
                    issues.push(DoctorIssue {
                        driver_id: d.driver_id.clone(),
                        device_id: Some(dev.device_id.clone()),
                        kind: dev.status.as_str().into(),
                        summary: dev.detail.clone(),
                        fix: dev.fix.clone(),
                    });
                }
            }
        }
        Self {
            ok: drivers.iter().all(DriverDiagnostics::is_ok),
            drivers,
            scan_errors,
            device_checks,
            issues,
        }
    }

    /// Add the diagnosis to a `doctor` JSON object: sets `ok` and adds the
    /// `driver_diagnostics`, `scan_errors`, `device_checks` and `issues` fields.
    pub fn merge_into(&self, doctor_json: &mut Value) {
        if let Some(obj) = doctor_json.as_object_mut() {
            obj.insert("ok".into(), json!(self.ok));
            obj.insert("driver_diagnostics".into(), json!(self.drivers));
            obj.insert("scan_errors".into(), json!(self.scan_errors));
            obj.insert("device_checks".into(), json!(self.device_checks));
            obj.insert("issues".into(), json!(self.issues));
        }
    }
}

fn scan_error_fix() -> &'static str {
    if cfg!(target_os = "linux") {
        "Check that USB is available to this process (`ls /sys/bus/usb/devices`); inside a container or sandbox, pass the USB bus through."
    } else {
        "Check that USB is available to this process and retry; if it persists, attach `bus-badger-cli doctor --bundle doctor.zip` to a bug report."
    }
}

/// One-line, OS-specific USB setup note kept for the pre-existing `usb_hint` doctor field.
/// The per-device `device_checks` / `issues` fields carry the actual diagnosis.
pub fn usb_setup_note() -> &'static str {
    if cfg!(target_os = "windows") {
        "Windows: analyzers must be bound to WinUSB (use Zadig if DSView's legacy libusbK/libusb-win32 driver is installed). See `device_checks` for what is bound now."
    } else if cfg!(target_os = "linux") {
        "Linux: install the udev rules printed by `bus-badger-cli doctor --print-udev-rules` into /etc/udev/rules.d/60-bus-badger.rules. See `device_checks` for whether each device is accessible now."
    } else {
        "macOS: native IOKit USB access via nusb requires no extra kernel extensions. See `device_checks` for whether each device is accessible now."
    }
}

struct CaptureSlot {
    /// Shared so that a decode can run on another thread while the engine stays where it is.
    store: Arc<CaptureStore>,
    session_json: Option<String>,
    markers: Vec<SessionMarker>,
    /// The `markers` of `session_json` are out of date and must be rewritten on save.
    markers_changed: bool,
    /// Each loaded marker as it was in the file, by id: fields this crate does not know
    /// (e.g. the desktop's `channel`) are kept when the markers are rewritten.
    marker_originals: BTreeMap<String, serde_json::Map<String, Value>>,
    /// Entries of the file's marker list without a usable `sample`; written back untouched.
    unreadable_markers: Vec<Value>,
    source: String,
    next_marker_seq: u64,
    /// Unique per stored capture for the lifetime of the engine; part of every decode
    /// cache key.
    generation: u64,
}

/// A finished acquisition that has not been stored in a slot yet.
struct AcquiredCapture {
    store: CaptureStore,
    source: String,
    warnings: Vec<String>,
}

/// Warnings for requested features the selected device cannot honour.
fn unsupported_feature_warnings(dev_info: &DeviceInfo, config: &CaptureConfig) -> Vec<String> {
    let mut warnings = Vec::new();
    // Software-triggered devices (fx2lafw) do honour the trigger; only warn when the device
    // has no trigger support of either kind.
    if config.trigger.is_some() && !dev_info.capabilities.triggers.supports_triggers() {
        warnings.push(format!(
            "Device '{}' does not support triggers; trigger specification was ignored.",
            dev_info.id
        ));
    }
    if !config.enabled_channels.is_empty() && dev_info.driver_id == "demo" {
        warnings.push(format!(
            "Device '{}' always captures all {} synthetic channels; `enabled_channels` was ignored.",
            dev_info.id, dev_info.capabilities.max_channels
        ));
    }
    if config.voltage_threshold.is_some() && dev_info.capabilities.voltage_threshold.is_none() {
        warnings.push(format!(
            "Device '{}' does not have an adjustable logic threshold; `voltage_threshold` was ignored.",
            dev_info.id
        ));
    }
    if config.rle_compression && !dev_info.capabilities.supports_rle {
        warnings.push(format!(
            "Device '{}' does not support hardware RLE compression; `rle_compression` was ignored.",
            dev_info.id
        ));
    }
    warnings
}

impl CaptureSlot {
    fn new(
        store: CaptureStore,
        source: String,
        session_json: Option<String>,
        generation: u64,
    ) -> Self {
        let loaded = session_json
            .as_deref()
            .map(|raw| extract_markers_from_session_json(raw, store.sample_rate()))
            .unwrap_or_default();
        // Continue after the highest `M<n>` in the file, so that ids of markers deleted from
        // the middle are not reused right away. `free_marker_id` guarantees uniqueness.
        let next_marker_seq = loaded
            .markers
            .iter()
            .filter_map(|m| m.id.strip_prefix('M')?.parse::<u32>().ok())
            .map(u64::from)
            .max()
            .unwrap_or(0)
            .max(loaded.markers.len() as u64)
            + 1;
        Self {
            store: Arc::new(store),
            session_json,
            markers: loaded.markers,
            markers_changed: loaded.ids_repaired,
            marker_originals: loaded.originals,
            unreadable_markers: loaded.unreadable,
            source,
            next_marker_seq,
            generation,
        }
    }

    /// The next `M<n>` id that no marker of this capture has.
    fn free_marker_id(&mut self) -> String {
        loop {
            let id = format!("M{}", self.next_marker_seq);
            self.next_marker_seq += 1;
            let in_use = self.markers.iter().any(|m| m.id == id)
                || self
                    .unreadable_markers
                    .iter()
                    .any(|m| m.get("id").and_then(Value::as_str) == Some(id.as_str()));
            if !in_use {
                return id;
            }
        }
    }

    fn merged_session_json(&self) -> Option<String> {
        if self.session_json.is_none() && self.markers.is_empty() {
            return None;
        }
        let mut root = self
            .session_json
            .as_deref()
            .and_then(|s| serde_json::from_str::<Value>(s).ok())
            .filter(|v| v.is_object())
            .unwrap_or_else(|| json!({ "version": 1 }));

        if self.markers_changed {
            // Written even when empty: otherwise deleting the last marker would leave the
            // file's old list in place.
            let mut list: Vec<Value> = Vec::with_capacity(self.markers.len());
            for marker in &self.markers {
                let mut entry = self.marker_originals.get(&marker.id).cloned().unwrap_or_default();
                if let Ok(Value::Object(known)) = serde_json::to_value(marker) {
                    entry.extend(known);
                }
                list.push(Value::Object(entry));
            }
            list.extend(self.unreadable_markers.iter().cloned());
            root["markers"] = Value::Array(list);
        }
        serde_json::to_string_pretty(&root).ok()
    }
}

/// The markers of a session sidecar, each with a unique id.
#[derive(Default)]
struct LoadedMarkers {
    markers: Vec<SessionMarker>,
    originals: BTreeMap<String, serde_json::Map<String, Value>>,
    unreadable: Vec<Value>,
    /// Some ids were missing or duplicated in the file and have been replaced.
    ids_repaired: bool,
}

fn extract_markers_from_session_json(raw: &str, sample_rate: u64) -> LoadedMarkers {
    let mut out = LoadedMarkers::default();
    let Ok(val) = serde_json::from_str::<Value>(raw) else {
        return out;
    };
    let Some(arr) = val.get("markers").and_then(Value::as_array) else {
        return out;
    };
    let us_per_sample = if sample_rate > 0 {
        1_000_000.0 / sample_rate as f64
    } else {
        0.0
    };
    let text = |m: &Value, key: &str| m.get(key).and_then(Value::as_str).map(ToOwned::to_owned);
    let file_id = |m: &Value| text(m, "id").filter(|id| !id.is_empty());
    // An id that is in the file belongs to the first marker that has it; replacements for
    // missing and duplicate ids must stay clear of all of them.
    let mut taken: BTreeSet<String> = arr.iter().filter_map(file_id).collect();
    // Entries that cannot be read are written back untouched, so their ids are not available.
    let readable =
        |m: &Value| m.is_object() && m.get("sample").and_then(Value::as_u64).is_some();
    let reserved: BTreeSet<String> =
        arr.iter().filter(|m| !readable(m)).filter_map(file_id).collect();
    let mut next_free = 1u64;
    for (i, m) in arr.iter().enumerate() {
        let (Some(sample), Some(original)) =
            (m.get("sample").and_then(Value::as_u64), m.as_object())
        else {
            out.unreadable.push(m.clone());
            continue;
        };
        let id = match file_id(m) {
            Some(id) if !out.originals.contains_key(&id) && !reserved.contains(&id) => id,
            _ => {
                out.ids_repaired = true;
                let mut id = format!("M{}", i + 1);
                while !taken.insert(id.clone()) {
                    id = format!("M{next_free}");
                    next_free += 1;
                }
                id
            }
        };
        out.originals.insert(id.clone(), original.clone());
        out.markers.push(SessionMarker {
            label: text(m, "label").unwrap_or_else(|| id.clone()),
            id,
            sample,
            time_us: sample as f64 * us_per_sample,
            color: text(m, "color"),
            note: text(m, "note"),
        });
    }
    out
}

/// The frame types native decoder `id` can emit, as the decoder itself declares them
/// (`ProtocolDecoder::frame_types`; the decoders' tests check that declaration against
/// what the decoder really emits). Empty for an id the default registry does not have.
pub fn emitted_frame_types_for_native(id: &str) -> Vec<String> {
    frame_types_of(&bus_badger_decoders::default_registry(), id)
}

fn frame_types_of(decoders: &DecoderRegistry, id: &str) -> Vec<String> {
    decoders
        .frame_types(id)
        .unwrap_or_default()
        .iter()
        .map(|t| (*t).to_string())
        .collect()
}

/// Shared stateful engine backing the headless MCP server, CLI pipelines,
/// and live desktop automation workflows.
pub struct SessionEngine {
    drivers: DriverRegistry,
    decoders: DecoderRegistry,
    script_decoders: BTreeMap<String, Arc<ScriptDecoder>>,
    captures: BTreeMap<String, CaptureSlot>,
    active_slot: Option<String>,
    max_capture_slots: usize,
    next_generation: u64,
    decode_cache: Arc<Mutex<DecodeCache>>,
}

/// Everything a full (unfiltered, unpaged) decode run depends on.
#[derive(Debug, Clone, PartialEq, Eq)]
struct DecodeCacheKey {
    slot: String,
    generation: u64,
    /// Canonical JSON of decoder id, channel map, options, input stack and sample window
    /// (`BTreeMap`s serialise in key order, so equal requests give equal strings).
    request: String,
}

/// The outcome of running a decoder stack over its range: every frame it produced before
/// filtering and paging, its log lines, and whether it stopped early.
#[derive(Clone)]
struct FullDecode {
    frames: Arc<Vec<DecodedFrame>>,
    logs: Arc<Vec<String>>,
    /// The most frames any native decoder of the stack produced: what a frame cap is
    /// compared with.
    native_frames: usize,
    truncation: Option<DecodeTruncation>,
}

impl FullDecode {
    /// Whether the result is small enough to keep for later pages.
    fn is_cacheable(&self) -> bool {
        self.frames
            .iter()
            .filter(|f| TRACE_FIELDS.iter().any(|&k| f.fields.contains_key(k)))
            .nth(DECODE_CACHE_MAX_TRACED_FRAMES)
            .is_none()
    }

    /// Whether this result is what a run under `max_frames` would produce.
    fn answers(&self, max_frames: Option<usize>) -> bool {
        match &self.truncation {
            // A complete result is complete under any cap it fits in.
            None => max_frames.is_none_or(|max| self.native_frames <= max),
            // A result cut off by a cap is only the answer for that same cap.
            Some(truncation) => {
                truncation.reason == TRUNCATION_FRAME_LIMIT && truncation.max_frames == max_frames
            }
        }
    }
}

struct DecodeCacheEntry {
    key: DecodeCacheKey,
    decode: FullDecode,
}

/// Small most-recently-used cache of full decode results, so paging and filtering one
/// decode does not run the decoder again for every page.
#[derive(Default)]
struct DecodeCache {
    /// Most recently used first.
    entries: VecDeque<DecodeCacheEntry>,
    hits: u64,
    misses: u64,
}

impl DecodeCache {
    /// The cached result for `key`, if it is what a run under `max_frames` would produce.
    fn get(&mut self, key: &DecodeCacheKey, max_frames: Option<usize>) -> Option<FullDecode> {
        let usable = |e: &DecodeCacheEntry| &e.key == key && e.decode.answers(max_frames);
        let Some(pos) = self.entries.iter().position(usable) else {
            self.misses += 1;
            return None;
        };
        self.hits += 1;
        let entry = self.entries.remove(pos)?;
        let out = entry.decode.clone();
        self.entries.push_front(entry);
        Some(out)
    }

    fn insert(&mut self, entry: DecodeCacheEntry) {
        self.entries.retain(|e| e.key != entry.key);
        self.entries.push_front(entry);
        self.entries.truncate(DECODE_CACHE_MAX_ENTRIES);
        let mut total = 0usize;
        let mut keep = 0usize;
        for (i, e) in self.entries.iter().enumerate() {
            total = total.saturating_add(e.decode.frames.len());
            if i > 0 && total > DECODE_CACHE_MAX_FRAMES {
                break;
            }
            keep = i + 1;
        }
        self.entries.truncate(keep);
    }

    fn clear(&mut self) {
        self.entries.clear();
    }

    fn drop_generation(&mut self, generation: u64) {
        self.entries.retain(|e| e.key.generation != generation);
    }
}

/// Counters describing the decode cache, for diagnostics and tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct DecodeCacheStats {
    /// Decode requests answered from a cached full result.
    pub hits: u64,
    /// Decode requests that had to run the decoder.
    pub misses: u64,
    /// Full decode results currently held.
    pub entries: usize,
    /// Decoded frames currently held across all cached results.
    pub cached_frames: usize,
}

impl SessionEngine {
    pub fn new(drivers: DriverRegistry, decoders: DecoderRegistry) -> Self {
        Self {
            drivers,
            decoders,
            script_decoders: BTreeMap::new(),
            captures: BTreeMap::new(),
            active_slot: None,
            max_capture_slots: DEFAULT_MAX_CAPTURE_SLOTS,
            next_generation: 0,
            decode_cache: Arc::new(Mutex::new(DecodeCache::default())),
        }
    }

    /// Maximum number of captures this session keeps at once (default
    /// [`DEFAULT_MAX_CAPTURE_SLOTS`]).
    pub fn max_capture_slots(&self) -> usize {
        self.max_capture_slots
    }

    /// Change the slot cap. Values below 1 are treated as 1; captures already held are
    /// never dropped by lowering it.
    pub fn set_max_capture_slots(&mut self, max: usize) {
        self.max_capture_slots = max.max(1);
    }

    fn decode_cache(&self) -> std::sync::MutexGuard<'_, DecodeCache> {
        lock_cache(&self.decode_cache)
    }

    /// Decode cache counters (see [`DecodeCacheStats`]).
    pub fn decode_cache_stats(&self) -> DecodeCacheStats {
        let cache = self.decode_cache();
        DecodeCacheStats {
            hits: cache.hits,
            misses: cache.misses,
            entries: cache.entries.len(),
            cached_frames: cache.entries.iter().map(|e| e.decode.frames.len()).sum(),
        }
    }

    pub fn with_defaults() -> Self {
        Self::new(
            bus_badger_drivers::default_registry(),
            bus_badger_decoders::default_registry(),
        )
    }

    fn active_slot_ref(&self) -> Result<(&str, &CaptureSlot)> {
        let name = self
            .active_slot
            .as_deref()
            .ok_or(SessionError::NoActiveCapture)?;
        let slot = self
            .captures
            .get(name)
            .ok_or(SessionError::NoActiveCapture)?;
        Ok((name, slot))
    }

    fn active_slot_mut(&mut self) -> Result<(String, &mut CaptureSlot)> {
        let name = self
            .active_slot
            .clone()
            .ok_or(SessionError::NoActiveCapture)?;
        let slot = self
            .captures
            .get_mut(&name)
            .ok_or(SessionError::NoActiveCapture)?;
        Ok((name, slot))
    }

    pub fn active_slot_name(&self) -> Option<&str> {
        self.active_slot.as_deref()
    }

    pub fn list_drivers(&self) -> Vec<DriverSummary> {
        self.drivers.list_drivers()
    }

    pub async fn scan_devices(&self) -> Vec<DeviceInfo> {
        self.drivers.scan_all().await
    }

    /// Scan every driver, keeping the error of each driver that could not enumerate.
    pub async fn scan_devices_detailed(&self) -> bus_badger_driver_api::ScanReport {
        self.drivers.scan_all_detailed().await
    }

    /// Run every driver's own diagnostics (host prerequisites plus a non-destructive
    /// open + claim of each detected device) and fold them into one verdict.
    pub async fn diagnose(&self) -> DoctorDiagnosis {
        DoctorDiagnosis::from_drivers(self.drivers.diagnose_all().await)
    }

    pub async fn capture(
        &mut self,
        device_selector: &str,
        config: &CaptureConfig,
    ) -> Result<CaptureSummary> {
        self.capture_into_slot(DEFAULT_CAPTURE_SLOT, device_selector, config)
            .await
    }

    pub async fn capture_into_slot(
        &mut self,
        slot_name: &str,
        device_selector: &str,
        config: &CaptureConfig,
    ) -> Result<CaptureSummary> {
        let slot_key = normalize_slot_name(slot_name)?;
        self.ensure_slot_available(&slot_key)?;
        let acquired = self.acquire(device_selector, config, None).await?;
        self.install_capture(slot_key, acquired)
    }

    /// Capture into the default slot with cooperative cancellation. Setting `cancel` stops
    /// the acquisition and **keeps** whatever was captured so far (the CLI's Ctrl+C path).
    pub async fn capture_cancellable(
        &mut self,
        device_selector: &str,
        config: &CaptureConfig,
        cancel: Arc<AtomicBool>,
    ) -> Result<CaptureSummary> {
        let slot_key = DEFAULT_CAPTURE_SLOT.to_string();
        self.ensure_slot_available(&slot_key)?;
        let acquired = self.acquire(device_selector, config, Some(cancel)).await?;
        self.install_capture(slot_key, acquired)
    }

    /// Capture into `slot_name` with cooperative cancellation where a cancelled request has
    /// **no effect**: if `cancel` is set by the time the device returns, the partial samples
    /// are dropped, the slot keeps its previous contents and `Ok(None)` is returned.
    ///
    /// This is the MCP `notifications/cancelled` path. Whether a capture actually stops
    /// early depends on the driver honouring the flag (`dslogic` and `fx2lafw` poll it in
    /// their acquisition loops; the synthetic `demo` generator does not).
    pub async fn capture_into_slot_discard_on_cancel(
        &mut self,
        slot_name: &str,
        device_selector: &str,
        config: &CaptureConfig,
        cancel: Arc<AtomicBool>,
    ) -> Result<Option<CaptureSummary>> {
        let slot_key = normalize_slot_name(slot_name)?;
        self.ensure_slot_available(&slot_key)?;
        let acquired = self
            .acquire(device_selector, config, Some(cancel.clone()))
            .await;
        if cancel.load(Ordering::Relaxed) {
            return Ok(None);
        }
        self.install_capture(slot_key, acquired?).map(Some)
    }

    /// Refuse to create a slot beyond `max_capture_slots`; replacing an existing slot is
    /// always allowed.
    fn ensure_slot_available(&self, slot_key: &str) -> Result<()> {
        if self.captures.contains_key(slot_key) || self.captures.len() < self.max_capture_slots {
            return Ok(());
        }
        let existing: Vec<&str> = self.captures.keys().map(String::as_str).collect();
        Err(SessionError::InvalidRequest(format!(
            "capture slot limit reached: this session already holds {} captures (maximum {}). Reuse an existing slot name or free one with `manage_session` action `delete_capture` (existing slots: {}).",
            self.captures.len(),
            self.max_capture_slots,
            existing.join(", ")
        )))
    }

    /// Open the device, run the capture and gather every warning about it. Shared by all
    /// capture entry points so none of them can drop the warnings.
    async fn acquire(
        &self,
        device_selector: &str,
        config: &CaptureConfig,
        cancel: Option<Arc<AtomicBool>>,
    ) -> Result<AcquiredCapture> {
        let mut dev = self.drivers.open_device(device_selector).await?;
        let dev_info = dev.info().clone();
        let mut warnings = unsupported_feature_warnings(&dev_info, config);

        let store = match cancel {
            Some(cancel) => dev.capture_streaming(config, None, cancel, None).await?,
            None => dev.capture(config).await?,
        };

        // Driver notes about this capture (capped pre-trigger, why it ended early, ...).
        warnings.extend(dev.take_capture_warnings());
        // A capture that ended on a fault must never look like a clean one. The driver's own
        // notes may be about something else entirely.
        if let Some(code) = store.stop_reason() {
            if stop_reason::is_fault(code) {
                let what = stop_reason::describe(code).unwrap_or("the capture ended early");
                let acquired = store.sample_count();
                // An open-ended capture has no requested length.
                let amount = if config.continuous {
                    format!("{acquired} samples were acquired")
                } else {
                    format!("Only {acquired} of the requested {} samples were acquired", config.sample_count)
                };
                warnings.push(format!("Partial capture ({code}): {what}. {amount}."));
            }
        }

        Ok(AcquiredCapture {
            store,
            source: format!("device:{}", dev_info.id),
            warnings,
        })
    }

    fn install_capture(
        &mut self,
        slot_key: String,
        acquired: AcquiredCapture,
    ) -> Result<CaptureSummary> {
        let slot = self.new_slot(acquired.store, acquired.source, None);
        self.replace_slot(slot_key.clone(), slot);
        self.active_slot = Some(slot_key);
        let mut summary = self.capture_summary()?;
        summary.warnings = acquired.warnings;
        Ok(summary)
    }

    /// Store `slot` under `slot_key`, releasing decode results cached for the capture it
    /// replaces.
    fn replace_slot(&mut self, slot_key: String, slot: CaptureSlot) {
        if let Some(old) = self.captures.insert(slot_key, slot) {
            self.decode_cache().drop_generation(old.generation);
        }
    }

    /// Build a slot with a fresh capture generation, so cached decodes of whatever the slot
    /// held before can never be served for the new samples.
    fn new_slot(
        &mut self,
        store: CaptureStore,
        source: String,
        session_json: Option<String>,
    ) -> CaptureSlot {
        self.next_generation += 1;
        CaptureSlot::new(store, source, session_json, self.next_generation)
    }

    pub fn load_sr_file(&mut self, path: impl AsRef<Path>) -> Result<CaptureSummary> {
        self.load_sr_into_slot(DEFAULT_CAPTURE_SLOT, path)
    }

    pub fn load_sr_into_slot(
        &mut self,
        slot_name: &str,
        path: impl AsRef<Path>,
    ) -> Result<CaptureSummary> {
        let slot_key = normalize_slot_name(slot_name)?;
        self.ensure_slot_available(&slot_key)?;
        let path_ref = path.as_ref();

        // Give a clear format error instead of leaking a raw ZIP EOCD error for .vcd/.csv.
        if let Some(ext) = path_ref.extension().and_then(|e| e.to_str()) {
            let lower = ext.to_ascii_lowercase();
            if matches!(lower.as_str(), "vcd" | "csv" | "json") {
                return Err(SessionError::InvalidRequest(format!(
                    "unsupported capture format '.{lower}': `load_capture` currently supports sigrok `.sr` archives (use `save_capture` for `.vcd`/`.csv` export)"
                )));
            }
        }

        let (mut store, sidecar) = load_sr_with_session(path_ref)?;
        store.build_pyramids();
        let slot = self.new_slot(store, format!("file:{}", path_ref.display()), sidecar);
        self.replace_slot(slot_key.clone(), slot);
        self.active_slot = Some(slot_key);
        self.capture_summary()
    }

    /// Save the active capture, replacing `path` if it already exists.
    pub fn save_active(&self, path: impl AsRef<Path>, format: &str) -> Result<()> {
        self.save_active_guarded(path, format, true)
    }

    /// Save the active capture. With `overwrite == false` an existing `path` is left
    /// untouched and the call fails; the check and the creation of the file are one atomic
    /// step, so a file that appears in between is not clobbered either.
    pub fn save_active_guarded(
        &self,
        path: impl AsRef<Path>,
        format: &str,
        overwrite: bool,
    ) -> Result<()> {
        let (_, slot) = self.active_slot_ref()?;
        let path = path.as_ref();
        let format = normalize_export_format(format)?;
        let reservation = NewFileReservation::acquire(path, overwrite)?;
        match format.as_str() {
            "sr" | "sigrok" => {
                let sidecar = slot.merged_session_json();
                save_sr_with_session(&slot.store, path, sidecar.as_deref())?;
            }
            "vcd" => export_vcd(&slot.store, path)?,
            _ => export_csv(&slot.store, path)?,
        }
        reservation.commit();
        Ok(())
    }

    pub fn capture_summary(&self) -> Result<CaptureSummary> {
        let (slot_name, slot) = self.active_slot_ref()?;
        let store = &slot.store;
        let mut stats = Vec::with_capacity(store.num_channels());
        for ch in 0..store.num_channels() {
            stats.push(store.channel_stats(ch)?);
        }
        let activity = store
            .channel_viewport_activity(&[], 0, store.sample_count())
            .unwrap_or_default()
            .into_iter()
            .map(|a| ChannelActivitySummary {
                channel: a.channel,
                first_edge_sample: a.first_visible_edge,
                last_edge_sample: a.last_visible_edge,
            })
            .collect();
        let storage = store.storage_stats();
        let duration_seconds = store.duration_seconds();
        Ok(CaptureSummary {
            slot: slot_name.to_string(),
            sample_rate: store.sample_rate(),
            sample_count: store.sample_count(),
            trigger_sample: store.trigger_sample(),
            stop_reason: store.stop_reason().map(ToOwned::to_owned),
            duration_seconds,
            duration_us: duration_seconds * 1_000_000.0,
            num_channels: store.num_channels(),
            memory_bytes: storage.ram_bytes,
            disk_bytes: storage.disk_bytes,
            compression_ratio: storage.compression_ratio,
            channels: stats,
            channel_activity: activity,
            markers: slot.markers.clone(),
            // Non-fatal problems found while loading this capture from a file (assumed sample
            // rate, skipped analog channels, ...). Capture paths replace these with theirs.
            warnings: store.load_warnings().iter().map(ToString::to_string).collect(),
        })
    }

    pub fn inspect_edges(
        &self,
        channel: usize,
        start_sample: u64,
        end_sample: Option<u64>,
        limit: usize,
    ) -> Result<Vec<Edge>> {
        let (_, slot) = self.active_slot_ref()?;
        let end = end_sample.unwrap_or_else(|| slot.store.sample_count());
        Ok(slot.store.edges_in_range(channel, start_sample, end, Some(limit))?)
    }

    pub fn inspect_edges_paged(
        &self,
        channel: usize,
        start_sample: u64,
        end_sample: Option<u64>,
        offset: usize,
        limit: usize,
    ) -> Result<EdgePageResult> {
        let (_, slot) = self.active_slot_ref()?;
        let store = &slot.store;
        let info = store.channel_info(channel)?;
        let s_end = end_sample
            .unwrap_or_else(|| store.sample_count())
            .min(store.sample_count());
        let initial_level = if store.sample_count() > 0 && start_sample < store.sample_count() {
            store.sample_at(channel, start_sample)?
        } else {
            0
        };
        let all_edges = store.edges_in_range(channel, start_sample, s_end, None)?;
        let total_in_range = all_edges.len();
        let us_per_sample = 1_000_000.0 / store.sample_rate() as f64;
        let page: Vec<TimedEdge> = all_edges
            .into_iter()
            .skip(offset)
            .take(limit)
            .map(|e| TimedEdge {
                sample: e.sample,
                time_us: e.sample as f64 * us_per_sample,
                level: e.level,
            })
            .collect();
        let count = page.len();
        let truncated = offset.saturating_add(count) < total_in_range;
        Ok(EdgePageResult {
            channel,
            channel_name: info.name.clone(),
            sample_rate: store.sample_rate(),
            start_sample,
            end_sample: s_end,
            initial_level,
            total_in_range,
            offset,
            count,
            truncated,
            edges: page,
        })
    }

    pub fn query_bins(
        &mut self,
        channel: usize,
        start_sample: u64,
        end_sample: Option<u64>,
        num_bins: usize,
    ) -> Result<Vec<SummaryBin>> {
        let (_, slot) = self.active_slot_mut()?;
        let end = end_sample.unwrap_or_else(|| slot.store.sample_count());
        // Builds the channel's summary pyramid on first use. No decode is running while
        // the engine is borrowed mutably, so this does not copy the capture.
        Ok(Arc::make_mut(&mut slot.store).query_bins(channel, start_sample, end, num_bins)?)
    }

    pub fn active_sample_rate(&self) -> Result<u64> {
        let (_, slot) = self.active_slot_ref()?;
        Ok(slot.store.sample_rate())
    }

    pub fn active_sample_count(&self) -> Result<u64> {
        let (_, slot) = self.active_slot_ref()?;
        Ok(slot.store.sample_count())
    }

    pub fn find_glitches(
        &self,
        channels: &[usize],
        mode: GlitchMode,
        max_results: usize,
    ) -> Result<Vec<GlitchPulse>> {
        let (_, slot) = self.active_slot_ref()?;
        Ok(slot.store.find_glitches(channels, mode, max_results)?)
    }

    /// Like [`SessionEngine::find_glitches`], but also reports what `max_results` left out.
    pub fn scan_glitches(
        &self,
        channels: &[usize],
        mode: GlitchMode,
        max_results: usize,
    ) -> Result<GlitchScan> {
        let (_, slot) = self.active_slot_ref()?;
        Ok(slot.store.scan_glitches_in_range(channels, mode, 0, None, max_results)?)
    }

    pub fn find_glitches_paged(
        &self,
        channels: &[usize],
        mode: GlitchMode,
        start_sample: u64,
        end_sample: Option<u64>,
        offset: usize,
        limit: usize,
    ) -> Result<GlitchPageResult> {
        let (_, slot) = self.active_slot_ref()?;
        let store = &slot.store;
        let s_end = end_sample
            .unwrap_or_else(|| store.sample_count())
            .min(store.sample_count());

        // Pages are cut from one result with a generous cap, so that they are consistent
        // with each other without allocating unbounded memory on noisy clocks.
        const SCAN_CAP: usize = 50_000;
        let scan =
            store.scan_glitches_in_range(channels, mode, start_sample, Some(s_end), SCAN_CAP)?;
        let per_channel_counts: BTreeMap<usize, usize> = scan
            .channels
            .iter()
            .filter(|c| c.found > 0)
            .map(|c| (c.channel, c.found as usize))
            .collect();
        let channels_where = |pred: fn(&GlitchChannelCount) -> bool| -> Vec<usize> {
            scan.channels.iter().filter(|c| pred(c)).map(|c| c.channel).collect()
        };
        let truncated_channels = channels_where(GlitchChannelCount::is_truncated);
        let lower_bound_channels = channels_where(|c| c.found_is_lower_bound);
        let pageable_matches = scan.glitches.len();
        let us_per_sample = 1_000_000.0 / store.sample_rate() as f64;
        let page: Vec<TimedGlitchPulse> = scan
            .glitches
            .into_iter()
            .skip(offset)
            .take(limit)
            .map(|g| TimedGlitchPulse {
                channel: g.channel,
                channel_name: g.channel_name,
                start_sample: g.start_sample,
                end_sample: g.end_sample,
                start_us: g.start_sample as f64 * us_per_sample,
                width_samples: g.width_samples,
                width_us: g.width_us,
                level: g.level,
            })
            .collect();
        let count = page.len();
        let truncated = offset.saturating_add(count) < pageable_matches || scan.truncated;

        Ok(GlitchPageResult {
            start_sample,
            end_sample: s_end,
            total_matches: per_channel_counts.values().sum(),
            pageable_matches,
            offset,
            count,
            truncated,
            per_channel_counts,
            truncated_channels,
            lower_bound_channels,
            glitches: page,
        })
    }

    pub fn inspect_bus(
        &self,
        channels: &[usize],
        start_sample: u64,
        end_sample: Option<u64>,
        limit: usize,
        ascii_width: Option<usize>,
    ) -> Result<BusInspectionResult> {
        let (_, slot) = self.active_slot_ref()?;
        let store = &slot.store;
        let total_samples = store.sample_count();
        let s_start = start_sample.min(total_samples);
        let s_end = end_sample.unwrap_or(total_samples).min(total_samples);

        let target_channels: Vec<usize> = if channels.is_empty() {
            (0..store.num_channels()).collect()
        } else {
            channels.to_vec()
        };
        if target_channels.is_empty() {
            return Err(SessionError::InvalidRequest(
                "capture has no channels".into(),
            ));
        }

        let mut ch_refs = Vec::with_capacity(target_channels.len());
        let mut initial_levels = BTreeMap::new();
        let mut initial_bus_value: u64 = 0;

        for (bit_pos, &ch) in target_channels.iter().enumerate() {
            let info = store.channel_info(ch)?;
            ch_refs.push(BusChannelRef {
                channel: ch,
                name: info.name.clone(),
            });
            let lvl = if total_samples > 0 && s_start < total_samples {
                store.sample_at(ch, s_start)?
            } else {
                0
            };
            initial_levels.insert(ch, lvl);
            if lvl != 0 && bit_pos < 64 {
                initial_bus_value |= 1u64 << bit_pos;
            }
        }

        let hex_digits = target_channels.len().div_ceil(4).max(1);
        let fmt_hex = |v: u64| format!("0x{v:0width$X}", width = hex_digits);

        // Gather transitions per channel and merge by sample timestamp.
        let mut by_sample: BTreeMap<u64, Vec<BusChange>> = BTreeMap::new();
        const PER_CH_SCAN_CAP: usize = 50_000;
        for &ch in &target_channels {
            let name = store.channel_info(ch)?.name.clone();
            let edges = store.edges_in_range(ch, s_start, s_end, Some(PER_CH_SCAN_CAP))?;
            for e in edges {
                by_sample.entry(e.sample).or_default().push(BusChange {
                    channel: ch,
                    name: name.clone(),
                    level: e.level,
                });
            }
        }

        let total_events = by_sample.len();
        let us_per_sample = 1_000_000.0 / store.sample_rate() as f64;
        let mut cur_levels = initial_levels.clone();
        let mut events = Vec::with_capacity(limit.min(total_events));

        for (sample, changes) in by_sample.into_iter().take(limit) {
            for c in &changes {
                cur_levels.insert(c.channel, c.level);
            }
            let mut bus_val: u64 = 0;
            for (bit_pos, &ch) in target_channels.iter().enumerate() {
                if cur_levels.get(&ch).copied().unwrap_or(0) != 0 && bit_pos < 64 {
                    bus_val |= 1u64 << bit_pos;
                }
            }
            events.push(BusTransitionEvent {
                sample,
                time_us: sample as f64 * us_per_sample,
                bus_value: bus_val,
                bus_hex: fmt_hex(bus_val),
                changes,
            });
        }
        let count = events.len();
        let truncated = count < total_events;

        let ascii_diagram = if let Some(width) = ascii_width.filter(|&w| w > 0) {
            let w = width.clamp(16, 160);
            let span = s_end.saturating_sub(s_start);
            if span == 0 {
                None
            } else {
                let mut lines = Vec::with_capacity(target_channels.len() + 1);
                lines.push(format!(
                    "Window: [{}..{}) ({:.3} us .. {:.3} us, {:.2} samples/col)",
                    s_start,
                    s_end,
                    s_start as f64 * us_per_sample,
                    s_end as f64 * us_per_sample,
                    span as f64 / w as f64
                ));
                for ch_ref in &ch_refs {
                    let bins = store.query_bins_readonly(ch_ref.channel, s_start, s_end, w)?;
                    let mut wave = String::with_capacity(bins.len());
                    for b in &bins {
                        let ch_char = if b.edge_count > 0 || b.min != b.max {
                            'X'
                        } else if b.max == 1 {
                            '¯'
                        } else {
                            '_'
                        };
                        wave.push(ch_char);
                    }
                    let label = format!("D{:<2} {:<10}", ch_ref.channel, ch_ref.name);
                    let short_label: String = label.chars().take(14).collect();
                    lines.push(format!("{short_label} |{wave}|"));
                }
                Some(lines.join("\n"))
            }
        } else {
            None
        };

        Ok(BusInspectionResult {
            sample_rate: store.sample_rate(),
            start_sample: s_start,
            end_sample: s_end,
            channels: ch_refs,
            initial_bus_value,
            initial_bus_hex: fmt_hex(initial_bus_value),
            initial_levels,
            total_events,
            count,
            truncated,
            events,
            ascii_diagram,
        })
    }

    pub fn inspect_pulse_at(
        &self,
        channel: usize,
        sample: u64,
    ) -> Result<Option<PulseMeasurement>> {
        let (_, slot) = self.active_slot_ref()?;
        Ok(slot.store.inspect_pulse_at(channel, sample)?)
    }

    pub fn find_edge(
        &self,
        channel: usize,
        from_sample: u64,
        direction: &str,
        edge_type: Option<&str>,
    ) -> Result<Option<TimedEdge>> {
        let (_, slot) = self.active_slot_ref()?;
        let store = &slot.store;
        let wanted_level: Option<u8> = match edge_type {
            None | Some("either") | Some("any") => None,
            Some("rising") | Some("r") => Some(1),
            Some("falling") | Some("f") => Some(0),
            Some(other) => {
                return Err(SessionError::InvalidRequest(format!(
                    "invalid edge_type '{other}' (expected rising, falling, or either)"
                )))
            }
        };

        let mut cursor = from_sample;
        let found = match direction {
            "next" => loop {
                let Some(e) = store.find_next_edge(channel, cursor)? else {
                    break None;
                };
                if wanted_level.is_none_or(|lvl| e.level == lvl) {
                    break Some(e);
                }
                cursor = e.sample.saturating_add(1);
            },
            "prev" => loop {
                let Some(e) = store.find_prev_edge(channel, cursor)? else {
                    break None;
                };
                if wanted_level.is_none_or(|lvl| e.level == lvl) {
                    break Some(e);
                }
                if e.sample == 0 {
                    break None;
                }
                cursor = e.sample - 1;
            },
            other => {
                return Err(SessionError::InvalidRequest(format!(
                    "invalid direction '{other}' (expected 'next' or 'prev')"
                )))
            }
        };

        let us_per_sample = 1_000_000.0 / store.sample_rate() as f64;
        Ok(found.map(|e| TimedEdge {
            sample: e.sample,
            time_us: e.sample as f64 * us_per_sample,
            level: e.level,
        }))
    }

    pub fn list_decoders(&self) -> AllDecodersInfo {
        AllDecodersInfo {
            native_rust: self
                .decoders
                .list()
                .into_iter()
                .map(|meta| {
                    let emitted_frame_types = frame_types_of(&self.decoders, &meta.id);
                    NativeDecoderInfo {
                        meta,
                        emitted_frame_types,
                    }
                })
                .collect(),
            script_js: self
                .script_decoders
                .values()
                .map(|s| s.meta.clone())
                .collect(),
        }
    }

    pub fn load_script_decoder(&mut self, source: String) -> Result<ScriptDecoderMeta> {
        let compiled = Self::compile_script_decoder(source)?;
        Ok(self.register_script_decoder(compiled))
    }

    /// Compile a JS decoder/HLA without registering it (see
    /// [`SessionEngine::prepare_script_test_run`] and
    /// [`SessionEngine::register_script_decoder`]).
    pub fn compile_script_decoder(source: String) -> Result<Arc<ScriptDecoder>> {
        Ok(Arc::new(ScriptDecoder::compile(source)?))
    }

    /// Register (or replace) a compiled script decoder. Cached decodes may have been produced
    /// by the script it replaces, or by a stack that includes it, so they are all dropped.
    pub fn register_script_decoder(&mut self, compiled: Arc<ScriptDecoder>) -> ScriptDecoderMeta {
        let meta = compiled.meta.clone();
        self.decode_cache().clear();
        self.script_decoders.insert(meta.id.clone(), compiled);
        meta
    }

    /// Compile a JS decoder/HLA and optionally run it immediately BEFORE registering it.
    /// If `run_immediately` fails, the broken script is NOT left registered in the session.
    pub fn load_and_maybe_run_script_decoder(
        &mut self,
        source: String,
        run_query: Option<DecodeQuery>,
    ) -> Result<(ScriptDecoderMeta, Option<DecodeRunResult>)> {
        let compiled = Self::compile_script_decoder(source)?;
        let result = match run_query {
            Some(query) => Some(
                self.prepare_script_test_run(&compiled, query)?
                    .run(DecodeRunControl::default())?,
            ),
            None => None,
        };
        Ok((self.register_script_decoder(compiled), result))
    }

    pub fn delete_script_decoder(&mut self, id: &str) -> bool {
        let removed = self.script_decoders.remove(id).is_some();
        if removed {
            self.decode_cache().clear();
        }
        removed
    }

    #[allow(clippy::too_many_arguments)]
    pub fn run_decoder(
        &self,
        decoder_id: &str,
        channels: BTreeMap<String, usize>,
        options: BTreeMap<String, Value>,
        input_decoder: Option<&str>,
        input_channels: Option<BTreeMap<String, usize>>,
        input_options: Option<BTreeMap<String, Value>>,
        frame_type_filter: Option<&str>,
        offset: usize,
        limit: usize,
    ) -> Result<DecodeRunResult> {
        self.run_decoder_advanced(&DecodeQuery {
            decoder_id: decoder_id.to_string(),
            channels,
            options,
            input_decoder: input_decoder.map(ToOwned::to_owned),
            input_channels,
            input_options,
            start_sample: None,
            end_sample: None,
            frame_type: frame_type_filter.map(ToOwned::to_owned),
            severities: None,
            query: None,
            offset,
            limit,
        })
    }

    /// Decode on the calling thread, to the end of the range, with no frame cap.
    pub fn run_decoder_advanced(&self, query: &DecodeQuery) -> Result<DecodeRunResult> {
        self.run_decoder_controlled(query, DecodeRunControl::default())
    }

    /// Decode on the calling thread under `control` (cancellation, frame cap, progress).
    pub fn run_decoder_controlled(
        &self,
        query: &DecodeQuery,
        control: DecodeRunControl,
    ) -> Result<DecodeRunResult> {
        self.prepare_decode(query)?.run(control)
    }

    /// Everything a decode of the active capture needs, detached from the engine so that it
    /// can run on another thread (it holds the capture, the decoders and the cache by shared
    /// reference). Decoder ids are resolved here; nothing is decoded until
    /// [`DecodeJob::run`].
    pub fn prepare_decode(&self, query: &DecodeQuery) -> Result<DecodeJob> {
        self.prepare_decode_job(query, None)
    }

    /// Like [`SessionEngine::prepare_decode`], for trying out a compiled script that is not
    /// registered yet. `query.decoder_id` is replaced by the script's id.
    pub fn prepare_script_test_run(
        &self,
        script: &Arc<ScriptDecoder>,
        mut query: DecodeQuery,
    ) -> Result<DecodeJob> {
        query.decoder_id = script.meta.id.clone();
        self.prepare_decode_job(&query, Some(script))
    }

    fn prepare_decode_job(
        &self,
        query: &DecodeQuery,
        candidate: Option<&Arc<ScriptDecoder>>,
    ) -> Result<DecodeJob> {
        let (slot_name, slot) = self.active_slot_ref()?;

        // A script that is being loaded and test-run is not registered yet, so its results
        // must neither come from nor go into the cache (a registered script may share its id).
        let cache_key = match candidate {
            Some(_) => None,
            None => Some(DecodeCacheKey {
                slot: slot_name.to_string(),
                generation: slot.generation,
                request: serde_json::to_string(&(
                    &query.decoder_id,
                    &query.channels,
                    &query.options,
                    &query.input_decoder,
                    &query.input_channels,
                    &query.input_options,
                    query.start_sample,
                    query.end_sample,
                ))
                .map_err(|e| SessionError::InvalidRequest(e.to_string()))?,
            }),
        };

        let mut visited = HashSet::new();
        let stage = self.plan_stage(
            &query.decoder_id,
            &query.channels,
            &query.options,
            query.input_decoder.as_deref(),
            query.input_channels.as_ref(),
            query.input_options.as_ref(),
            query.start_sample,
            query.end_sample,
            candidate,
            &mut visited,
        )?;

        Ok(DecodeJob {
            store: slot.store.clone(),
            stage,
            cache: self.decode_cache.clone(),
            cache_key,
            query: query.clone(),
        })
    }

    /// Resolve a decoder id (and, for a stacked script, what it is stacked on) into the
    /// decoders that will run.
    #[allow(clippy::too_many_arguments)]
    fn plan_stage(
        &self,
        decoder_id: &str,
        channels: &BTreeMap<String, usize>,
        options: &BTreeMap<String, Value>,
        input_decoder: Option<&str>,
        input_channels: Option<&BTreeMap<String, usize>>,
        input_options: Option<&BTreeMap<String, Value>>,
        start_sample: Option<u64>,
        end_sample: Option<u64>,
        candidate: Option<&Arc<ScriptDecoder>>,
        visited: &mut HashSet<String>,
    ) -> Result<DecodeStage> {
        if !visited.insert(decoder_id.to_string()) {
            return Err(SessionError::InvalidRequest(format!(
                "decoder stacking cycle detected involving '{decoder_id}'"
            )));
        }

        let res = if let Some(script) = candidate
            .filter(|c| c.meta.id == decoder_id)
            .or_else(|| self.script_decoders.get(decoder_id))
        {
            let upstream = if script.meta.kind == ScriptDecoderKind::Hla || input_decoder.is_some()
            {
                let base_id = input_decoder
                    .or(script.meta.input_decoder.as_deref())
                    .ok_or_else(|| {
                        SessionError::InvalidRequest(
                            "HLA decoder requires `input_decoder` (either in script `meta` or call args)"
                                .into(),
                        )
                    })?;
                let base_channels = input_channels.unwrap_or(channels);
                let empty_opts = BTreeMap::new();
                let base_options = input_options.unwrap_or(&empty_opts);

                Some(Box::new(self.plan_stage(
                    base_id,
                    base_channels,
                    base_options,
                    None,
                    Some(base_channels),
                    Some(base_options),
                    start_sample,
                    end_sample,
                    None,
                    visited,
                )?))
            } else {
                None
            };
            Ok(DecodeStage::Script {
                script: script.clone(),
                channels: channels.clone(),
                options: options.clone(),
                upstream,
            })
        } else if let Some(decoder) = self.decoders.get(decoder_id) {
            Ok(DecodeStage::Native {
                decoder,
                request: DecodeRequest {
                    channels: channels.clone(),
                    options: options.clone(),
                    start_sample,
                    end_sample,
                },
            })
        } else {
            Err(SessionError::DecoderNotFound(decoder_id.to_string()))
        };

        visited.remove(decoder_id);
        res
    }

    pub fn rename_channels(&mut self, renames: &BTreeMap<usize, String>) -> Result<Vec<String>> {
        let (_, slot) = self.active_slot_mut()?;
        for (&ch, name) in renames {
            // No decode is running while the engine is borrowed mutably, so this does not copy.
            Arc::make_mut(&mut slot.store).set_channel_name(ch, name.clone())?;
        }
        Ok(slot
            .store
            .channels()
            .iter()
            .map(|c| format!("D{}: {}", c.index, c.name))
            .collect())
    }

    pub fn add_marker(
        &mut self,
        sample: u64,
        label: String,
        color: Option<String>,
        note: Option<String>,
    ) -> Result<SessionMarker> {
        let (_, slot) = self.active_slot_mut()?;
        let rate = slot.store.sample_rate();
        let id = slot.free_marker_id();
        let marker = SessionMarker {
            id,
            label,
            sample,
            time_us: sample as f64 * (1_000_000.0 / rate as f64),
            color,
            note,
        };
        slot.markers.push(marker.clone());
        slot.markers_changed = true;
        Ok(marker)
    }

    pub fn list_markers(&self) -> Result<Vec<SessionMarker>> {
        let (_, slot) = self.active_slot_ref()?;
        Ok(slot.markers.clone())
    }

    pub fn remove_marker(&mut self, id: &str) -> Result<bool> {
        let (_, slot) = self.active_slot_mut()?;
        let before = slot.markers.len();
        slot.markers.retain(|m| m.id != id);
        slot.marker_originals.remove(id);
        let removed = slot.markers.len() < before;
        slot.markers_changed |= removed;
        Ok(removed)
    }

    pub fn list_captures(&self) -> Vec<CaptureSlotInfo> {
        self.captures
            .iter()
            .map(|(name, slot)| CaptureSlotInfo {
                slot: name.clone(),
                active: self.active_slot.as_deref() == Some(name.as_str()),
                source: slot.source.clone(),
                sample_rate: slot.store.sample_rate(),
                sample_count: slot.store.sample_count(),
                num_channels: slot.store.num_channels(),
                duration_us: slot.store.duration_seconds() * 1_000_000.0,
                marker_count: slot.markers.len(),
            })
            .collect()
    }

    pub fn switch_capture(&mut self, slot_name: &str) -> Result<CaptureSummary> {
        if !self.captures.contains_key(slot_name) {
            return Err(SessionError::SlotNotFound(slot_name.to_string()));
        }
        self.active_slot = Some(slot_name.to_string());
        self.capture_summary()
    }

    pub fn delete_capture(&mut self, slot_name: &str) -> bool {
        let removed = match self.captures.remove(slot_name) {
            Some(old) => {
                self.decode_cache().drop_generation(old.generation);
                true
            }
            None => false,
        };
        if removed && self.active_slot.as_deref() == Some(slot_name) {
            self.active_slot = self.captures.keys().next().cloned();
        }
        removed
    }

    pub fn diff_captures(&self, slot_a: &str, slot_b: &str) -> Result<Value> {
        let a = self
            .captures
            .get(slot_a)
            .ok_or_else(|| SessionError::SlotNotFound(slot_a.to_string()))?;
        let b = self
            .captures
            .get(slot_b)
            .ok_or_else(|| SessionError::SlotNotFound(slot_b.to_string()))?;

        let shared_ch = a.store.num_channels().min(b.store.num_channels());
        let mut channel_diffs = Vec::with_capacity(shared_ch);
        for ch in 0..shared_ch {
            let sa = a.store.channel_stats(ch)?;
            let sb = b.store.channel_stats(ch)?;
            let edge_delta = sb.edge_count as i64 - sa.edge_count as i64;
            let duty_delta = sb.duty_cycle - sa.duty_cycle;
            let freq_delta_hz = match (sa.estimated_freq_hz, sb.estimated_freq_hz) {
                (Some(fa), Some(fb)) => Some(fb - fa),
                _ => None,
            };
            let changed = edge_delta != 0
                || duty_delta.abs() > 1e-6
                || sa.min_pulse_samples != sb.min_pulse_samples
                || sa.max_pulse_samples != sb.max_pulse_samples;
            channel_diffs.push(json!({
                "channel": ch,
                "name_a": sa.name,
                "name_b": sb.name,
                "changed": changed,
                "edges_a": sa.edge_count,
                "edges_b": sb.edge_count,
                "edge_delta": edge_delta,
                "duty_a": sa.duty_cycle,
                "duty_b": sb.duty_cycle,
                "duty_delta": duty_delta,
                "min_pulse_us_a": sa.min_pulse_us,
                "min_pulse_us_b": sb.min_pulse_us,
                "freq_hz_a": sa.estimated_freq_hz,
                "freq_hz_b": sb.estimated_freq_hz,
                "freq_delta_hz": freq_delta_hz,
            }));
        }

        Ok(json!({
            "slot_a": slot_a,
            "slot_b": slot_b,
            "sample_rate_a": a.store.sample_rate(),
            "sample_rate_b": b.store.sample_rate(),
            "sample_count_a": a.store.sample_count(),
            "sample_count_b": b.store.sample_count(),
            "num_channels_a": a.store.num_channels(),
            "num_channels_b": b.store.num_channels(),
            "channels": channel_diffs,
        }))
    }

    /// Export decoded frames, replacing `path` if it already exists.
    pub fn export_decoded(
        &self,
        query: &DecodeQuery,
        path: impl AsRef<Path>,
        format: &str,
    ) -> Result<Value> {
        self.export_decoded_guarded(query, path, format, true)
    }

    /// Export decoded frames. With `overwrite == false` an existing `path` is left
    /// untouched and the call fails (see [`SessionEngine::save_active_guarded`]).
    pub fn export_decoded_guarded(
        &self,
        query: &DecodeQuery,
        path: impl AsRef<Path>,
        format: &str,
        overwrite: bool,
    ) -> Result<Value> {
        let exported = self
            .prepare_export(query, path, format, overwrite)?
            .run(DecodeRunControl::default())?;
        // Nothing can cancel a run without a cancel flag.
        exported.ok_or_else(|| SessionError::InvalidRequest("export was cancelled".into()))
    }

    /// Everything an export needs, detached from the engine so that it can run on another
    /// thread (see [`SessionEngine::prepare_decode`]). Nothing is decoded or written until
    /// [`ExportJob::run`].
    pub fn prepare_export(
        &self,
        query: &DecodeQuery,
        path: impl AsRef<Path>,
        format: &str,
        overwrite: bool,
    ) -> Result<ExportJob> {
        let mut full_query = query.clone();
        full_query.offset = 0;
        if full_query.limit == 0 {
            full_query.limit = usize::MAX;
        }
        Ok(ExportJob {
            decode: self.prepare_decode(&full_query)?,
            path: path.as_ref().to_path_buf(),
            format: format.to_string(),
            overwrite,
        })
    }

    pub async fn doctor_report(&self) -> Value {
        let drivers = self.list_drivers();
        let devices = self.scan_devices().await;
        let decoders = self.list_decoders();

        let dslogic_bitstreams: Vec<Value> = bus_badger_drivers::dslogic::profiles::DSLOGIC_PROFILES
            .iter()
            .map(|p| {
                let loaded = bus_badger_drivers::dslogic::profiles::load_bitstream(p.fpga_bitstream);
                json!({
                    "vid_pid": format!("{:04x}:{:04x}", p.vid, p.pid),
                    "model": format!("{} ({})", p.model, p.revision),
                    "bitstream": p.fpga_bitstream,
                    "available": loaded.is_ok(),
                    "size_bytes": loaded.as_ref().map(|b| b.len()).unwrap_or(0)
                })
            })
            .collect();

        let fx2_profiles: Vec<Value> = bus_badger_drivers::fx2lafw::profiles::FX2LAFW_PROFILES
            .iter()
            .map(|p| {
                json!({
                    "vid_pid": format!("{:04x}:{:04x}", p.vid, p.pid),
                    "vendor": p.vendor,
                    "model": p.model,
                    "max_channels": p.max_channels,
                    "expects_firmware_upload": p.expects_firmware_upload
                })
            })
            .collect();

        let diagnosis = self.diagnose().await;

        let mut report = json!({
            "os": std::env::consts::OS,
            "arch": std::env::consts::ARCH,
            "allow_live_hardware_capture": crate::activity::is_live_hardware_capture_allowed(),
            "drivers": drivers,
            "native_decoders": decoders.native_rust.iter().map(|d| &d.meta.id).collect::<Vec<_>>(),
            "script_decoders": decoders.script_js.iter().map(|d| &d.id).collect::<Vec<_>>(),
            "dslogic_bitstreams": dslogic_bitstreams,
            "fx2lafw_profiles": fx2_profiles,
            "detected_devices": devices,
            "usb_hint": usb_setup_note()
        });
        // `ok` is the drivers' own verdict: scans worked, host prerequisites are present
        // and every detected device could actually be opened and claimed.
        diagnosis.merge_into(&mut report);
        report
    }
}

fn lock_cache(cache: &Mutex<DecodeCache>) -> std::sync::MutexGuard<'_, DecodeCache> {
    // The cache holds only derived data, so a poisoned lock is safe to keep using.
    cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// One decoder of a stack, resolved and ready to run.
enum DecodeStage {
    Native {
        decoder: Arc<dyn ProtocolDecoder>,
        request: DecodeRequest,
    },
    Script {
        script: Arc<ScriptDecoder>,
        channels: BTreeMap<String, usize>,
        options: BTreeMap<String, Value>,
        /// The decoder whose frames the script consumes (a High-Level Analyzer's input).
        upstream: Option<Box<DecodeStage>>,
    },
}

/// What stopped a stack early, if anything.
#[derive(Default)]
struct StageStops {
    /// The first native decoder that did not reach the end of its range, with its summary.
    stopped: Option<bus_badger_decoders::DecodeSummary>,
    /// The most frames any native decoder produced.
    native_frames: usize,
    /// A script stage was not run because the cancel flag was already set.
    script_skipped: bool,
}

impl DecodeStage {
    fn run(
        &self,
        store: &CaptureStore,
        control: &mut DecodeRunControl,
        stops: &mut StageStops,
    ) -> Result<(Vec<DecodedFrame>, Vec<String>)> {
        match self {
            DecodeStage::Native { decoder, request } => {
                let mut frames = Vec::new();
                let mut decode_control = DecodeControl::new();
                if let Some(flag) = control.cancel.as_deref() {
                    decode_control = decode_control.with_cancel(flag);
                }
                if let Some(max_frames) = control.max_frames {
                    decode_control = decode_control.with_max_frames(max_frames);
                }
                let mut forward;
                if let Some(progress) = control.progress.as_mut() {
                    forward = move |p: DecodeProgress| progress(p);
                    decode_control = decode_control.with_progress(&mut forward);
                }
                let summary = decoder.decode_stream(store, request, &mut frames, decode_control)?;
                stops.native_frames = stops.native_frames.max(summary.frames_emitted);
                if summary.stop_reason != StopReason::Completed && stops.stopped.is_none() {
                    stops.stopped = Some(summary);
                }
                Ok((frames, Vec::new()))
            }
            DecodeStage::Script {
                script,
                channels,
                options,
                upstream,
            } => {
                let (upstream_frames, mut logs) = match upstream {
                    Some(stage) => stage.run(store, control, stops)?,
                    None => (Vec::new(), Vec::new()),
                };
                // A script cannot be interrupted, so it is at least not started any more.
                let cancelled = |control: &DecodeRunControl| {
                    control
                        .cancel
                        .as_ref()
                        .is_some_and(|flag| flag.load(Ordering::Relaxed))
                };
                if cancelled(control) {
                    stops.script_skipped = true;
                    return Ok((Vec::new(), logs));
                }
                let out = script.run(store, channels, options, &upstream_frames)?;
                logs.extend(out.logs);
                Ok((out.frames, logs))
            }
        }
    }
}

/// A decode that is ready to run, detached from the [`SessionEngine`] it was prepared by
/// (see [`SessionEngine::prepare_decode`]). It is `Send + 'static`: hand it to another thread
/// to keep the current one free.
pub struct DecodeJob {
    store: Arc<CaptureStore>,
    stage: DecodeStage,
    cache: Arc<Mutex<DecodeCache>>,
    cache_key: Option<DecodeCacheKey>,
    query: DecodeQuery,
}

impl DecodeJob {
    /// Run the decoder stack (or take its result from the cache) and return the page of
    /// frames the query asks for.
    ///
    /// When the run stops early the result says so in `truncated` / `truncation` and holds
    /// what was decoded up to that point. A result cut short by `control.max_frames` is
    /// cached as exactly that; a cancelled one is never cached, nor is one with many wire
    /// field traces.
    pub fn run(self, mut control: DecodeRunControl) -> Result<DecodeRunResult> {
        let cached = self
            .cache_key
            .as_ref()
            .and_then(|key| lock_cache(&self.cache).get(key, control.max_frames));
        let decode = match cached {
            Some(hit) => hit,
            None => {
                let mut stops = StageStops::default();
                let (frames, logs) = self.stage.run(&self.store, &mut control, &mut stops)?;
                let truncation = truncation_of(&stops, &control, &self.store);
                let decode = FullDecode {
                    frames: Arc::new(frames),
                    logs: Arc::new(logs),
                    native_frames: stops.native_frames,
                    truncation,
                };
                let cancelled = decode.truncation.as_ref().is_some_and(DecodeTruncation::is_cancelled);
                let keep = !cancelled && decode.is_cacheable();
                if let (Some(key), true) = (self.cache_key, keep) {
                    lock_cache(&self.cache).insert(DecodeCacheEntry {
                        key,
                        decode: decode.clone(),
                    });
                }
                decode
            }
        };
        Ok(page_of(&self.query, &self.store, &decode))
    }
}

/// Describe why a run stopped early: a native decoder stopped before the end of its
/// range, or a script stage was skipped because the run had been cancelled. (A script that
/// was already running when the cancel flag was set runs to its end; that result is
/// complete.)
fn truncation_of(
    stops: &StageStops,
    control: &DecodeRunControl,
    store: &CaptureStore,
) -> Option<DecodeTruncation> {
    let script_skipped = stops.script_skipped;
    let (reason, decoded_frames, decoded_until_sample, range_end_sample) = match &stops.stopped {
        Some(summary) => {
            let reason = match summary.stop_reason {
                StopReason::FrameLimit if !script_skipped => TRUNCATION_FRAME_LIMIT,
                _ => TRUNCATION_CANCELLED,
            };
            (reason, summary.frames_emitted, summary.position, summary.end_sample)
        }
        None if script_skipped => (
            TRUNCATION_CANCELLED,
            stops.native_frames,
            store.sample_count(),
            store.sample_count(),
        ),
        None => return None,
    };
    let message = if reason == TRUNCATION_FRAME_LIMIT {
        format!(
            "The decoder stopped at the frame cap of {} frames, at sample {decoded_until_sample} of a range that ends at {range_end_sample}. Frames and counts cover only that part. Decode the rest with `start_sample` set to {decoded_until_sample} or just before it, narrow the range, or raise `max_frames`.",
            control.max_frames.unwrap_or(decoded_frames),
        )
    } else {
        format!(
            "The decode was cancelled at sample {decoded_until_sample} of a range that ends at {range_end_sample}, after {decoded_frames} frames. Frames and counts cover only that part."
        )
    };
    Some(DecodeTruncation {
        reason: reason.to_string(),
        max_frames: control.max_frames,
        decoded_frames,
        decoded_until_sample,
        range_end_sample,
        message,
    })
}

/// A frame's fields as the JSON text a query is matched against. The wire trace is left out:
/// it is large, and its sample numbers and bit strings would match almost any number.
fn searchable_fields(frame: &DecodedFrame) -> String {
    let text = if TRACE_FIELDS.iter().any(|&k| frame.fields.contains_key(k)) {
        let fields: BTreeMap<&String, &Value> =
            frame.fields.iter().filter(|(id, _)| !TRACE_FIELDS.contains(&id.as_str())).collect();
        serde_json::to_string(&fields)
    } else {
        serde_json::to_string(&frame.fields)
    };
    text.unwrap_or_default()
}

#[derive(Default, Serialize)]
struct AddressStats {
    read: usize,
    write: usize,
    nack: usize,
    write_nack: usize,
}

fn bus_summary<'a>(id: &str, frames: impl Iterator<Item = &'a DecodedFrame>) -> Option<Value> {
    if !matches!(id, "i2c" | "spi" | "swd" | "onewire") { return None; }
    let mut issues = BTreeMap::<&str, usize>::new();
    let mut short_pulses = 0u64;
    let mut addresses = BTreeMap::<&str, AddressStats>::new();
    let mut current = None;
    let mut responses = BTreeMap::<&str, usize>::new();
    let mut rom_checks = 0usize;
    let mut narrow_phases = 0usize;
    for frame in frames {
        // SWD summaries mirror the phase diagnostics. Count each event once.
        if id == "swd" && frame.frame_type == "transaction" { continue; }
        if id == "swd" && frame.fields.contains_key("narrow_clock_sample") { narrow_phases += 1; }
        if id == "swd" && frame.frame_type == "ack" {
            if let Some(ack) = frame.fields.get("ack").and_then(Value::as_str) {
                *responses.entry(ack).or_default() += 1;
            }
        }
        if id == "onewire" && frame.fields.contains_key("crc_ok") { rom_checks += 1; }
        for issue in frame.fields.get("issues").and_then(Value::as_array).into_iter().flatten() {
            if let Some(code) = issue["code"].as_str() {
                // One SPI decode window has at most one clipped boundary at
                // each end. The transaction and its partial word both explain it.
                if id == "spi" && matches!(code, "alignment_unknown" | "range_end") {
                    issues.insert(code, 1);
                    continue;
                }
                if code == "single_sample_clock" {
                    short_pulses += issue["count"].as_u64().unwrap_or(1);
                }
                *issues.entry(code).or_default() += 1;
            }
        }
        match frame.frame_type.as_str() {
            "start" | "repeated_start" | "stop" => current = None,
            "address" => {
                // START bytes, Hs master codes and unresolved 10-bit prefixes
                // are bus events, not accesses to a 7-bit target.
                let prefix = matches!(frame.fields.get("raw").and_then(Value::as_u64), Some(0xf0..=0xf7));
                current = frame.fields.get("hex").and_then(Value::as_str)
                    .filter(|_| !prefix && !frame.fields.contains_key("special"));
                if let Some(address) = current {
                    let stats = addresses.entry(address).or_default();
                    if frame.fields["rw"] == "read" { stats.read += 1; } else { stats.write += 1; }
                    if frame.fields["ack"] == false { stats.nack += 1; }
                }
            }
            "data" if frame.fields.get("rw").is_some_and(|v| v == "write") && frame.fields["ack"] == false => {
                if let Some(address) = current { addresses.entry(address).or_default().write_nack += 1; }
            }
            _ => {}
        }
    }
    let mut summary = json!({"issues":issues});
    if short_pulses > 0 { summary["single_sample_clock_pulses"] = json!(short_pulses); }
    if narrow_phases > 0 { summary["narrow_clock_phases"] = json!(narrow_phases); }
    if id == "swd" { summary["acks"] = json!(responses); }
    if id == "onewire" { summary["rom_crc_checks"] = json!(rom_checks); }
    if id == "i2c" { summary["addresses"] = json!(addresses); }
    Some(summary)
}

/// Filter a full decode by the query's window, type, severity and text, and cut the page
/// it asks for.
fn page_of(query: &DecodeQuery, store: &CaptureStore, decode: &FullDecode) -> DecodeRunResult {
    let all_frames = &decode.frames;

    // Enforce sample window filtering uniformly (covers JS protocol decoders & HLAs too).
    let win_start = query.start_sample.unwrap_or(0);
    let win_end = query.end_sample.unwrap_or(u64::MAX);
    let windowed = query.start_sample.is_some() || query.end_sample.is_some();
    let in_window =
        |f: &DecodedFrame| !windowed || (f.end_sample > win_start && f.start_sample < win_end);

    // Type/severity rollups cover every frame in the window, before the
    // frame_type/severity/query filters and before pagination.
    let mut frame_type_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut severity_counts: BTreeMap<String, usize> = BTreeMap::new();
    for f in all_frames.iter().filter(|f| in_window(f)) {
        *frame_type_counts.entry(f.frame_type.clone()).or_insert(0) += 1;
        let sev_key = severity_label(f.severity).to_string();
        *severity_counts.entry(sev_key).or_insert(0) += 1;
    }

    // Keep ambiguity visible even when a compact response drops frame fields.
    // Read the resolved setting from the decoder, including boolean aliases.
    let uart_auto_baud = if query.decoder_id == "uart" {
        all_frames.iter().find(|frame| frame.frame_type != "unknown_option").and_then(|frame| {
            let fields = &frame.fields;
            Some(serde_json::json!({
                "baud": fields.get("baud")?,
                "baud_confidence": fields.get("baud_confidence")?,
                "baud_ambiguous": fields.get("baud_ambiguous").and_then(Value::as_bool).unwrap_or(false),
            }))
        })
    } else {
        None
    };

    let query_lower = query.query.as_deref().map(|q| q.to_ascii_lowercase());
    let filtered: Vec<&DecodedFrame> = all_frames
        .iter()
        .filter(|f| in_window(f))
        .filter(|f| {
            if let Some(ft) = query.frame_type.as_deref() {
                if f.frame_type != ft {
                    return false;
                }
            }
            if let Some(ref sevs) = query.severities {
                if !sevs.is_empty() && !sevs.contains(&f.severity) {
                    return false;
                }
            }
            if let Some(ref needle) = query_lower {
                let in_label = f.label.to_ascii_lowercase().contains(needle);
                let in_type = f.frame_type.to_ascii_lowercase().contains(needle);
                let in_fields = if in_label || in_type {
                    true
                } else {
                    searchable_fields(f).to_ascii_lowercase().contains(needle)
                };
                if !in_fields {
                    return false;
                }
            }
            true
        })
        .collect();

    // Protocol-aware UART reassembled text summary (capped at 4096 chars).
    let uart_text = if query.decoder_id == "uart" {
        let duplex = query.channels.contains_key("tx");
        let mut previews = [String::new(), String::new()];
        for f in &filtered {
            if previews[0].len() >= 4096 && (!duplex || previews[1].len() >= 4096) {
                break;
            }
            let buf = &mut previews[usize::from(f.row == 1)];
            if buf.len() >= 4096 { continue; }
            if f.frame_type == "data" {
                if let Some(v) = f.fields.get("value").and_then(Value::as_u64) {
                    if v <= 0x7F {
                        let b = v as u8;
                        if b.is_ascii_graphic() || matches!(b, b' ' | b'\r' | b'\n' | b'\t') {
                            buf.push(b as char);
                        } else {
                            buf.push('.');
                        }
                    }
                }
            }
        }
        let [rx, tx] = previews;
        if rx.is_empty() && tx.is_empty() {
            None
        } else if duplex {
            Some(format!("RX: {rx}\nTX: {tx}"))
        } else {
            Some(rx)
        }
    } else {
        None
    };

    let total_frames = filtered.len();
    let page: Vec<DecodedFrame> = filtered
        .into_iter()
        .skip(query.offset)
        .take(query.limit)
        .cloned()
        .collect();
    let returned_frames = page.len();
    let has_more = query.offset.saturating_add(returned_frames) < total_frames;

    DecodeRunResult {
        decoder_id: query.decoder_id.clone(),
        sample_rate: store.sample_rate(),
        total_frames,
        returned_frames,
        offset: query.offset,
        has_more,
        frame_type_counts,
        severity_counts,
        uart_text,
        uart_auto_baud,
        bus_summary: bus_summary(&query.decoder_id, all_frames.iter().filter(|f| in_window(f))),
        truncated: decode.truncation.is_some(),
        truncation: decode.truncation.clone(),
        frames: page,
        logs: decode.logs.as_ref().clone(),
    }
}

/// An export that is ready to run, detached from the [`SessionEngine`] it was prepared by
/// (see [`SessionEngine::prepare_export`]).
pub struct ExportJob {
    decode: DecodeJob,
    path: PathBuf,
    format: String,
    overwrite: bool,
}

impl ExportJob {
    /// Decode and write the file. Returns `None`, having written nothing, when the decode
    /// was cancelled. A decode cut short by `control.max_frames` is still exported, and the
    /// returned summary says so (`truncated`, `truncation`).
    pub fn run(self, control: DecodeRunControl) -> Result<Option<Value>> {
        let cancel = control.cancel.clone();
        let res = self.decode.run(control)?;
        // Also when the decode itself got to its end (from the cache, or in a script
        // that could not be stopped): a cancelled export writes nothing.
        let cancelled = res.truncation.as_ref().is_some_and(DecodeTruncation::is_cancelled)
            || cancel.is_some_and(|flag| flag.load(Ordering::Relaxed));
        if cancelled {
            return Ok(None);
        }
        let format = self.format.as_str();
        let us_per_sample = 1_000_000.0 / res.sample_rate.max(1) as f64;
        let path_ref = self.path.as_path();
        if let Some(parent) = path_ref.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }

        let content = match format.to_ascii_lowercase().as_str() {
            "json" => serde_json::to_string_pretty(&res)
                .map_err(|e| SessionError::InvalidRequest(e.to_string()))?,
            "csv" => {
                let mut out = String::from(
                    "start_sample,end_sample,start_us,end_us,frame_type,severity,row,label,fields_json\n",
                );
                for f in &res.frames {
                    let fields_str = serde_json::to_string(&f.fields).unwrap_or_default();
                    out.push_str(&format!(
                        "{},{},{:.3},{:.3},{},{},{},{},{}\n",
                        f.start_sample,
                        f.end_sample,
                        f.start_sample as f64 * us_per_sample,
                        f.end_sample as f64 * us_per_sample,
                        csv_escape(&f.frame_type),
                        severity_label(f.severity),
                        f.row,
                        csv_escape(&f.label),
                        csv_escape(&fields_str),
                    ));
                }
                out
            }
            "md" | "markdown" => {
                let mut out = format!(
                    "# Decoded Frames (`{}`)\n\nTotal frames: {}\n\n| Start | End | Start (us) | Type | Severity | Label |\n|---:|---:|---:|---|---|---|\n",
                    res.decoder_id, res.total_frames
                );
                if let Some(truncation) = &res.truncation {
                    out = out.replacen(
                        "\n\n|",
                        &format!("\n\n**Truncated:** {}\n\n|", truncation.message),
                        1,
                    );
                }
                for f in &res.frames {
                    let safe_label = f.label.replace('|', "\\|");
                    out.push_str(&format!(
                        "| {} | {} | {:.3} | `{}` | {} | {} |\n",
                        f.start_sample,
                        f.end_sample,
                        f.start_sample as f64 * us_per_sample,
                        f.frame_type,
                        severity_label(f.severity),
                        safe_label,
                    ));
                }
                out
            }
            other => {
                return Err(SessionError::InvalidRequest(format!(
                    "unsupported export_decoded format '{other}' (expected csv, json, or md)"
                )))
            }
        };

        let reservation = NewFileReservation::acquire(path_ref, self.overwrite)?;
        std::fs::write(path_ref, content.as_bytes())?;
        reservation.commit();
        let mut summary = json!({
            "exported": path_ref.to_string_lossy(),
            "format": format.to_ascii_lowercase(),
            "decoder_id": res.decoder_id,
            "total_frames": res.total_frames,
            "exported_frames": res.returned_frames,
            "bytes_written": content.len(),
        });
        if let Some(truncation) = &res.truncation {
            summary["truncated"] = json!(true);
            summary["truncation"] = json!(truncation);
        }
        Ok(Some(summary))
    }
}

/// Lower-case a capture export format name, rejecting ones
/// [`SessionEngine::save_active`] cannot write.
pub fn normalize_export_format(format: &str) -> Result<String> {
    let format = format.to_ascii_lowercase();
    if matches!(format.as_str(), "sr" | "sigrok" | "vcd" | "csv") {
        Ok(format)
    } else {
        Err(SessionError::InvalidRequest(format!(
            "unsupported export format '{format}' (expected sr, vcd, or csv)"
        )))
    }
}

/// Guard for writing an output file without clobbering an existing one.
///
/// With `overwrite == false`, [`NewFileReservation::acquire`] creates the destination with
/// `create_new`, which fails atomically if anything (file, directory, symlink) is already
/// there. The writer then fills that empty file. If the write fails before
/// [`NewFileReservation::commit`], the placeholder this guard created is removed again so a
/// failed save leaves nothing behind. With `overwrite == true` the guard does nothing.
struct NewFileReservation {
    created: Option<std::path::PathBuf>,
}

impl NewFileReservation {
    fn acquire(path: &Path, overwrite: bool) -> Result<Self> {
        if overwrite {
            return Ok(Self { created: None });
        }
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
        {
            Ok(_) => Ok(Self {
                created: Some(path.to_path_buf()),
            }),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                Err(SessionError::FileExists(path.to_path_buf()))
            }
            Err(e) => Err(SessionError::Io(e)),
        }
    }

    fn commit(mut self) {
        self.created = None;
    }
}

impl Drop for NewFileReservation {
    fn drop(&mut self) {
        if let Some(path) = self.created.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn normalize_slot_name(slot: &str) -> Result<String> {
    let trimmed = slot.trim();
    if trimmed.is_empty() {
        return Err(SessionError::InvalidRequest(
            "capture slot name cannot be empty".into(),
        ));
    }
    Ok(trimmed.to_string())
}

pub fn severity_label(s: FrameSeverity) -> &'static str {
    match s {
        FrameSeverity::Normal => "normal",
        FrameSeverity::Info => "info",
        FrameSeverity::Warning => "warning",
        FrameSeverity::Error => "error",
    }
}

pub fn parse_severity(s: &str) -> std::result::Result<FrameSeverity, String> {
    match s.to_ascii_lowercase().as_str() {
        "normal" => Ok(FrameSeverity::Normal),
        "info" => Ok(FrameSeverity::Info),
        "warning" | "warn" => Ok(FrameSeverity::Warning),
        "error" => Ok(FrameSeverity::Error),
        other => Err(format!(
            "invalid severity '{other}' (expected normal, info, warning, or error)"
        )),
    }
}

fn csv_escape(s: &str) -> String {
    if s.contains(',') || s.contains('"') || s.contains('\n') || s.contains('\r') {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_string()
    }
}

#[test]
fn i2c_bus_codes_are_not_target_addresses() {
    let address = DecodedFrame::new(0, 1, "address", "General Call")
        .with_field("hex", "0x00")
        .with_field("rw", "write")
        .with_field("ack", true);
    let frames = [
        address.clone().with_field("special", "START byte").with_field("raw", 1),
        address.clone().with_field("hex", "0x78").with_field("raw", 0xf1),
        address,
    ];
    let summary = bus_summary("i2c", frames.iter()).unwrap();
    assert_eq!(summary["addresses"].as_object().unwrap().len(), 1);
    assert_eq!(summary["addresses"]["0x00"]["write"], 1);
}

#[test]
fn swd_and_rom_summaries_count_wire_events_once() {
    let ack = DecodedFrame::new(8, 10, "ack", "WAIT")
        .with_field("ack", "WAIT").with_field("issues", json!([{"code":"wait"}]));
    let transaction = DecodedFrame::new(0, 10, "transaction", "AP: WAIT")
        .with_field("issues", json!([{"code":"wait"}]));
    assert_eq!(bus_summary("swd", [&transaction, &ack].into_iter()).unwrap(),
        json!({"acks":{"WAIT":1},"issues":{"wait":1}}));
    let rom = DecodedFrame::new(10, 20, "data", "CRC ERR")
        .with_field("crc_ok", false).with_field("issues", json!([{"code":"rom_crc"}]));
    assert_eq!(bus_summary("onewire", [&rom].into_iter()).unwrap(),
        json!({"rom_crc_checks":1,"issues":{"rom_crc":1}}));
}
