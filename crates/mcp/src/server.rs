use crate::session::SessionEngine;
use bus_badger_driver_api::{CaptureConfig, CaptureMode};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

const PROTOCOL_VERSION: &str = "2024-11-05";

#[derive(Debug, Deserialize)]
struct RpcRequest {
    #[allow(dead_code)]
    jsonrpc: String,
    #[serde(default)]
    id: Option<Value>,
    method: String,
    #[serde(default)]
    params: Value,
}

#[derive(Debug, Serialize)]
struct RpcResponse {
    jsonrpc: &'static str,
    id: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<RpcError>,
}

#[derive(Debug, Serialize)]
struct RpcError {
    code: i32,
    message: String,
}

/// Run the Bus Badger headless MCP server over newline-delimited JSON-RPC 2.0 on stdio.
pub async fn run_stdio_server(mut engine: SessionEngine) -> std::io::Result<()> {
    let stdin = tokio::io::stdin();
    let mut stdout = tokio::io::stdout();
    let mut lines = BufReader::new(stdin).lines();

    while let Some(line) = lines.next_line().await? {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let response = handle_raw_line(&mut engine, trimmed).await;
        if let Some(resp) = response {
            let serialized = serde_json::to_string(&resp)
                .expect("MCP JSON-RPC response must serialize cleanly");
            stdout.write_all(serialized.as_bytes()).await?;
            stdout.write_all(b"\n").await?;
            stdout.flush().await?;
        }
    }

    Ok(())
}

/// Process a single JSON-RPC request line (public so integration tests can drive MCP directly).
pub async fn handle_raw_line(engine: &mut SessionEngine, line: &str) -> Option<Value> {
    let req: RpcRequest = match serde_json::from_str(line) {
        Ok(r) => r,
        Err(e) => {
            return Some(
                serde_json::to_value(RpcResponse {
                    jsonrpc: "2.0",
                    id: Value::Null,
                    result: None,
                    error: Some(RpcError {
                        code: -32700,
                        message: format!("Parse error: {e}"),
                    }),
                })
                .unwrap(),
            );
        }
    };

    // Notifications (no `id`) do not expect a response.
    let id = req.id?;

    let resp = match req.method.as_str() {
        "initialize" => RpcResponse {
            jsonrpc: "2.0",
            id,
            result: Some(json!({
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {
                    "tools": { "listChanged": false }
                },
                "serverInfo": {
                    "name": "bus-badger-mcp",
                    "version": env!("CARGO_PKG_VERSION")
                }
            })),
            error: None,
        },
        "ping" => RpcResponse {
            jsonrpc: "2.0",
            id,
            result: Some(json!({})),
            error: None,
        },
        "tools/list" => RpcResponse {
            jsonrpc: "2.0",
            id,
            result: Some(json!({ "tools": tool_definitions() })),
            error: None,
        },
        "tools/call" => {
            let tool_name = req
                .params
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("");
            let args = req
                .params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));

            let t0 = std::time::Instant::now();
            let outcome = dispatch_tool(engine, tool_name, args.clone()).await;
            let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
            if let Some(log_path) = crate::activity::default_activity_log_path() {
                let ev =
                    crate::activity::build_activity_event(tool_name, &args, &outcome, elapsed_ms);
                let _ = crate::activity::append_activity_event(&log_path, &ev);
            }

            match outcome {
                Ok(payload) => RpcResponse {
                    jsonrpc: "2.0",
                    id,
                    result: Some(json!({
                        "content": [{
                            "type": "text",
                            "text": serde_json::to_string_pretty(&payload).unwrap_or_default()
                        }],
                        "isError": false
                    })),
                    error: None,
                },
                Err(msg) => RpcResponse {
                    jsonrpc: "2.0",
                    id,
                    result: Some(json!({
                        "content": [{
                            "type": "text",
                            "text": msg
                        }],
                        "isError": true
                    })),
                    error: None,
                },
            }
        }
        other => RpcResponse {
            jsonrpc: "2.0",
            id,
            result: None,
            error: Some(RpcError {
                code: -32601,
                message: format!("Method not found: {other}"),
            }),
        },
    };

    Some(serde_json::to_value(resp).unwrap())
}

