//! Running native decoders and scripts, and stacking them on each other.

use crate::log::log_err;
use crate::state::{DesktopState, FrameCache};
use bus_badger_core::{CaptureStore, DecodedFrame};
use bus_badger_decoders::{DecodeControl, DecodeRequest, DecoderMeta, DecoderRegistry, StopReason};
use bus_badger_script_runtime::{ScriptDecoder, ScriptDiagnostic};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tauri::State;

/// Upper bound on frames returned from a single native decode in the desktop backend.
/// Matches `script-runtime`'s 250k frame cap so IPC and the webview stay responsive.
pub const DESKTOP_MAX_DECODE_FRAMES: usize = 250_000;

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

#[tauri::command]
pub(crate) fn list_native_decoders(state: State<'_, DesktopState>) -> Vec<DecoderMeta> {
    state.decoders.list()
}

/// Deepest analyzer stack the backend will execute (script on script on ... on native).
pub(crate) const MAX_CHAIN_DEPTH: usize = 16;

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

pub(crate) fn upstream_key(node: &UpstreamNode) -> String {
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
    // Inspection traces are intentionally ephemeral. This cache is sized by frame
    // count, so keeping even a few full wire traces can displace many summaries.
    if frames.iter().any(|f| f.fields.contains_key("can_trace") || f.fields.contains_key("uart_trace") || f.fields.contains_key("clock_trace")) {
        return;
    }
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
pub(crate) fn run_native_decoder_core(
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
pub(crate) fn cancel_decode(
    state: State<'_, DesktopState>,
    session_id: String,
    analyzer_id: Option<String>,
) -> usize {
    state.cancel_decode(&session_id, analyzer_id.as_deref())
}

#[tauri::command]
pub(crate) async fn run_native_decoder(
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
pub(crate) fn run_script_decoder_core(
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
pub(crate) async fn run_script_decoder(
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

/// Re-read one selected CAN frame even when the list used summaries or hit the
/// trace budget. Leave the original list, frame IDs and stacked decoders alone.
pub(crate) fn inspect_can_frame_core(
    store: &CaptureStore,
    decoders: &DecoderRegistry,
    channels: BTreeMap<String, usize>,
    mut options: BTreeMap<String, Value>,
    start: u64,
    end: u64,
) -> Result<Option<Value>, String> {
    options.insert("detail".into(), Value::from("bits"));
    let mut request = DecodeRequest {
        channels,
        options,
        ..Default::default()
    };
    let bitrate = request
        .option_u64("bitrate", 500_000)
        .map_err(|e| e.to_string())?;
    if start >= end || bitrate == 0 || end > store.sample_count() {
        return Err("Invalid CAN frame range or bitrate".into());
    }
    // Include idle before SOF, and a little lookahead for error delimiters.
    let padding = store.sample_rate().saturating_mul(9).div_ceil(bitrate);
    request.start_sample = Some(start.saturating_sub(padding));
    request.end_sample = Some(end.saturating_add(padding).min(store.sample_count()));
    let mut frames = Vec::new();
    decoders
        .get("can")
        .ok_or("CAN decoder unavailable")?
        .decode_stream(
            store,
            &request,
            &mut frames,
            DecodeControl::new().with_max_frames(3),
        )
        .map_err(|e| e.to_string())?;
    Ok(frames
        .into_iter()
        .find(|frame| frame.start_sample == start && frame.end_sample == end)
        .and_then(|mut frame| frame.fields.remove("can_trace")))
}

#[tauri::command]
pub(crate) async fn inspect_can_frame(
    state: State<'_, DesktopState>,
    session_id: String,
    channels: BTreeMap<String, usize>,
    options: BTreeMap<String, Value>,
    start: u64,
    end: u64,
) -> Result<Option<Value>, String> {
    let session = state.get_session(&session_id)?;
    let decoders = Arc::clone(&state.decoders);
    tokio::task::spawn_blocking(move || {
        let store = session.read().map_err(|_| "session lock poisoned".to_string())?;
        inspect_can_frame_core(&store, &decoders, channels, options, start, end)
    })
    .await
    .map_err(|e| format!("CAN inspection worker failed: {e}"))?
}

/// Inspect exactly one word on the selected line. The caller supplies the
/// effective baud because a single word cannot establish a reliable estimate.
pub(crate) fn inspect_uart_frame_core(
    store: &CaptureStore,
    decoders: &DecoderRegistry,
    channel: usize,
    mut options: BTreeMap<String, Value>,
    start: u64,
    end: u64,
) -> Result<Option<Value>, String> {
    if start >= end || end > store.sample_count() {
        return Err("Invalid UART frame range".into());
    }
    options.insert("detail".into(), Value::from("bits"));
    options.insert("auto_baud".into(), Value::from(false));
    let request = DecodeRequest {
        channels: BTreeMap::from([("rx".into(), channel)]),
        options,
        start_sample: Some(start),
        end_sample: Some(end),
    };
    let mut frames = Vec::new();
    let decoder = decoders.get("uart").ok_or("UART decoder unavailable")?;
    let limit = request.unknown_option_keys(&decoder.meta()).len() + 1;
    decoder.decode_stream(store, &request, &mut frames, DecodeControl::new().with_max_frames(limit))
        .map_err(|e| e.to_string())?;
    Ok(frames.into_iter()
        .find(|f| f.start_sample == start && f.end_sample == end && f.fields.contains_key("uart_trace"))
        .map(|mut f| {
            f.fields.remove("direction");
            Value::Object(f.fields.into_iter().collect())
        }))
}

#[tauri::command]
pub(crate) async fn inspect_uart_frame(
    state: State<'_, DesktopState>,
    session_id: String,
    channel: usize,
    options: BTreeMap<String, Value>,
    start: u64,
    end: u64,
) -> Result<Option<Value>, String> {
    let session = state.get_session(&session_id)?;
    let decoders = Arc::clone(&state.decoders);
    tokio::task::spawn_blocking(move || {
        let store = session.read().map_err(|_| "session lock poisoned".to_string())?;
        inspect_uart_frame_core(&store, &decoders, channel, options, start, end)
    })
    .await
    .map_err(|e| format!("UART inspection worker failed: {e}"))?
}

/// SPI words can be replayed directly from the first sampling edge. I2C
/// requires the preceding START to recover direction and the ninth clock.
/// Return only the trace, preserving the original frame's diagnostic context.
pub(crate) fn inspect_clock_frame_core(
    store: &CaptureStore,
    decoders: &DecoderRegistry,
    decoder: &str,
    channels: BTreeMap<String, usize>,
    mut options: BTreeMap<String, Value>,
    (anchor, start, end): (u64, u64, u64),
) -> Result<Option<Value>, String> {
    use bus_badger_decoders::{FnSink, SinkControl};
    if !matches!(decoder, "i2c" | "spi" | "onewire" | "swd") || anchor > start || start >= end || end > store.sample_count() {
        return Err("Invalid clocked frame range or protocol".into());
    }
    options.insert("detail".into(), Value::from("bits"));
    options.insert("trace_start_sample".into(), Value::from(start));
    if decoder == "i2c" {
        options.insert("transactions".into(), Value::from(false));
        options.insert("pec".into(), Value::from(false));
    }
    // I2C needs START context and the terminating START/STOP
    // edge, plus enough lookaround for the optional pulse filter.
    let (from, until) = if decoder == "i2c" {
        let ns = options.get("glitch_filter_ns").and_then(Value::as_u64).unwrap_or(0);
        let pad = (u128::from(ns) * u128::from(store.sample_rate()))
            .div_ceil(1_000_000_000).min(u128::from(store.sample_count())) as u64;
        (anchor.saturating_sub(pad), end.saturating_add(1).saturating_add(pad).min(store.sample_count()))
    } else if decoder == "swd" {
        // Replay only the selected transaction with its effective settings.
        // SWD spans end ON the final sampled clock. Data also needs parity.
        options.insert("strict_start".into(), Value::from(false));
        (anchor, store.sample_count())
    } else if decoder == "onewire" {
        // Include the last rising edge, even for a zero held past the sample.
        (start, end.saturating_add(1).min(store.sample_count()))
    } else {
        // Include adjacent one-sample clock pulses, even at the first
        // trailing edge or final leading edge. Keep CS to clip partial words.
        let clk = *channels.get("clk").ok_or("Missing SPI clock channel")?;
        let last_edge = end > 1 && store.sample_at(clk, end - 1).map_err(|e| e.to_string())?
            != store.sample_at(clk, end - 2).map_err(|e| e.to_string())?;
        (start.saturating_sub(1), end.saturating_add(u64::from(last_edge)).min(store.sample_count()))
    };
    let request = DecodeRequest {
        channels,
        options,
        start_sample: Some(from),
        end_sample: Some(until),
    };
    let mut trace = None;
    let mut sink = FnSink(|mut frame: DecodedFrame| {
        if frame.start_sample == start && frame.end_sample == end {
            trace = frame.fields.remove("clock_trace");
        }
        if trace.is_some() || frame.start_sample > start { SinkControl::Stop } else { SinkControl::Continue }
    });
    decoders.decode_stream(decoder, store, &request, &mut sink, DecodeControl::new())
        .map_err(|err| err.to_string())?;
    Ok(trace)
}

#[tauri::command]
pub(crate) async fn inspect_clock_frame(
    state: State<'_, DesktopState>,
    session_id: String,
    decoder: String,
    channels: BTreeMap<String, usize>,
    options: BTreeMap<String, Value>,
    range: (u64, u64, u64),
) -> Result<Option<Value>, String> {
    let session = state.get_session(&session_id)?;
    let decoders = Arc::clone(&state.decoders);
    tokio::task::spawn_blocking(move || {
        let store = session.read().map_err(|_| "session lock poisoned".to_string())?;
        inspect_clock_frame_core(&store, &decoders, &decoder, channels, options, range)
    })
    .await
    .map_err(|e| format!("Clock inspection worker failed: {e}"))?
}
