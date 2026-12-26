//! Keeps a copy of every unsaved capture on disk, so a crash, a power cut or a logout does
//! not lose it.
//!
//! Layout below the recovery directory:
//!
//! ```text
//! index.lock              held briefly while run directories are created or claimed
//! run-<pid>-<time>/
//!   run.lock              held for as long as the owning process lives
//!   <n>.json              one unsaved capture: its title, annotations and data file
//!   <n>-<revision>.sr     its samples
//! ```
//!
//! The samples are written once per acquisition; later edits only replace the small JSON
//! file. The JSON is what makes a capture exist: it is written after the samples it names and
//! removed before them, so an interruption at any point leaves a usable pair or nothing.

use bus_badger_core::{
    disk_available_bytes, save_sr_with_session_to_writer, sync_dir, sync_file, CaptureStore,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

type SharedStore = Arc<RwLock<CaptureStore>>;

const INDEX_LOCK: &str = "index.lock";
const RUN_LOCK: &str = "run.lock";
const RUN_PREFIX: &str = "run-";
const ENTRY_VERSION: u32 = 1;
/// Backups never use the last of the disk; the user's own files need it more.
const MIN_FREE_DISK_BYTES: u64 = 512 * 1024 * 1024;
/// How much is written between two looks at the free disk space.
const DISK_CHECK_INTERVAL_BYTES: u64 = 32 * 1024 * 1024;

/// What the frontend knows about an unsaved capture.
#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    pub title: String,
    pub session_json: String,
    /// A file that holds more than was loaded from it; must not be saved over.
    pub partial_source: Option<PathBuf>,
}

/// An unsaved capture of an earlier run, offered to the user.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct RecoverableCapture {
    pub id: String,
    pub title: String,
    pub saved_at_ms: u64,
    pub sample_rate: u64,
    pub sample_count: u64,
}

/// Where to load an offered capture from.
#[derive(Debug, Clone)]
pub struct RecoverySource {
    pub data_path: PathBuf,
    pub snapshot: Snapshot,
    /// The samples may have been written before the last rename.
    pub channel_names: Vec<String>,
}

/// Contents of `<n>.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct EntryFile {
    version: u32,
    title: String,
    saved_at_ms: u64,
    sample_rate: u64,
    sample_count: u64,
    data_file: String,
    session_json: String,
    channel_names: Vec<String>,
    #[serde(default)]
    partial_source: Option<PathBuf>,
}

struct Entry {
    dir: PathBuf,
    /// `<n>`, unique within `dir`.
    stem: String,
    revision: u64,
    file: EntryFile,
    /// The capture whose samples are in the data file.
    source: Weak<RwLock<CaptureStore>>,
    /// For a capture on offer: the session it was restored as.
    session: Option<String>,
}

impl Entry {
    fn id(&self) -> String {
        let run = self.dir.file_name().unwrap_or_default().to_string_lossy();
        format!("{run}/{}", self.stem)
    }

    fn meta_path(&self) -> PathBuf {
        self.dir.join(format!("{}.json", self.stem))
    }

    fn data_path(&self) -> PathBuf {
        self.dir.join(&self.file.data_file)
    }

    fn write_meta(&self) -> Result<(), String> {
        let json = serde_json::to_vec(&self.file).map_err(|e| e.to_string())?;
        // The old file stays in place until the new one replaces it in a single step.
        let tmp = self.dir.join(format!("{}.tmp", self.stem));
        let written = File::create(&tmp).and_then(|mut file| {
            file.write_all(&json)?;
            sync_file(&file)?;
            drop(file);
            fs::rename(&tmp, self.meta_path())
        });
        if written.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        written.map_err(|e| e.to_string())
    }

    fn delete(&self) -> Result<(), String> {
        remove_if_present(&self.meta_path())?;
        let _ = sync_dir(&self.dir);
        remove_if_present(&self.data_path())
    }
}

/// A run directory this process owns. The lock goes when the process does, however it ends.
struct RunDir {
    path: PathBuf,
    _lock: File,
}

#[derive(Default)]
struct Inner {
    run: Option<RunDir>,
    /// Directories of ended runs, kept locked so no other window offers the same captures.
    claimed: Vec<RunDir>,
    next_stem: u64,
    /// Unsaved captures of open tabs, by session.
    active: HashMap<String, Entry>,
    /// Captures the user has neither restored nor discarded. A restored one stays here until
    /// its tab is first backed up: only then has it certainly arrived in the UI.
    offered: Vec<Entry>,
}

impl Inner {
    fn offered_as(&self, session_id: &str) -> Option<usize> {
        self.offered
            .iter()
            .position(|entry| entry.session.as_deref() == Some(session_id))
    }
}

pub struct RecoveryStore {
    root: Option<PathBuf>,
    inner: Mutex<Inner>,
    /// Captures somebody needs write access to, which a backup may be reading.
    writers_waiting: Mutex<Vec<StoreId>>,
    quitting: AtomicBool,
    /// [`sync_dir`], unless a test needs it to fail.
    sync_dir: fn(&Path) -> io::Result<()>,
}

/// The address of a capture that is alive.
type StoreId = usize;

fn store_id(store: &SharedStore) -> StoreId {
    Arc::as_ptr(store) as StoreId
}