async fn dispatch_tool(
    engine: &mut SessionEngine,
    name: &str,
    args: Value,
) -> Result<Value, String> {
    match name {
        "list_devices" => {
            let drivers = engine.list_drivers();
            let devices = engine.scan_devices().await;
            Ok(json!({ "drivers": drivers, "devices": devices }))
        }
        "capture" => {
            let device = args
                .get("device")
                .and_then(Value::as_str)
                .unwrap_or("demo");
            let sample_rate = args
                .get("sample_rate")
                .and_then(Value::as_u64)
                .unwrap_or(1_000_000);
            let sample_count = args
                .get("sample_count")
                .and_then(Value::as_u64)
                .unwrap_or(200_000);
            let mode = match args.get("mode").and_then(Value::as_str) {
                Some("buffer") => CaptureMode::Buffer,
                _ => CaptureMode::Stream,
            };
            let voltage_threshold = args
                .get("voltage_threshold")
                .and_then(Value::as_f64)
                .map(|v| v as f32);
            let enabled_channels: Vec<usize> = args
                .get("enabled_channels")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_u64().map(|n| n as usize))
                        .collect()
                })
                .unwrap_or_default();
            let rle_compression = args
                .get("rle_compression")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let trigger: Option<bus_badger_core::TriggerSpec> = match args.get("trigger") {
                Some(v) if !v.is_null() => Some(
                    serde_json::from_value(v.clone())
                        .map_err(|e| format!("invalid `trigger` specification: {e}"))?,
                ),
                _ => None,
            };
            let options = parse_json_map(args.get("options"));

            let cfg = CaptureConfig {
                sample_rate,
                sample_count,
                mode,
                enabled_channels,
                voltage_threshold,
                rle_compression,
                trigger,
                options,
            };

            let summary = engine
                .capture(device, &cfg)
                .await
                .map_err(|e| e.to_string())?;
            serde_json::to_value(summary).map_err(|e| e.to_string())
        }
        "load_capture" => {
            let path = args
                .get("path")
                .and_then(Value::as_str)
                .ok_or("missing required argument `path`")?;
            let summary = engine.load_sr_file(path).map_err(|e| e.to_string())?;
            serde_json::to_value(summary).map_err(|e| e.to_string())
        }
        "save_capture" => {
            let path = args
                .get("path")
                .and_then(Value::as_str)
                .ok_or("missing required argument `path`")?;
            let format = args.get("format").and_then(Value::as_str).unwrap_or("sr");
            engine
                .save_active(path, format)
                .map_err(|e| e.to_string())?;
            Ok(json!({ "saved": path, "format": format }))
        }
        "get_capture_info" => {
            let summary = engine.capture_summary().map_err(|e| e.to_string())?;
            serde_json::to_value(summary).map_err(|e| e.to_string())
        }
        "inspect_edges" => {
            let channel = args
                .get("channel")
                .and_then(Value::as_u64)
                .ok_or("missing required argument `channel`")? as usize;
            let start_sample = args
                .get("start_sample")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let end_sample = args.get("end_sample").and_then(Value::as_u64);
            let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(200) as usize;

            let edges = engine
                .inspect_edges(channel, start_sample, end_sample, limit)
                .map_err(|e| e.to_string())?;
            Ok(json!({
                "channel": channel,
                "count": edges.len(),
                "edges": edges
            }))
        }
        "query_waveform_bins" => {
            let channel = args
                .get("channel")
                .and_then(Value::as_u64)
                .ok_or("missing required argument `channel`")? as usize;
            let start_sample = args
                .get("start_sample")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let end_sample = args.get("end_sample").and_then(Value::as_u64);
            let num_bins = args
                .get("num_bins")
                .and_then(Value::as_u64)
                .unwrap_or(256) as usize;

            let bins = engine
                .query_bins(channel, start_sample, end_sample, num_bins)
                .map_err(|e| e.to_string())?;
            Ok(json!({
                "channel": channel,
                "num_bins": bins.len(),
                "bins": bins
            }))
        }
        "find_glitches" => {
            let channels: Vec<usize> = args
                .get("channels")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_u64().map(|n| n as usize))
                        .collect()
                })
                .unwrap_or_default();
            let mode_str = args
                .get("mode")
                .and_then(Value::as_str)
                .unwrap_or("runt_ratio");
            let mode = match mode_str {
                "single_sample" => bus_badger_core::GlitchMode::SingleSample,
                "max_width_samples" => {
                    let max_samples = args
                        .get("max_samples")
                        .and_then(Value::as_u64)
                        .unwrap_or(1)
                        .max(1);
                    bus_badger_core::GlitchMode::MaxWidthSamples { max_samples }
                }
                "max_width_ns" => {
                    let max_ns = args
                        .get("max_width_ns")
                        .and_then(Value::as_f64)
                        .unwrap_or(1_000.0)
                        .max(1.0);
                    let rate = engine.active_sample_rate().map_err(|e| e.to_string())?;
                    let max_samples = ((max_ns / 1e9) * rate as f64).floor().max(1.0) as u64;
                    bus_badger_core::GlitchMode::MaxWidthSamples { max_samples }
                }
                "runt_ratio" => {
                    let ratio = args
                        .get("ratio")
                        .and_then(Value::as_f64)
                        .unwrap_or(0.25);
                    bus_badger_core::GlitchMode::RuntRatio { ratio }
                }
                other => {
                    return Err(format!(
                        "invalid glitch mode '{other}' (expected single_sample, max_width_samples, max_width_ns, or runt_ratio)"
                    ));
                }
            };
            let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(200) as usize;
            let glitches = engine
                .find_glitches(&channels, mode, limit)
                .map_err(|e| e.to_string())?;
            Ok(json!({
                "count": glitches.len(),
                "glitches": glitches
            }))
        }
        "list_decoders" => {
            serde_json::to_value(engine.list_decoders()).map_err(|e| e.to_string())
        }
        "run_decoder" => {
            let decoder_id = args
                .get("decoder")
                .and_then(Value::as_str)
                .ok_or("missing required argument `decoder`")?;
            let channels = parse_channel_map(args.get("channels"))?;
            let options = parse_json_map(args.get("options"));
            let input_decoder = args.get("input_decoder").and_then(Value::as_str);
            let input_channels = match args.get("input_channels") {
                Some(_) => Some(parse_channel_map(args.get("input_channels"))?),
                None => None,
            };
            let input_options = args.get("input_options").map(|v| parse_json_map(Some(v)));
            let frame_type = args.get("frame_type").and_then(Value::as_str);
            let offset = args.get("offset").and_then(Value::as_u64).unwrap_or(0) as usize;
            let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(200) as usize;

            let res = engine
                .run_decoder(
                    decoder_id,
                    channels,
                    options,
                    input_decoder,
                    input_channels,
                    input_options,
                    frame_type,
                    offset,
                    limit,
                )
                .map_err(|e| e.to_string())?;
            serde_json::to_value(res).map_err(|e| e.to_string())
        }
        "load_script_decoder" => {
            let source = args
                .get("source")
                .and_then(Value::as_str)
                .ok_or("missing required argument `source`")?
                .to_string();
            let meta = engine
                .load_script_decoder(source)
                .map_err(|e| e.to_string())?;

            let run_immediately = args
                .get("run_immediately")
                .and_then(Value::as_bool)
                .unwrap_or(false);

            if run_immediately {
                let channels = parse_channel_map(args.get("channels"))?;
                let options = parse_json_map(args.get("options"));
                let input_decoder = args.get("input_decoder").and_then(Value::as_str);
                let input_channels = match args.get("input_channels") {
                    Some(_) => Some(parse_channel_map(args.get("input_channels"))?),
                    None => None,
                };
                let input_options = args.get("input_options").map(|v| parse_json_map(Some(v)));
                let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(200) as usize;
                let res = engine
                    .run_decoder(
                        &meta.id,
                        channels,
                        options,
                        input_decoder,
                        input_channels,
                        input_options,
                        None,
                        0,
                        limit,
                    )
                    .map_err(|e| e.to_string())?;
                Ok(json!({ "loaded": meta, "result": res }))
            } else {
                Ok(json!({ "loaded": meta }))
            }
        }
        "delete_script_decoder" => {
            let id = args
                .get("id")
                .and_then(Value::as_str)
                .ok_or("missing required argument `id`")?;
            let removed = engine.delete_script_decoder(id);
            Ok(json!({ "id": id, "removed": removed }))
        }
        other => Err(format!("unknown tool '{other}'")),
    }
}

