//! Read-only queries on a loaded capture, for drawing and measuring it.

use crate::state::DesktopState;
use bus_badger_core::{
    pack_bins, CaptureStore, ChannelActivityBounds, ChannelStats, Edge, GlitchMode, GlitchPulse,
    PulseMeasurement,
};
use serde::Serialize;
use tauri::State;

#[tauri::command]
pub(crate) async fn query_waveform_bins(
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

pub(crate) fn pack_bins_batch(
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
pub(crate) async fn query_waveform_bins_batch(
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
pub(crate) async fn query_edges(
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
pub(crate) struct NearestEdgeResult {
    pub(crate) channel: usize,
    pub(crate) sample: u64,
    pub(crate) level: u8,
}

pub(crate) fn find_nearest_edge_in_store(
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
pub(crate) async fn find_nearest_edge(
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
pub(crate) async fn inspect_pulse_at(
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
pub(crate) async fn query_channel_activity(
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
pub(crate) async fn find_glitches(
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
pub(crate) async fn channel_stats(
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
