use crate::session::{
    parse_severity, severity_label, DecodeQuery, DecodeRunResult, SessionEngine,
    DEFAULT_CAPTURE_SLOT,
};
use bus_badger_core::SummaryBin;
use bus_badger_driver_api::{CaptureConfig, CaptureMode};
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

const DEFAULT_PROTOCOL_VERSION: &str = "2024-11-05";
const SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &["2024-11-05", "2025-03-26", "2025-06-18"];
const MAX_WAVEFORM_BINS: usize = 4096;
const MAX_DECODE_LIMIT: usize = 5000;
const MAX_EDGES_LIMIT: usize = 5000;
const MAX_GLITCHES_LIMIT: usize = 2000;
const MAX_BUS_EVENTS_LIMIT: usize = 2000;

const SERVER_INSTRUCTIONS: &str = "\
Bus Badger MCP Server — high-speed digital logic analyzer automation & custom JS decoder workbench.

Recommended workflow:
1. Run `doctor` or `list_devices` to inspect connected hardware (`demo`, `dslogic`, `fx2lafw`) and live-capture policy.
2. Call `capture` (or `load_capture` for `.sr` files) to load waveforms into a named session slot (default: 'default').
3. Inspect `get_capture_info` (includes per-channel stats and `channel_activity` first/last edge bounds) to orient quickly.
4. Use `query_waveform_bins` (set `compact: true` for RLE-collapsed output), `inspect_edges`, `inspect_bus` (multi-channel timeline + ASCII diagram), `measure_timing` (pulse/delta/edge navigation), and `find_glitches` to investigate signals.
5. Call `list_decoders` to inspect Tier-1 Rust decoders (`uart`, `spi`, `i2c`, `can`, `onewire` with `emitted_frame_types`) and loaded Tier-2 JS decoders/HLAs, then run `run_decoder` (supports `start_sample`/`end_sample`, `frame_type`, `severity`, `query`, and `format: 'compact'|'summary'|'full'`).
6. For custom protocols or High-Level Analyzers (HLAs), read resource `bus-badger://docs/script-api` and use `load_script_decoder` (with `run_immediately: true` for atomic compile+test).";

const SCRIPT_API_DOC: &str = r#"# Bus Badger Tier-2 JavaScript Decoder & HLA API Reference

A Tier-2 script is plain synchronous JavaScript (classic or ESM `export` syntax) defining `meta` and `function decode(ctx)`.
Asynchronous `async function decode(ctx)` is NOT supported.

## `meta` Schema (strict — unknown keys are rejected)
```js
const meta = {
  id: "my-decoder",                // required, non-empty unique identifier
  name: "My Protocol Decoder",     // optional (defaults to `id`)
  description: "Short summary",    // optional
  kind: "protocol",                // "protocol" (default) or "hla" (stacked High-Level Analyzer)
  input_decoder: "i2c",            // required for HLAs (native decoder id, raw JS decoder id, or another HLA id)
  channels: [                      // required/optional channels for raw protocol decoders
    { id: "sig", name: "Signal", required: true, description: "Input signal" }
  ],
  options: [                       // optional user-configurable options
    { id: "threshold_us", name: "Threshold (us)", description: "Pulse threshold", default: 5 }
  ]
};
```

## `ctx` Object (all properties are enumerable & read-only)
- `ctx.sampleRate`: number — capture sample rate in Hz
- `ctx.sampleCount`: number — total sample count
- `ctx.options`: object — merged option defaults and caller overrides
- `ctx.channels`: object — map of channel id -> 0-based capture channel index
- `ctx.frames`: array — upstream `DecodedFrame[]` when `kind: "hla"` (`{ start_sample, end_sample, frame_type, label, fields, row, severity }`)
- `ctx.edges(channel, start?, end?, maxEdges?)`: returns `[{ sample, level }, ...]` (`channel` = mapped name or 0-based index)
- `ctx.sampleAt(channel, sampleIndex)`: returns `0` or `1`
- `ctx.sampleMaskAt(sampleIndex)`: returns integer bitmask of all channels at `sampleIndex`
- `ctx.emit({ start_sample, end_sample?, frame_type?, label, fields?, row?, severity? })`:
  - Aliases accepted: `start` (`start_sample`), `end` (`end_sample`), `type` (`frame_type`)
  - `end_sample` defaults to `start_sample + 1` and must be `>= start_sample`
  - `row`: integer `0..=255` (default `0`)
  - `severity`: `"normal" | "info" | "warning" | "error"`
  - `fields`: plain JSON-serializable object (`undefined` properties are safely omitted; cycles/depth > 16 throw `TypeError`/`RangeError`)
- `ctx.log(message)`: appends diagnostic message (preserved even if `decode(ctx)` throws)

## Sandbox Limits
- Loop iteration, recursion, stack, wall-clock (~5 s), frame count (25,000), and log limits are enforced automatically.
- No filesystem, network, or host process APIs are exposed.

## Example: Stacked HLA on SPI
```js
const meta = {
  id: "spi-flash-hla",
  name: "SPI Flash HLA",
  kind: "hla",
  input_decoder: "spi"
};
function decode(ctx) {
  for (const f of ctx.frames) {
    if (f.frame_type !== "transaction") continue;
    const cmd = f.fields.mosi_words?.[0];
    if (cmd === 0x9F) {
      const id = f.fields.miso_words.slice(1, 4);
      ctx.log("JEDEC ID: " + id.map(b => "0x" + b.toString(16)).join(" "));
      ctx.emit({
        start_sample: f.start_sample,
        end_sample: f.end_sample,
        frame_type: "jedec_id",
        label: `JEDEC ${id.map(b => b.toString(16).padStart(2, "0")).join(":")}`,
        fields: { manufacturer: id[0], memory_type: id[1], capacity: id[2] }
      });
    }
  }
}
```
"#;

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

fn rpc_ok(id: Value, result: Value) -> Value {
    serde_json::to_value(RpcResponse {
        jsonrpc: "2.0",
        id,
        result: Some(result),
        error: None,
    })
    .unwrap()
}

