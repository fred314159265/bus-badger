//! File dialogs, text files and watching script files for edits.

use crate::log::log_err;
use crate::state::{DesktopState, PathAccess, WatchEntry};
use serde::{Deserialize, Serialize};
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};
use tauri::{AppHandle, Emitter, State};
use tauri_plugin_dialog::DialogExt;
use tokio::task::JoinHandle;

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

pub(crate) fn spawn_file_watcher<F>(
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
pub(crate) async fn pick_open_path(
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
pub(crate) async fn pick_save_path(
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

pub(crate) fn read_text_file_core(state: &DesktopState, path: &str) -> Result<String, String> {
    let resolved = state.check_path(path, PathAccess::Read)?;
    std::fs::read_to_string(&resolved).map_err(|e| format!("failed to read '{path}': {e}"))
}

pub(crate) fn write_text_file_core(state: &DesktopState, path: &str, contents: &str) -> Result<(), String> {
    let resolved = state.check_path(path, PathAccess::Write)?;
    std::fs::write(&resolved, contents).map_err(|e| format!("failed to write '{path}': {e}"))
}

pub(crate) fn write_binary_file_core(state: &DesktopState, path: &str, bytes: &[u8]) -> Result<(), String> {
    let resolved = state.check_path(path, PathAccess::Write)?;
    std::fs::write(&resolved, bytes).map_err(|e| format!("failed to write '{path}': {e}"))
}

/// Read a text file the user opened through a dialog (or that is being watched).
#[tauri::command]
pub(crate) fn read_text_file(state: State<'_, DesktopState>, path: String) -> Result<String, String> {
    read_text_file_core(&state, &path)
}

/// Write a text file to a destination the user chose through a dialog.
#[tauri::command]
pub(crate) fn write_text_file(
    state: State<'_, DesktopState>,
    path: String,
    contents: String,
) -> Result<(), String> {
    write_text_file_core(&state, &path, &contents)
}

/// Write raw bytes (e.g. a PNG snapshot) to a destination the user chose through a dialog.
#[tauri::command]
pub(crate) async fn write_binary_file(
    state: State<'_, DesktopState>,
    path: String,
    bytes: Vec<u8>,
) -> Result<(), String> {
    let res = write_binary_file_core(&state, &path, &bytes);
    log_err("backend:write_binary_file", res)
}

/// Start (or restart) watching a decoder script for `(session_id, analyzer_id)` and return
/// its current contents. The path must have been chosen through a dialog.
pub(crate) fn watch_js_file_core<F>(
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
pub(crate) async fn watch_js_file(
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
pub(crate) fn unwatch_js_file(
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