/// While this exists, a running backup lets go of `store`. See
/// [`RecoveryStore::yield_to_writer`].
pub struct WriterTurn<'a> {
    recovery: &'a RecoveryStore,
    store: SharedStore,
}

impl Drop for WriterTurn<'_> {
    fn drop(&mut self) {
        let mut waiting = self.recovery.writers_waiting();
        if let Some(at) = waiting.iter().position(|id| *id == store_id(&self.store)) {
            waiting.swap_remove(at);
        }
    }
}

pub fn default_recovery_dir() -> Option<PathBuf> {
    bus_badger_core::default_diagnostics_dir().map(|dir| dir.join("recovery"))
}

impl RecoveryStore {
    pub fn new(root: Option<PathBuf>) -> Self {
        Self {
            root,
            inner: Mutex::default(),
            writers_waiting: Mutex::default(),
            quitting: AtomicBool::new(false),
            sync_dir,
        }
    }

    fn lock(&self) -> Result<MutexGuard<'_, Inner>, String> {
        self.inner
            .lock()
            .map_err(|_| "recovery lock poisoned".to_string())
    }

    fn writers_waiting(&self) -> MutexGuard<'_, Vec<StoreId>> {
        self.writers_waiting
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Hold the result while waiting for write access to `store`. A backup of a large
    /// capture reads it for seconds; a writer queued behind that would block every waveform
    /// query as well.
    pub fn yield_to_writer(&self, store: &SharedStore) -> WriterTurn<'_> {
        self.writers_waiting().push(store_id(store));
        WriterTurn {
            recovery: self,
            store: Arc::clone(store),
        }
    }

    fn must_stop(&self, store: StoreId) -> bool {
        self.quitting.load(Ordering::Acquire) || self.writers_waiting().contains(&store)
    }

    /// Bring the backup of `session_id` up to date. Does file I/O; not for the main thread.
    pub fn back_up(
        &self,
        session_id: &str,
        store: &SharedStore,
        snapshot: Snapshot,
    ) -> Result<(), String> {
        let mut inner = self.lock()?;
        if self.quitting.load(Ordering::Acquire) {
            return Ok(());
        }
        // A capture restored as this session has arrived in the UI.
        if let Some(at) = inner.offered_as(session_id) {
            let entry = inner.offered.remove(at);
            inner.active.insert(session_id.to_string(), entry);
        }
        let source = Arc::downgrade(store);
        let (dir, stem, old_revision) = match inner.active.get(session_id) {
            Some(entry) => (entry.dir.clone(), entry.stem.clone(), entry.revision),
            None => {
                let dir = self.own_run_dir(&mut inner)?;
                inner.next_stem += 1;
                (dir, inner.next_stem.to_string(), 0)
            }
        };
        let old = inner.active.get(session_id);
        // Unchanged samples are already on disk.
        let written = old.filter(|entry| entry.source.ptr_eq(&source));
        let (revision, data_file, (sample_rate, sample_count)) = match written {
            Some(entry) => (
                old_revision,
                entry.file.data_file.clone(),
                (entry.file.sample_rate, entry.file.sample_count),
            ),
            None => {
                let revision = old_revision + 1;
                let name = format!("{stem}-{revision}.sr");
                let path = dir.join(&name);
                let summary = self.write_data(&path, store, &snapshot.session_json)?;
                // The JSON file must not outlive a power cut that its samples do not.
                if let Err(e) = (self.sync_dir)(&dir) {
                    let _ = fs::remove_file(path);
                    return Err(e.to_string());
                }
                (revision, name, summary)
            }
        };
        let superseded = match written {
            Some(_) => None,
            None => old.map(Entry::data_path),
        };
        let wrote_data = written.is_none();
        let channel_names = store
            .read()
            .map_err(|_| "session lock poisoned".to_string())?
            .channels()
            .iter()
            .map(|channel| channel.name.clone())
            .collect();
        let entry = Entry {
            dir,
            stem,
            revision,
            file: EntryFile {
                version: ENTRY_VERSION,
                title: snapshot.title,
                saved_at_ms: now_ms(),
                sample_rate,
                sample_count,
                data_file,
                session_json: snapshot.session_json,
                channel_names,
                partial_source: snapshot.partial_source,
            },
            source,
            session: None,
        };
        if let Err(e) = entry.write_meta() {
            // The previous backup, if there is one, stays valid.
            if wrote_data {
                let _ = fs::remove_file(entry.data_path());
            }
            return Err(e);
        }
        let synced = (self.sync_dir)(&entry.dir);
        inner.active.insert(session_id.to_string(), entry);
        // Until then, a power cut could bring the old JSON file back: it needs its samples.
        synced.map_err(|e| e.to_string())?;
        if let Some(path) = superseded {
            let _ = fs::remove_file(path);
        }
        Ok(())
    }

    /// Write the samples of `store`, starting over whenever a writer needs it meanwhile.
    fn write_data(
        &self,
        path: &Path,
        store: &SharedStore,
        session_json: &str,
    ) -> Result<(u64, u64), String> {
        loop {
            while self.must_stop(store_id(store)) {
                if self.quitting.load(Ordering::Acquire) {
                    return Err("the app is quitting".to_string());
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            let result = self.try_write_data(path, store, session_json);
            match result {
                Ok(summary) => return Ok(summary),
                Err(e) => {
                    let _ = fs::remove_file(path);
                    if let WriteError::Failed(message) = e {
                        return Err(message);
                    }
                }
            }
        }
    }

    fn try_write_data(
        &self,
        path: &Path,
        shared: &SharedStore,
        session_json: &str,
    ) -> Result<(u64, u64), WriteError> {
        let failed = |e: &dyn std::fmt::Display| WriteError::Failed(e.to_string());
        let store = shared.read().map_err(|e| failed(&e))?;
        let file = File::create(path).map_err(|e| failed(&e))?;
        let mut writer = BackupWriter {
            file,
            path,
            recovery: self,
            store: store_id(shared),
            until_disk_check: 0,
            stopped_by: None,
        };
        let saved = save_sr_with_session_to_writer(&store, &mut writer, Some(session_json));
        // The writer knows why it stopped; the archive library does not always pass that on.
        if let Some(reason) = writer.stopped_by {
            return Err(reason);
        }
        saved.map_err(|e| failed(&e))?;
        sync_file(&writer.file).map_err(|e| failed(&e))?;
        Ok((store.sample_rate(), store.sample_count()))
    }

    /// The capture of `session_id` was saved, or its tab closed: its backup is not needed.
    pub fn forget(&self, session_id: &str) -> Result<(), String> {
        let mut inner = self.lock()?;
        if let Some(entry) = inner.active.get(session_id) {
            entry.delete()?;
            inner.active.remove(session_id);
        }
        if let Some(at) = inner.offered_as(session_id) {
            inner.offered[at].delete()?;
            inner.offered.remove(at);
        }
        Ok(())
    }

    /// The user is quitting and has decided about every open tab. Captures still on offer
    /// are kept: the user has not decided about those, unless they were restored as one of
    /// `open_tabs`. Stops a backup in progress and refuses later ones. Does file I/O.
    pub fn forget_open_tabs_and_quit(&self, open_tabs: &[String]) {
        self.quitting.store(true, Ordering::Release);
        if let Ok(mut inner) = self.lock() {
            for (_, entry) in inner.active.drain() {
                let _ = entry.delete();
            }
            for session_id in open_tabs {
                if let Some(at) = inner.offered_as(session_id) {
                    let _ = inner.offered.remove(at).delete();
                }
            }
        }
    }

    /// Unsaved captures nobody shows. For a UI that has just started and has no tabs: what
    /// this process still has backed up belonged to tabs of a UI that is gone.
    /// The second value is the sessions of those tabs, which nobody needs any more.
    pub fn offer(&self) -> Result<(Vec<RecoverableCapture>, Vec<String>), String> {
        let mut inner = self.lock()?;
        let mut ownerless = Vec::new();
        for entry in &mut inner.offered {
            ownerless.extend(entry.session.take());
        }
        let lost: Vec<_> = inner.active.drain().collect();
        for (session, entry) in lost {
            ownerless.push(session);
            inner.offered.push(entry);
        }
        self.claim_ended_runs(&mut inner)?;
        inner.offered.sort_by_key(|entry| entry.file.saved_at_ms);
        let captures = inner
            .offered
            .iter()
            .map(|entry| RecoverableCapture {
                id: entry.id(),
                title: entry.file.title.clone(),
                saved_at_ms: entry.file.saved_at_ms,
                sample_rate: entry.file.sample_rate,
                sample_count: entry.file.sample_count,
            })
            .collect();
        Ok((captures, ownerless))
    }

    pub fn source_of(&self, id: &str) -> Result<RecoverySource, String> {
        let inner = self.lock()?;
        let entry = inner
            .offered
            .iter()
            .find(|entry| entry.id() == id)
            .ok_or_else(|| format!("no recoverable capture '{id}'"))?;
        Ok(RecoverySource {
            data_path: entry.data_path(),
            snapshot: Snapshot {
                title: entry.file.title.clone(),
                session_json: entry.file.session_json.clone(),
                partial_source: entry.file.partial_source.clone(),
            },
            channel_names: entry.file.channel_names.clone(),
        })
    }

    /// The offered capture `id` was loaded into `store` as `session_id`. Its files stay as
    /// they are and become the backup of that session.
    pub fn restored(&self, id: &str, session_id: &str, store: &SharedStore) -> Result<(), String> {
        let mut inner = self.lock()?;
        let entry = inner
            .offered
            .iter_mut()
            .find(|entry| entry.id() == id)
            .ok_or_else(|| format!("no recoverable capture '{id}'"))?;
        entry.source = Arc::downgrade(store);
        entry.session = Some(session_id.to_string());
        Ok(())
    }

    pub fn discard_offered(&self, id: &str) -> Result<(), String> {
        let mut inner = self.lock()?;
        let Some(position) = inner.offered.iter().position(|entry| entry.id() == id) else {
            return Ok(());
        };
        inner.offered[position].delete()?;
        inner.offered.remove(position);
        Ok(())
    }

    fn own_run_dir(&self, inner: &mut Inner) -> Result<PathBuf, String> {
        if let Some(run) = &inner.run {
            return Ok(run.path.clone());
        }
        let root = self.root.as_deref().ok_or("no directory for backups")?;
        create_private_dir(root).map_err(|e| e.to_string())?;
        let _index = lock_index(root)?;
        let path = root.join(format!("{RUN_PREFIX}{}-{}", std::process::id(), now_ns()));
        create_private_dir(&path).map_err(|e| e.to_string())?;
        let lock = open_lock_file(&path.join(RUN_LOCK)).map_err(|e| e.to_string())?;
        lock.try_lock().map_err(|e| e.to_string())?;
        // The backups in it are only as safe as the directory itself.
        for dir in [Some(root), root.parent()].into_iter().flatten() {
            (self.sync_dir)(dir).map_err(|e| e.to_string())?;
        }
        inner.run = Some(RunDir {
            path: path.clone(),
            _lock: lock,
        });
        Ok(path)
    }

    /// Take over the directories of runs that have ended.
    fn claim_ended_runs(&self, inner: &mut Inner) -> Result<(), String> {
        let Some(root) = self.root.as_deref().filter(|root| root.is_dir()) else {
            return Ok(());
        };
        let _index = lock_index(root)?;
        for dir in fs::read_dir(root).map_err(|e| e.to_string())?.flatten() {
            let path = dir.path();
            let is_run = is_run_name(&dir.file_name().to_string_lossy());
            let ours = inner.run.iter().chain(&inner.claimed).any(|run| run.path == path);
            // Not `path.is_dir()`, which follows links to directories that are not ours.
            let is_dir = dir.file_type().is_ok_and(|kind| kind.is_dir());
            if !is_run || ours || !is_dir {
                continue;
            }
            // Without a lock file, it is not a directory this app has made.
            let lock_path = path.join(RUN_LOCK);
            if !fs::symlink_metadata(&lock_path).is_ok_and(|lock| lock.is_file()) {
                continue;
            }
            let Ok(lock) = open_lock_file(&lock_path) else {
                continue;
            };
            if lock.try_lock().is_err() {
                continue; // still running
            }
            let found = read_entries(&path);
            if found.entries.is_empty() && !found.unreadable {
                drop(lock);
                let _ = fs::remove_file(&lock_path);
                // Fails, as it should, if there is anything in it that is not ours.
                let _ = fs::remove_dir(&path);
                continue;
            }
            inner.offered.extend(found.entries);
            inner.claimed.push(RunDir { path, _lock: lock });
        }
        Ok(())
    }
}

struct FoundEntries {
    entries: Vec<Entry>,
    /// Something in the directory could not be understood (damaged, or written by a newer
    /// version), so nothing in it may be cleaned up.
    unreadable: bool,
}

/// Read the captures of an ended run and clear away what an interrupted write left behind.
fn read_entries(dir: &Path) -> FoundEntries {
    let mut found = FoundEntries {
        entries: Vec::new(),
        unreadable: false,
    };
    let Ok(files) = fs::read_dir(dir) else {
        found.unreadable = true;
        return found;
    };
    let mut others = Vec::new();
    for file in files {
        let Ok(path) = file.map(|file| file.path()) else {
            // The rest is unknown, maybe including the JSON file of samples seen here.
            found.unreadable = true;
            break;
        };
        if path.extension().is_none_or(|ext| ext != "json") {
            others.push(path);
            continue;
        }
        let stem = path.file_stem().and_then(|stem| stem.to_str());
        let file = fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<EntryFile>(&bytes).ok())
            .filter(|file| file.version == ENTRY_VERSION && is_data_name(&file.data_file))
            // A copy of a JSON file must not lay claim to the samples of the original.
            .filter(|file| file.data_file.split('-').next() == stem)
            .filter(|file| {
                fs::symlink_metadata(dir.join(&file.data_file)).is_ok_and(|data| data.is_file())
            });
        match (file, stem) {
            (Some(file), Some(stem)) => found.entries.push(Entry {
                dir: dir.to_path_buf(),
                stem: stem.to_string(),
                revision: data_revision(&file.data_file),
                file,
                source: Weak::new(),
                session: None,
            }),
            _ => found.unreadable = true,
        }
    }
    if !found.unreadable {
        for path in others {
            let in_use = found.entries.iter().any(|entry| entry.data_path() == path);
            if !in_use && is_leftover_name(&path) {
                let _ = fs::remove_file(path);
            }
        }
    }
    found
}