fn rpc_err(id: Value, code: i32, message: impl Into<String>) -> Value {
    serde_json::to_value(RpcResponse {
        jsonrpc: "2.0",
        id,
        result: None,
        error: Some(RpcError {
            code,
            message: message.into(),
        }),
    })
    .unwrap()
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
    let raw: Value = match serde_json::from_str(line) {
        Ok(v) => v,
        Err(e) => {
            return Some(rpc_err(Value::Null, -32700, format!("Parse error: {e}")));
        }
    };

    let Some(obj) = raw.as_object() else {
        return Some(rpc_err(
            Value::Null,
            -32600,
            "Invalid Request: JSON-RPC message must be an object",
        ));
    };

    // Distinguish absent `id` (true JSON-RPC notification) from explicit `"id": null`.
    let has_id = obj.contains_key("id");
    let id = obj.get("id").cloned().unwrap_or(Value::Null);

    // Validate `jsonrpc: "2.0"` strictly per JSON-RPC 2.0 spec.
    match obj.get("jsonrpc").and_then(Value::as_str) {
        Some("2.0") => {}
        Some(other) => {
            return Some(rpc_err(
                id,
                -32600,
                format!("Invalid Request: unsupported jsonrpc version '{other}' (expected '2.0')"),
            ));
        }
        None => {
            return Some(rpc_err(
                id,
                -32600,
                "Invalid Request: missing required string field `jsonrpc` ('2.0')",
            ));
        }
    }

    // Validate `id` type when present (JSON-RPC 2.0 allows string, number, or null).
    if has_id && !(id.is_string() || id.is_number() || id.is_null()) {
        return Some(rpc_err(
            Value::Null,
            -32600,
            "Invalid Request: `id` must be a string, number, or null",
        ));
    }

    let Some(method) = obj.get("method").and_then(Value::as_str) else {
        return Some(rpc_err(
            id,
            -32600,
            "Invalid Request: missing required string field `method`",
        ));
    };

    // Notifications (absent `id` key) do not expect a response.
    if !has_id {
        return None;
    }

    let params = obj.get("params").cloned().unwrap_or_else(|| json!({}));

    let resp = match method {
        "initialize" => {
            let requested = params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .unwrap_or(DEFAULT_PROTOCOL_VERSION);
            let negotiated = if SUPPORTED_PROTOCOL_VERSIONS.contains(&requested) {
                requested
            } else {
                DEFAULT_PROTOCOL_VERSION
            };
            rpc_ok(
                id,
                json!({
                    "protocolVersion": negotiated,
                    "capabilities": {
                        "tools": { "listChanged": false },
                        "resources": { "subscribe": false, "listChanged": false },
                        "prompts": { "listChanged": false }
                    },
                    "serverInfo": {
                        "name": "bus-badger-mcp",
                        "version": env!("CARGO_PKG_VERSION")
                    },
                    "instructions": SERVER_INSTRUCTIONS
                }),
            )
        }
        "ping" => rpc_ok(id, json!({})),
        "tools/list" => rpc_ok(id, json!({ "tools": tool_definitions() })),
        "resources/list" => rpc_ok(
            id,
            json!({
                "resources": [
                    {
                        "uri": "bus-badger://docs/script-api",
                        "name": "Tier-2 JS Decoder & HLA API Reference",
                        "description": "Complete schema for `meta`, `ctx` methods/properties, sandbox limits, and working JS decoder/HLA templates.",
                        "mimeType": "text/markdown"
                    },
                    {
                        "uri": "bus-badger://session/summary",
                        "name": "Active Bus Badger Session Summary",
                        "description": "Live JSON snapshot of loaded capture slots, active capture stats/activity, markers, loaded JS decoders, and hardware policy.",
                        "mimeType": "application/json"
                    }
                ]
            }),
        ),
        "resources/read" => {
            let uri = params.get("uri").and_then(Value::as_str).unwrap_or("");
            match uri {
                "bus-badger://docs/script-api" => rpc_ok(
                    id,
                    json!({
                        "contents": [{
                            "uri": uri,
                            "mimeType": "text/markdown",
                            "text": SCRIPT_API_DOC
                        }]
                    }),
                ),
                "bus-badger://session/summary" => {
                    let snapshot = json!({
                        "allow_live_hardware_capture": crate::activity::is_live_hardware_capture_allowed(),
                        "active_slot": engine.active_slot_name(),
                        "captures": engine.list_captures(),
                        "active_capture": engine.capture_summary().ok(),
                        "decoders": engine.list_decoders(),
                    });
                    rpc_ok(
                        id,
                        json!({
                            "contents": [{
                                "uri": uri,
                                "mimeType": "application/json",
                                "text": serde_json::to_string_pretty(&snapshot).unwrap_or_default()
                            }]
                        }),
                    )
                }
                other => rpc_err(id, -32602, format!("Unknown resource URI: '{other}'")),
            }
        }
        "prompts/list" => rpc_ok(
            id,
            json!({
                "prompts": [
                    {
                        "name": "reverse_engineer_capture",
                        "description": "Guided workflow to inspect an unknown logic capture, classify buses, hunt glitches, and decode all channels.",
                        "arguments": [
                            { "name": "device", "description": "Device selector (default: demo)", "required": false }
                        ]
                    },
                    {
                        "name": "write_js_decoder",
                        "description": "Guided template for authoring and hot-testing a Tier-2 JS protocol decoder or stacked HLA.",
                        "arguments": [
                            { "name": "protocol", "description": "Target protocol or chip name (e.g. TMP102, W25Q128, PWM)", "required": true },
                            { "name": "input_decoder", "description": "Upstream decoder id if authoring a stacked HLA (e.g. i2c, spi, uart)", "required": false }
                        ]
                    },
                    {
                        "name": "diagnose_hardware",
                        "description": "Check USB logic analyzer readiness, bitstreams, permissions, and live-capture policy before arming hardware.",
                        "arguments": []
                    }
                ]
            }),
        ),
        "prompts/get" => {
            let name = params.get("name").and_then(Value::as_str).unwrap_or("");
            let args = params.get("arguments").and_then(Value::as_object);
            match name {
                "reverse_engineer_capture" => {
                    let dev = args
                        .and_then(|a| a.get("device"))
                        .and_then(Value::as_str)
                        .unwrap_or("demo");
                    rpc_ok(
                        id,
                        json!({
                            "description": "Reverse-engineer all channels in a logic analyzer capture",
                            "messages": [{
                                "role": "user",
                                "content": {
                                    "type": "text",
                                    "text": format!(
                                        "Capture a waveform from device '{dev}' (or use the active capture), inspect `get_capture_info` (paying attention to `channel_activity` and pulse widths), run `find_glitches`, inspect active windows with `inspect_bus` (including `ascii_width: 80`), decode every identifiable bus using `run_decoder` (`format: \"compact\"`), and summarize findings with exact timestamps."
                                    )
                                }
                            }]
                        }),
                    )
                }
                "write_js_decoder" => {
                    let proto = args
                        .and_then(|a| a.get("protocol"))
                        .and_then(Value::as_str)
                        .unwrap_or("custom protocol");
                    let upstream = args
                        .and_then(|a| a.get("input_decoder"))
                        .and_then(Value::as_str);
                    let instruction = match upstream {
                        Some(up) => format!(
                            "First read resource `bus-badger://docs/script-api`. Then write a stacked Tier-2 JS High-Level Analyzer (`kind: \"hla\"`, `input_decoder: \"{up}\"`) for {proto}, and test it atomically using `load_script_decoder` with `run_immediately: true`."
                        ),
                        None => format!(
                            "First read resource `bus-badger://docs/script-api`. Inspect raw transitions with `inspect_edges` or `inspect_bus`, then write a Tier-2 JS protocol decoder (`kind: \"protocol\"`) for {proto}, and test it atomically using `load_script_decoder` with `run_immediately: true`."
                        ),
                    };
                    rpc_ok(
                        id,
                        json!({
                            "description": format!("Author a Tier-2 JS decoder for {proto}"),
                            "messages": [{
                                "role": "user",
                                "content": { "type": "text", "text": instruction }
                            }]
                        }),
                    )
                }
                "diagnose_hardware" => rpc_ok(
                    id,
                    json!({
                        "description": "Diagnose USB logic analyzer readiness",
                        "messages": [{
                            "role": "user",
                            "content": {
                                "type": "text",
                                "text": "Run `doctor` and `list_devices`, verify DSLogic FPGA bitstreams, FX2LP profiles, USB permissions, and `allow_live_hardware_capture` policy, and report any setup steps needed before capturing."
                            }
                        }]
                    }),
                ),
                other => rpc_err(id, -32602, format!("Unknown prompt: '{other}'")),
            }
        }
        "tools/call" => {
            let tool_name = params.get("name").and_then(Value::as_str).unwrap_or("");
            let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));

            let t0 = std::time::Instant::now();
            let outcome = dispatch_tool(engine, tool_name, args.clone()).await;
            let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
            if let Some(log_path) = crate::activity::default_activity_log_path() {
                let ev =
                    crate::activity::build_activity_event(tool_name, &args, &outcome, elapsed_ms);
                let _ = crate::activity::append_activity_event(&log_path, &ev);
            }

            match outcome {
                Ok(payload) => rpc_ok(
                    id,
                    json!({
                        "content": [{
                            "type": "text",
                            "text": serde_json::to_string_pretty(&payload).unwrap_or_default()
                        }],
                        "isError": false
                    }),
                ),
                Err(msg) => rpc_ok(
                    id,
                    json!({
                        "content": [{
                            "type": "text",
                            "text": msg
                        }],
                        "isError": true
                    }),
                ),
            }
        }
        other => rpc_err(id, -32601, format!("Method not found: {other}")),
    };

    Some(resp)
}

