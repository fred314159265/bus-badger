//! Loading, saving and exporting captures.

use crate::capture::{summarize_capture, CaptureSessionInfo};
use crate::log::log_err;
use crate::state::{DesktopState, PartialSource};
use bus_badger_core::{
    export_csv, export_vcd, load_sr_bytes_with_session_progress, load_sr_with_session_progress,
    save_sr_with_session, CaptureStore, SrLoadProgress,
};
use serde::Serialize;
use std::path::Path;
use std::sync::Arc;
use tauri::{AppHandle, Emitter, State};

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
pub(crate) fn read_sr_file(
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
pub(crate) async fn load_sr_file(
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
pub(crate) async fn load_sr_bytes(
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
pub(crate) async fn rename_channel(
    state: State<'_, DesktopState>,
    session_id: String,
    channel: usize,
    name: String,
) -> Result<(), String> {
    rename_channel_core(&state, session_id, channel, name).await
}

pub(crate) async fn rename_channel_core(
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
pub(crate) async fn save_sr_file(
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

#[tauri::command]
pub(crate) async fn export_capture_file(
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