/// The `<revision>` in `<n>-<revision>.sr`.
fn data_revision(name: &str) -> u64 {
    name.strip_suffix(".sr")
        .and_then(|name| name.rsplit_once('-'))
        .and_then(|(_, revision)| revision.parse().ok())
        .unwrap_or(0)
}

fn is_number(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit())
}

/// `run-<pid>-<time>`
fn is_run_name(name: &str) -> bool {
    name.strip_prefix(RUN_PREFIX)
        .and_then(|name| name.split_once('-'))
        .is_some_and(|(pid, time)| is_number(pid) && is_number(time))
}

/// `<n>-<revision>.sr`, so nothing outside the directory and no other kind of file.
fn is_data_name(name: &str) -> bool {
    name.strip_suffix(".sr")
        .and_then(|name| name.split_once('-'))
        .is_some_and(|(stem, revision)| is_number(stem) && is_number(revision))
}

/// Whether an interrupted backup may have left a file of this name.
fn is_leftover_name(path: &Path) -> bool {
    path.file_name().and_then(|name| name.to_str()).is_some_and(|name| {
        is_data_name(name) || name.strip_suffix(".tmp").is_some_and(is_number)
    })
}

fn remove_if_present(path: &Path) -> Result<(), String> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e.to_string()),
        _ => Ok(()),
    }
}

