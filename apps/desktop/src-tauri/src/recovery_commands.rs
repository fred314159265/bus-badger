//! Commands for backing up unsaved captures and restoring them. See [`crate::recovery`].

use crate::capture::{summarize_capture, CaptureSessionInfo};
use crate::capture_files::read_sr_file;
use crate::log::log_err;
use crate::recovery;
use crate::state::{DesktopState, PartialSource};
use bus_badger_core::CaptureStore;
use std::path::Path;
use std::sync::Arc;
use tauri::{AppHandle, State};

/// Keep the unsaved capture of a tab, with its annotations, in case the app does not get to
/// save it.
#[tauri::command]
pub(crate) async fn back_up_capture(
    state: State<'_, DesktopState>,
    session_id: String,
    title: String,
    session_json: String,
) -> Result<(), String> {
    back_up_capture_core(&state, session_id, title, session_json).await
}

pub(crate) async fn back_up_capture_core(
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
pub(crate) async fn delete_capture_backup(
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
pub(crate) async fn list_recoverable_captures(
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
pub(crate) async fn restore_capture(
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

pub(crate) async fn restore_capture_core(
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
pub(crate) async fn discard_recoverable_capture(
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