async fn dispatch_tool(
    engine: &mut SessionEngine,
    name: &str,
    args: Value,
) -> Result<Value, String> {
    let args_obj = args
        .as_object()
        .ok_or_else(|| "tool `arguments` must be a JSON object".to_string())?;

    match name {
        "list_devices" => {
            let drivers = engine.list_drivers();
            let devices = engine.scan_devices().await;
            Ok(json!({
                "allow_live_hardware_capture": crate::activity::is_live_hardware_capture_allowed(),
                "drivers": drivers,
                "devices": devices
            }))
        }
        "doctor" => Ok(engine.doctor_report().await),
        "capture" => {
            let device = opt_str(args_obj, "device")?.unwrap_or("demo");
            let slot = opt_str(args_obj, "slot")?.unwrap_or(DEFAULT_CAPTURE_SLOT);

            // Enforce the Desktop/env live hardware capture safety switch for physical devices.
            let is_demo = device == "demo" || device.starts_with("demo:");
            if !is_demo && !crate::activity::is_live_hardware_capture_allowed() {
                return Err(format!(
                    "live hardware capture on '{device}' is currently disabled by policy (enable 'Allow Live Hardware Capture' in Bus Badger MCP Control Center or set BUS_BADGER_MCP_ALLOW_LIVE_CAPTURE=1; synthetic 'demo' captures remain allowed)"
                ));
            }

            let sample_rate = opt_u64(args_obj, "sample_rate")?.unwrap_or(1_000_000);
            let sample_count = opt_u64(args_obj, "sample_count")?.unwrap_or(200_000);
            let mode = match opt_str(args_obj, "mode")? {
                None | Some("stream") => CaptureMode::Stream,
                Some("buffer") => CaptureMode::Buffer,
                Some(other) => {
                    return Err(format!(
                        "invalid `mode` '{other}' (expected 'stream' or 'buffer')"
                    ));
                }
            };
            let voltage_threshold = opt_f64(args_obj, "voltage_threshold")?.map(|v| v as f32);
            let enabled_channels = parse_channel_indices(args_obj.get("enabled_channels"), "enabled_channels")?;
            let rle_compression = opt_bool(args_obj, "rle_compression")?.unwrap_or(false);
            let memory_limit_bytes =
                opt_u64(args_obj, "memory_limit_mb")?.map(|mb| mb.saturating_mul(1024 * 1024));
            let disk_spool_limit_bytes =
                opt_u64(args_obj, "max_disk_mb")?.map(|mb| mb.saturating_mul(1024 * 1024));
            let allow_disk_spool = opt_bool(args_obj, "allow_disk_spool")?.unwrap_or(false)
                || disk_spool_limit_bytes.is_some();

            let trigger: Option<bus_badger_core::TriggerSpec> = match args_obj.get("trigger") {
                Some(v) if !v.is_null() => Some(
                    serde_json::from_value(v.clone())
                        .map_err(|e| format!("invalid `trigger` specification: {e}"))?,
                ),
                _ => None,
            };
            let options = parse_json_map(args_obj.get("options"), "options")?;

            // Validate demo scenario explicitly instead of silently falling back to `mixed`.
            if is_demo {
                if let Some(sc) = options.get("scenario") {
                    let Some(s) = sc.as_str() else {
                        return Err("invalid `options.scenario`: expected string ('mixed', 'uart', 'spi', or 'i2c')".into());
                    };
                    if !matches!(s, "mixed" | "uart" | "spi" | "i2c") {
                        return Err(format!(
                            "unknown demo scenario '{s}' (expected 'mixed', 'uart', 'spi', or 'i2c')"
                        ));
                    }
                }
            }

            let cfg = CaptureConfig {
                sample_rate,
                sample_count,
                mode,
                continuous: false,
                memory_limit_bytes,
                compress_stream: true,
                allow_disk_spool,
                disk_spool_limit_bytes,
                enabled_channels,
                voltage_threshold,
                rle_compression,
                trigger,
                options,
            };

            let summary = engine
                .capture_into_slot(slot, device, &cfg)
                .await
                .map_err(|e| e.to_mcp_error_string())?;
            serde_json::to_value(summary).map_err(|e| e.to_string())
        }
        "load_capture" => {
            let path = req_str(args_obj, "path")?;
            let slot = opt_str(args_obj, "slot")?.unwrap_or(DEFAULT_CAPTURE_SLOT);
            let summary = engine
                .load_sr_into_slot(slot, path)
                .map_err(|e| e.to_mcp_error_string())?;
            serde_json::to_value(summary).map_err(|e| e.to_string())
        }
        "save_capture" => {
            let path = req_str(args_obj, "path")?;
            let format = opt_str(args_obj, "format")?.unwrap_or("sr");
            engine
                .save_active(path, format)
                .map_err(|e| e.to_mcp_error_string())?;
            Ok(json!({ "saved": path, "format": format }))
        }
        "get_capture_info" => {
            let summary = engine
                .capture_summary()
                .map_err(|e| e.to_mcp_error_string())?;
            serde_json::to_value(summary).map_err(|e| e.to_string())
        }
        "inspect_edges" => {
            let channel = req_usize(args_obj, "channel")?;
            let start_sample = opt_u64(args_obj, "start_sample")?.unwrap_or(0);
            let end_sample = opt_u64(args_obj, "end_sample")?;
            let offset = opt_usize(args_obj, "offset")?.unwrap_or(0);
            let limit = opt_usize(args_obj, "limit")?.unwrap_or(200);
            if limit > MAX_EDGES_LIMIT {
                return Err(format!(
                    "invalid `limit` {limit}: maximum allowed is {MAX_EDGES_LIMIT}"
                ));
            }

            let page = engine
                .inspect_edges_paged(channel, start_sample, end_sample, offset, limit)
                .map_err(|e| e.to_mcp_error_string())?;
            serde_json::to_value(page).map_err(|e| e.to_string())
        }
        "query_waveform_bins" => {
            let channel = req_usize(args_obj, "channel")?;
            let start_sample = opt_u64(args_obj, "start_sample")?.unwrap_or(0);
            let end_sample_opt = opt_u64(args_obj, "end_sample")?;
            let num_bins = opt_usize(args_obj, "num_bins")?.unwrap_or(256);
            if num_bins == 0 || num_bins > MAX_WAVEFORM_BINS {
                return Err(format!(
                    "invalid `num_bins` {num_bins}: must be between 1 and {MAX_WAVEFORM_BINS}"
                ));
            }
            let compact = opt_bool(args_obj, "compact")?.unwrap_or(false);
            let only_active = opt_bool(args_obj, "only_active")?.unwrap_or(false);

            let total_samples = engine
                .active_sample_count()
                .map_err(|e| e.to_mcp_error_string())?;
            let sample_rate = engine
                .active_sample_rate()
                .map_err(|e| e.to_mcp_error_string())?;
            let resolved_end = end_sample_opt.unwrap_or(total_samples).min(total_samples);

            let bins = engine
                .query_bins(channel, start_sample, Some(resolved_end), num_bins)
                .map_err(|e| e.to_mcp_error_string())?;

            let span = resolved_end.saturating_sub(start_sample);
            let samples_per_bin = if bins.is_empty() {
                0.0
            } else {
                span as f64 / bins.len() as f64
            };

            if compact || only_active {
                let runs = compress_waveform_bins(&bins, only_active);
                Ok(json!({
                    "channel": channel,
                    "sample_rate": sample_rate,
                    "start_sample": start_sample,
                    "end_sample": resolved_end,
                    "samples_per_bin": samples_per_bin,
                    "num_bins": bins.len(),
                    "compact": true,
                    "only_active": only_active,
                    "run_count": runs.len(),
                    "runs": runs
                }))
            } else {
                Ok(json!({
                    "channel": channel,
                    "sample_rate": sample_rate,
                    "start_sample": start_sample,
                    "end_sample": resolved_end,
                    "samples_per_bin": samples_per_bin,
                    "num_bins": bins.len(),
                    "bins": bins
                }))
            }
        }
        "inspect_bus" => {
            let channels = parse_channel_indices(args_obj.get("channels"), "channels")?;
            let start_sample = opt_u64(args_obj, "start_sample")?.unwrap_or(0);
            let end_sample = opt_u64(args_obj, "end_sample")?;
            let limit = opt_usize(args_obj, "limit")?.unwrap_or(100);
            if limit > MAX_BUS_EVENTS_LIMIT {
                return Err(format!(
                    "invalid `limit` {limit}: maximum allowed is {MAX_BUS_EVENTS_LIMIT}"
                ));
            }
            let ascii_width = opt_usize(args_obj, "ascii_width")?;
            let res = engine
                .inspect_bus(&channels, start_sample, end_sample, limit, ascii_width)
                .map_err(|e| e.to_mcp_error_string())?;
            serde_json::to_value(res).map_err(|e| e.to_string())
        }
        "measure_timing" => {
            let mode = opt_str(args_obj, "mode")?.unwrap_or("pulse");
            match mode {
                "pulse" => {
                    let channel = req_usize(args_obj, "channel")?;
                    let sample = req_u64(args_obj, "sample")?;
                    let pulse = engine
                        .inspect_pulse_at(channel, sample)
                        .map_err(|e| e.to_mcp_error_string())?;
                    Ok(json!({
                        "mode": "pulse",
                        "channel": channel,
                        "sample": sample,
                        "pulse": pulse
                    }))
                }
                "find_edge" => {
                    let channel = req_usize(args_obj, "channel")?;
                    let from_sample = opt_u64(args_obj, "from_sample")?
                        .or(opt_u64(args_obj, "sample")?)
                        .unwrap_or(0);
                    let direction = opt_str(args_obj, "direction")?.unwrap_or("next");
                    let edge_type = opt_str(args_obj, "edge_type")?;
                    let edge = engine
                        .find_edge(channel, from_sample, direction, edge_type)
                        .map_err(|e| e.to_mcp_error_string())?;
                    Ok(json!({
                        "mode": "find_edge",
                        "channel": channel,
                        "from_sample": from_sample,
                        "direction": direction,
                        "edge_type": edge_type.unwrap_or("either"),
                        "edge": edge
                    }))
                }
                "delta" => {
                    let rate = engine
                        .active_sample_rate()
                        .map_err(|e| e.to_mcp_error_string())?;
                    let us_per_sample = 1_000_000.0 / rate as f64;

                    let sample_a = if let Some(s) = opt_u64(args_obj, "sample_a")? {
                        s
                    } else if let Some(ch_a) = opt_usize(args_obj, "channel_a")? {
                        let from_a = opt_u64(args_obj, "from_sample_a")?.unwrap_or(0);
                        let dir_a = opt_str(args_obj, "direction_a")?.unwrap_or("next");
                        let et_a = opt_str(args_obj, "edge_type_a")?;
                        engine
                            .find_edge(ch_a, from_a, dir_a, et_a)
                            .map_err(|e| e.to_mcp_error_string())?
                            .ok_or_else(|| {
                                format!("no matching edge found on channel {ch_a} from sample {from_a}")
                            })?
                            .sample
                    } else {
                        return Err("`delta` mode requires `sample_a` or `channel_a`".into());
                    };

                    let sample_b = if let Some(s) = opt_u64(args_obj, "sample_b")? {
                        s
                    } else if let Some(ch_b) = opt_usize(args_obj, "channel_b")? {
                        let from_b = opt_u64(args_obj, "from_sample_b")?.unwrap_or(sample_a);
                        let dir_b = opt_str(args_obj, "direction_b")?.unwrap_or("next");
                        let et_b = opt_str(args_obj, "edge_type_b")?;
                        engine
                            .find_edge(ch_b, from_b, dir_b, et_b)
                            .map_err(|e| e.to_mcp_error_string())?
                            .ok_or_else(|| {
                                format!("no matching edge found on channel {ch_b} from sample {from_b}")
                            })?
                            .sample
                    } else {
                        return Err("`delta` mode requires `sample_b` or `channel_b`".into());
                    };

                    let signed_delta = sample_b as i128 - sample_a as i128;
                    let abs_delta = signed_delta.unsigned_abs() as u64;
                    let delta_us = signed_delta as f64 * us_per_sample;
                    let freq_hz = if abs_delta > 0 {
                        Some(rate as f64 / abs_delta as f64)
                    } else {
                        None
                    };

                    Ok(json!({
                        "mode": "delta",
                        "sample_rate": rate,
                        "sample_a": sample_a,
                        "sample_b": sample_b,
                        "time_a_us": sample_a as f64 * us_per_sample,
                        "time_b_us": sample_b as f64 * us_per_sample,
                        "signed_delta_samples": signed_delta as i64,
                        "abs_delta_samples": abs_delta,
                        "delta_us": delta_us,
                        "abs_delta_us": abs_delta as f64 * us_per_sample,
                        "freq_hz": freq_hz
                    }))
                }
                other => Err(format!(
                    "invalid `mode` '{other}' (expected 'pulse', 'find_edge', or 'delta')"
                )),
            }
        }
        "find_glitches" => {
            let channels = parse_channel_indices(args_obj.get("channels"), "channels")?;
            let mode_str = opt_str(args_obj, "mode")?.unwrap_or("runt_ratio");
            let mode = match mode_str {
                "single_sample" => bus_badger_core::GlitchMode::SingleSample,
                "max_width_samples" => {
                    let max_samples = opt_u64(args_obj, "max_samples")?.unwrap_or(1);
                    if max_samples == 0 {
                        return Err("invalid `max_samples`: must be >= 1".into());
                    }
                    bus_badger_core::GlitchMode::MaxWidthSamples { max_samples }
                }
                "max_width_ns" => {
                    let max_ns = opt_f64(args_obj, "max_width_ns")?.unwrap_or(1_000.0);
                    if max_ns <= 0.0 {
                        return Err("invalid `max_width_ns`: must be > 0".into());
                    }
                    let rate = engine
                        .active_sample_rate()
                        .map_err(|e| e.to_mcp_error_string())?;
                    let max_samples = ((max_ns / 1e9) * rate as f64).floor().max(1.0) as u64;
                    bus_badger_core::GlitchMode::MaxWidthSamples { max_samples }
                }
                "runt_ratio" => {
                    let ratio = opt_f64(args_obj, "ratio")?.unwrap_or(0.25);
                    if !(0.0..=1.0).contains(&ratio) {
                        return Err("invalid `ratio`: must be in [0.0, 1.0]".into());
                    }
                    bus_badger_core::GlitchMode::RuntRatio { ratio }
                }
                other => {
                    return Err(format!(
                        "invalid glitch mode '{other}' (expected single_sample, max_width_samples, max_width_ns, or runt_ratio)"
                    ));
                }
            };
            let start_sample = opt_u64(args_obj, "start_sample")?.unwrap_or(0);
            let end_sample = opt_u64(args_obj, "end_sample")?;
            let offset = opt_usize(args_obj, "offset")?.unwrap_or(0);
            let limit = opt_usize(args_obj, "limit")?.unwrap_or(50);
            if limit > MAX_GLITCHES_LIMIT {
                return Err(format!(
                    "invalid `limit` {limit}: maximum allowed is {MAX_GLITCHES_LIMIT}"
                ));
            }
            let page = engine
                .find_glitches_paged(&channels, mode, start_sample, end_sample, offset, limit)
                .map_err(|e| e.to_mcp_error_string())?;
            serde_json::to_value(page).map_err(|e| e.to_string())
        }
        "list_decoders" => {
            serde_json::to_value(engine.list_decoders()).map_err(|e| e.to_string())
        }
        "run_decoder" => {
            let query = parse_decode_query(args_obj, true)?;
            let format = opt_str(args_obj, "format")?.unwrap_or("full");
            let res = engine
                .run_decoder_advanced(&query)
                .map_err(|e| e.to_mcp_error_string())?;
            format_decode_result(&res, format)
        }
        "export_decoded" => {
            let path = req_str(args_obj, "path")?;
            let format = opt_str(args_obj, "format")?.unwrap_or("csv");
            let mut query = parse_decode_query(args_obj, true)?;
            if !args_obj.contains_key("limit") {
                query.limit = usize::MAX;
            }
            engine
                .export_decoded(&query, path, format)
                .map_err(|e| e.to_mcp_error_string())
        }
        "load_script_decoder" => {
            let source = match (opt_str(args_obj, "source")?, opt_str(args_obj, "path")?) {
                (Some(src), None) => src.to_string(),
                (None, Some(path)) => std::fs::read_to_string(path)
                    .map_err(|e| format!("failed to read script file '{path}': {e}"))?,
                (Some(_), Some(_)) => {
                    return Err("provide either `source` or `path`, not both".into());
                }
                (None, None) => {
                    return Err("missing required argument `source` (or `path`)".into());
                }
            };

            let run_immediately = opt_bool(args_obj, "run_immediately")?.unwrap_or(false);
            let format = opt_str(args_obj, "format")?.unwrap_or("full");

            let run_query = if run_immediately {
                Some(parse_decode_query(args_obj, false)?)
            } else {
                None
            };

            let (meta, maybe_res) = engine
                .load_and_maybe_run_script_decoder(source, run_query)
                .map_err(|e| e.to_mcp_error_string())?;

            if let Some(res) = maybe_res {
                let formatted = format_decode_result(&res, format)?;
                Ok(json!({ "loaded": meta, "result": formatted }))
            } else {
                Ok(json!({ "loaded": meta }))
            }
        }
        "delete_script_decoder" => {
            let id = req_str(args_obj, "id")?;
            let removed = engine.delete_script_decoder(id);
            Ok(json!({ "id": id, "removed": removed }))
        }
        "manage_session" => {
            let action = req_str(args_obj, "action")?;
            match action {
                "rename_channels" => {
                    let map_val = args_obj
                        .get("channels")
                        .and_then(Value::as_object)
                        .ok_or("`rename_channels` requires object `channels` mapping index string -> new name (e.g. {\"0\": \"UART_RX\"})")?;
                    let mut renames = BTreeMap::new();
                    for (k, v) in map_val {
                        let ch_idx: usize = k.parse().map_err(|_| {
                            format!("invalid channel index key '{k}' (expected non-negative integer string)")
                        })?;
                        let new_name = v
                            .as_str()
                            .ok_or_else(|| format!("new name for channel {ch_idx} must be a string"))?;
                        renames.insert(ch_idx, new_name.to_string());
                    }
                    let updated = engine
                        .rename_channels(&renames)
                        .map_err(|e| e.to_mcp_error_string())?;
                    Ok(json!({ "action": "rename_channels", "channels": updated }))
                }
                "add_marker" => {
                    let sample = req_u64(args_obj, "sample")?;
                    let label = req_str(args_obj, "label")?.to_string();
                    let color = opt_str(args_obj, "color")?.map(ToOwned::to_owned);
                    let note = opt_str(args_obj, "note")?.map(ToOwned::to_owned);
                    let marker = engine
                        .add_marker(sample, label, color, note)
                        .map_err(|e| e.to_mcp_error_string())?;
                    Ok(json!({ "action": "add_marker", "marker": marker }))
                }
                "list_markers" => {
                    let markers = engine.list_markers().map_err(|e| e.to_mcp_error_string())?;
                    Ok(json!({ "action": "list_markers", "count": markers.len(), "markers": markers }))
                }
                "remove_marker" => {
                    let id = req_str(args_obj, "id")?;
                    let removed = engine
                        .remove_marker(id)
                        .map_err(|e| e.to_mcp_error_string())?;
                    Ok(json!({ "action": "remove_marker", "id": id, "removed": removed }))
                }
                "list_captures" => {
                    let captures = engine.list_captures();
                    Ok(json!({
                        "action": "list_captures",
                        "active_slot": engine.active_slot_name(),
                        "count": captures.len(),
                        "captures": captures
                    }))
                }
                "switch_capture" => {
                    let slot = req_str(args_obj, "slot")?;
                    let summary = engine
                        .switch_capture(slot)
                        .map_err(|e| e.to_mcp_error_string())?;
                    Ok(json!({ "action": "switch_capture", "active_slot": slot, "capture": summary }))
                }
                "delete_capture" => {
                    let slot = req_str(args_obj, "slot")?;
                    let removed = engine.delete_capture(slot);
                    Ok(json!({
                        "action": "delete_capture",
                        "slot": slot,
                        "removed": removed,
                        "active_slot": engine.active_slot_name()
                    }))
                }
                "diff_captures" => {
                    let slot_a = req_str(args_obj, "slot_a")?;
                    let slot_b = req_str(args_obj, "slot_b")?;
                    let diff = engine
                        .diff_captures(slot_a, slot_b)
                        .map_err(|e| e.to_mcp_error_string())?;
                    Ok(diff)
                }
                other => Err(format!(
                    "invalid `action` '{other}' (expected rename_channels, add_marker, list_markers, remove_marker, list_captures, switch_capture, delete_capture, or diff_captures)"
                )),
            }
        }
        other => Err(format!("unknown tool '{other}'")),
    }
}