/// Captures may show things that are nobody else's business.
fn create_private_dir(path: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(path)
}

fn open_lock_file(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
}

/// Keeps other processes from claiming a run directory before its owner has locked it.
fn lock_index(root: &Path) -> Result<File, String> {
    let file = open_lock_file(&root.join(INDEX_LOCK)).map_err(|e| e.to_string())?;
    file.lock().map_err(|e| e.to_string())?;
    Ok(file)
}

fn since_epoch() -> Duration {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
}

fn now_ms() -> u64 {
    since_epoch().as_millis() as u64
}

fn now_ns() -> u128 {
    since_epoch().as_nanos()
}

#[derive(Debug)]
enum WriteError {
    /// Something else needs the capture, or the app is quitting.
    Interrupted,
    Failed(String),
}

/// A backup file that stops growing when something more important comes up.
struct BackupWriter<'a> {
    file: File,
    path: &'a Path,
    recovery: &'a RecoveryStore,
    store: StoreId,
    until_disk_check: u64,
    stopped_by: Option<WriteError>,
}

impl Write for BackupWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.recovery.must_stop(self.store) {
            self.stopped_by = Some(WriteError::Interrupted);
            // Not `ErrorKind::Interrupted`: `write_all` would simply try again.
            return Err(io::Error::other("backup interrupted"));
        }
        if self.until_disk_check < buf.len() as u64 {
            if disk_available_bytes(self.path).is_some_and(|free| free < MIN_FREE_DISK_BYTES) {
                let message = "not enough free disk space";
                self.stopped_by = Some(WriteError::Failed(message.to_string()));
                return Err(io::Error::other(message));
            }
            self.until_disk_check = DISK_CHECK_INTERVAL_BYTES.max(buf.len() as u64);
        }
        let written = self.file.write(buf)?;
        self.until_disk_check -= written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