fn parse_channel_map(val: Option<&Value>) -> Result<BTreeMap<String, usize>, String> {
    let mut map = BTreeMap::new();
    let Some(v) = val else {
        return Ok(map);
    };
    let obj = v
        .as_object()
        .ok_or("`channels` must be an object mapping channel names to numeric indices")?;
    for (k, ch_val) in obj {
        let idx = ch_val
            .as_u64()
            .ok_or_else(|| format!("channel '{k}' must map to a non-negative integer index"))?
            as usize;
        map.insert(k.clone(), idx);
    }
    Ok(map)
}

fn parse_json_map(val: Option<&Value>) -> BTreeMap<String, Value> {
    let mut map = BTreeMap::new();
    if let Some(obj) = val.and_then(Value::as_object) {
        for (k, v) in obj {
            map.insert(k.clone(), v.clone());
        }
    }
    map
}

fn tool_definitions() -> Value {
    json!([
        {
            "name": "list_devices",
            "description": "List all registered Bus Badger hardware drivers and currently connected logic analyzers with their capability sheets.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "capture",
            "description": "Acquire digital samples from a logic analyzer (e.g. 'demo' or 'dslogic') and set it as the active capture.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "device": { "type": "string", "description": "Device id or driver id (default: 'demo')" },
                    "sample_rate": { "type": "integer", "description": "Sample rate in Hz (default: 1000000)" },
                    "sample_count": { "type": "integer", "description": "Number of samples to acquire (default: 200000)" },
                    "mode": { "type": "string", "enum": ["stream", "buffer"] },
                    "enabled_channels": { "type": "array", "items": { "type": "integer" }, "description": "Optional list of 0-based hardware channel indices to enable (e.g. [0, 1, 2, 3])" },
                    "voltage_threshold": { "type": "number", "description": "Logic threshold voltage in volts (hardware-dependent, e.g. DSLogic 0.0-5.0V or 0.0-2.5V)" },
                    "rle_compression": { "type": "boolean", "description": "Enable hardware RLE compression in Buffer Mode (DSLogic)" },
                    "trigger": { "type": "object", "description": "Optional TriggerSpec ({stages: [{conditions: {\"0\": \"rising\"}, repeat_count: 1}], pre_trigger_ratio: 0.1})" },
                    "options": { "type": "object", "description": "Driver-specific options (e.g. {\"scenario\": \"mixed\"} for demo, {\"filter\": \"1t\", \"trigger_timeout_ms\": 15000} for dslogic)" }
                }
            }
        },
        {
            "name": "load_capture",
            "description": "Load a sigrok .sr capture file into the active Bus Badger session.",
            "inputSchema": {
                "type": "object",
                "required": ["path"],
                "properties": { "path": { "type": "string" } }
            }
        },
        {
            "name": "save_capture",
            "description": "Save or export the active capture to disk in .sr, .vcd, or .csv format.",
            "inputSchema": {
                "type": "object",
                "required": ["path"],
                "properties": {
                    "path": { "type": "string" },
                    "format": { "type": "string", "enum": ["sr", "vcd", "csv"], "default": "sr" }
                }
            }
        },
        {
            "name": "get_capture_info",
            "description": "Return sample rate, duration, channel names, and per-channel signal statistics (edge counts, duty cycle, min/max pulse widths, estimated frequencies).",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "inspect_edges",
            "description": "Return exact raw logic transitions [{sample, level}] for a channel in a sample range. Use this to analyze unknown signals before writing a custom JS decoder.",
            "inputSchema": {
                "type": "object",
                "required": ["channel"],
                "properties": {
                    "channel": { "type": "integer" },
                    "start_sample": { "type": "integer", "default": 0 },
                    "end_sample": { "type": "integer" },
                    "limit": { "type": "integer", "default": 200 }
                }
            }
        },
        {
            "name": "query_waveform_bins",
            "description": "Query the O(bins) glitch-preserving summary pyramid for a channel over a sample window.",
            "inputSchema": {
                "type": "object",
                "required": ["channel"],
                "properties": {
                    "channel": { "type": "integer" },
                    "start_sample": { "type": "integer", "default": 0 },
                    "end_sample": { "type": "integer" },
                    "num_bins": { "type": "integer", "default": 256 }
                }
            }
        },
        {
            "name": "find_glitches",
            "description": "Detect single-sample spikes, narrow pulses, or anomalous runt pulses across one or more channels without false-flagging fast clocks.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "channels": { "type": "array", "items": { "type": "integer" }, "description": "Optional list of 0-based channel indices (empty scans all channels)" },
                    "mode": { "type": "string", "enum": ["runt_ratio", "single_sample", "max_width_ns", "max_width_samples"], "default": "runt_ratio" },
                    "ratio": { "type": "number", "default": 0.25, "description": "Runt threshold ratio relative to channel median pulse width (for runt_ratio)" },
                    "max_width_ns": { "type": "number", "default": 1000, "description": "Maximum pulse width in nanoseconds (for max_width_ns)" },
                    "max_samples": { "type": "integer", "default": 1, "description": "Maximum pulse width in samples (for max_width_samples)" },
                    "limit": { "type": "integer", "default": 200 }
                }
            }
        },
        {
            "name": "list_decoders",
            "description": "List all Tier-1 compiled native Rust decoders and Tier-2 hot-loaded JavaScript decoders/HLAs with channel & option schemas.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "run_decoder",
            "description": "Run a Tier-1 Rust decoder or Tier-2 JS decoder/HLA on the active capture and return structured decoded frames.",
            "inputSchema": {
                "type": "object",
                "required": ["decoder"],
                "properties": {
                    "decoder": { "type": "string" },
                    "channels": { "type": "object", "description": "Map of decoder channel id -> capture channel index (e.g. {\"rx\": 0})" },
                    "options": { "type": "object", "description": "Decoder option overrides" },
                    "input_decoder": { "type": "string", "description": "Optional upstream decoder id when running a stacked HLA" },
                    "input_channels": { "type": "object", "description": "Channel map for the upstream decoder" },
                    "input_options": { "type": "object", "description": "Option overrides for the upstream decoder" },
                    "frame_type": { "type": "string", "description": "Filter returned frames to a specific frame_type" },
                    "offset": { "type": "integer", "default": 0 },
                    "limit": { "type": "integer", "default": 200 }
                }
            }
        },
        {
            "name": "load_script_decoder",
            "description": "Compile and hot-load a JavaScript Tier-2 protocol decoder or stacked High-Level Analyzer (HLA). Script must define `meta` and `function decode(ctx)` using `ctx.edges()`, `ctx.sampleAt()`, `ctx.frames`, and `ctx.emit()`. Set `run_immediately: true` to test it right away.",
            "inputSchema": {
                "type": "object",
                "required": ["source"],
                "properties": {
                    "source": { "type": "string", "description": "JavaScript decoder source code" },
                    "run_immediately": { "type": "boolean", "default": false },
                    "channels": { "type": "object" },
                    "options": { "type": "object" },
                    "input_decoder": { "type": "string" },
                    "input_channels": { "type": "object" },
                    "input_options": { "type": "object" },
                    "limit": { "type": "integer", "default": 200 }
                }
            }
        },
        {
            "name": "delete_script_decoder",
            "description": "Unregister a previously hot-loaded JavaScript decoder.",
            "inputSchema": {
                "type": "object",
                "required": ["id"],
                "properties": { "id": { "type": "string" } }
            }
        }
    ])
}
