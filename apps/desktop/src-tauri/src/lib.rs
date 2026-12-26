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
mod recovery;
mod telemetry;
use bus_badger_decoders::{DecodeControl, DecodeRequest, DecoderMeta, DecoderRegistry, StopReason};
use bus_badger_driver_api::{
    CaptureConfig, CaptureMode, CaptureProgress, DeviceInfo, DriverRegistry,
};
use bus_badger_script_runtime::{ScriptDecoder, ScriptDiagnostic};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::hash_map::DefaultHasher;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs::OpenOptions;
use std::hash::{Hash, Hasher};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Emitter, Manager, State};
use tauri_plugin_dialog::DialogExt;
use tokio::task::JoinHandle;

const MAX_DESKTOP_LOG_BYTES: u64 = 2 * 1024 * 1024;
/// Upper bound on frames returned from a single native decode in the desktop backend.
/// Matches `script-runtime`'s 250k frame cap so IPC and the webview stay responsive.
pub const DESKTOP_MAX_DECODE_FRAMES: usize = 250_000;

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

type SharedStore = Arc<RwLock<CaptureStore>>;

/// Upper bound on decoded frames kept per session for parent-chain reuse. Results larger
/// than this are simply re-decoded on demand instead of being pinned in memory.
const FRAME_CACHE_MAX_FRAMES: usize = 2_000_000;

/// Per-session cache of decoded frames keyed by a hash of the full decode recipe
/// (decoder or script source, channel map, options and the parent recipe). Stacked
/// analyzers look their parent's output up here instead of decoding it again.
#[derive(Default)]
struct FrameCache {
    entries: HashMap<String, Arc<Vec<DecodedFrame>>>,
    order: VecDeque<String>,
    total_frames: usize,
}

impl FrameCache {
    fn get(&self, key: &str) -> Option<Arc<Vec<DecodedFrame>>> {
        self.entries.get(key).cloned()
    }

    fn insert(&mut self, key: String, frames: Arc<Vec<DecodedFrame>>) {
        if frames.len() > FRAME_CACHE_MAX_FRAMES {
            return;
        }
        if let Some(prev) = self.entries.remove(&key) {
            self.total_frames = self.total_frames.saturating_sub(prev.len());
            self.order.retain(|k| k != &key);
        }
        self.total_frames += frames.len();
        self.entries.insert(key.clone(), frames);
        self.order.push_back(key);
        while self.total_frames > FRAME_CACHE_MAX_FRAMES {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if let Some(evicted) = self.entries.remove(&oldest) {
                self.total_frames = self.total_frames.saturating_sub(evicted.len());
            }
        }
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.len()
    }
}

/// Backend state for one capture tab.
struct SessionSlot {
    /// The capture the tab currently owns: decoders, save and export all read this.
    committed: Option<SharedStore>,
    /// Store being filled by an in-flight acquisition. Waveform queries switch to it as
    /// soon as it holds samples; it only replaces `committed` when the capture succeeds.
    live: Option<LiveCapture>,
    /// Decoded-frame cache for `committed`. Replaced wholesale whenever `committed` is.
    frames: Arc<Mutex<FrameCache>>,
}

#[derive(Clone)]
struct LiveCapture {
    store: SharedStore,
    /// Sticky: set once the acquisition has produced samples. Drivers move the data out
    /// of the shared store while they finalize, so "currently non-empty" is not enough to
    /// keep the waveform on the new acquisition until it is committed.
    has_data: Arc<AtomicBool>,
}

struct WatchEntry {
    handle: JoinHandle<()>,
    path: PathBuf,
}

/// Paths the user explicitly chose in a native dialog during this run. The text/binary
/// file commands refuse everything else, so the webview cannot read or write arbitrary
/// files even if it is tricked into asking.
#[derive(Default)]
struct PathGrants {
    read: HashSet<PathBuf>,
    write: HashSet<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PathAccess {
    Read,
    Write,
}

/// Prefix of the error returned when a file command is called with a path the user did
/// not pick. The frontend matches on it to fall back to a save dialog.
const PATH_NOT_ALLOWED_PREFIX: &str = "PATH_NOT_ALLOWED:";

/// Prefix of the error returned instead of saving over a file that was only partly loaded.
const PARTIAL_SOURCE_PREFIX: &str = "PARTIAL_SOURCE:";
/// Prefix of the error returned instead of saving over what was saved from another open tab.
const SHARED_TARGET_PREFIX: &str = "SHARED_TARGET:";

/// A file that holds more than was loaded from it.
struct PartialSource {
    path: PathBuf,
    /// The file itself, which stays recognisable when it is renamed or reached through a hard
    /// link. Keeping it open also keeps the system from giving its identity to a new file.
    file: Option<same_file::Handle>,
}

impl PartialSource {
    /// Call before loading, so this is the file the data comes from.
    fn new(path: &Path) -> Result<Self, String> {
        Ok(Self {
            path: normalize_user_path(path)?,
            file: same_file::Handle::from_path(path).ok(),
        })
    }

    /// The source as recorded by an earlier run. It may not be reachable right now, e.g. on a
    /// drive that is not connected, but it can come back.
    fn from_backup(path: PathBuf) -> Self {
        Self {
            file: same_file::Handle::from_path(&path).ok(),
            path,
        }
    }

    fn is(&self, target: &Path) -> Result<bool, String> {
        if self.path == normalize_user_path(target)? {
            return Ok(true);
        }
        Ok(match &self.file {
            Some(file) => same_file::Handle::from_path(target).is_ok_and(|target| target == *file),
            None => same_file::is_same_file(&self.path, target).unwrap_or(false),
        })
    }
}

/// A requested capture that has not ended yet.
struct ActiveCapture {
    /// The frontend's id for this one acquisition, so a late Stop cannot hit the next.
    capture_id: Option<String>,
    cancel: Arc<AtomicBool>,
}

/// Resolve a user-supplied path to the form grants are stored in: absolute, with the
/// parent directory canonicalized (the file itself may not exist yet for a save).
fn normalize_user_path(path: &Path) -> Result<PathBuf, String> {
    if !path.is_absolute() {
        return Err(format!("path '{}' must be absolute", path.display()));
    }
    if let Ok(full) = std::fs::canonicalize(path) {
        return Ok(full);
    }
    let file_name = path
        .file_name()
        .ok_or_else(|| format!("path '{}' has no file name", path.display()))?;
    let parent = path
        .parent()
        .ok_or_else(|| format!("path '{}' has no parent directory", path.display()))?;
    let parent = std::fs::canonicalize(parent)
        .map_err(|e| format!("cannot resolve directory of '{}': {e}", path.display()))?;
    Ok(parent.join(file_name))
}

pub struct DesktopState {
    telemetry: Arc<telemetry::TelemetryManager>,
    drivers: DriverRegistry,
    decoders: Arc<DecoderRegistry>,
    sessions: RwLock<HashMap<String, SessionSlot>>,
    scripts: Arc<Mutex<HashMap<String, ScriptDecoder>>>,
    /// JS file watchers keyed by `(session_id, analyzer_id)` so closing a tab can stop
    /// exactly its own watchers.
    watchers: Mutex<HashMap<(String, String), WatchEntry>>,
    active_captures: Mutex<HashMap<String, ActiveCapture>>,
    active_decodes: Mutex<HashMap<(String, String), Arc<AtomicBool>>>,
    path_grants: Mutex<PathGrants>,
    /// Files that hold more than could be loaded from them (analog channels, ...), by the
    /// session showing them. That session must never save over its file.
    partial_sources: Mutex<HashMap<String, PartialSource>>,
    hardware_lock: tokio::sync::Mutex<()>,
    recovery: Arc<recovery::RecoveryStore>,
}

impl Default for DesktopState {
    fn default() -> Self {
        Self::new()
    }
}

impl DesktopState {
    pub fn new() -> Self {
        Self::with_drivers(bus_badger_drivers::default_registry())
    }

    fn with_drivers(drivers: DriverRegistry) -> Self {
        // Best-effort cleanup of any orphaned temporary spool files left behind by a prior crash.
        cleanup_stale_spool_files();
        let telemetry = TELEMETRY_MANAGER
            .get_or_init(|| Arc::new(telemetry::TelemetryManager::new()))
            .clone();
        Self {
            telemetry,
            drivers,
            decoders: Arc::new(bus_badger_decoders::default_registry()),
            sessions: RwLock::new(HashMap::new()),
            scripts: Arc::new(Mutex::new(HashMap::new())),
            watchers: Mutex::new(HashMap::new()),
            active_captures: Mutex::new(HashMap::new()),
            active_decodes: Mutex::new(HashMap::new()),
            path_grants: Mutex::new(PathGrants::default()),
            partial_sources: Mutex::new(HashMap::new()),
            hardware_lock: tokio::sync::Mutex::new(()),
            recovery: Arc::new(recovery::RecoveryStore::new(recovery::default_recovery_dir())),
        }
    }

    /// The committed capture of a session (what decoders, save and export operate on).
    fn get_session(&self, session_id: &str) -> Result<SharedStore, String> {
        let sessions = self
            .sessions
            .read()
            .map_err(|_| "session lock poisoned".to_string())?;
        sessions
            .get(session_id)
            .and_then(|slot| slot.committed.clone())
            .ok_or_else(|| format!("unknown session '{session_id}'"))
    }

    /// The committed capture together with its decoded-frame cache.
    fn get_session_with_cache(
        &self,
        session_id: &str,
    ) -> Result<(SharedStore, Arc<Mutex<FrameCache>>), String> {
        let sessions = self
            .sessions
            .read()
            .map_err(|_| "session lock poisoned".to_string())?;
        let slot = sessions
            .get(session_id)
            .ok_or_else(|| format!("unknown session '{session_id}'"))?;
        let store = slot
            .committed
            .clone()
            .ok_or_else(|| format!("unknown session '{session_id}'"))?;
        Ok((store, Arc::clone(&slot.frames)))
    }

    /// The store the waveform should display: the in-flight acquisition once it has
    /// samples, otherwise the committed capture.
    fn get_view_session(&self, session_id: &str) -> Result<SharedStore, String> {
        let (committed, live) = {
            let sessions = self
                .sessions
                .read()
                .map_err(|_| "session lock poisoned".to_string())?;
            let slot = sessions
                .get(session_id)
                .ok_or_else(|| format!("unknown session '{session_id}'"))?;
            (slot.committed.clone(), slot.live.clone())
        };
        if let Some(live) = live {
            if !live.has_data.load(Ordering::Relaxed) {
                let has_samples = live
                    .store
                    .read()
                    .map(|s| s.sample_count() > 0)
                    .unwrap_or(false);
                if has_samples {
                    live.has_data.store(true, Ordering::Relaxed);
                }
            }
            if live.has_data.load(Ordering::Relaxed) || committed.is_none() {
                return Ok(live.store);
            }
        }
        committed.ok_or_else(|| format!("unknown session '{session_id}'"))
    }

    /// Install `store` as the session's capture, discarding any previous capture, any
    /// in-flight acquisition and all cached decoder output.
    fn insert_session(&self, session_id: String, store: CaptureStore) -> Result<(), String> {
        let mut sessions = self
            .sessions
            .write()
            .map_err(|_| "session lock poisoned".to_string())?;
        sessions.insert(
            session_id,
            SessionSlot {
                committed: Some(Arc::new(RwLock::new(store))),
                live: None,
                frames: Arc::new(Mutex::new(FrameCache::default())),
            },
        );
        Ok(())
    }

    /// Publish `live` as the session's in-flight acquisition without touching the
    /// capture the tab already holds.
    fn begin_live_capture(
        &self,
        session_id: &str,
        live: SharedStore,
    ) -> Result<Arc<AtomicBool>, String> {
        let has_data = Arc::new(AtomicBool::new(false));
        let live = LiveCapture {
            store: live,
            has_data: Arc::clone(&has_data),
        };
        let mut sessions = self
            .sessions
            .write()
            .map_err(|_| "session lock poisoned".to_string())?;
        match sessions.get_mut(session_id) {
            Some(slot) => slot.live = Some(live),
            None => {
                sessions.insert(
                    session_id.to_string(),
                    SessionSlot {
                        committed: None,
                        live: Some(live),
                        frames: Arc::new(Mutex::new(FrameCache::default())),
                    },
                );
            }
        }
        Ok(has_data)
    }