fn parse_decode_query(
    args_obj: &serde_json::Map<String, Value>,
    require_decoder: bool,
) -> Result<DecodeQuery, String> {
    let decoder_id = if require_decoder {
        req_str(args_obj, "decoder")?.to_string()
    } else {
        opt_str(args_obj, "decoder")?.unwrap_or("").to_string()
    };
    let channels = parse_channel_map(args_obj.get("channels"), "channels")?;
    let options = parse_json_map(args_obj.get("options"), "options")?;
    let input_decoder = opt_str(args_obj, "input_decoder")?.map(ToOwned::to_owned);
    let input_channels = match args_obj.get("input_channels") {
        Some(v) if !v.is_null() => Some(parse_channel_map(Some(v), "input_channels")?),
        _ => None,
    };
    let input_options = match args_obj.get("input_options") {
        Some(v) if !v.is_null() => Some(parse_json_map(Some(v), "input_options")?),
        _ => None,
    };
    let start_sample = opt_u64(args_obj, "start_sample")?;
    let end_sample = opt_u64(args_obj, "end_sample")?;
    if let (Some(s), Some(e)) = (start_sample, end_sample) {
        if s > e {
            return Err(format!(
                "invalid sample window: start_sample ({s}) > end_sample ({e})"
            ));
        }
    }
    let frame_type = opt_str(args_obj, "frame_type")?.map(ToOwned::to_owned);
    let severities = match args_obj.get("severity") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(vec![parse_severity(s)?]),
        Some(Value::Array(arr)) => {
            let mut list = Vec::with_capacity(arr.len());
            for item in arr {
                let s = item
                    .as_str()
                    .ok_or("`severity` array elements must be strings")?;
                list.push(parse_severity(s)?);
            }
            Some(list)
        }
        Some(_) => {
            return Err(
                "invalid `severity`: expected string or array of strings ('normal'|'info'|'warning'|'error')"
                    .into(),
            )
        }
    };
    let query = opt_str(args_obj, "query")?.map(ToOwned::to_owned);
    let offset = opt_usize(args_obj, "offset")?.unwrap_or(0);
    let limit = opt_usize(args_obj, "limit")?.unwrap_or(200);
    if limit > MAX_DECODE_LIMIT && limit != usize::MAX {
        return Err(format!(
            "invalid `limit` {limit}: maximum allowed is {MAX_DECODE_LIMIT} (use `export_decoded` for full-capture dumps)"
        ));
    }

    Ok(DecodeQuery {
        decoder_id,
        channels,
        options,
        input_decoder,
        input_channels,
        input_options,
        start_sample,
        end_sample,
        frame_type,
        severities,
        query,
        offset,
        limit,
    })
}

