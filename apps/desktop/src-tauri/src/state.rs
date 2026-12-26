//! What the backend holds: captures by session, running work, and which files it may touch.

use crate::log::TELEMETRY_MANAGER;
use crate::{recovery, telemetry};
use bus_badger_core::{cleanup_stale_spool_files, CaptureStore, DecodedFrame};
use bus_badger_decoders::DecoderRegistry;
use bus_badger_driver_api::DriverRegistry;
use bus_badger_script_runtime::ScriptDecoder;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use tokio::task::JoinHandle;

pub(crate) type SharedStore = Arc<RwLock<CaptureStore>>;

/// Upper bound on decoded frames kept per session for parent-chain reuse. Results larger
/// than this are simply re-decoded on demand instead of being pinned in memory.
pub(crate) const FRAME_CACHE_MAX_FRAMES: usize = 2_000_000;

/// Per-session cache of decoded frames keyed by a hash of the full decode recipe
/// (decoder or script source, channel map, options and the parent recipe). Stacked
/// analyzers look their parent's output up here instead of decoding it again.
#[derive(Default)]
pub(crate) struct FrameCache {
    entries: HashMap<String, Arc<Vec<DecodedFrame>>>,
    order: VecDeque<String>,
    pub(crate) total_frames: usize,
}

impl FrameCache {
    pub(crate) fn get(&self, key: &str) -> Option<Arc<Vec<DecodedFrame>>> {
        self.entries.get(key).cloned()
    }

    pub(crate) fn insert(&mut self, key: String, frames: Arc<Vec<DecodedFrame>>) {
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
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }
}

/// Backend state for one capture tab.
pub(crate) struct SessionSlot {
    /// The capture the tab currently owns: decoders, save and export all read this.
    committed: Option<SharedStore>,
    /// Store being filled by an in-flight acquisition. Waveform queries switch to it as
    /// soon as it holds samples; it only replaces `committed` when the capture succeeds.
    pub(crate) live: Option<LiveCapture>,
    /// Decoded-frame cache for `committed`. Replaced wholesale whenever `committed` is.
    frames: Arc<Mutex<FrameCache>>,
}

#[derive(Clone)]
pub(crate) struct LiveCapture {
    store: SharedStore,
    /// Sticky: set once the acquisition has produced samples. Drivers move the data out
    /// of the shared store while they finalize, so "currently non-empty" is not enough to
    /// keep the waveform on the new acquisition until it is committed.
    has_data: Arc<AtomicBool>,
}

pub(crate) struct WatchEntry {
    pub(crate) handle: JoinHandle<()>,
    pub(crate) path: PathBuf,
}

/// Paths the user explicitly chose in a native dialog during this run. The text/binary
/// file commands refuse everything else, so the webview cannot read or write arbitrary
/// files even if it is tricked into asking.
#[derive(Default)]
pub(crate) struct PathGrants {
    pub(crate) read: HashSet<PathBuf>,
    write: HashSet<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PathAccess {
    Read,
    Write,
}

/// Prefix of the error returned when a file command is called with a path the user did
/// not pick. The frontend matches on it to fall back to a save dialog.
pub(crate) const PATH_NOT_ALLOWED_PREFIX: &str = "PATH_NOT_ALLOWED:";

/// Prefix of the error returned instead of saving over a file that was only partly loaded.
pub(crate) const PARTIAL_SOURCE_PREFIX: &str = "PARTIAL_SOURCE:";

/// Prefix of the error returned instead of saving over what was saved from another open tab.
pub(crate) const SHARED_TARGET_PREFIX: &str = "SHARED_TARGET:";

/// A file that holds more than was loaded from it.
pub(crate) struct PartialSource {
    pub(crate) path: PathBuf,
    /// The file itself, which stays recognisable when it is renamed or reached through a hard
    /// link. Keeping it open also keeps the system from giving its identity to a new file.
    file: Option<same_file::Handle>,
}

impl PartialSource {
    /// Call before loading, so this is the file the data comes from.
    pub(crate) fn new(path: &Path) -> Result<Self, String> {
        Ok(Self {
            path: normalize_user_path(path)?,
            file: same_file::Handle::from_path(path).ok(),
        })
    }

    /// The source as recorded by an earlier run. It may not be reachable right now, e.g. on a
    /// drive that is not connected, but it can come back.
    pub(crate) fn from_backup(path: PathBuf) -> Self {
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
pub(crate) struct ActiveCapture {
    /// The frontend's id for this one acquisition, so a late Stop cannot hit the next.
    pub(crate) capture_id: Option<String>,
    pub(crate) cancel: Arc<AtomicBool>,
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
    pub(crate) telemetry: Arc<telemetry::TelemetryManager>,
    pub(crate) drivers: DriverRegistry,
    pub(crate) decoders: Arc<DecoderRegistry>,
    pub(crate) sessions: RwLock<HashMap<String, SessionSlot>>,
    pub(crate) scripts: Arc<Mutex<HashMap<String, ScriptDecoder>>>,
    /// JS file watchers keyed by `(session_id, analyzer_id)` so closing a tab can stop
    /// exactly its own watchers.
    pub(crate) watchers: Mutex<HashMap<(String, String), WatchEntry>>,
    pub(crate) active_captures: Mutex<HashMap<String, ActiveCapture>>,
    pub(crate) active_decodes: Mutex<HashMap<(String, String), Arc<AtomicBool>>>,
    pub(crate) path_grants: Mutex<PathGrants>,
    /// Files that hold more than could be loaded from them (analog channels, ...), by the
    /// session showing them. That session must never save over its file.
    pub(crate) partial_sources: Mutex<HashMap<String, PartialSource>>,
    pub(crate) hardware_lock: tokio::sync::Mutex<()>,
    pub(crate) recovery: Arc<recovery::RecoveryStore>,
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

    pub(crate) fn with_drivers(drivers: DriverRegistry) -> Self {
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
    pub(crate) fn get_session(&self, session_id: &str) -> Result<SharedStore, String> {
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
    pub(crate) fn get_session_with_cache(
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
    pub(crate) fn get_view_session(&self, session_id: &str) -> Result<SharedStore, String> {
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
    pub(crate) fn insert_session(&self, session_id: String, store: CaptureStore) -> Result<(), String> {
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
    pub(crate) fn begin_live_capture(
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
    pub(crate) fn finish_live_capture(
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

    pub(crate) fn begin_decode(&self, session_id: &str, analyzer_id: &str) -> Arc<AtomicBool> {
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

    pub(crate) fn finish_decode(&self, session_id: &str, analyzer_id: &str, flag: &Arc<AtomicBool>) {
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

    pub(crate) fn protect_partial_source(&self, session_id: &str, source: PartialSource) -> Result<(), String> {
        self.partial_sources
            .lock()
            .map_err(|_| "partial source lock poisoned".to_string())?
            .insert(session_id.to_string(), source);
        Ok(())
    }

    /// Refuse to replace the file a session was only partly loaded from, whatever spelling
    /// or link it is reached through, or one of `others`: files saved from other open tabs.
    pub(crate) fn check_save_target(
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

    pub(crate) fn grant_path(&self, path: &Path, read: bool, write: bool) {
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
    pub(crate) fn check_path(&self, path: &str, access: PathAccess) -> Result<PathBuf, String> {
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