    /// End the acquisition that published `live`. With `Some(store)` the new capture
    /// replaces the committed one; with `None` the previous capture simply stays in
    /// place. Returns `false` (and changes nothing) when the session was closed or a
    /// newer acquisition took over in the meantime.
    fn finish_live_capture(
        &self,
        session_id: &str,
        live: &SharedStore,
        result: Option<CaptureStore>,
    ) -> Result<bool, String> {
        let mut sessions = self
            .sessions
            .write()
            .map_err(|_| "session lock poisoned".to_string())?;
        let Some(slot) = sessions.get_mut(session_id) else {
            return Ok(false);
        };
        let owns_slot = slot
            .live
            .as_ref()
            .map(|current| Arc::ptr_eq(&current.store, live))
            .unwrap_or(false);
        if !owns_slot {
            return Ok(false);
        }
        slot.live = None;
        match result {
            Some(store) => {
                slot.committed = Some(Arc::new(RwLock::new(store)));
                slot.frames = Arc::new(Mutex::new(FrameCache::default()));
            }
            None => {
                if slot.committed.is_none() {
                    sessions.remove(session_id);
                }
            }
        }
        Ok(true)
    }

    fn begin_decode(&self, session_id: &str, analyzer_id: &str) -> Arc<AtomicBool> {
        let flag = Arc::new(AtomicBool::new(false));
        if let Ok(mut map) = self.active_decodes.lock() {
            if let Some(prev) = map.insert(
                (session_id.to_string(), analyzer_id.to_string()),
                Arc::clone(&flag),
            ) {
                if !analyzer_id.is_empty() {
                    prev.store(true, Ordering::Relaxed);
                }
            }
        }
        flag
    }

    fn finish_decode(&self, session_id: &str, analyzer_id: &str, flag: &Arc<AtomicBool>) {
        if let Ok(mut map) = self.active_decodes.lock() {
            let key = (session_id.to_string(), analyzer_id.to_string());
            if map.get(&key).is_some_and(|cur| Arc::ptr_eq(cur, flag)) {
                map.remove(&key);
            }
        }
    }

    /// Signal cancellation to an in-flight native decode for `session_id`, or to all
    /// decodes in that session when `analyzer_id` is `None` or empty. Returns the number
    /// of active decodes signalled.
    pub fn cancel_decode(&self, session_id: &str, analyzer_id: Option<&str>) -> usize {
        let Ok(map) = self.active_decodes.lock() else {
            return 0;
        };
        match analyzer_id.filter(|aid| !aid.is_empty()) {
            Some(aid) => {
                if let Some(flag) = map.get(&(session_id.to_string(), aid.to_string())) {
                    flag.store(true, Ordering::Relaxed);
                    1
                } else {
                    0
                }
            }
            None => {
                let mut count = 0;
                for ((sid, _), flag) in map.iter() {
                    if sid == session_id {
                        flag.store(true, Ordering::Relaxed);
                        count += 1;
                    }
                }
                count
            }
        }
    }

    /// Release everything a closed tab held: its capture stores (and their disk spool),
    /// cached frames, any in-flight capture or decode cancel tokens, and its JS file watchers.
    /// Returns whether the session existed.
    pub fn close_session(&self, session_id: &str) -> bool {
        if let Ok(mut map) = self.active_captures.lock() {
            if let Some(active) = map.remove(session_id) {
                active.cancel.store(true, Ordering::Relaxed);
            }
        }
        self.cancel_decode(session_id, None);
        if let Ok(mut sources) = self.partial_sources.lock() {
            sources.remove(session_id);
        }
        if let Ok(mut watchers) = self.watchers.lock() {
            watchers.retain(|(sid, _), entry| {
                if sid == session_id {
                    entry.handle.abort();
                    false
                } else {
                    true
                }
            });
        }
        self.sessions
            .write()
            .map(|mut sessions| sessions.remove(session_id).is_some())
            .unwrap_or(false)
    }

    fn protect_partial_source(&self, session_id: &str, source: PartialSource) -> Result<(), String> {
        self.partial_sources
            .lock()
            .map_err(|_| "partial source lock poisoned".to_string())?
            .insert(session_id.to_string(), source);
        Ok(())
    }

    /// Refuse to replace the file a session was only partly loaded from, whatever spelling
    /// or link it is reached through, or one of `others`: files saved from other open tabs.
    fn check_save_target(
        &self,
        session_id: &str,
        target: &Path,
        others: &[String],
    ) -> Result<(), String> {
        let sources = self
            .partial_sources
            .lock()
            .map_err(|_| "partial source lock poisoned".to_string())?;
        if let Some(source) = sources.get(session_id) {
            if source.is(target)? {
                return Err(format!(
                    "{PARTIAL_SOURCE_PREFIX} '{}' holds data that was not loaded",
                    target.display()
                ));
            }
        }
        let normalized = normalize_user_path(target)?;
        let shared = others.iter().map(Path::new).any(|other| {
            normalize_user_path(other).is_ok_and(|other| other == normalized)
                || same_file::is_same_file(other, target).unwrap_or(false)
        });
        if shared {
            return Err(format!(
                "{SHARED_TARGET_PREFIX} '{}' was saved from another open tab",
                target.display()
            ));
        }
        Ok(())
    }

    fn grant_path(&self, path: &Path, read: bool, write: bool) {
        let Ok(normalized) = normalize_user_path(path) else {
            return;
        };
        if let Ok(mut grants) = self.path_grants.lock() {
            if read {
                grants.read.insert(normalized.clone());
            }
            if write {
                grants.write.insert(normalized);
            }
        }
    }

    /// Resolve `path` and confirm the user granted `access` to it through a dialog
    /// (reads are also allowed for files currently registered with the JS watcher).
    fn check_path(&self, path: &str, access: PathAccess) -> Result<PathBuf, String> {
        let denied = || {
            format!(
                "{PATH_NOT_ALLOWED_PREFIX} '{path}' was not chosen in a file dialog during this session"
            )
        };
        let normalized = normalize_user_path(Path::new(path)).map_err(|_| denied())?;
        let granted = self
            .path_grants
            .lock()
            .map(|grants| match access {
                PathAccess::Read => grants.read.contains(&normalized),
                PathAccess::Write => grants.write.contains(&normalized),
            })
            .unwrap_or(false);
        if granted {
            return Ok(normalized);
        }
        if access == PathAccess::Read {
            let watched = self
                .watchers
                .lock()
                .map(|watchers| watchers.values().any(|entry| entry.path == normalized))
                .unwrap_or(false);
            if watched {
                return Ok(normalized);
            }
        }
        Err(denied())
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

/// Decoded frames shared between the per-session cache and an IPC response without
/// copying the vector.
#[derive(Debug, Clone)]
pub struct SharedFrames(Arc<Vec<DecodedFrame>>);

impl Serialize for SharedFrames {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.as_slice().serialize(serializer)
    }
}

impl std::ops::Deref for SharedFrames {
    type Target = [DecodedFrame];