fn format_decode_result(res: &DecodeRunResult, format: &str) -> Result<Value, String> {
    let us_per_sample = 1_000_000.0 / res.sample_rate.max(1) as f64;
    match format {
        "full" => {
            let mut v = serde_json::to_value(res).map_err(|e| e.to_string())?;
            if let Some(arr) = v.get_mut("frames").and_then(Value::as_array_mut) {
                for f in arr {
                    if let Some(obj) = f.as_object_mut() {
                        if let Some(s) = obj.get("start_sample").and_then(Value::as_u64) {
                            obj.insert("start_us".into(), json!(s as f64 * us_per_sample));
                        }
                        if let Some(e) = obj.get("end_sample").and_then(Value::as_u64) {
                            obj.insert("end_us".into(), json!(e as f64 * us_per_sample));
                        }
                    }
                }
            }
            Ok(v)
        }
        "compact" => {
            let rows: Vec<Value> = res
                .frames
                .iter()
                .map(|f| {
                    json!([
                        f.start_sample,
                        f.end_sample,
                        (f.start_sample as f64 * us_per_sample * 1000.0).round() / 1000.0,
                        f.frame_type,
                        f.label,
                        severity_label(f.severity)
                    ])
                })
                .collect();
            let mut out = json!({
                "decoder_id": res.decoder_id,
                "sample_rate": res.sample_rate,
                "format": "compact",
                "columns": ["start_sample", "end_sample", "start_us", "frame_type", "label", "severity"],
                "total_frames": res.total_frames,
                "returned_frames": res.returned_frames,
                "offset": res.offset,
                "has_more": res.has_more,
                "frame_type_counts": res.frame_type_counts,
                "severity_counts": res.severity_counts,
                "frames": rows,
            });
            if let Some(ref txt) = res.uart_text {
                out["uart_text"] = json!(txt);
            }
            if !res.logs.is_empty() {
                out["logs"] = json!(res.logs);
            }
            Ok(out)
        }
        "summary" => {
            let mut out = json!({
                "decoder_id": res.decoder_id,
                "sample_rate": res.sample_rate,
                "format": "summary",
                "total_frames": res.total_frames,
                "frame_type_counts": res.frame_type_counts,
                "severity_counts": res.severity_counts,
                "first_sample": res.frames.first().map(|f| f.start_sample),
                "last_sample": res.frames.last().map(|f| f.end_sample),
            });
            if let Some(ref txt) = res.uart_text {
                out["uart_text"] = json!(txt);
            }
            if !res.logs.is_empty() {
                out["logs"] = json!(res.logs);
            }
            Ok(out)
        }
        other => Err(format!(
            "invalid `format` '{other}' (expected 'full', 'compact', or 'summary')"
        )),
    }
}