impl Seek for BackupWriter<'_> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.file.seek(pos)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bus_badger_core::load_sr_with_session;

    fn temp_root(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "bus_badger_recovery_{tag}_{}_{}",
            std::process::id(),
            now_ns()
        ));
        let _ = fs::remove_dir_all(&root);
        root
    }

    fn capture(samples: u64) -> SharedStore {
        let mut store = CaptureStore::with_default_channels(1_000_000, 2).unwrap();
        store.fill_range(0, 0, samples, false).unwrap();
        store.fill_range(0, samples / 4, samples / 2, true).unwrap();
        store.fill_range(1, 0, samples, true).unwrap();
        Arc::new(RwLock::new(store))
    }

    fn snapshot(title: &str, session_json: &str) -> Snapshot {
        Snapshot {
            title: title.into(),
            session_json: session_json.into(),
            partial_source: None,
        }
    }

    fn files(root: &Path, extension: &str) -> Vec<PathBuf> {
        let mut out = Vec::new();
        for dir in fs::read_dir(root).into_iter().flatten().flatten() {
            for file in fs::read_dir(dir.path()).into_iter().flatten().flatten() {
                if file.path().extension().is_some_and(|ext| ext == extension) {
                    out.push(file.path());
                }
            }
        }
        out
    }

    #[test]
    fn a_capture_survives_the_process_and_can_be_adopted() {
        let root = temp_root("survives");
        let crashed = RecoveryStore::new(Some(root.clone()));
        let partial = root.join("original.sr");
        crashed
            .back_up(
                "tab-1",
                &capture(4_000),
                Snapshot {
                    partial_source: Some(partial.clone()),
                    ..snapshot("Boot failure", "{\"markers\":[1]}")
                },
            )
            .unwrap();
        drop(crashed); // releases the lock without any clean-up, as a crash does

        let next = RecoveryStore::new(Some(root.clone()));
        let offered = next.offer().unwrap().0;
        assert_eq!(offered.len(), 1);
        assert_eq!(offered[0].title, "Boot failure");
        assert_eq!(offered[0].sample_count, 4_000);
        assert_eq!(offered[0].sample_rate, 1_000_000);

        let source = next.source_of(&offered[0].id).unwrap();
        assert_eq!(source.snapshot.session_json, "{\"markers\":[1]}");
        assert_eq!(source.snapshot.partial_source, Some(partial));
        let (loaded, _) = load_sr_with_session(&source.data_path).unwrap();
        assert_eq!(loaded.sample_count(), 4_000);
        assert_eq!(loaded.channel_stats(0).unwrap().edge_count, 2);

        // Restoring does not give the backup up: another crash still loses nothing.
        let restored = Arc::new(RwLock::new(loaded));
        next.restored(&offered[0].id, "tab-9", &restored).unwrap();
        next.back_up("tab-9", &restored, snapshot("Boot failure", "{}"))
            .unwrap();
        drop(next);
        let third = RecoveryStore::new(Some(root.clone()));
        let again = third.offer().unwrap().0;
        assert_eq!(again.len(), 1);
        assert_eq!(third.source_of(&again[0].id).unwrap().snapshot.session_json, "{}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn edits_replace_the_annotations_without_rewriting_the_samples() {
        let root = temp_root("edits");
        let recovery = RecoveryStore::new(Some(root.clone()));
        let store = capture(4_000);
        recovery.back_up("tab-1", &store, snapshot("A", "{}")).unwrap();
        let data = files(&root, "sr");
        assert_eq!(data.len(), 1);
        // Recognisable content: a rewrite would replace it.
        fs::write(&data[0], b"untouched").unwrap();
        recovery
            .back_up("tab-1", &store, snapshot("A", "{\"markers\":[2]}"))
            .unwrap();
        assert_eq!(fs::read(&data[0]).unwrap(), b"untouched");

        // A new acquisition does replace them, and leaves only one data file behind.
        recovery
            .back_up("tab-1", &capture(8_000), snapshot("A", "{}"))
            .unwrap();
        let data = files(&root, "sr");
        assert_eq!(data.len(), 1);
        assert_eq!(load_sr_with_session(&data[0]).unwrap().0.sample_count(), 8_000);
        assert_eq!(files(&root, "json").len(), 1);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_failed_backup_keeps_the_previous_one() {
        let root = temp_root("failed");
        let recovery = RecoveryStore::new(Some(root.clone()));
        recovery
            .back_up("tab-1", &capture(4_000), snapshot("Good", "{}"))
            .unwrap();
        let data = files(&root, "sr").remove(0);
        // The next data file cannot be created: its name is taken by a directory.
        let blocked = data.with_file_name("1-2.sr");
        fs::create_dir(&blocked).unwrap();
        recovery
            .back_up("tab-1", &capture(8_000), snapshot("Bad", "{}"))
            .unwrap_err();
        fs::remove_dir(&blocked).unwrap();
        drop(recovery);

        let next = RecoveryStore::new(Some(root.clone()));
        let offered = next.offer().unwrap().0;
        assert_eq!(offered.len(), 1);
        assert_eq!((offered[0].title.as_str(), offered[0].sample_count), ("Good", 4_000));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn saved_and_closed_captures_are_not_offered_again() {
        let root = temp_root("forget");
        let recovery = RecoveryStore::new(Some(root.clone()));
        let store = capture(4_000);
        recovery.back_up("saved", &store, snapshot("Saved", "{}")).unwrap();
        recovery.back_up("open", &store, snapshot("Open", "{}")).unwrap();
        recovery.forget("saved").unwrap();
        recovery.forget("never-backed-up").unwrap();
        assert_eq!(files(&root, "sr").len(), 1);
        recovery.forget_open_tabs_and_quit(&[]);
        // A backup that was still queued must not bring anything back.
        recovery.back_up("open", &store, snapshot("Open", "{}")).unwrap();
        drop(recovery);

        assert!(RecoveryStore::new(Some(root.clone())).offer().unwrap().0.is_empty());
        assert!(files(&root, "sr").is_empty());
        let runs = fs::read_dir(&root).unwrap().flatten();
        assert_eq!(runs.filter(|dir| dir.path().is_dir()).count(), 0);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn quitting_keeps_captures_the_user_has_not_decided_about() {
        let root = temp_root("undecided");
        let crashed = RecoveryStore::new(Some(root.clone()));
        crashed.back_up("a", &capture(4_000), snapshot("Older", "{}")).unwrap();
        crashed.back_up("b", &capture(4_000), snapshot("Newer", "{}")).unwrap();
        drop(crashed);

        let second = RecoveryStore::new(Some(root.clone()));
        let offered = second.offer().unwrap().0;
        assert_eq!(offered.len(), 2);
        let older = offered.iter().find(|c| c.title == "Older").unwrap();
        second.discard_offered(&older.id).unwrap();
        second.back_up("c", &capture(4_000), snapshot("Own", "{}")).unwrap();
        second.forget_open_tabs_and_quit(&[]);
        drop(second);

        let third = RecoveryStore::new(Some(root.clone())).offer().unwrap().0;
        assert_eq!(third.iter().map(|c| c.title.as_str()).collect::<Vec<_>>(), ["Newer"]);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn captures_of_another_running_window_are_left_alone() {
        let root = temp_root("two_windows");
        let first = RecoveryStore::new(Some(root.clone()));
        first.back_up("a", &capture(4_000), snapshot("First", "{}")).unwrap();
        let second = RecoveryStore::new(Some(root.clone()));
        assert!(second.offer().unwrap().0.is_empty());
        assert_eq!(files(&root, "sr").len(), 1);

        // Once offered in one window, an ended run is not offered in another as well.
        drop(first);
        assert_eq!(second.offer().unwrap().0.len(), 1);
        let third = RecoveryStore::new(Some(root.clone()));
        assert!(third.offer().unwrap().0.is_empty());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_reloaded_ui_is_offered_the_captures_of_the_one_before() {
        let root = temp_root("reload");
        let recovery = RecoveryStore::new(Some(root.clone()));
        recovery.back_up("tab-1", &capture(4_000), snapshot("A", "{}")).unwrap();
        let (offered, ownerless) = recovery.offer().unwrap();
        assert_eq!((offered.len(), ownerless), (1, vec!["tab-1".to_string()]));
        assert_eq!(recovery.offer().unwrap(), (offered.clone(), vec![]));
        // The new UI's own captures do not collide with it.
        recovery.back_up("tab-2", &capture(4_000), snapshot("B", "{}")).unwrap();
        assert_eq!(files(&root, "json").len(), 2);
        recovery.discard_offered(&offered[0].id).unwrap();
        assert_eq!(files(&root, "json").len(), 1);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn leftovers_are_cleaned_up_but_never_next_to_something_unreadable() {
        let root = temp_root("leftovers");
        let crashed = RecoveryStore::new(Some(root.clone()));
        crashed.back_up("a", &capture(4_000), snapshot("A", "{}")).unwrap();
        let half_written = files(&root, "sr")[0].with_file_name("2-1.sr");
        fs::write(&half_written, b"PK").unwrap();
        let from_the_future = half_written.with_file_name("3.json");
        fs::write(&from_the_future, br#"{"version":2}"#).unwrap();
        drop(crashed);

        let next = RecoveryStore::new(Some(root.clone()));
        assert_eq!(next.offer().unwrap().0.len(), 1);
        assert!(half_written.exists() && from_the_future.exists());
        drop(next);

        fs::remove_file(&from_the_future).unwrap();
        let next = RecoveryStore::new(Some(root.clone()));
        assert_eq!(next.offer().unwrap().0.len(), 1);
        assert!(!half_written.exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_waiting_writer_interrupts_a_backup_which_then_completes() {
        let root = temp_root("yield");
        let recovery = Arc::new(RecoveryStore::new(Some(root.clone())));
        let store = capture(4_000);
        let turn = recovery.yield_to_writer(&store);
        fs::create_dir_all(&root).unwrap();
        assert!(matches!(
            recovery.try_write_data(&root.join("probe.sr"), &store, "{}"),
            Err(WriteError::Interrupted)
        ));

        // Nobody waits for this one.
        recovery.back_up("b", &capture(4_000), snapshot("B", "{}")).unwrap();
        recovery.forget("b").unwrap();

        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let worker = {
            let (recovery, store) = (recovery.clone(), store.clone());
            std::thread::spawn(move || {
                done_tx
                    .send(recovery.back_up("a", &store, snapshot("A", "{}")))
                    .unwrap();
            })
        };
        assert!(done_rx.recv_timeout(Duration::from_millis(100)).is_err());
        // The backup is not holding the capture meanwhile.
        store.write().unwrap().set_channel_name(0, "SCL").unwrap();
        drop(turn);
        done_rx
            .recv_timeout(Duration::from_secs(30))
            .unwrap()
            .unwrap();
        worker.join().unwrap();
        let (saved, _) = load_sr_with_session(files(&root, "sr").remove(0)).unwrap();
        assert_eq!(saved.channels()[0].name, "SCL");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_restored_capture_is_kept_until_its_tab_has_arrived() {
        let root = temp_root("restoring");
        let crashed = RecoveryStore::new(Some(root.clone()));
        crashed.back_up("a", &capture(4_000), snapshot("A", "{}")).unwrap();
        drop(crashed);

        // Quitting before the tab was opened: the user was not asked about it.
        let second = RecoveryStore::new(Some(root.clone()));
        let id = second.offer().unwrap().0[0].id.clone();
        second.restored(&id, "tab-1", &capture(4_000)).unwrap();
        second.forget_open_tabs_and_quit(&[]);
        drop(second);

        // It could not be opened: it is still on offer.
        let third = RecoveryStore::new(Some(root.clone()));
        assert_eq!(third.offer().unwrap().0[0].id, id);
        let store = capture(4_000);
        third.restored(&id, "tab-1", &store).unwrap();
        assert!(third.source_of(&id).is_ok());
        third.restored(&id, "tab-2", &store).unwrap();
        // Saved before this run has backed it up.
        third.forget("tab-2").unwrap();
        assert!(files(&root, "sr").is_empty() && files(&root, "json").is_empty());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_rename_after_the_samples_were_written_is_kept() {
        let root = temp_root("rename");
        let recovery = RecoveryStore::new(Some(root.clone()));
        let store = capture(4_000);
        recovery.back_up("a", &store, snapshot("A", "{}")).unwrap();
        store.write().unwrap().set_channel_name(1, "SDA").unwrap();
        recovery.back_up("a", &store, snapshot("A", "{}")).unwrap();
        let id = recovery.offer().unwrap().0[0].id.clone();
        assert_eq!(recovery.source_of(&id).unwrap().channel_names[1], "SDA");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn quitting_does_not_wait_for_a_backup_that_waits_for_a_writer() {
        let root = temp_root("quit_waiting");
        let recovery = RecoveryStore::new(Some(root.clone()));
        let store = capture(4_000);
        let _turn = recovery.yield_to_writer(&store);
        std::thread::scope(|scope| {
            let backup = scope.spawn(|| recovery.back_up("a", &store, snapshot("A", "{}")));
            std::thread::sleep(Duration::from_millis(50));
            recovery.forget_open_tabs_and_quit(&[]);
            let _ = backup.join().unwrap();
        });
        assert!(files(&root, "sr").is_empty() && files(&root, "json").is_empty());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn cleaning_up_touches_nothing_but_leftovers_of_backups() {
        let root = temp_root("foreign");
        let run = root.join("run-1-1");
        fs::create_dir_all(&run).unwrap();
        fs::write(run.join(RUN_LOCK), b"").unwrap();
        for name in ["1-1.sr", "2.tmp", "notes.txt", "holiday.sr", "x-1.sr"] {
            fs::write(run.join(name), b"x").unwrap();
        }
        #[cfg(unix)]
        let elsewhere = {
            let elsewhere = temp_root("elsewhere");
            fs::create_dir_all(&elsewhere).unwrap();
            fs::write(elsewhere.join("1-1.sr"), b"mine").unwrap();
            std::os::unix::fs::symlink(&elsewhere, root.join("run-2-2")).unwrap();
            elsewhere
        };
        let recovery = RecoveryStore::new(Some(root.clone()));
        assert!(recovery.offer().unwrap().0.is_empty());
        let mut left: Vec<_> = fs::read_dir(&run)
            .unwrap()
            .map(|file| file.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(left, ["holiday.sr", "notes.txt", "x-1.sr"]);
        #[cfg(unix)]
        {
            assert_eq!(fs::read_dir(&elsewhere).unwrap().count(), 1);
            let _ = fs::remove_dir_all(&elsewhere);
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn names_from_a_backup_cannot_point_outside_its_directory() {
        assert!(is_data_name("1-1.sr"));
        for name in ["../1-1.sr", "/etc/passwd", "a/1-1.sr", "..", "", RUN_LOCK, "2.json"] {
            assert!(!is_data_name(name), "{name}");
        }
    }

    #[test]
    fn a_backup_that_may_not_survive_a_power_cut_is_reported_and_keeps_the_old_samples() {
        let root = temp_root("sync");
        let mut recovery = RecoveryStore::new(Some(root.clone()));
        recovery.back_up("tab-1", &capture(4_000), snapshot("A", "{}")).unwrap();
        let newer = capture(8_000);
        // Before the new JSON file replaces the old one: nothing has changed.
        recovery.sync_dir = |_| Err(io::Error::from_raw_os_error(5));
        recovery.back_up("tab-1", &newer, snapshot("A", "{}")).unwrap_err();
        assert_eq!(files(&root, "sr").len(), 1);
        // After it: either of the two may be there after a power cut.
        recovery.sync_dir = |dir| {
            if dir.join("1-2.sr").exists() && fs::read_to_string(dir.join("1.json"))?.contains("1-2.sr") {
                return Err(io::Error::from_raw_os_error(5));
            }
            Ok(())
        };
        recovery.back_up("tab-1", &newer, snapshot("A", "{}")).unwrap_err();
        assert_eq!(files(&root, "sr").len(), 2);
        // Trying again once the disk is well succeeds.
        recovery.sync_dir = sync_dir;
        recovery.back_up("tab-1", &newer, snapshot("A", "{}")).unwrap();
        drop(recovery);
        let next = RecoveryStore::new(Some(root.clone()));
        assert_eq!(next.offer().unwrap().0[0].sample_count, 8_000);
        assert_eq!(files(&root, "sr").len(), 1);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn directories_and_copies_somebody_else_made_are_left_alone() {
        let root = temp_root("foreign");
        for run in ["run-notes", "run-1-1"] {
            fs::create_dir_all(root.join(run)).unwrap();
            fs::write(root.join(run).join("2026-12.sr"), b"mine").unwrap();
        }
        let crashed = RecoveryStore::new(Some(root.clone()));
        crashed.back_up("tab-1", &capture(4_000), snapshot("A", "{}")).unwrap();
        let json = files(&root, "json").remove(0);
        fs::copy(&json, json.with_file_name("1-copy.json")).unwrap();
        fs::copy(&json, json.with_file_name("2.json")).unwrap();
        drop(crashed);

        let next = RecoveryStore::new(Some(root.clone()));
        let offered = next.offer().unwrap().0;
        assert_eq!(offered.len(), 1);
        assert!(next.source_of(&offered[0].id).unwrap().data_path.is_file());
        for run in ["run-notes", "run-1-1"] {
            assert_eq!(files(&root, "sr").iter().filter(|f| f.starts_with(root.join(run))).count(), 1);
            assert!(!root.join(run).join(RUN_LOCK).exists());
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn quitting_right_after_a_restore_decides_about_that_capture_only() {
        let root = temp_root("restored_quit");
        let crashed = RecoveryStore::new(Some(root.clone()));
        for tab in ["tab-1", "tab-2"] {
            crashed.back_up(tab, &capture(4_000), snapshot(tab, "{}")).unwrap();
        }
        drop(crashed);
        let next = RecoveryStore::new(Some(root.clone()));
        for (offer, tab) in next.offer().unwrap().0.iter().zip(["open", "still-loading"]) {
            next.restored(&offer.id, tab, &capture(4_000)).unwrap();
        }
        next.forget_open_tabs_and_quit(&["open".to_string()]);
        drop(next);
        let left = RecoveryStore::new(Some(root.clone())).offer().unwrap().0;
        assert_eq!(left.len(), 1);
        let _ = fs::remove_dir_all(&root);
    }
}