    fn deref(&self) -> &Self::Target {
        self.0.as_slice()
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct NativeDecodeResponse {
    pub frames: SharedFrames,
    pub elapsed_ms: f64,
    pub truncated: bool,
    pub stop_reason: Option<&'static str>,
    pub cancelled: bool,
    pub max_frames: usize,
    pub position_sample: u64,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum UpstreamKind {
    Native,
    Script,
}

/// One analyzer in the parent chain the UI configured for a stacked script: either a
/// native decoder or another script (raw JS protocol decoder or HLA) with its own parent.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpstreamNode {
    pub analyzer_id: String,
    pub kind: UpstreamKind,
    #[serde(default)]
    pub decoder_id: Option<String>,
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub channels: BTreeMap<String, usize>,
    #[serde(default)]
    pub options: BTreeMap<String, Value>,
    #[serde(default)]
    pub parent: Option<Box<UpstreamNode>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScriptDecodeRequest {
    pub session_id: String,
    /// UI id of the analyzer being run (used for stacking-cycle detection).
    #[serde(default)]
    pub analyzer_id: String,
    pub source: String,
    #[serde(default)]
    pub channels: BTreeMap<String, usize>,
    #[serde(default)]
    pub options: BTreeMap<String, Value>,
    /// The parent analyzer chosen in the UI, with its own ancestors. `None` runs the
    /// script with no upstream frames.
    #[serde(default)]
    pub parent: Option<UpstreamNode>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ScriptDecodeResponse {
    pub ok: bool,
    pub frames: SharedFrames,
    pub logs: Vec<String>,
    /// Number of frames the parent chain supplied as `ctx.frames`.
    pub upstream_frame_count: usize,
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
        warnings: store
            .load_warnings()
            .iter()
            .map(ToString::to_string)
            .collect(),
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
fn stop_capture(
    state: State<'_, DesktopState>,
    session_id: String,
    capture_id: Option<String>,
) -> bool {
    stop_capture_core(&state, &session_id, capture_id.as_deref())
}

/// Stop the capture of `session_id`, or every capture if that is empty. With a `capture_id`,
/// only that acquisition: commands may arrive in another order than they were sent.
fn stop_capture_core(state: &DesktopState, session_id: &str, capture_id: Option<&str>) -> bool {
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
const CAPTURE_CANCELLED: &str = "Capture cancelled by user";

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

type CaptureProgressSink = Arc<dyn Fn(CaptureProgressEvent) + Send + Sync>;

/// Close a tab's backend session: cancels any in-flight capture, stops the tab's JS file
/// watchers and frees its capture stores and cached decoder output.
#[tauri::command]
fn close_session(state: State<'_, DesktopState>, session_id: String) -> bool {
    let existed = state.close_session(&session_id);
    append_desktop_log(
        "INFO",
        "backend:close_session",
        &format!("session={session_id} existed={existed}"),
    );
    existed
}

#[tauri::command]
async fn run_capture(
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
async fn run_capture_core(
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

/// Load and index a `.sr` file, reporting progress for `session_id`.
fn read_sr_file(
    app: &AppHandle,
    session_id: &str,
    path: &Path,
) -> Result<(CaptureStore, Option<String>), String> {
    let mut chunks_total = 0usize;
    let (mut store, session_json) = load_sr_with_session_progress(path, |p| {
        chunks_total = p.chunks_total;
        emit_sr_progress(app, session_id, p);
    })
    .map_err(|e| e.to_string())?;
    let emit_phase = |phase: &str, percent: u8| {
        let _ = app.emit(
            "sr-load-progress",
            SrLoadProgressEvent {
                session_id: session_id.to_string(),
                phase: phase.to_string(),
                chunks_done: chunks_total,
                chunks_total,
                percent,
            },
        );
    };
    emit_phase("indexing", 84);
    store.build_pyramids();
    emit_phase("done", 100);
    Ok((store, session_json))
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
    let source = PartialSource::new(Path::new(&path));
    let (store, info) = log_err(
        "backend:load_sr_file",
        tokio::task::spawn_blocking(move || -> Result<_, String> {
            let (store, session_json) = read_sr_file(&app_clone, &sid_clone, Path::new(&path))?;
            let info = summarize_capture(sid_clone, &store, session_json);
            Ok((store, info))
        })
        .await
        .map_err(|e| format!("load_sr_file worker failed: {e}"))
        .and_then(|r| r),
    )?;
    let partly_loaded = !info.warnings.is_empty();
    if partly_loaded {
        log_err(
            "backend:load_sr_file",
            source.and_then(|source| state.protect_partial_source(&session_id, source)),
        )?;
    }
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

/// Rename a channel in the session's committed capture.
///
/// Runs on a blocking worker: taking the store's write lock can wait behind a long decode
/// or save holding the read lock, and that wait must never happen on the main thread.
#[tauri::command]
async fn rename_channel(
    state: State<'_, DesktopState>,
    session_id: String,
    channel: usize,
    name: String,
) -> Result<(), String> {
    rename_channel_core(&state, session_id, channel, name).await
}

async fn rename_channel_core(
    state: &DesktopState,
    session_id: String,
    channel: usize,
    name: String,
) -> Result<(), String> {
    // A tab that has not captured anything yet has no backend session; the name then
    // lives only in the frontend until the first capture.
    let Ok(session) = state.get_session(&session_id) else {
        return Ok(());
    };
    let recovery = Arc::clone(&state.recovery);
    tokio::task::spawn_blocking(move || {
        let _turn = recovery.yield_to_writer(&session);
        let mut store = session
            .write()
            .map_err(|_| "session lock poisoned".to_string())?;
        store
            .set_channel_name(channel, name)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| format!("rename_channel worker failed: {e}"))?
}

#[tauri::command]
async fn save_sr_file(
    state: State<'_, DesktopState>,
    session_id: String,
    path: String,
    session_json: Option<String>,
    other_saved_paths: Vec<String>,
) -> Result<(), String> {
    let session = log_err("backend:save_sr_file", state.get_session(&session_id))?;
    state.check_save_target(&session_id, Path::new(&path), &other_saved_paths)?;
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

/// Keep the unsaved capture of a tab, with its annotations, in case the app does not get to
/// save it.
#[tauri::command]
async fn back_up_capture(
    state: State<'_, DesktopState>,
    session_id: String,
    title: String,
    session_json: String,
) -> Result<(), String> {
    back_up_capture_core(&state, session_id, title, session_json).await
}

async fn back_up_capture_core(
    state: &DesktopState,
    session_id: String,
    title: String,
    session_json: String,
) -> Result<(), String> {
    let store = state.get_session(&session_id)?;
    let partial_source = state
        .partial_sources
        .lock()
        .ok()
        .and_then(|sources| Some(sources.get(&session_id)?.path.clone()));
    let snapshot = recovery::Snapshot {
        title,
        session_json,
        partial_source,
    };
    let recovery = Arc::clone(&state.recovery);
    tokio::task::spawn_blocking(move || recovery.back_up(&session_id, &store, snapshot))
        .await
        .map_err(|e| format!("backup worker failed: {e}"))?
}

/// The capture was saved or its tab closed on purpose.
#[tauri::command]
async fn delete_capture_backup(
    state: State<'_, DesktopState>,
    session_id: String,
) -> Result<(), String> {
    let recovery = Arc::clone(&state.recovery);
    tokio::task::spawn_blocking(move || recovery.forget(&session_id))
        .await
        .map_err(|e| format!("backup worker failed: {e}"))?
}

/// Unsaved captures of earlier runs. Only for a UI that has just started and has no tabs.
#[tauri::command]
async fn list_recoverable_captures(
    state: State<'_, DesktopState>,
) -> Result<Vec<recovery::RecoverableCapture>, String> {
    let recovery = Arc::clone(&state.recovery);
    let offered = tokio::task::spawn_blocking(move || recovery.offer())
        .await
        .map_err(|e| format!("backup worker failed: {e}"))
        .and_then(|r| r);
    let (captures, ownerless) = log_err("backend:list_recoverable_captures", offered)?;
    for session_id in ownerless {
        state.close_session(&session_id);
    }
    Ok(captures)
}

/// Load an offered capture as `session_id`. Its backup is kept until that tab is saved.
#[tauri::command]
async fn restore_capture(
    app: AppHandle,
    state: State<'_, DesktopState>,
    id: String,
    session_id: String,
) -> Result<CaptureSessionInfo, String> {
    let restored = restore_capture_core(&state, &id, &session_id, move |session_id, path| {
        read_sr_file(&app, session_id, path).map(|(store, _)| store)
    })
    .await;
    log_err("backend:restore_capture", restored)
}

async fn restore_capture_core(
    state: &DesktopState,
    id: &str,
    session_id: &str,
    read: impl FnOnce(&str, &Path) -> Result<CaptureStore, String> + Send + 'static,
) -> Result<CaptureSessionInfo, String> {
    // Asking the recovery store may have to wait for a backup that is being written.
    let recovery = Arc::clone(&state.recovery);
    let (offer, sid) = (id.to_string(), session_id.to_string());
    let (store, info, partial_source) = tokio::task::spawn_blocking(move || -> Result<_, String> {
        let source = recovery.source_of(&offer)?;
        let mut store = read(&sid, &source.data_path)?;
        for (channel, name) in source.channel_names.into_iter().enumerate() {
            store.set_channel_name(channel, name).map_err(|e| e.to_string())?;
        }
        let info = summarize_capture(sid, &store, Some(source.snapshot.session_json));
        Ok((store, info, source.snapshot.partial_source))
    })
    .await
    .map_err(|e| format!("restore worker failed: {e}"))??;
    if let Some(path) = partial_source {
        state.protect_partial_source(session_id, PartialSource::from_backup(path))?;
    }
    state.insert_session(session_id.to_string(), store)?;
    let recovery = Arc::clone(&state.recovery);
    let (offer, sid) = (id.to_string(), session_id.to_string());
    let store = state.get_session(session_id)?;
    tokio::task::spawn_blocking(move || recovery.restored(&offer, &sid, &store))
        .await
        .map_err(|e| format!("restore worker failed: {e}"))??;
    Ok(info)
}

/// The user does not want an offered capture.
#[tauri::command]
async fn discard_recoverable_capture(
    state: State<'_, DesktopState>,
    id: String,
) -> Result<(), String> {
    let recovery = Arc::clone(&state.recovery);
    let discarded = tokio::task::spawn_blocking(move || recovery.discard_offered(&id))
        .await
        .map_err(|e| format!("backup worker failed: {e}"))
        .and_then(|r| r);
    log_err("backend:discard_recoverable_capture", discarded)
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
    let session = state.get_view_session(&session_id)?;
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
    let session = state.get_view_session(&session_id)?;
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
    let session = state.get_view_session(&session_id)?;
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
    let session = state.get_view_session(&session_id)?;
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
    let session = state.get_view_session(&session_id)?;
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
    let session = state.get_view_session(&session_id)?;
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
    let session = state.get_view_session(&session_id)?;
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
    // The finished capture: numbers of one still filling up would be outdated on arrival.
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

/// Deepest analyzer stack the backend will execute (script on script on ... on native).
const MAX_CHAIN_DEPTH: usize = 16;

/// Stable identity of one decode recipe on a given capture: same recipe, same frames.
fn recipe_key(
    kind: &str,
    ident: &str,
    channels: &BTreeMap<String, usize>,
    options: &BTreeMap<String, Value>,
    parent_key: Option<&str>,
) -> String {
    let payload = serde_json::json!({
        "kind": kind,
        "ident": ident,
        "channels": channels,
        "options": options,
        "parent": parent_key,
    });
    let digest = Sha256::digest(payload.to_string().as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

fn upstream_key(node: &UpstreamNode) -> String {
    match node.kind {
        UpstreamKind::Native => recipe_key(
            "native",
            node.decoder_id.as_deref().unwrap_or(""),
            &node.channels,
            &node.options,
            None,
        ),
        UpstreamKind::Script => {
            let parent_key = node.parent.as_deref().map(upstream_key);
            recipe_key(
                "script",
                node.source.as_deref().unwrap_or(""),
                &node.channels,
                &node.options,
                parent_key.as_deref(),
            )
        }
    }
}

/// Reject parent chains that loop back on themselves or are implausibly deep before any
/// decoding starts. `self_id` is the analyzer at the bottom of the stack.
fn validate_chain(self_id: &str, parent: &UpstreamNode) -> Result<(), String> {
    let mut seen: Vec<&str> = Vec::new();
    if !self_id.is_empty() {
        seen.push(self_id);
    }
    let mut cursor = Some(parent);
    while let Some(node) = cursor {
        if seen.contains(&node.analyzer_id.as_str()) {
            return Err(format!(
                "decoder stacking cycle detected involving '{}'",
                node.analyzer_id
            ));
        }
        if seen.len() >= MAX_CHAIN_DEPTH {
            return Err(format!(
                "decoder stack is deeper than {MAX_CHAIN_DEPTH} levels"
            ));
        }
        seen.push(node.analyzer_id.as_str());
        cursor = node.parent.as_deref();
    }
    Ok(())
}

fn cache_get(cache: &Mutex<FrameCache>, key: &str) -> Option<Arc<Vec<DecodedFrame>>> {
    cache.lock().ok().and_then(|guard| guard.get(key))
}

fn cache_put(cache: &Mutex<FrameCache>, key: String, frames: &Arc<Vec<DecodedFrame>>) {
    if let Ok(mut guard) = cache.lock() {
        guard.insert(key, Arc::clone(frames));
    }
}

/// Produce the frames of one analyzer in a parent chain, reusing cached output and only
/// decoding ancestors that are not already cached. The chain must already be validated.
fn resolve_upstream(
    store: &CaptureStore,
    decoders: &DecoderRegistry,
    cache: &Mutex<FrameCache>,
    node: &UpstreamNode,
) -> Result<Arc<Vec<DecodedFrame>>, String> {
    let key = upstream_key(node);
    if let Some(hit) = cache_get(cache, &key) {
        return Ok(hit);
    }
    let (frames, cacheable) = match node.kind {
        UpstreamKind::Native => {
            let decoder_id = node.decoder_id.as_deref().ok_or_else(|| {
                format!(
                    "upstream analyzer '{}' has no native decoder id",
                    node.analyzer_id
                )
            })?;
            let dec = decoders
                .get(decoder_id)
                .ok_or_else(|| format!("unknown upstream decoder '{decoder_id}'"))?;
            let req = DecodeRequest {
                channels: node.channels.clone(),
                options: node.options.clone(),
                start_sample: None,
                end_sample: None,
            };
            let mut out = Vec::new();
            let control = DecodeControl::new().with_max_frames(DESKTOP_MAX_DECODE_FRAMES);
            let summary = dec
                .decode_stream(store, &req, &mut out, control)
                .map_err(|e| format!("upstream decoder '{decoder_id}' failed: {e}"))?;
            (out, summary.stop_reason == StopReason::Completed)
        }
        UpstreamKind::Script => {
            let source = node.source.as_deref().ok_or_else(|| {
                format!("upstream analyzer '{}' has no script source", node.analyzer_id)
            })?;
            let upstream = match node.parent.as_deref() {
                Some(parent) => Some(resolve_upstream(store, decoders, cache, parent)?),
                None => None,
            };
            let script = ScriptDecoder::compile(source).map_err(|e| {
                format!(
                    "upstream script '{}' failed to compile: {}",
                    node.analyzer_id,
                    e.diagnostic().message
                )
            })?;
            let input: &[DecodedFrame] = upstream.as_deref().map(Vec::as_slice).unwrap_or(&[]);
            let frames = script
                .run(store, &node.channels, &node.options, input)
                .map_err(|e| {
                    format!(
                        "upstream script '{}' failed: {}",
                        node.analyzer_id,
                        e.diagnostic().message
                    )
                })?
                .frames;
            (frames, true)
        }
    };
    let frames = Arc::new(frames);
    if cacheable {
        cache_put(cache, key, &frames);
    }
    Ok(frames)
}

#[allow(clippy::too_many_arguments)]
fn run_native_decoder_core(
    store: &CaptureStore,
    decoders: &DecoderRegistry,
    cache: &Mutex<FrameCache>,
    decoder_id: &str,
    channels: BTreeMap<String, usize>,
    options: BTreeMap<String, Value>,
    cancel: Option<&AtomicBool>,
    max_frames: usize,
) -> Result<NativeDecodeResponse, String> {
    let t0 = Instant::now();
    if cancel.is_some_and(|f| f.load(Ordering::Relaxed)) {
        return Ok(NativeDecodeResponse {
            frames: SharedFrames(Arc::new(Vec::new())),
            elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
            truncated: true,
            stop_reason: Some("cancelled"),
            cancelled: true,
            max_frames,
            position_sample: 0,
        });
    }
    let key = recipe_key("native", decoder_id, &channels, &options, None);
    if let Some(hit) = cache_get(cache, &key) {
        return Ok(NativeDecodeResponse {
            frames: SharedFrames(hit),
            elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
            truncated: false,
            stop_reason: None,
            cancelled: false,
            max_frames,
            position_sample: store.sample_count(),
        });
    }
    let dec = decoders
        .get(decoder_id)
        .ok_or_else(|| format!("unknown decoder '{decoder_id}'"))?;
    let req = DecodeRequest {
        channels,
        options,
        start_sample: None,
        end_sample: None,
    };
    let mut out = Vec::new();
    let mut control = DecodeControl::new().with_max_frames(max_frames);
    if let Some(flag) = cancel {
        control = control.with_cancel(flag);
    }
    let summary = dec
        .decode_stream(store, &req, &mut out, control)
        .map_err(|e| e.to_string())?;
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
    match summary.stop_reason {
        StopReason::Completed => {
            let frames = Arc::new(out);
            // Stacked analyzers that name this decoder as their parent reuse these frames.
            cache_put(cache, key, &frames);
            Ok(NativeDecodeResponse {
                frames: SharedFrames(frames),
                elapsed_ms,
                truncated: false,
                stop_reason: None,
                cancelled: false,
                max_frames,
                position_sample: summary.position,
            })
        }
        StopReason::FrameLimit => Ok(NativeDecodeResponse {
            frames: SharedFrames(Arc::new(out)),
            elapsed_ms,
            truncated: true,
            stop_reason: Some("frame_limit"),
            cancelled: false,
            max_frames,
            position_sample: summary.position,
        }),
        StopReason::Cancelled => Ok(NativeDecodeResponse {
            frames: SharedFrames(Arc::new(Vec::new())),
            elapsed_ms,
            truncated: true,
            stop_reason: Some("cancelled"),
            cancelled: true,
            max_frames,
            position_sample: summary.position,
        }),
        StopReason::SinkStopped => Ok(NativeDecodeResponse {
            frames: SharedFrames(Arc::new(out)),
            elapsed_ms,
            truncated: true,
            stop_reason: Some("stopped"),
            cancelled: false,
            max_frames,
            position_sample: summary.position,
        }),
    }
}

#[tauri::command]
fn cancel_decode(
    state: State<'_, DesktopState>,
    session_id: String,
    analyzer_id: Option<String>,
) -> usize {
    state.cancel_decode(&session_id, analyzer_id.as_deref())
}

#[tauri::command]
async fn run_native_decoder(
    state: State<'_, DesktopState>,
    session_id: String,
    analyzer_id: Option<String>,
    decoder_id: String,
    channels: BTreeMap<String, usize>,
    options: BTreeMap<String, Value>,
) -> Result<NativeDecodeResponse, String> {
    let (session, cache) = log_err(
        "backend:run_native_decoder",
        state.get_session_with_cache(&session_id),
    )?;
    let aid = analyzer_id.unwrap_or_default();
    let token = state.begin_decode(&session_id, &aid);
    let token_for_task = Arc::clone(&token);
    let decoders = Arc::clone(&state.decoders);
    let res = tokio::task::spawn_blocking(move || {
        let store = session
            .read()
            .map_err(|_| "session lock poisoned".to_string())?;
        run_native_decoder_core(
            &store,
            &decoders,
            &cache,
            &decoder_id,
            channels,
            options,
            Some(token_for_task.as_ref()),
            DESKTOP_MAX_DECODE_FRAMES,
        )
    })
    .await
    .map_err(|e| format!("run_native_decoder worker failed: {e}"))
    .and_then(|r| r);
    state.finish_decode(&session_id, &aid, &token);
    log_err("backend:run_native_decoder", res)
}

/// Run a script decoder or HLA on top of the exact parent chain the UI configured.
///
/// The parent may be a native decoder, a raw JS protocol decoder or another HLA; each
/// ancestor's frames come from the session cache when that recipe was already decoded
/// (which is the normal case, because the UI decodes parents before their children).
/// Returns the response plus the compiled script on success.
fn run_script_decoder_core(
    store: &CaptureStore,
    decoders: &DecoderRegistry,
    cache: &Mutex<FrameCache>,
    request: &ScriptDecodeRequest,
) -> (ScriptDecodeResponse, Option<ScriptDecoder>) {
    let t0 = Instant::now();
    let failure = |diagnostic: ScriptDiagnostic, upstream_frame_count: usize| ScriptDecodeResponse {
        ok: false,
        frames: SharedFrames(Arc::new(Vec::new())),
        logs: Vec::new(),
        upstream_frame_count,
        elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
        diagnostic: Some(diagnostic),
    };

    let script = match ScriptDecoder::compile(&request.source) {
        Ok(s) => s,
        Err(err) => return (failure(err.diagnostic(), 0), None),
    };

    let upstream = match request.parent.as_ref() {
        Some(parent) => {
            if let Err(message) = validate_chain(&request.analyzer_id, parent) {
                let diagnostic = ScriptDiagnostic {
                    kind: "stacking".into(),
                    message,
                    line: None,
                    column: None,
                };
                return (failure(diagnostic, 0), None);
            }
            match resolve_upstream(store, decoders, cache, parent) {
                Ok(frames) => Some(frames),
                Err(message) => {
                    let diagnostic = ScriptDiagnostic {
                        kind: "upstream".into(),
                        message,
                        line: None,
                        column: None,
                    };
                    return (failure(diagnostic, 0), None);
                }
            }
        }
        None => None,
    };
    let input: &[DecodedFrame] = upstream.as_deref().map(Vec::as_slice).unwrap_or(&[]);
    let upstream_frame_count = input.len();

    match script.run(store, &request.channels, &request.options, input) {
        Ok(out) => {
            let frames = Arc::new(out.frames);
            // Cache under this analyzer's own recipe so an HLA stacked on it reuses the output.
            let parent_key = request.parent.as_ref().map(upstream_key);
            let key = recipe_key(
                "script",
                &request.source,
                &request.channels,
                &request.options,
                parent_key.as_deref(),
            );
            cache_put(cache, key, &frames);
            (
                ScriptDecodeResponse {
                    ok: true,
                    frames: SharedFrames(frames),
                    logs: out.logs,
                    upstream_frame_count,
                    elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
                    diagnostic: None,
                },
                Some(script),
            )
        }
        Err(err) => {
            let mut response = failure(err.diagnostic(), upstream_frame_count);
            response.logs = err.logs().to_vec();
            (response, None)
        }
    }
}

#[tauri::command]
async fn run_script_decoder(
    state: State<'_, DesktopState>,
    request: ScriptDecodeRequest,
) -> Result<ScriptDecodeResponse, String> {
    let (session, cache) = state.get_session_with_cache(&request.session_id)?;
    let decoders = Arc::clone(&state.decoders);
    let scripts = Arc::clone(&state.scripts);
    tokio::task::spawn_blocking(move || {
        let store = session
            .read()
            .map_err(|_| "session lock poisoned".to_string())?;
        let (response, compiled) = run_script_decoder_core(&store, &decoders, &cache, &request);
        if let Some(script) = compiled {
            if let Ok(mut guard) = scripts.lock() {
                guard.insert(script.meta.id.clone(), script);
            }
        }
        Ok(response)
    })
    .await
    .map_err(|e| format!("run_script_decoder worker failed: {e}"))?
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsFileChangedEvent {
    pub session_id: String,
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

/// File kinds the native open dialog can be asked for.
#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum OpenFileKind {
    Sr,
    Js,
    Firmware,
}

/// File kinds the native save dialog can be asked for.
#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SaveFileKind {
    Sr,
    Vcd,
    Csv,
    Js,
    Json,
    Png,
    Zip,
}

impl SaveFileKind {
    fn dialog_spec(self) -> (&'static str, &'static str, &'static [&'static str]) {
        match self {
            SaveFileKind::Sr => ("Save SR File", "Sigrok Capture Archive", &["sr"]),
            SaveFileKind::Vcd => ("Save VCD File", "Value Change Dump", &["vcd"]),
            SaveFileKind::Csv => ("Save CSV File", "Comma-Separated Values", &["csv"]),
            SaveFileKind::Js => ("Save JS File", "JavaScript Decoder", &["js", "mjs"]),
            SaveFileKind::Json => ("Save JSON File", "JSON Document", &["json"]),
            SaveFileKind::Png => ("Save PNG Image", "PNG Image", &["png"]),
            SaveFileKind::Zip => ("Save Diagnostics Bundle (.zip)", "ZIP Archive", &["zip"]),
        }
    }
}

/// Show the native open dialog and remember the chosen file as readable. JavaScript
/// decoders are also writable, because JS Studio saves edits back to the opened file.
#[tauri::command]
async fn pick_open_path(
    window: tauri::Window,
    state: State<'_, DesktopState>,
    kind: OpenFileKind,
) -> Result<Option<String>, String> {
    let (title, filter_name, extensions): (&str, &str, &[&str]) = match kind {
        OpenFileKind::Sr => ("Open Sigrok Capture (.sr)", "Sigrok Capture", &["sr"]),
        OpenFileKind::Js => (
            "Open & Watch JavaScript Decoder",
            "JavaScript Decoder",
            &["js", "mjs"],
        ),
        OpenFileKind::Firmware => (
            "Select FX2LAFW Firmware File (.fw, .ihx, .hex, .tar.gz)",
            "FX2 Firmware or Archive",
            &["fw", "ihx", "hex", "gz", "tgz"],
        ),
    };
    let mut builder = window
        .dialog()
        .file()
        .set_title(title)
        .add_filter(filter_name, extensions);
    #[cfg(desktop)]
    {
        builder = builder.set_parent(&window);
    }
    let Some(picked) = builder.blocking_pick_file() else {
        return Ok(None);
    };
    let path = picked
        .into_path()
        .map_err(|e| format!("unsupported file location: {e}"))?;
    state.grant_path(&path, true, kind == OpenFileKind::Js);
    Ok(Some(path.to_string_lossy().into_owned()))
}

/// Show the native save dialog and remember the chosen destination as writable.
#[tauri::command]
async fn pick_save_path(
    window: tauri::Window,
    state: State<'_, DesktopState>,
    default_name: String,
    kind: SaveFileKind,
) -> Result<Option<String>, String> {
    let (title, filter_name, extensions) = kind.dialog_spec();
    let mut builder = window
        .dialog()
        .file()
        .set_title(title)
        .set_file_name(default_name)
        .add_filter(filter_name, extensions);
    #[cfg(desktop)]
    {
        builder = builder.set_parent(&window);
    }
    let Some(picked) = builder.blocking_save_file() else {
        return Ok(None);
    };
    let path = picked
        .into_path()
        .map_err(|e| format!("unsupported file location: {e}"))?;
    // A saved decoder script is watched (read back) right after it is written.
    state.grant_path(&path, kind == SaveFileKind::Js, true);
    Ok(Some(path.to_string_lossy().into_owned()))
}

fn read_text_file_core(state: &DesktopState, path: &str) -> Result<String, String> {
    let resolved = state.check_path(path, PathAccess::Read)?;
    std::fs::read_to_string(&resolved).map_err(|e| format!("failed to read '{path}': {e}"))
}

fn write_text_file_core(state: &DesktopState, path: &str, contents: &str) -> Result<(), String> {
    let resolved = state.check_path(path, PathAccess::Write)?;
    std::fs::write(&resolved, contents).map_err(|e| format!("failed to write '{path}': {e}"))
}

fn write_binary_file_core(state: &DesktopState, path: &str, bytes: &[u8]) -> Result<(), String> {
    let resolved = state.check_path(path, PathAccess::Write)?;
    std::fs::write(&resolved, bytes).map_err(|e| format!("failed to write '{path}': {e}"))
}

/// Read a text file the user opened through a dialog (or that is being watched).
#[tauri::command]
fn read_text_file(state: State<'_, DesktopState>, path: String) -> Result<String, String> {
    read_text_file_core(&state, &path)
}

/// Write a text file to a destination the user chose through a dialog.
#[tauri::command]
fn write_text_file(
    state: State<'_, DesktopState>,
    path: String,
    contents: String,
) -> Result<(), String> {
    write_text_file_core(&state, &path, &contents)
}

/// Write raw bytes (e.g. a PNG snapshot) to a destination the user chose through a dialog.
#[tauri::command]
async fn write_binary_file(
    state: State<'_, DesktopState>,
    path: String,
    bytes: Vec<u8>,
) -> Result<(), String> {
    let res = write_binary_file_core(&state, &path, &bytes);
    log_err("backend:write_binary_file", res)
}

/// Start (or restart) watching a decoder script for `(session_id, analyzer_id)` and return
/// its current contents. The path must have been chosen through a dialog.
fn watch_js_file_core<F>(
    state: &DesktopState,
    session_id: String,
    analyzer_id: String,
    path: &str,
    poll_interval: Duration,
    on_change: F,
) -> Result<String, String>
where
    F: FnMut(String) + Send + 'static,
{
    let resolved = state.check_path(path, PathAccess::Read)?;
    let source = std::fs::read_to_string(&resolved)
        .map_err(|e| format!("failed to read '{path}': {e}"))?;

    let mut watchers = state
        .watchers
        .lock()
        .map_err(|_| "watchers lock poisoned".to_string())?;
    let key = (session_id, analyzer_id);
    if let Some(prev) = watchers.remove(&key) {
        prev.handle.abort();
    }
    let handle = spawn_file_watcher(resolved.clone(), source.clone(), poll_interval, on_change);
    watchers.insert(
        key,
        WatchEntry {
            handle,
            path: resolved,
        },
    );
    Ok(source)
}

#[tauri::command]
async fn watch_js_file(
    app: AppHandle,
    state: State<'_, DesktopState>,
    session_id: String,
    analyzer_id: String,
    path: String,
) -> Result<String, String> {
    let sid = session_id.clone();
    let aid = analyzer_id.clone();
    let watched_path = path.clone();
    watch_js_file_core(
        &state,
        session_id,
        analyzer_id,
        &path,
        Duration::from_millis(250),
        move |next_source| {
            let _ = app.emit(
                "js-script-changed",
                JsFileChangedEvent {
                    session_id: sid.clone(),
                    analyzer_id: aid.clone(),
                    path: watched_path.clone(),
                    source: next_source,
                },
            );
        },
    )
}

#[tauri::command]
fn unwatch_js_file(
    state: State<'_, DesktopState>,
    session_id: String,
    analyzer_id: String,
) -> Result<(), String> {
    let mut watchers = state
        .watchers
        .lock()
        .map_err(|_| "watchers lock poisoned".to_string())?;
    if let Some(prev) = watchers.remove(&(session_id, analyzer_id)) {
        prev.handle.abort();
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

/// Label written to the shared activity log by the "Test Tool Call" button. It is
/// deliberately not the name of a real MCP tool, and carries no capture numbers, so
/// the entry can never be mistaken for an agent's tool call.
const ACTIVITY_SELF_TEST_TOOL: &str = "activity_log_self_test";

fn build_activity_self_test_event() -> bus_badger_mcp::McpActivityEvent {
    let mut event = bus_badger_mcp::activity::build_activity_event(
        ACTIVITY_SELF_TEST_TOOL,
        &serde_json::json!({}),
        &Ok(serde_json::json!({})),
        0.0,
    );
    event.summary =
        "Desktop self-test of the MCP activity log (not an agent tool call)".to_string();
    event
}

/// Append a clearly labelled self-test event to the shared NDJSON log so the
/// "Test Tool Call" button exercises the live tailer end-to-end in Tauri.
#[tauri::command]
fn record_test_mcp_activity() -> Result<bool, String> {
    let Some(path) = bus_badger_mcp::activity::default_activity_log_path() else {
        return Ok(false);
    };
    let event = build_activity_self_test_event();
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
/// How long the frontend may take to react to a quit request. If it has not by the next
/// request, it is not going to: let the user out rather than trap them in a hung window.
const QUIT_ACK_TIMEOUT: Duration = Duration::from_secs(3);

/// Decides whether closing the app must first ask about unsaved work.
#[derive(Default)]
struct QuitGuard {
    /// Reported by the frontend whenever it changes.
    unsaved: AtomicBool,
    /// Every open tab is saved or was closed on purpose. Not simply `!unsaved`: when the UI
    /// is gone, there is nobody to ask, but nothing has been decided either.
    settled: AtomicBool,
    /// When the oldest quit request the frontend has not reacted to was made.
    unanswered_since: Mutex<Option<Instant>>,
}

impl QuitGuard {
    /// `None`: the UI has gone.
    fn report(&self, unsaved: Option<bool>) {
        self.unsaved.store(unsaved == Some(true), Ordering::Relaxed);
        self.settled.store(unsaved == Some(false), Ordering::Relaxed);
    }

    /// `true` when the frontend has to be asked, `false` when the app may close right away.
    fn must_ask(&self, now: Instant) -> bool {
        if !self.unsaved.load(Ordering::Relaxed) {
            return false;
        }
        let Ok(mut since) = self.unanswered_since.lock() else {
            return false;
        };
        let first = *since.get_or_insert(now);
        now.saturating_duration_since(first) < QUIT_ACK_TIMEOUT
    }

    fn acknowledge(&self) {
        if let Ok(mut since) = self.unanswered_since.lock() {
            *since = None;
        }
    }
}

/// Ask the frontend about unsaved work if there is any. Returns `false` when there is
/// nothing to ask and the app is about to close.
fn ask_before_quit(app: &AppHandle) -> bool {
    let guard = app.state::<QuitGuard>();
    if guard.must_ask(Instant::now()) && app.emit("quit-requested", ()).is_ok() {
        return true;
    }
    if guard.settled.load(Ordering::Relaxed) {
        delete_backups_of_open_tabs(&app.state::<DesktopState>().recovery, Vec::new());
    }
    false
}

/// How long quitting may wait for the disk. Backups that are left are offered once more.
const BACKUP_CLEANUP_TIMEOUT: Duration = Duration::from_secs(3);

/// The user has decided about every open tab, and the app is about to close.
fn delete_backups_of_open_tabs(recovery: &Arc<recovery::RecoveryStore>, open_tabs: Vec<String>) {
    let recovery = Arc::clone(recovery);
    let (done, finished) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        recovery.forget_open_tabs_and_quit(&open_tabs);
        let _ = done.send(());
    });
    let _ = finished.recv_timeout(BACKUP_CLEANUP_TIMEOUT);
}

#[tauri::command]
fn set_unsaved_work(guard: State<'_, QuitGuard>, unsaved: Option<bool>) {
    guard.report(unsaved);
}

/// The frontend is showing its quit confirmation.
#[tauri::command]
fn acknowledge_quit_request(guard: State<'_, QuitGuard>) {
    guard.acknowledge();
}

/// Close the app; the user has decided what happens to unsaved work in `open_tabs`. `None`: the
/// UI has not found out yet what an earlier one left behind, so all backups are kept.
#[tauri::command]
async fn confirm_quit(
    app: AppHandle,
    state: State<'_, DesktopState>,
    open_tabs: Option<Vec<String>>,
) -> Result<(), String> {
    append_desktop_log("INFO", "backend:quit", "quit confirmed");
    if let Some(open_tabs) = open_tabs {
        let recovery = Arc::clone(&state.recovery);
        let _ = tokio::task::spawn_blocking(move || {
            delete_backups_of_open_tabs(&recovery, open_tabs);
        })
        .await;
    }
    app.exit(0);
    Ok(())
}

#[cfg(target_os = "macos")]
const QUIT_MENU_ID: &str = "bus-badger-quit";

/// The default menu with its Quit item replaced. The predefined one (Cmd+Q) terminates the
/// process without a close request, so unsaved work could not be asked about.
#[cfg(target_os = "macos")]
fn build_app_menu(app: &AppHandle) -> tauri::Result<tauri::menu::Menu<tauri::Wry>> {
    use tauri::menu::{Menu, MenuItem};
    let menu = Menu::default(app)?;
    if let Some(app_menu) = menu.items()?.first().and_then(|item| item.as_submenu().cloned()) {
        let last = app_menu.items()?.len().saturating_sub(1);
        app_menu.remove_at(last)?;
        app_menu.append(&MenuItem::with_id(
            app,
            QUIT_MENU_ID,
            format!("Quit {}", app.package_info().name),
            true,
            Some("Cmd+Q"),
        )?)?;
    }
    Ok(menu)
}

pub fn run() {
    bus_badger_core::diagnostics::install_panic_hook(
        "bus-badger-desktop",
        env!("CARGO_PKG_VERSION"),
        default_desktop_log_path(),
    );
    append_desktop_log("INFO", "backend:startup", "Bus Badger Desktop started");
    let builder = tauri::Builder::default();
    #[cfg(target_os = "macos")]
    let builder = builder.menu(build_app_menu).on_menu_event(|app, event| {
        if event.id().as_ref() == QUIT_MENU_ID && !ask_before_quit(app) {
            app.exit(0);
        }
    });
    builder
        .plugin(tauri_plugin_dialog::init())
        .manage(DesktopState::new())
        .manage(QuitGuard::default())
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                if ask_before_quit(window.app_handle()) {
                    api.prevent_close();
                }
            }
        })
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
            set_unsaved_work,
            acknowledge_quit_request,
            confirm_quit,
            close_session,
            load_sr_file,
            load_sr_bytes,
            rename_channel,
            save_sr_file,
            back_up_capture,
            delete_capture_backup,
            list_recoverable_captures,
            restore_capture,
            discard_recoverable_capture,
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
            cancel_decode,
            run_script_decoder,
            pick_open_path,
            pick_save_path,
            read_text_file,
            write_text_file,
            write_binary_file,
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
        assert!(decoders.iter().any(|d| d.id == "i2s"));
        assert!(decoders.iter().any(|d| d.id == "swd"));
    }

    #[test]
    fn desktop_decoder_config_matches_rust_registry() {
        let ts = include_str!("../../src/utils/decoderConfig.ts");
        for meta in bus_badger_decoders::default_registry().list() {
            let id_marker = format!("id: \"{}\"", meta.id);
            assert!(
                ts.contains(&id_marker),
                "decoderConfig.ts is missing decoder '{id_marker}'"
            );
            for ch in &meta.channels {
                let ch_marker = format!("id: \"{}\"", ch.id);
                assert!(
                    ts.contains(&ch_marker),
                    "decoderConfig.ts is missing channel '{}' for decoder '{}'",
                    ch.id,
                    meta.id
                );
            }
            for opt in &meta.options {
                let opt_marker = format!("id: \"{}\"", opt.id);
                assert!(
                    ts.contains(&opt_marker),
                    "decoderConfig.ts is missing option '{}' for decoder '{}'",
                    opt.id,
                    meta.id
                );
            }
        }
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
        // The text-file commands only touch paths the user picked in a dialog.
        let state = DesktopState::new();
        state.grant_path(&file, true, true);
        let file_str = file.to_string_lossy().into_owned();
        write_text_file_core(&state, &file_str, initial).unwrap();
        assert_eq!(read_text_file_core(&state, &file_str).unwrap(), initial);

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

    // ------------------------------------------------------------------
    // Session lifecycle
    // ------------------------------------------------------------------

    fn small_store(samples: u64) -> CaptureStore {
        let mut store = CaptureStore::with_default_channels(1_000_000, 2).unwrap();
        store.fill_range(0, 0, samples, false).unwrap();
        store.fill_range(0, samples / 4, samples / 2, true).unwrap();
        store.fill_range(1, 0, samples, true).unwrap();
        store.build_pyramids();
        store
    }

    fn demo_request(session_id: &str, sample_count: u64) -> RunCaptureRequest {
        RunCaptureRequest {
            session_id: session_id.to_string(),
            device: "demo:default".to_string(),
            sample_rate: 1_000_000,
            sample_count,
            mode: None,
            continuous: false,
            memory_limit_bytes: None,
            allow_disk_spool: None,
            disk_spool_limit_bytes: None,
            rle_enabled: false,
            voltage_threshold_v: None,
            enabled_channels: Vec::new(),
            trigger: None,
            trigger_timeout_ms: None,
            capture_id: None,
        }
    }

    fn temp_dir(tag: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "bus_badger_desktop_{tag}_{}_{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[tokio::test]
    async fn close_session_frees_store_cancel_token_and_only_its_own_watchers() {
        let state = DesktopState::new();
        state.insert_session("tab-a".into(), small_store(400)).unwrap();
        state.insert_session("tab-b".into(), small_store(400)).unwrap();
        let weak_a = Arc::downgrade(&state.get_session("tab-a").unwrap());

        let cancel_a = Arc::new(AtomicBool::new(false));
        state
            .active_captures
            .lock()
            .unwrap()
            .insert(
                "tab-a".into(),
                ActiveCapture {
                    capture_id: None,
                    cancel: cancel_a.clone(),
                },
            );

        // Both tabs watch a script under the *same* analyzer id (starter analyzers share ids).
        let dir = temp_dir("close_session");
        let file = dir.join("decoder.js");
        std::fs::write(&file, "// v1").unwrap();
        state.grant_path(&file, true, false);
        let file_str = file.to_string_lossy().into_owned();
        for sid in ["tab-a", "tab-b"] {
            watch_js_file_core(
                &state,
                sid.to_string(),
                "an-tmp102".to_string(),
                &file_str,
                Duration::from_millis(25),
                |_| {},
            )
            .unwrap();
        }
        assert_eq!(state.watchers.lock().unwrap().len(), 2);

        assert!(state.close_session("tab-a"));

        assert!(state.get_session("tab-a").is_err());
        assert!(state.get_view_session("tab-a").is_err());
        assert!(weak_a.upgrade().is_none(), "closed capture store must be freed");
        assert!(cancel_a.load(Ordering::Relaxed), "in-flight capture must be cancelled");
        assert!(!state.active_captures.lock().unwrap().contains_key("tab-a"));
        {
            let watchers = state.watchers.lock().unwrap();
            assert_eq!(watchers.len(), 1);
            assert!(watchers.contains_key(&("tab-b".to_string(), "an-tmp102".to_string())));
        }
        // The other tab is untouched, and closing twice is a harmless no-op.
        assert!(state.get_session("tab-b").is_ok());
        assert!(!state.close_session("tab-a"));

        state.close_session("tab-b");
        assert!(state.watchers.lock().unwrap().is_empty());
        assert!(state.sessions.read().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn failed_capture_keeps_the_previous_capture_committed() {
        let state = DesktopState::new();
        let sink: CaptureProgressSink = Arc::new(|_| {});

        let first = run_capture_core(&state, demo_request("tab-1", 20_000), sink.clone())
            .await
            .unwrap();
        assert_eq!(first.sample_count, 20_000);
        let before = state.get_session("tab-1").unwrap();
        let (_, cache_before) = state.get_session_with_cache("tab-1").unwrap();

        // The demo generator rejects a zero-sample request after the live store is published.
        let err = run_capture_core(&state, demo_request("tab-1", 0), sink.clone())
            .await
            .unwrap_err();
        assert!(err.contains("sample_count"), "unexpected error: {err}");

        let after = state.get_session("tab-1").unwrap();
        assert!(
            Arc::ptr_eq(&before, &after),
            "a failed capture must not replace the committed capture"
        );
        assert!(Arc::ptr_eq(&after, &state.get_view_session("tab-1").unwrap()));
        assert_eq!(after.read().unwrap().sample_count(), 20_000);
        let (_, cache_after) = state.get_session_with_cache("tab-1").unwrap();
        assert!(
            Arc::ptr_eq(&cache_before, &cache_after),
            "decoded frames of the surviving capture stay valid"
        );
        assert!(state.sessions.read().unwrap()["tab-1"].live.is_none());
        assert!(state.active_captures.lock().unwrap().is_empty());

        // A successful re-capture does replace it and starts a fresh frame cache.
        let second = run_capture_core(&state, demo_request("tab-1", 30_000), sink)
            .await
            .unwrap();
        assert_eq!(second.sample_count, 30_000);
        let replaced = state.get_session("tab-1").unwrap();
        assert!(!Arc::ptr_eq(&before, &replaced));
        let (_, cache_new) = state.get_session_with_cache("tab-1").unwrap();
        assert!(!Arc::ptr_eq(&cache_before, &cache_new));
    }

    #[tokio::test]
    async fn an_unsaved_capture_is_restored_by_the_next_run() {
        let root = temp_dir("recovery").join("recovery");
        let state_with_recovery = || {
            let mut state = DesktopState::new();
            state.recovery = Arc::new(recovery::RecoveryStore::new(Some(root.clone())));
            state
        };
        let read = |_: &str, path: &Path| {
            load_sr_with_session(path)
                .map(|(store, _)| store)
                .map_err(|e| e.to_string())
        };
        let original = root.with_file_name("mixed.sr");
        std::fs::write(&original, b"more than was loaded").unwrap();

        let state = state_with_recovery();
        let nothing = back_up_capture_core(&state, "tab-1".into(), "A".into(), "{}".into());
        assert!(nothing.await.is_err(), "no capture, nothing to back up");
        state.insert_session("tab-1".into(), small_store(400)).unwrap();
        state
            .protect_partial_source("tab-1", PartialSource::new(&original).unwrap())
            .unwrap();
        let session = r#"{"markers":[]}"#;
        for name in ["SCL", "SCL_RENAMED"] {
            rename_channel_core(&state, "tab-1".into(), 0, name.into()).await.unwrap();
            back_up_capture_core(&state, "tab-1".into(), "Mixed".into(), session.into())
                .await
                .unwrap();
        }
        drop(state);
        // The drive with the original on it is not connected at the next start.
        let unplugged = root.with_file_name("unplugged");
        std::fs::create_dir(&unplugged).unwrap();
        std::fs::rename(&original, unplugged.join("mixed.sr")).unwrap();

        let state = state_with_recovery();
        let (offered, _) = state.recovery.offer().unwrap();
        assert_eq!(offered.len(), 1);
        let id = offered[0].id.clone();
        let failed = restore_capture_core(&state, &id, "tab-2", |_, _| Err("disk error".into()));
        assert_eq!(failed.await.unwrap_err(), "disk error");
        assert!(state.get_session("tab-2").is_err());

        // The failure did not use the backup up.
        let info = restore_capture_core(&state, &id, "tab-2", read).await.unwrap();
        assert_eq!((info.session_id.as_str(), info.sample_count), ("tab-2", 400));
        assert_eq!(info.session_json.as_deref(), Some(session));
        let restored = state.get_session("tab-2").unwrap();
        assert_eq!(restored.read().unwrap().channels()[0].name, "SCL_RENAMED");
        // Once it is back, the file it was partly loaded from is still protected.
        std::fs::rename(unplugged.join("mixed.sr"), &original).unwrap();
        let refused = state.check_save_target("tab-2", &original, &[]).unwrap_err();
        assert!(refused.starts_with(PARTIAL_SOURCE_PREFIX), "{refused}");
        state.recovery.forget("tab-2").unwrap();
        drop(state);
        assert!(state_with_recovery().recovery.offer().unwrap().0.is_empty());
        let _ = std::fs::remove_dir_all(root.parent().unwrap());
    }

    /// A driver whose `open` blocks until the test lets it finish.
    struct SlowOpenDriver {
        opening: Arc<tokio::sync::Notify>,
        finish_open: Arc<tokio::sync::Notify>,
        captures: Arc<Mutex<Vec<CaptureConfig>>>,
    }

    fn slow_device_info() -> DeviceInfo {
        serde_json::from_value(serde_json::json!({
            "id": "slow:1",
            "driver_id": "slow",
            "vendor": "Test",
            "model": "Slow",
            "capabilities": {
                "max_channels": 2,
                "presets": [],
                "supports_rle": false,
                "supports_external_clock": false,
                "supports_glitch_filter": false,
                "triggers": {
                    "hardware_triggers": true,
                    "max_stages": 1,
                    "supports_pre_trigger_ratio": true
                }
            }
        }))
        .unwrap()
    }

    struct SlowOpenDevice {
        info: DeviceInfo,
        captures: Arc<Mutex<Vec<CaptureConfig>>>,
    }

    #[async_trait::async_trait]
    impl bus_badger_driver_api::LogicDevice for SlowOpenDevice {
        fn info(&self) -> &DeviceInfo {
            &self.info
        }
        async fn capture(
            &mut self,
            config: &CaptureConfig,
        ) -> bus_badger_driver_api::Result<CaptureStore> {
            self.captures.lock().unwrap().push(config.clone());
            Ok(small_store(100))
        }
    }

    #[async_trait::async_trait]
    impl bus_badger_driver_api::LogicDriver for SlowOpenDriver {
        fn id(&self) -> &'static str {
            "slow"
        }
        fn name(&self) -> &'static str {
            "slow"
        }
        fn description(&self) -> &'static str {
            "slow to open"
        }
        async fn scan(&self) -> bus_badger_driver_api::Result<Vec<DeviceInfo>> {
            Ok(vec![slow_device_info()])
        }
        async fn open(
            &self,
            _device_id: &str,
        ) -> bus_badger_driver_api::Result<Box<dyn bus_badger_driver_api::LogicDevice>> {
            self.opening.notify_one();
            self.finish_open.notified().await;
            Ok(Box::new(SlowOpenDevice {
                info: slow_device_info(),
                captures: Arc::clone(&self.captures),
            }))
        }
    }

    #[tokio::test]
    async fn stop_and_close_reach_a_capture_that_is_still_opening_its_device() {
        for close_tab in [false, true] {
            let opening = Arc::new(tokio::sync::Notify::new());
            let finish_open = Arc::new(tokio::sync::Notify::new());
            let captures = Arc::new(Mutex::new(Vec::new()));
            let mut drivers = DriverRegistry::default();
            drivers.register(SlowOpenDriver {
                opening: Arc::clone(&opening),
                finish_open: Arc::clone(&finish_open),
                captures: Arc::clone(&captures),
            });
            let state = DesktopState::with_drivers(drivers);
            let mut request = demo_request("tab-1", 100);
            request.device = "slow".into();
            request.capture_id = Some("run-2".into());

            let capture = run_capture_core(&state, request, Arc::new(|_| {}));
            let stop = async {
                opening.notified().await;
                // A Stop meant for an earlier capture of this tab, delivered late.
                assert!(!stop_capture_core(&state, "tab-1", Some("run-1")));
                let active = |s: &DesktopState| {
                    let map = s.active_captures.lock().unwrap();
                    map["tab-1"].cancel.load(Ordering::Relaxed)
                };
                assert!(!active(&state));
                if close_tab {
                    state.close_session("tab-1");
                } else {
                    assert!(
                        stop_capture_core(&state, "tab-1", Some("run-2")),
                        "Stop must find the capture while the device opens"
                    );
                }
                finish_open.notify_one();
            };
            let (result, ()) = tokio::time::timeout(Duration::from_secs(10), async {
                tokio::join!(capture, stop)
            })
            .await
            .expect("a stopped capture must end");

            assert_eq!(result.unwrap_err(), CAPTURE_CANCELLED);
            assert!(captures.lock().unwrap().is_empty(), "nothing may be acquired");
            assert!(state.sessions.read().unwrap().is_empty());
            assert!(state.active_captures.lock().unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn trigger_timeout_reaches_the_driver_only_with_a_trigger() {
        for (trigger, expected) in [(true, Some(Value::from(0u64))), (false, None)] {
            let finish_open = Arc::new(tokio::sync::Notify::new());
            finish_open.notify_one();
            let captures = Arc::new(Mutex::new(Vec::new()));
            let mut drivers = DriverRegistry::default();
            drivers.register(SlowOpenDriver {
                opening: Arc::new(tokio::sync::Notify::new()),
                finish_open,
                captures: Arc::clone(&captures),
            });
            let state = DesktopState::with_drivers(drivers);
            let mut request = demo_request("tab-1", 100);
            request.device = "slow".into();
            request.trigger = trigger.then(|| TriggerSpec {
                stages: Vec::new(),
                pre_trigger_ratio: 0.1,
            });
            request.trigger_timeout_ms = Some(0);
            run_capture_core(&state, request, Arc::new(|_| {})).await.unwrap();
            let seen = captures.lock().unwrap();
            assert_eq!(seen[0].options.get("trigger_timeout_ms").cloned(), expected);
        }
    }

    #[test]
    fn a_partly_loaded_file_is_never_a_save_target_for_its_session() {
        let state = DesktopState::new();
        let dir = temp_dir("partial_source");
        std::fs::create_dir(dir.join("sub")).unwrap();
        let source = dir.join("bench.sr");
        std::fs::write(&source, b"x").unwrap();
        state
            .protect_partial_source("tab-1", PartialSource::new(&source).unwrap())
            .unwrap();

        let mut aliases = vec![source.clone(), dir.join("sub").join("..").join("bench.sr")];
        #[cfg(unix)]
        {
            let link = dir.join("link.sr");
            std::os::unix::fs::symlink(&source, &link).unwrap();
            aliases.push(link);
        }
        let hard = dir.join("hard.sr");
        std::fs::hard_link(&source, &hard).unwrap();
        aliases.push(hard);
        let refuses = |alias: &Path| {
            let err = state.check_save_target("tab-1", alias, &[]).unwrap_err();
            assert!(err.starts_with(PARTIAL_SOURCE_PREFIX), "{err}");
        };
        aliases.iter().for_each(|alias| refuses(alias));
        state.check_save_target("tab-1", &dir.join("other.sr"), &[]).unwrap();
        state.check_save_target("tab-2", &source, &[]).unwrap();

        // Renaming the file while it is open does not make it safe to replace.
        let renamed = dir.join("renamed.sr");
        std::fs::rename(&source, &renamed).unwrap();
        refuses(&renamed);
        refuses(&source);
        state.close_session("tab-1");
        assert!(state.partial_sources.lock().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_file_saved_from_another_tab_is_not_a_save_target() {
        let state = DesktopState::new();
        let dir = temp_dir("shared_target");
        std::fs::create_dir(dir.join("sub")).unwrap();
        let saved = dir.join("bench.sr");
        std::fs::write(&saved, b"x").unwrap();
        let hard = dir.join("hard.sr");
        std::fs::hard_link(&saved, &hard).unwrap();
        let others = [saved.to_string_lossy().into_owned()];
        for alias in [&saved, &dir.join("sub").join("..").join("bench.sr"), &hard] {
            let err = state.check_save_target("tab-2", alias, &others).unwrap_err();
            assert!(err.starts_with(SHARED_TARGET_PREFIX), "{err}");
        }
        state.check_save_target("tab-2", &dir.join("new.sr"), &others).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quitting_asks_only_about_unsaved_work_and_never_traps_the_user() {
        let guard = QuitGuard::default();
        let t0 = Instant::now();
        assert!(!guard.must_ask(t0), "nothing unsaved: close right away");

        guard.report(Some(true));
        assert!(guard.must_ask(t0));
        assert!(guard.must_ask(t0 + Duration::from_secs(1)));
        // The frontend never reacted: the next request goes through.
        assert!(!guard.must_ask(t0 + QUIT_ACK_TIMEOUT));

        // A frontend that shows its dialog keeps being asked, however late.
        guard.acknowledge();
        let later = t0 + Duration::from_secs(600);
        assert!(guard.must_ask(later));
        guard.acknowledge();
        assert!(guard.must_ask(later + Duration::from_secs(600)));

        // Only a UI that is there can say that backups are not needed any more.
        for (reported, settled) in [(Some(true), false), (Some(false), true), (None, false)] {
            guard.report(reported);
            assert_eq!(guard.settled.load(Ordering::Relaxed), settled, "{reported:?}");
        }
        assert!(!guard.must_ask(later), "nobody left to ask");
    }

    #[tokio::test]
    async fn failed_first_capture_leaves_no_session_behind() {
        let state = DesktopState::new();
        let sink: CaptureProgressSink = Arc::new(|_| {});
        assert!(run_capture_core(&state, demo_request("tab-new", 0), sink)
            .await
            .is_err());
        assert!(state.sessions.read().unwrap().is_empty());
        assert!(state.active_captures.lock().unwrap().is_empty());
    }

    #[test]
    fn live_acquisition_is_previewed_then_discarded_on_failure() {
        let state = DesktopState::new();
        state.insert_session("tab-1".into(), small_store(400)).unwrap();
        let committed = state.get_session("tab-1").unwrap();

        let live: SharedStore = Arc::new(RwLock::new(
            CaptureStore::with_default_channels(1_000_000, 2).unwrap(),
        ));
        let has_data = state.begin_live_capture("tab-1", Arc::clone(&live)).unwrap();

        // Armed but nothing acquired yet: the waveform still shows the previous capture.
        assert!(Arc::ptr_eq(&state.get_view_session("tab-1").unwrap(), &committed));
        // Decoders / save keep operating on the committed capture throughout.
        assert!(Arc::ptr_eq(&state.get_session("tab-1").unwrap(), &committed));

        // Samples arrive: live streaming preview switches to the new acquisition.
        live.write().unwrap().fill_range(0, 0, 64, true).unwrap();
        assert!(Arc::ptr_eq(&state.get_view_session("tab-1").unwrap(), &live));
        assert!(has_data.load(Ordering::Relaxed));

        // Drivers move the data out of the shared store while finalizing; the view must
        // not flip back to the old capture in that window.
        *live.write().unwrap() = CaptureStore::with_default_channels(1_000_000, 1).unwrap();
        assert!(Arc::ptr_eq(&state.get_view_session("tab-1").unwrap(), &live));
        assert!(Arc::ptr_eq(&state.get_session("tab-1").unwrap(), &committed));

        // The acquisition fails: previous capture is what the tab shows again.
        assert!(state.finish_live_capture("tab-1", &live, None).unwrap());
        assert!(Arc::ptr_eq(&state.get_view_session("tab-1").unwrap(), &committed));
        assert_eq!(committed.read().unwrap().sample_count(), 400);
    }

    #[test]
    fn capture_finishing_after_close_does_not_resurrect_the_session() {
        let state = DesktopState::new();
        let live: SharedStore = Arc::new(RwLock::new(
            CaptureStore::with_default_channels(1_000_000, 2).unwrap(),
        ));
        state.begin_live_capture("tab-1", Arc::clone(&live)).unwrap();
        assert!(state.close_session("tab-1"));

        let committed = state
            .finish_live_capture("tab-1", &live, Some(small_store(400)))
            .unwrap();
        assert!(!committed);
        assert!(state.sessions.read().unwrap().is_empty());

        // A stale acquisition also cannot overwrite a newer one on the same session.
        let newer: SharedStore = Arc::new(RwLock::new(
            CaptureStore::with_default_channels(1_000_000, 2).unwrap(),
        ));
        state.begin_live_capture("tab-2", Arc::clone(&live)).unwrap();
        state.begin_live_capture("tab-2", Arc::clone(&newer)).unwrap();
        assert!(!state
            .finish_live_capture("tab-2", &live, Some(small_store(400)))
            .unwrap());
        assert!(state.get_session("tab-2").is_err());
        assert!(state
            .finish_live_capture("tab-2", &newer, Some(small_store(800)))
            .unwrap());
        assert_eq!(
            state.get_session("tab-2").unwrap().read().unwrap().sample_count(),
            800
        );
    }

    #[tokio::test]
    async fn rename_channel_updates_committed_store_and_tolerates_missing_session() {
        let state = DesktopState::new();
        state.insert_session("tab-1".into(), small_store(400)).unwrap();
        rename_channel_core(&state, "tab-1".into(), 1, "SDA".into())
            .await
            .unwrap();
        assert_eq!(
            state.get_session("tab-1").unwrap().read().unwrap().channels()[1].name,
            "SDA"
        );
        // Out-of-range channel is a real error; an unknown session is not.
        assert!(rename_channel_core(&state, "tab-1".into(), 99, "X".into())
            .await
            .is_err());
        rename_channel_core(&state, "no-such-tab".into(), 0, "X".into())
            .await
            .unwrap();
    }

    // ------------------------------------------------------------------
    // Path-restricted file commands
    // ------------------------------------------------------------------

    #[tokio::test]
    async fn file_commands_reject_paths_the_user_did_not_pick() {
        let state = DesktopState::new();
        let dir = temp_dir("path_grants");
        let secret = dir.join("secret.txt");
        std::fs::write(&secret, "do not leak").unwrap();
        let secret_str = secret.to_string_lossy().into_owned();
        let fresh = dir.join("out.png");
        let fresh_str = fresh.to_string_lossy().into_owned();

        // Nothing was picked yet: every command refuses, and nothing is touched on disk.
        for err in [
            read_text_file_core(&state, &secret_str).unwrap_err(),
            write_text_file_core(&state, &secret_str, "overwritten").unwrap_err(),
            write_binary_file_core(&state, &fresh_str, &[1, 2, 3]).unwrap_err(),
            watch_js_file_core(
                &state,
                "tab-1".into(),
                "an-1".into(),
                &secret_str,
                Duration::from_millis(25),
                |_| {},
            )
            .unwrap_err(),
            read_text_file_core(&state, "relative/path.txt").unwrap_err(),
        ] {
            assert!(err.starts_with(PATH_NOT_ALLOWED_PREFIX), "unexpected error: {err}");
        }
        assert_eq!(std::fs::read_to_string(&secret).unwrap(), "do not leak");
        assert!(!fresh.exists());
        assert!(state.watchers.lock().unwrap().is_empty());

        // An open-dialog pick grants read only.
        state.grant_path(&secret, true, false);
        assert_eq!(read_text_file_core(&state, &secret_str).unwrap(), "do not leak");
        assert!(write_text_file_core(&state, &secret_str, "overwritten").is_err());
        assert_eq!(std::fs::read_to_string(&secret).unwrap(), "do not leak");

        // A save-dialog pick grants write to exactly that destination, even before it exists.
        state.grant_path(&fresh, false, true);
        write_binary_file_core(&state, &fresh_str, &[0x89, b'P', b'N', b'G']).unwrap();
        assert_eq!(std::fs::read(&fresh).unwrap(), vec![0x89, b'P', b'N', b'G']);
        assert!(read_text_file_core(&state, &fresh_str).is_err());
        let sibling = dir.join("other.png").to_string_lossy().into_owned();
        assert!(write_binary_file_core(&state, &sibling, &[1]).is_err());
        // `..` tricks resolve to the real target, which was never granted.
        let sneaky = dir
            .join("sub")
            .join("..")
            .join("other.png")
            .to_string_lossy()
            .into_owned();
        assert!(write_binary_file_core(&state, &sneaky, &[1]).is_err());

        // A watched file stays readable through its watch registration.
        let script = dir.join("decoder.js");
        std::fs::write(&script, "// v1").unwrap();
        let script_str = script.to_string_lossy().into_owned();
        state.grant_path(&script, true, false);
        let source = watch_js_file_core(
            &state,
            "tab-1".into(),
            "an-1".into(),
            &script_str,
            Duration::from_millis(25),
            |_| {},
        )
        .unwrap();
        assert_eq!(source, "// v1");
        state.path_grants.lock().unwrap().read.clear();
        assert_eq!(read_text_file_core(&state, &script_str).unwrap(), "// v1");
        state.close_session("tab-1");
        assert!(read_text_file_core(&state, &script_str).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn granted_path_swapped_for_a_symlink_is_refused() {
        let state = DesktopState::new();
        let dir = temp_dir("path_symlink");
        let secret = dir.join("secret.txt");
        std::fs::write(&secret, "do not leak").unwrap();
        let picked = dir.join("notes.js");
        std::fs::write(&picked, "// mine").unwrap();
        state.grant_path(&picked, true, true);
        let picked_str = picked.to_string_lossy().into_owned();
        assert_eq!(read_text_file_core(&state, &picked_str).unwrap(), "// mine");

        std::fs::remove_file(&picked).unwrap();
        std::os::unix::fs::symlink(&secret, &picked).unwrap();
        assert!(read_text_file_core(&state, &picked_str).is_err());
        assert!(write_text_file_core(&state, &picked_str, "pwned").is_err());
        assert_eq!(std::fs::read_to_string(&secret).unwrap(), "do not leak");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ------------------------------------------------------------------
    // Parent-chain script decoding
    // ------------------------------------------------------------------

    const TMP102_HLA: &str = include_str!("../../../../examples/decoders/tmp102_hla.js");

    /// Raw JS protocol decoder: one frame per pulse on `sig`.
    const EDGE_PROTOCOL: &str = r#"
const meta = {
  id: "edge-proto",
  name: "Edge Protocol",
  kind: "protocol",
  channels: [{ id: "sig", name: "Signal", required: true }]
};
function decode(ctx) {
  const edges = ctx.edges("sig");
  for (let i = 0; i + 1 < edges.length && i < 40; i++) {
    ctx.emit({ start: edges[i].sample, end: edges[i + 1].sample, type: "pulse", label: "p" + i });
  }
}
"#;

    /// HLA whose `meta.input_decoder` names a native decoder that is deliberately *not*
    /// the parent the UI stacked it on.
    const SUMMARY_HLA: &str = r#"
const meta = { id: "summary-hla", name: "Summary", kind: "hla", input_decoder: "uart" };
function decode(ctx) {
  if (ctx.frames.length === 0) return;
  const first = ctx.frames[0];
  const last = ctx.frames[ctx.frames.length - 1];
  ctx.emit({
    start: first.start_sample,
    end: last.end_sample,
    type: "summary",
    label: ctx.frames.length + "x " + first.frame_type
  });
}
"#;

    /// HLA stacked on another HLA.
    const RELABEL_HLA: &str = r#"
const meta = { id: "relabel-hla", name: "Relabel", kind: "hla", input_decoder: "summary-hla" };
function decode(ctx) {
  for (const f of ctx.frames) {
    ctx.emit({ start: f.start_sample, end: f.end_sample, type: "relabel", label: "[" + f.label + "]" });
  }
}
"#;

    async fn demo_store() -> CaptureStore {
        let state = DesktopState::new();
        let mut dev = state.drivers.open_device("demo").await.unwrap();
        let mut store = dev.capture(&CaptureConfig::default()).await.unwrap();
        store.build_pyramids();
        store
    }

    fn channel_map(pairs: &[(&str, usize)]) -> BTreeMap<String, usize> {
        pairs.iter().map(|(k, v)| (k.to_string(), *v)).collect()
    }

    fn native_node(analyzer_id: &str, decoder_id: &str, channels: &[(&str, usize)]) -> UpstreamNode {
        UpstreamNode {
            analyzer_id: analyzer_id.to_string(),
            kind: UpstreamKind::Native,
            decoder_id: Some(decoder_id.to_string()),
            source: None,
            channels: channel_map(channels),
            options: BTreeMap::new(),
            parent: None,
        }
    }

    fn script_node(
        analyzer_id: &str,
        source: &str,
        channels: &[(&str, usize)],
        parent: Option<UpstreamNode>,
    ) -> UpstreamNode {
        UpstreamNode {
            analyzer_id: analyzer_id.to_string(),
            kind: UpstreamKind::Script,
            decoder_id: None,
            source: Some(source.to_string()),
            channels: channel_map(channels),
            options: BTreeMap::new(),
            parent: parent.map(Box::new),
        }
    }

    fn script_request(analyzer_id: &str, source: &str, parent: Option<UpstreamNode>) -> ScriptDecodeRequest {
        ScriptDecodeRequest {
            session_id: "tab-1".to_string(),
            analyzer_id: analyzer_id.to_string(),
            source: source.to_string(),
            channels: BTreeMap::new(),
            options: BTreeMap::new(),
            parent,
        }
    }

    #[tokio::test]
    async fn hla_runs_on_the_native_parent_and_reuses_its_cached_frames() {
        let store = demo_store().await;
        let decoders = bus_badger_decoders::default_registry();
        let cache = Mutex::new(FrameCache::default());
        let i2c_channels = channel_map(&[("scl", 5), ("sda", 6)]);

        // The UI decodes the native parent first; that result lands in the cache.
        let native = run_native_decoder_core(
            &store,
            &decoders,
            &cache,
            "i2c",
            i2c_channels.clone(),
            BTreeMap::new(),
            None,
            DESKTOP_MAX_DECODE_FRAMES,
        )
        .unwrap();
        assert!(!native.frames.is_empty());
        assert!(!native.truncated);
        assert!(!native.cancelled);
        assert_eq!(cache.lock().unwrap().len(), 1);

        let parent = native_node("an-i2c", "i2c", &[("scl", 5), ("sda", 6)]);
        let (res, compiled) = run_script_decoder_core(
            &store,
            &decoders,
            &cache,
            &script_request("an-tmp102", TMP102_HLA, Some(parent.clone())),
        );
        assert!(res.ok, "diagnostic: {:?}", res.diagnostic);
        assert!(compiled.is_some());
        assert_eq!(res.upstream_frame_count, native.frames.len());
        assert!(res.frames.iter().any(|f| f.frame_type == "temperature"));
        // Only the HLA's own output was added: the parent was not decoded a second time.
        assert_eq!(cache.lock().unwrap().len(), 2);

        // Proof of reuse: swap the cached parent output for a sentinel and the HLA sees it.
        let sentinel = Arc::new(vec![
            DecodedFrame::new(10, 20, "address", "sentinel"),
            DecodedFrame::new(20, 30, "stop", "sentinel"),
        ]);
        cache.lock().unwrap().insert(upstream_key(&parent), sentinel);
        let (res2, _) = run_script_decoder_core(
            &store,
            &decoders,
            &cache,
            &script_request("an-tmp102", TMP102_HLA, Some(parent)),
        );
        assert!(res2.ok);
        assert_eq!(res2.upstream_frame_count, 2);

        // A native run with different pins is a different recipe and is decoded for real.
        let other = run_native_decoder_core(
            &store,
            &decoders,
            &cache,
            "i2c",
            channel_map(&[("scl", 6), ("sda", 5)]),
            BTreeMap::new(),
            None,
            DESKTOP_MAX_DECODE_FRAMES,
        );
        if let Ok(other) = other {
            assert!(other.frames.iter().all(|f| f.label != "sentinel"));
        }
    }

    #[tokio::test]
    async fn hla_runs_on_a_js_protocol_parent_not_on_meta_input_decoder() {
        let store = demo_store().await;
        let decoders = bus_badger_decoders::default_registry();
        let cache = Mutex::new(FrameCache::default());

        // SUMMARY_HLA's meta names native "uart", but the UI stacked it on a JS protocol
        // decoder. The old backend re-decoded "uart" with empty pins and fed it nothing.
        let parent = script_node("an-edges", EDGE_PROTOCOL, &[("sig", 1)], None);
        let (res, _) = run_script_decoder_core(
            &store,
            &decoders,
            &cache,
            &script_request("an-summary", SUMMARY_HLA, Some(parent)),
        );
        assert!(res.ok, "diagnostic: {:?}", res.diagnostic);
        assert!(res.upstream_frame_count > 0);
        assert_eq!(res.frames.len(), 1);
        assert_eq!(
            res.frames[0].label,
            format!("{}x pulse", res.upstream_frame_count)
        );

        // With no parent configured the script gets no upstream frames at all.
        let (orphan, _) = run_script_decoder_core(
            &store,
            &decoders,
            &cache,
            &script_request("an-summary", SUMMARY_HLA, None),
        );
        assert!(orphan.ok);
        assert_eq!(orphan.upstream_frame_count, 0);
        assert!(orphan.frames.is_empty());
    }

    #[tokio::test]
    async fn hla_stacks_on_another_hla_through_the_full_chain() {
        let store = demo_store().await;
        let decoders = bus_badger_decoders::default_registry();
        let cache = Mutex::new(FrameCache::default());

        let edges = script_node("an-edges", EDGE_PROTOCOL, &[("sig", 1)], None);
        let summary = script_node("an-summary", SUMMARY_HLA, &[], Some(edges));
        // Cold cache: the whole chain (protocol -> HLA -> HLA) is executed by the backend.
        let (res, _) = run_script_decoder_core(
            &store,
            &decoders,
            &cache,
            &script_request("an-relabel", RELABEL_HLA, Some(summary.clone())),
        );
        assert!(res.ok, "diagnostic: {:?}", res.diagnostic);
        assert_eq!(res.upstream_frame_count, 1);
        assert_eq!(res.frames.len(), 1);
        assert!(res.frames[0].label.starts_with('[') && res.frames[0].label.ends_with("x pulse]"));
        // edges + summary + relabel
        assert_eq!(cache.lock().unwrap().len(), 3);

        // Editing the grandparent's pins changes every recipe key below it.
        let edges_moved = script_node("an-edges", EDGE_PROTOCOL, &[("sig", 2)], None);
        let summary_moved = script_node("an-summary", SUMMARY_HLA, &[], Some(edges_moved));
        assert_ne!(upstream_key(&summary), upstream_key(&summary_moved));
    }

    #[tokio::test]
    async fn stacking_cycles_and_broken_parents_become_diagnostics() {
        let store = demo_store().await;
        let decoders = bus_badger_decoders::default_registry();
        let cache = Mutex::new(FrameCache::default());

        // an-a -> an-b -> an-a
        let loop_back = script_node("an-a", SUMMARY_HLA, &[], None);
        let b = script_node("an-b", SUMMARY_HLA, &[], Some(loop_back));
        let (res, compiled) = run_script_decoder_core(
            &store,
            &decoders,
            &cache,
            &script_request("an-a", SUMMARY_HLA, Some(b)),
        );
        assert!(!res.ok);
        assert!(compiled.is_none());
        let diag = res.diagnostic.unwrap();
        assert_eq!(diag.kind, "stacking");
        assert!(diag.message.contains("cycle"), "{}", diag.message);
        assert_eq!(cache.lock().unwrap().len(), 0, "nothing runs for a cyclic stack");

        // Absurdly deep stacks are refused up front as well.
        let mut deep = script_node("an-0", EDGE_PROTOCOL, &[("sig", 1)], None);
        for i in 1..=MAX_CHAIN_DEPTH {
            deep = script_node(&format!("an-{i}"), SUMMARY_HLA, &[], Some(deep));
        }
        let (res, _) = run_script_decoder_core(
            &store,
            &decoders,
            &cache,
            &script_request("an-top", SUMMARY_HLA, Some(deep)),
        );
        assert_eq!(res.diagnostic.unwrap().kind, "stacking");

        // A parent that cannot run is reported against the child instead of feeding it nothing.
        let broken = script_node("an-broken", "this is not javascript (", &[], None);
        let (res, _) = run_script_decoder_core(
            &store,
            &decoders,
            &cache,
            &script_request("an-child", SUMMARY_HLA, Some(broken)),
        );
        assert!(!res.ok);
        let diag = res.diagnostic.unwrap();
        assert_eq!(diag.kind, "upstream");
        assert!(diag.message.contains("an-broken"), "{}", diag.message);

        let unknown = native_node("an-x", "no-such-decoder", &[]);
        let (res, _) = run_script_decoder_core(
            &store,
            &decoders,
            &cache,
            &script_request("an-child", SUMMARY_HLA, Some(unknown)),
        );
        assert_eq!(res.diagnostic.unwrap().kind, "upstream");
    }

    #[test]
    fn activity_self_test_event_is_not_disguised_as_a_real_tool_call() {
        let event = build_activity_self_test_event();
        assert_eq!(event.tool, ACTIVITY_SELF_TEST_TOOL);
        assert_ne!(event.tool, "get_capture_info");
        assert!(event.summary.contains("not an agent tool call"));
        assert_eq!(event.jump_sample, None);
        assert_eq!(event.script_id, None);
    }

    #[test]
    fn frame_cache_evicts_oldest_entries_and_skips_oversized_results() {
        let mut cache = FrameCache::default();
        let frames = |n: usize| {
            Arc::new(
                (0..n as u64)
                    .map(|i| DecodedFrame::new(i, i + 1, "x", "x"))
                    .collect::<Vec<_>>(),
            )
        };
        cache.insert("a".into(), frames(10));
        cache.insert("b".into(), frames(10));
        assert_eq!(cache.len(), 2);
        // Re-inserting a key replaces it without double counting.
        cache.insert("a".into(), frames(20));
        assert_eq!(cache.total_frames, 30);
        // Force the budget: the oldest entry ("b") goes first.
        cache.total_frames = FRAME_CACHE_MAX_FRAMES;
        cache.insert("c".into(), frames(5));
        assert!(cache.get("b").is_none());
        assert!(cache.get("c").is_some());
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

    #[tokio::test]
    async fn run_native_decoder_core_respects_max_frames_without_caching() {
        let store = demo_store().await;
        let decoders = bus_badger_decoders::default_registry();
        let cache = Mutex::new(FrameCache::default());
        let res = run_native_decoder_core(
            &store,
            &decoders,
            &cache,
            "i2c",
            channel_map(&[("scl", 5), ("sda", 6)]),
            BTreeMap::new(),
            None,
            3,
        )
        .unwrap();
        assert_eq!(res.frames.len(), 3);
        assert!(res.truncated);
        assert_eq!(res.stop_reason, Some("frame_limit"));
        assert!(!res.cancelled);
        assert_eq!(res.max_frames, 3);
        assert_eq!(cache.lock().unwrap().len(), 0, "truncated result must not be cached");
    }

    #[tokio::test]
    async fn run_native_decoder_core_respects_cancel_flag_without_caching() {
        let store = demo_store().await;
        let decoders = bus_badger_decoders::default_registry();
        let cache = Mutex::new(FrameCache::default());
        let flag = AtomicBool::new(true);
        let res = run_native_decoder_core(
            &store,
            &decoders,
            &cache,
            "i2c",
            channel_map(&[("scl", 5), ("sda", 6)]),
            BTreeMap::new(),
            Some(&flag),
            DESKTOP_MAX_DECODE_FRAMES,
        )
        .unwrap();
        assert!(res.frames.is_empty());
        assert!(res.truncated);
        assert_eq!(res.stop_reason, Some("cancelled"));
        assert!(res.cancelled);
        assert_eq!(cache.lock().unwrap().len(), 0, "cancelled result must not be cached");
    }

    #[test]
    fn begin_decode_supersedes_previous_and_close_session_cancels_tab_decodes() {
        let state = DesktopState::new();
        state.insert_session("tab-1".into(), small_store(100)).unwrap();
        state.insert_session("tab-2".into(), small_store(100)).unwrap();

        let first = state.begin_decode("tab-1", "an-1");
        let second = state.begin_decode("tab-1", "an-1");
        assert!(first.load(Ordering::Relaxed), "superseded decode must be cancelled");
        assert!(!second.load(Ordering::Relaxed));

        // Finishing the stale token must not clear the newer entry.
        state.finish_decode("tab-1", "an-1", &first);
        assert_eq!(state.active_decodes.lock().unwrap().len(), 1);

        let other_tab = state.begin_decode("tab-2", "an-1");
        assert_eq!(state.cancel_decode("tab-1", Some("missing")), 0);
        assert!(state.close_session("tab-1"));
        assert!(second.load(Ordering::Relaxed), "close_session must cancel tab decodes");
        assert!(!other_tab.load(Ordering::Relaxed), "other tab's decode must be untouched");
        state.finish_decode("tab-2", "an-1", &other_tab);
    }
}