fn compress_waveform_bins(bins: &[SummaryBin], only_active: bool) -> Vec<Value> {
    let mut runs = Vec::new();
    let mut i = 0usize;
    while i < bins.len() {
        let b = bins[i];
        let is_idle = b.edge_count == 0 && b.min == b.max;
        if is_idle {
            let lvl = b.min;
            let start = i;
            while i < bins.len()
                && bins[i].edge_count == 0
                && bins[i].min == lvl
                && bins[i].max == lvl
            {
                i += 1;
            }
            if !only_active {
                runs.push(json!({
                    "bins": [start, i],
                    "state": if lvl == 1 { "high" } else { "low" },
                    "edges": 0
                }));
            }
        } else {
            runs.push(json!({
                "bin": i,
                "min": b.min,
                "max": b.max,
                "first": b.first,
                "last": b.last,
                "edges": b.edge_count
            }));
            i += 1;
        }
    }
    runs
}

// --- Strict JSON argument validation helpers (no silent bad-type fallbacks!) ---

fn req_str<'a>(obj: &'a serde_json::Map<String, Value>, key: &str) -> Result<&'a str, String> {
    match obj.get(key) {
        None | Some(Value::Null) => Err(format!("missing required argument `{key}`")),
        Some(Value::String(s)) => Ok(s.as_str()),
        Some(_) => Err(format!("invalid argument `{key}`: expected string")),
    }
}

fn opt_str<'a>(
    obj: &'a serde_json::Map<String, Value>,
    key: &str,
) -> Result<Option<&'a str>, String> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.as_str())),
        Some(_) => Err(format!("invalid argument `{key}`: expected string")),
    }
}

fn req_u64(obj: &serde_json::Map<String, Value>, key: &str) -> Result<u64, String> {
    match obj.get(key) {
        None | Some(Value::Null) => Err(format!("missing required argument `{key}`")),
        Some(v) => parse_nonneg_u64(v, key),
    }
}

fn opt_u64(obj: &serde_json::Map<String, Value>, key: &str) -> Result<Option<u64>, String> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => parse_nonneg_u64(v, key).map(Some),
    }
}

fn req_usize(obj: &serde_json::Map<String, Value>, key: &str) -> Result<usize, String> {
    let v = req_u64(obj, key)?;
    usize::try_from(v).map_err(|_| format!("invalid argument `{key}`: integer out of range"))
}

fn opt_usize(obj: &serde_json::Map<String, Value>, key: &str) -> Result<Option<usize>, String> {
    match opt_u64(obj, key)? {
        None => Ok(None),
        Some(v) => usize::try_from(v)
            .map(Some)
            .map_err(|_| format!("invalid argument `{key}`: integer out of range")),
    }
}

fn parse_nonneg_u64(val: &Value, key: &str) -> Result<u64, String> {
    if let Some(n) = val.as_u64() {
        return Ok(n);
    }
    Err(format!(
        "invalid argument `{key}`: expected non-negative integer"
    ))
}

fn opt_f64(obj: &serde_json::Map<String, Value>, key: &str) -> Result<Option<f64>, String> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => n
            .as_f64()
            .filter(|f| f.is_finite())
            .map(Some)
            .ok_or_else(|| format!("invalid argument `{key}`: expected finite number")),
        Some(_) => Err(format!("invalid argument `{key}`: expected number")),
    }
}

fn opt_bool(obj: &serde_json::Map<String, Value>, key: &str) -> Result<Option<bool>, String> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(_) => Err(format!("invalid argument `{key}`: expected boolean")),
    }
}

fn parse_channel_indices(val: Option<&Value>, key: &str) -> Result<Vec<usize>, String> {
    let Some(v) = val else {
        return Ok(Vec::new());
    };
    if v.is_null() {
        return Ok(Vec::new());
    }
    let arr = v
        .as_array()
        .ok_or_else(|| format!("invalid argument `{key}`: expected array of non-negative integers"))?;
    let mut out = Vec::with_capacity(arr.len());
    for (idx, item) in arr.iter().enumerate() {
        let n = item.as_u64().ok_or_else(|| {
            format!("invalid element `{key}[{idx}]`: expected non-negative integer channel index")
        })?;
        let ch = usize::try_from(n)
            .map_err(|_| format!("invalid element `{key}[{idx}]`: channel index out of range"))?;
        out.push(ch);
    }
    Ok(out)
}

fn parse_channel_map(val: Option<&Value>, key: &str) -> Result<BTreeMap<String, usize>, String> {
    let mut map = BTreeMap::new();
    let Some(v) = val else {
        return Ok(map);
    };
    if v.is_null() {
        return Ok(map);
    }
    let obj = v.as_object().ok_or_else(|| {
        format!("`{key}` must be an object mapping channel names to non-negative integer indices")
    })?;
    for (k, ch_val) in obj {
        let idx = ch_val
            .as_u64()
            .ok_or_else(|| format!("channel '{k}' in `{key}` must map to a non-negative integer index"))?
            as usize;
        map.insert(k.clone(), idx);
    }
    Ok(map)
}

fn parse_json_map(val: Option<&Value>, key: &str) -> Result<BTreeMap<String, Value>, String> {
    let mut map = BTreeMap::new();
    let Some(v) = val else {
        return Ok(map);
    };
    if v.is_null() {
        return Ok(map);
    }
    let obj = v
        .as_object()
        .ok_or_else(|| format!("invalid argument `{key}`: expected JSON object"))?;
    for (k, val) in obj {
        map.insert(k.clone(), val.clone());
    }
    Ok(map)
}

fn tool_definitions() -> Value {
    json!([
        {
            "name": "list_devices",
            "description": "List all registered Bus Badger hardware drivers (`demo`, `dslogic`, `fx2lafw`), currently connected USB logic analyzers with capability sheets, and live-hardware capture policy status.",
            "annotations": { "readOnlyHint": true, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false },
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "doctor",
            "description": "Diagnose hardware driver readiness, bundled DSLogic FPGA bitstreams, FX2LP firmware profiles, connected USB devices, OS driver setup hints, and live hardware capture policy.",
            "annotations": { "readOnlyHint": true, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false },
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "capture",
            "description": "Acquire digital samples from a logic analyzer (`demo`, `dslogic`, or `fx2lafw`) into a named session slot (default: 'default') and set it active. Returns full stats, channel_activity bounds, and explicit warnings if a device does not support requested options.",
            "annotations": { "readOnlyHint": false, "destructiveHint": false, "idempotentHint": false, "openWorldHint": true },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "device": { "type": "string", "description": "Device id or driver id (`demo`, `dslogic`, `fx2lafw`; default: 'demo')" },
                    "slot": { "type": "string", "description": "Named capture slot to store into (default: 'default')" },
                    "sample_rate": { "type": "integer", "minimum": 1, "description": "Sample rate in Hz (default: 1000000)" },
                    "sample_count": { "type": "integer", "minimum": 1, "description": "Number of samples to acquire (default: 200000)" },
                    "mode": { "type": "string", "enum": ["stream", "buffer"], "default": "stream" },
                    "enabled_channels": { "type": "array", "items": { "type": "integer", "minimum": 0 }, "description": "Optional list of 0-based hardware channel indices to enable (e.g. [0, 1, 2, 3])" },
                    "voltage_threshold": { "type": "number", "description": "Logic threshold voltage in volts (hardware-dependent, e.g. DSLogic 0.0-5.0V or 0.0-2.5V)" },
                    "rle_compression": { "type": "boolean", "description": "Enable hardware RLE compression in Buffer Mode (DSLogic)" },
                    "memory_limit_mb": { "type": "integer", "minimum": 1, "description": "Optional host RAM cap in MiB for streaming captures" },
                    "allow_disk_spool": { "type": "boolean", "description": "Allow spilling oldest compressed chunks to a temporary disk spool" },
                    "max_disk_mb": { "type": "integer", "minimum": 1, "description": "Optional temporary disk spool limit in MiB (implies allow_disk_spool)" },
                    "trigger": {
                        "type": "object",
                        "description": "Optional hardware TriggerSpec: {stages: [{conditions: {\"0\": \"rising\"|\"falling\"|\"high\"|\"low\"|\"either_edge\"}, repeat_count: 1}], pre_trigger_ratio: 0.1}"
                    },
                    "options": {
                        "type": "object",
                        "description": "Driver-specific options. For `demo`: {\"scenario\": \"mixed\"|\"uart\"|\"spi\"|\"i2c\"}. For `dslogic`: {\"filter\": \"none\"|\"1t\", \"trigger_timeout_ms\": 15000}."
                    }
                }
            }
        },
        {
            "name": "load_capture",
            "description": "Load a sigrok `.sr` capture archive (preserving `bus-badger-session.json` sidecar metadata & markers) into a named capture slot.",
            "annotations": { "readOnlyHint": false, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false },
            "inputSchema": {
                "type": "object",
                "required": ["path"],
                "properties": {
                    "path": { "type": "string", "description": "Path to a `.sr` archive" },
                    "slot": { "type": "string", "description": "Named capture slot (default: 'default')" }
                }
            }
        },
        {
            "name": "save_capture",
            "description": "Save or export the active capture to disk in `.sr` (preserving session metadata & markers), `.vcd`, or `.csv` format.",
            "annotations": { "readOnlyHint": false, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false },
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
            "description": "Return active capture metadata (slot, sample rate, duration, trigger_sample, memory/compression stats), per-channel signal stats, `channel_activity` first/last edge bounds, and session markers.",
            "annotations": { "readOnlyHint": true, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false },
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "inspect_edges",
            "description": "Return paginated raw logic transitions [{sample, time_us, level}] for a channel in `[start_sample, end_sample)` with `initial_level`, `total_in_range`, and `truncated` metadata.",
            "annotations": { "readOnlyHint": true, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false },
            "inputSchema": {
                "type": "object",
                "required": ["channel"],
                "properties": {
                    "channel": { "type": "integer", "minimum": 0 },
                    "start_sample": { "type": "integer", "minimum": 0, "default": 0 },
                    "end_sample": { "type": "integer", "minimum": 0 },
                    "offset": { "type": "integer", "minimum": 0, "default": 0 },
                    "limit": { "type": "integer", "minimum": 0, "maximum": 5000, "default": 200 }
                }
            }
        },
        {
            "name": "query_waveform_bins",
            "description": "Query the O(bins) glitch-preserving summary pyramid for a channel over `[start_sample, end_sample)`. Set `compact: true` to RLE-collapse idle runs (recommended to save tokens) or `only_active: true` to return only bins with transitions.",
            "annotations": { "readOnlyHint": true, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false },
            "inputSchema": {
                "type": "object",
                "required": ["channel"],
                "properties": {
                    "channel": { "type": "integer", "minimum": 0 },
                    "start_sample": { "type": "integer", "minimum": 0, "default": 0 },
                    "end_sample": { "type": "integer", "minimum": 0 },
                    "num_bins": { "type": "integer", "minimum": 1, "maximum": 4096, "default": 256 },
                    "compact": { "type": "boolean", "default": false, "description": "RLE-collapse adjacent idle bins into compact runs" },
                    "only_active": { "type": "boolean", "default": false, "description": "Return only bins containing transitions (implies compact)" }
                }
            }
        },
        {
            "name": "inspect_bus",
            "description": "Inspect multiple channels simultaneously over `[start_sample, end_sample)`: returns initial parallel bus value/levels, time-aligned multi-channel transition events, and an optional compact ASCII timing diagram.",
            "annotations": { "readOnlyHint": true, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "channels": { "type": "array", "items": { "type": "integer", "minimum": 0 }, "description": "0-based channel indices (empty = all channels); bit 0 corresponds to channels[0]" },
                    "start_sample": { "type": "integer", "minimum": 0, "default": 0 },
                    "end_sample": { "type": "integer", "minimum": 0 },
                    "limit": { "type": "integer", "minimum": 0, "maximum": 2000, "default": 100 },
                    "ascii_width": { "type": "integer", "minimum": 16, "maximum": 160, "description": "Optional column width (16..=160) to render a multi-channel ASCII timing diagram" }
                }
            }
        },
        {
            "name": "measure_timing",
            "description": "Measure exact digital timing: `pulse` (inspect contiguous pulse width, period, frequency, duty at a sample), `find_edge` (next/prev rising/falling/either edge), or `delta` (exact signed/unsigned time delta & frequency between two samples or channel edges).",
            "annotations": { "readOnlyHint": true, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "mode": { "type": "string", "enum": ["pulse", "find_edge", "delta"], "default": "pulse" },
                    "channel": { "type": "integer", "minimum": 0, "description": "Channel index for `pulse` or `find_edge`" },
                    "sample": { "type": "integer", "minimum": 0, "description": "Sample index for `pulse` (or alias for `from_sample` in `find_edge`)" },
                    "from_sample": { "type": "integer", "minimum": 0, "description": "Starting sample for `find_edge`" },
                    "direction": { "type": "string", "enum": ["next", "prev"], "default": "next" },
                    "edge_type": { "type": "string", "enum": ["rising", "falling", "either"], "default": "either" },
                    "sample_a": { "type": "integer", "minimum": 0, "description": "Explicit first sample for `delta`" },
                    "sample_b": { "type": "integer", "minimum": 0, "description": "Explicit second sample for `delta`" },
                    "channel_a": { "type": "integer", "minimum": 0, "description": "Alternative to `sample_a`: search edge on channel_a" },
                    "from_sample_a": { "type": "integer", "minimum": 0 },
                    "direction_a": { "type": "string", "enum": ["next", "prev"], "default": "next" },
                    "edge_type_a": { "type": "string", "enum": ["rising", "falling", "either"], "default": "either" },
                    "channel_b": { "type": "integer", "minimum": 0, "description": "Alternative to `sample_b`: search edge on channel_b (defaults `from_sample_b` to resolved `sample_a`)" },
                    "from_sample_b": { "type": "integer", "minimum": 0 },
                    "direction_b": { "type": "string", "enum": ["next", "prev"], "default": "next" },
                    "edge_type_b": { "type": "string", "enum": ["rising", "falling", "either"], "default": "either" }
                }
            }
        },
        {
            "name": "find_glitches",
            "description": "Detect single-sample spikes, narrow pulses, or anomalous runt pulses across channels within `[start_sample, end_sample)` with per-channel counts and pagination.",
            "annotations": { "readOnlyHint": true, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "channels": { "type": "array", "items": { "type": "integer", "minimum": 0 }, "description": "Optional list of 0-based channel indices (empty scans all channels)" },
                    "mode": { "type": "string", "enum": ["runt_ratio", "single_sample", "max_width_ns", "max_width_samples"], "default": "runt_ratio" },
                    "ratio": { "type": "number", "minimum": 0.0, "maximum": 1.0, "default": 0.25, "description": "Runt threshold ratio relative to channel median pulse width (for runt_ratio)" },
                    "max_width_ns": { "type": "number", "exclusiveMinimum": 0, "default": 1000, "description": "Maximum pulse width in nanoseconds (for max_width_ns)" },
                    "max_samples": { "type": "integer", "minimum": 1, "default": 1, "description": "Maximum pulse width in samples (for max_width_samples)" },
                    "start_sample": { "type": "integer", "minimum": 0, "default": 0 },
                    "end_sample": { "type": "integer", "minimum": 0 },
                    "offset": { "type": "integer", "minimum": 0, "default": 0 },
                    "limit": { "type": "integer", "minimum": 0, "maximum": 2000, "default": 50 }
                }
            }
        },
        {
            "name": "list_decoders",
            "description": "List all Tier-1 compiled native Rust decoders (`uart`, `spi`, `i2c`, `can`, `onewire`, including `emitted_frame_types`, channel & option schemas) and Tier-2 hot-loaded JavaScript decoders/HLAs.",
            "annotations": { "readOnlyHint": true, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false },
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "run_decoder",
            "description": "Run a Tier-1 Rust decoder or Tier-2 JS decoder/HLA (including chained HLA-on-HLA) on the active capture. Supports windowed decoding (`start_sample`/`end_sample`), filtering (`frame_type`, `severity`, `query`), rollups (`frame_type_counts`, `severity_counts`), `uart_text` preview, and token-saving output formats (`compact`, `summary`, `full`).",
            "annotations": { "readOnlyHint": true, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false },
            "inputSchema": {
                "type": "object",
                "required": ["decoder"],
                "properties": {
                    "decoder": { "type": "string" },
                    "channels": { "type": "object", "description": "Map of decoder channel id -> 0-based capture channel index (e.g. {\"rx\": 0})" },
                    "options": { "type": "object", "description": "Decoder option overrides" },
                    "input_decoder": { "type": "string", "description": "Optional upstream decoder id when running a stacked HLA" },
                    "input_channels": { "type": "object", "description": "Channel map for the upstream decoder" },
                    "input_options": { "type": "object", "description": "Option overrides for the upstream decoder" },
                    "start_sample": { "type": "integer", "minimum": 0, "description": "Optional window start sample (inclusive)" },
                    "end_sample": { "type": "integer", "minimum": 0, "description": "Optional window end sample (exclusive)" },
                    "frame_type": { "type": "string", "description": "Filter returned frames to a specific frame_type" },
                    "severity": {
                        "description": "Filter by severity ('normal'|'info'|'warning'|'error') or array of severities",
                        "oneOf": [
                            { "type": "string", "enum": ["normal", "info", "warning", "error"] },
                            { "type": "array", "items": { "type": "string", "enum": ["normal", "info", "warning", "error"] } }
                        ]
                    },
                    "query": { "type": "string", "description": "Case-insensitive substring search across frame type, label, and JSON fields" },
                    "format": { "type": "string", "enum": ["full", "compact", "summary"], "default": "full", "description": "'compact' returns tabular rows [start, end, start_us, type, label, severity]; 'summary' returns counts + uart_text only" },
                    "offset": { "type": "integer", "minimum": 0, "default": 0 },
                    "limit": { "type": "integer", "minimum": 0, "maximum": 5000, "default": 200 }
                }
            }
        },
        {
            "name": "export_decoded",
            "description": "Run a native or JS/HLA decoder and export all matching decoded frames directly to disk as `.csv`, `.json`, or `.md` without flooding LLM context.",
            "annotations": { "readOnlyHint": false, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false },
            "inputSchema": {
                "type": "object",
                "required": ["decoder", "path"],
                "properties": {
                    "decoder": { "type": "string" },
                    "path": { "type": "string", "description": "Output file path" },
                    "format": { "type": "string", "enum": ["csv", "json", "md"], "default": "csv" },
                    "channels": { "type": "object" },
                    "options": { "type": "object" },
                    "input_decoder": { "type": "string" },
                    "input_channels": { "type": "object" },
                    "input_options": { "type": "object" },
                    "start_sample": { "type": "integer", "minimum": 0 },
                    "end_sample": { "type": "integer", "minimum": 0 },
                    "frame_type": { "type": "string" },
                    "severity": {
                        "oneOf": [
                            { "type": "string", "enum": ["normal", "info", "warning", "error"] },
                            { "type": "array", "items": { "type": "string", "enum": ["normal", "info", "warning", "error"] } }
                        ]
                    },
                    "query": { "type": "string" }
                }
            }
        },
        {
            "name": "load_script_decoder",
            "description": "Compile and hot-load a synchronous JavaScript Tier-2 protocol decoder or stacked HLA from inline `source` or a `.js` file `path`. Script must define `meta` (`{id, name?, description?, kind?: 'protocol'|'hla', input_decoder?, channels?, options?}`) and `function decode(ctx)` using enumerable `ctx` members (`sampleRate`, `sampleCount`, `options`, `channels`, `frames`, `edges(ch, start?, end?, max?)`, `sampleAt(ch, idx)`, `sampleMaskAt(idx)`, `emit({start_sample, end_sample?, frame_type?, label, fields?, row?, severity?})`, `log(msg)`). With `run_immediately: true`, execution is atomic: failed runs do NOT leave a broken decoder registered and return captured `logs` + `diagnostic`. Read resource `bus-badger://docs/script-api` for full templates.",
            "annotations": { "readOnlyHint": false, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "source": { "type": "string", "description": "JavaScript decoder source code (mutually exclusive with `path`)" },
                    "path": { "type": "string", "description": "Path to a `.js` decoder file on disk (mutually exclusive with `source`)" },
                    "run_immediately": { "type": "boolean", "default": false },
                    "channels": { "type": "object" },
                    "options": { "type": "object" },
                    "input_decoder": { "type": "string" },
                    "input_channels": { "type": "object" },
                    "input_options": { "type": "object" },
                    "start_sample": { "type": "integer", "minimum": 0 },
                    "end_sample": { "type": "integer", "minimum": 0 },
                    "frame_type": { "type": "string" },
                    "format": { "type": "string", "enum": ["full", "compact", "summary"], "default": "full" },
                    "limit": { "type": "integer", "minimum": 0, "maximum": 5000, "default": 200 }
                }
            }
        },
        {
            "name": "delete_script_decoder",
            "description": "Unregister a previously hot-loaded JavaScript decoder by id.",
            "annotations": { "readOnlyHint": false, "destructiveHint": true, "idempotentHint": true, "openWorldHint": false },
            "inputSchema": {
                "type": "object",
                "required": ["id"],
                "properties": { "id": { "type": "string" } }
            }
        },
        {
            "name": "manage_session",
            "description": "Manage capture session state: rename channels (`rename_channels`), manage timeline markers (`add_marker`, `list_markers`, `remove_marker` — persisted in `.sr` sidecar), or manage/compare multiple capture slots (`list_captures`, `switch_capture`, `delete_capture`, `diff_captures`).",
            "annotations": { "readOnlyHint": false, "destructiveHint": false, "idempotentHint": false, "openWorldHint": false },
            "inputSchema": {
                "type": "object",
                "required": ["action"],
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": [
                            "rename_channels",
                            "add_marker",
                            "list_markers",
                            "remove_marker",
                            "list_captures",
                            "switch_capture",
                            "delete_capture",
                            "diff_captures"
                        ]
                    },
                    "channels": { "type": "object", "description": "For `rename_channels`: map of string channel index -> new name (e.g. {\"0\": \"UART_RX\"})" },
                    "sample": { "type": "integer", "minimum": 0, "description": "For `add_marker`: 0-based sample index" },
                    "label": { "type": "string", "description": "For `add_marker`: marker label" },
                    "color": { "type": "string", "description": "Optional CSS color for `add_marker`" },
                    "note": { "type": "string", "description": "Optional note for `add_marker`" },
                    "id": { "type": "string", "description": "For `remove_marker`: marker id (e.g. 'M1')" },
                    "slot": { "type": "string", "description": "For `switch_capture` / `delete_capture`: capture slot name" },
                    "slot_a": { "type": "string", "description": "For `diff_captures`: baseline capture slot" },
                    "slot_b": { "type": "string", "description": "For `diff_captures`: comparison capture slot" }
                }
            }
        }
    ])
}
