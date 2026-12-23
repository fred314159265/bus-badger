//! End-to-end JSON-RPC 2.0 integration tests for `bus-badger-mcp`.

use bus_badger_mcp::{handle_raw_line, SessionEngine};
use serde_json::{json, Value};

async fn rpc(engine: &mut SessionEngine, req: Value) -> Value {
    let line = serde_json::to_string(&req).unwrap();
    handle_raw_line(engine, &line)
        .await
        .expect("expected JSON-RPC response")
}

async fn call_tool(engine: &mut SessionEngine, id: u64, name: &str, arguments: Value) -> Value {
    let resp = rpc(
        engine,
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": {
                "name": name,
                "arguments": arguments
            }
        }),
    )
    .await;
    assert_eq!(resp["result"]["isError"], Value::Bool(false), "tool {name} errored: {resp}");
    let text = resp["result"]["content"][0]["text"]
        .as_str()
        .expect("tool content text");
    serde_json::from_str(text).expect("tool JSON payload")
}

#[tokio::test]
async fn mcp_full_headless_workflow_capture_decode_glitch_hla_and_roundtrip() {
    let mut engine = SessionEngine::with_defaults();

    // 1. Handshake & tool discovery
    let init = rpc(
        &mut engine,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {} }),
    )
    .await;
    assert_eq!(init["result"]["serverInfo"]["name"], "bus-badger-mcp");

    let tools = rpc(
        &mut engine,
        json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {} }),
    )
    .await;
    let tool_names: Vec<&str> = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    assert!(tool_names.contains(&"list_devices"));
    assert!(tool_names.contains(&"capture"));
    assert!(tool_names.contains(&"find_glitches"));
    assert!(tool_names.contains(&"load_script_decoder"));

    // 2. Verify all 3 drivers (demo, dslogic, fx2lafw) are registered
    let devices = call_tool(&mut engine, 3, "list_devices", json!({})).await;
    let driver_ids: Vec<&str> = devices["drivers"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|d| d["id"].as_str())
        .collect();
    assert!(driver_ids.contains(&"demo"));
    assert!(driver_ids.contains(&"dslogic"));
    assert!(driver_ids.contains(&"fx2lafw"));

    // 3. Acquire synthetic mixed-protocol capture
    let cap = call_tool(
        &mut engine,
        4,
        "capture",
        json!({
            "device": "demo",
            "sample_rate": 1_000_000,
            "sample_count": 200_000
        }),
    )
    .await;
    assert_eq!(cap["sample_rate"], 1_000_000);
    assert_eq!(cap["sample_count"], 200_000);
    assert_eq!(cap["num_channels"], 8);

    // 4. Inspect info, edges, and O(bins) glitch-preserving pyramid
    let info = call_tool(&mut engine, 5, "get_capture_info", json!({})).await;
    assert_eq!(info["channels"].as_array().unwrap().len(), 8);

    let edges = call_tool(
        &mut engine,
        6,
        "inspect_edges",
        json!({ "channel": 0, "limit": 20 }),
    )
    .await;
    assert!(edges["count"].as_u64().unwrap() > 0);

    let bins = call_tool(
        &mut engine,
        7,
        "query_waveform_bins",
        json!({ "channel": 7, "num_bins": 128 }),
    )
    .await;
    assert_eq!(bins["num_bins"], 128);

    // 5. Detect the injected single-sample glitch on D7 (PWM) via find_glitches
    let glitches = call_tool(
        &mut engine,
        8,
        "find_glitches",
        json!({
            "channels": [7],
            "mode": "single_sample",
            "limit": 20
        }),
    )
    .await;
    assert!(
        glitches["count"].as_u64().unwrap() >= 1,
        "expected injected glitch on D7, got: {glitches}"
    );
    assert_eq!(glitches["glitches"][0]["width_samples"], 1);

    // 6. Native Rust UART decode
    let uart = call_tool(
        &mut engine,
        9,
        "run_decoder",
        json!({
            "decoder": "uart",
            "channels": { "rx": 0 },
            "options": { "baud": 115200 }
        }),
    )
    .await;
    let uart_text: String = uart["frames"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|f| f["frame_type"] == "data")
        .filter_map(|f| f["fields"]["value"].as_u64())
        .map(|b| b as u8 as char)
        .collect();
    assert!(
        uart_text.contains("Hello Bus Badger!"),
        "unexpected UART payload: {uart_text}"
    );

    // 7. Hot-load & immediately execute a Tier-2 JS High-Level Analyzer stacked on I2C
    let hla_source = r#"
const meta = {
    id: "mcp_tmp102",
    name: "TMP102 Temp HLA",
    kind: "hla",
    input_decoder: "i2c",
    channels: [],
    options: []
};
function decode(ctx) {
    let reading = false;
    let bytes = [];
    let start = 0;
    for (const f of ctx.frames) {
        if (f.frame_type === "address") {
            reading = (f.fields.address === 0x48 && f.fields.rw === "read");
            bytes = [];
            start = f.start_sample;
        } else if (f.frame_type === "data" && reading) {
            bytes.push(f.fields.value);
            if (bytes.length === 2) {
                const raw12 = ((bytes[0] << 4) | (bytes[1] >> 4)) & 0x0FFF;
                const tempC = raw12 * 0.0625;
                ctx.log("@" + start + " TMP102 temp=" + tempC.toFixed(1) + "C");
                ctx.emit({
                    start: start,
                    end: f.end_sample,
                    type: "temperature",
                    label: tempC.toFixed(1) + " C",
                    fields: { temp_c: tempC }
                });
                reading = false;
            }
        }
    }
}
"#;
    let hla_res = call_tool(
        &mut engine,
        10,
        "load_script_decoder",
        json!({
            "source": hla_source,
            "run_immediately": true,
            "input_channels": { "scl": 5, "sda": 6 }
        }),
    )
    .await;
    assert_eq!(hla_res["loaded"]["id"], "mcp_tmp102");
    let hla_frames = hla_res["result"]["frames"].as_array().unwrap();
    assert!(!hla_frames.is_empty());
    assert_eq!(hla_frames[0]["label"], "25.5 C");
    assert!(!hla_res["result"]["logs"].as_array().unwrap().is_empty());

    // Delete script decoder cleanly
    let del = call_tool(
        &mut engine,
        11,
        "delete_script_decoder",
        json!({ "id": "mcp_tmp102" }),
    )
    .await;
    assert_eq!(del["removed"], true);

    // 8. Save & reload .sr, plus export .vcd and .csv
    let tmp_dir = std::env::temp_dir().join(format!("bus_badger_mcp_test_{}", std::process::id()));
    // `save_capture` refuses to replace existing files; clear leftovers of an aborted run.
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir).unwrap();
    let sr_path = tmp_dir.join("test_roundtrip.sr");
    let vcd_path = tmp_dir.join("test_export.vcd");
    let csv_path = tmp_dir.join("test_export.csv");

    call_tool(
        &mut engine,
        12,
        "save_capture",
        json!({ "path": sr_path.to_string_lossy(), "format": "sr" }),
    )
    .await;
    call_tool(
        &mut engine,
        13,
        "save_capture",
        json!({ "path": vcd_path.to_string_lossy(), "format": "vcd" }),
    )
    .await;
    call_tool(
        &mut engine,
        14,
        "save_capture",
        json!({ "path": csv_path.to_string_lossy(), "format": "csv" }),
    )
    .await;

    assert!(sr_path.is_file());
    assert!(vcd_path.is_file());
    assert!(csv_path.is_file());

    let reloaded = call_tool(
        &mut engine,
        15,
        "load_capture",
        json!({ "path": sr_path.to_string_lossy() }),
    )
    .await;
    assert_eq!(reloaded["sample_count"], 200_000);
    assert_eq!(reloaded["sample_rate"], 1_000_000);

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[tokio::test]
async fn mcp_protocol_error_handling_is_clean() {
    let mut engine = SessionEngine::with_defaults();

    // Parse error returns JSON-RPC -32700
    let bad = handle_raw_line(&mut engine, "{not valid json")
        .await
        .unwrap();
    assert_eq!(bad["error"]["code"], -32700);

    // Notification (no id) returns None
    let notif = handle_raw_line(
        &mut engine,
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
    )
    .await;
    assert!(notif.is_none());

    // Unknown method returns -32601
    let unknown = rpc(
        &mut engine,
        json!({ "jsonrpc": "2.0", "id": 99, "method": "does/not/exist" }),
    )
    .await;
    assert_eq!(unknown["error"]["code"], -32601);

    // Calling find_glitches before capture returns tool isError: true
    let no_cap = rpc(
        &mut engine,
        json!({
            "jsonrpc": "2.0",
            "id": 100,
            "method": "tools/call",
            "params": { "name": "find_glitches", "arguments": {} }
        }),
    )
    .await;
    assert_eq!(no_cap["result"]["isError"], Value::Bool(true));

    // Explicit `id: null` must NOT be dropped as a notification
    let null_id = handle_raw_line(
        &mut engine,
        r#"{"jsonrpc":"2.0","id":null,"method":"ping"}"#,
    )
    .await
    .expect("explicit id:null must return a response");
    assert_eq!(null_id["id"], Value::Null);
    assert_eq!(null_id["result"], json!({}));

    // Missing jsonrpc -> -32600 preserving id
    let missing_ver = rpc(
        &mut engine,
        json!({ "id": 101, "method": "ping" }),
    )
    .await;
    assert_eq!(missing_ver["id"], json!(101));
    assert_eq!(missing_ver["error"]["code"], json!(-32600));

    // Wrong jsonrpc version -> -32600 preserving id
    let bad_ver = rpc(
        &mut engine,
        json!({ "jsonrpc": "1.0", "id": 102, "method": "ping" }),
    )
    .await;
    assert_eq!(bad_ver["id"], json!(102));
    assert_eq!(bad_ver["error"]["code"], json!(-32600));
}

#[tokio::test]
async fn mcp_new_features_resources_prompts_hla_stacking_timing_bus_and_session() {
    let mut engine = SessionEngine::with_defaults();

    // 1. Protocol negotiation + instructions + resources + prompts
    let init = rpc(
        &mut engine,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "protocolVersion": "2025-03-26" }
        }),
    )
    .await;
    assert_eq!(init["result"]["protocolVersion"], "2025-03-26");
    assert!(init["result"]["instructions"]
        .as_str()
        .unwrap()
        .contains("bus-badger://docs/script-api"));

    let res_list = rpc(
        &mut engine,
        json!({ "jsonrpc": "2.0", "id": 2, "method": "resources/list" }),
    )
    .await;
    assert_eq!(res_list["result"]["resources"].as_array().unwrap().len(), 2);

    let api_doc = rpc(
        &mut engine,
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "resources/read",
            "params": { "uri": "bus-badger://docs/script-api" }
        }),
    )
    .await;
    assert!(api_doc["result"]["contents"][0]["text"]
        .as_str()
        .unwrap()
        .contains("ctx.sampleMaskAt"));

    let prompt = rpc(
        &mut engine,
        json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "prompts/get",
            "params": {
                "name": "write_js_decoder",
                "arguments": { "protocol": "TMP102", "input_decoder": "i2c" }
            }
        }),
    )
    .await;
    assert!(prompt["result"]["messages"][0]["content"]["text"]
        .as_str()
        .unwrap()
        .contains("input_decoder: \"i2c\""));

    // 2. Doctor tool
    let doc = call_tool(&mut engine, 5, "doctor", json!({})).await;
    assert!(doc["drivers"].as_array().unwrap().len() >= 3);
    assert!(doc["usb_hint"].is_string());

    // 3. Capture with warnings when trigger is passed to demo, plus channel_activity
    let cap = call_tool(
        &mut engine,
        6,
        "capture",
        json!({
            "device": "demo",
            "slot": "baseline",
            "sample_rate": 1_000_000,
            "sample_count": 200_000,
            "trigger": { "stages": [{ "conditions": { "4": "falling" } }] }
        }),
    )
    .await;
    assert_eq!(cap["slot"], "baseline");
    assert!(!cap["warnings"].as_array().unwrap().is_empty());
    assert_eq!(cap["channel_activity"].as_array().unwrap().len(), 8);

    // 4. Runt glitch scan should NOT false-flag SPI_CS (D4) and should find D7 glitch
    let glitches = call_tool(
        &mut engine,
        7,
        "find_glitches",
        json!({ "mode": "runt_ratio", "ratio": 0.25 }),
    )
    .await;
    assert_eq!(glitches["total_matches"], 1);
    assert_eq!(glitches["glitches"][0]["channel"], 7);

    // limit: 0 returns 0 items consistently
    let g_zero = call_tool(
        &mut engine,
        8,
        "find_glitches",
        json!({ "mode": "single_sample", "limit": 0 }),
    )
    .await;
    assert_eq!(g_zero["count"], 0);
    let e_zero = call_tool(
        &mut engine,
        9,
        "inspect_edges",
        json!({ "channel": 0, "limit": 0 }),
    )
    .await;
    assert_eq!(e_zero["count"], 0);

    // 5. Compact RLE waveform bins + strict num_bins validation
    let compact_bins = call_tool(
        &mut engine,
        10,
        "query_waveform_bins",
        json!({ "channel": 0, "num_bins": 256, "compact": true }),
    )
    .await;
    assert!(compact_bins["run_count"].as_u64().unwrap() < 20);
    assert_eq!(compact_bins["end_sample"], 200_000);

    let bad_bins = rpc(
        &mut engine,
        json!({
            "jsonrpc": "2.0",
            "id": 11,
            "method": "tools/call",
            "params": { "name": "query_waveform_bins", "arguments": { "channel": 0, "num_bins": 0 } }
        }),
    )
    .await;
    assert_eq!(bad_bins["result"]["isError"], true);

    // 6. Multi-channel inspect_bus with ASCII diagram + measure_timing
    let bus = call_tool(
        &mut engine,
        12,
        "inspect_bus",
        json!({ "channels": [1, 2, 3, 4], "start_sample": 190, "end_sample": 600, "ascii_width": 40 }),
    )
    .await;
    assert!(bus["count"].as_u64().unwrap() > 0);
    assert!(bus["ascii_diagram"].as_str().unwrap().contains("SPI_CS"));

    let pulse = call_tool(
        &mut engine,
        13,
        "measure_timing",
        json!({ "mode": "pulse", "channel": 7, "sample": 50 }),
    )
    .await;
    assert_eq!(pulse["pulse"]["width_samples"], 1);

    let delta = call_tool(
        &mut engine,
        14,
        "measure_timing",
        json!({
            "mode": "delta",
            "channel_a": 0,
            "edge_type_a": "falling",
            "channel_b": 4,
            "edge_type_b": "falling"
        }),
    )
    .await;
    assert_eq!(delta["sample_a"], 35);
    assert_eq!(delta["sample_b"], 200);
    assert_eq!(delta["abs_delta_samples"], 165);

    // 7. Windowed run_decoder + compact/summary formats + uart_text + query search
    let uart_win = call_tool(
        &mut engine,
        15,
        "run_decoder",
        json!({
            "decoder": "uart",
            "channels": { "rx": 0 },
            "options": { "baud": 115200 },
            "start_sample": 0,
            "end_sample": 500,
            "format": "compact"
        }),
    )
    .await;
    assert!(uart_win["total_frames"].as_u64().unwrap() < 10);
    assert!(uart_win["uart_text"].as_str().unwrap().starts_with("Hello"));

    // 8. Recursive HLA-on-HLA stacking (i2c -> l1_i2c_bytes -> l2_temp)
    let _ = call_tool(
        &mut engine,
        16,
        "load_script_decoder",
        json!({
            "source": r#"
                const meta = { id: "l1_i2c_bytes", kind: "hla", input_decoder: "i2c" };
                function decode(ctx) {
                    let reading = false;
                    for (const f of ctx.frames) {
                        if (f.frame_type === "address") reading = (f.fields.address === 0x48 && f.fields.rw === "read");
                        else if (f.frame_type === "data" && reading) {
                            ctx.emit({ start_sample: f.start_sample, end_sample: f.end_sample, frame_type: "sensor_byte", label: "B", fields: { v: f.fields.value } });
                        }
                    }
                }
            "#
        }),
    )
    .await;

    let l2 = call_tool(
        &mut engine,
        17,
        "load_script_decoder",
        json!({
            "source": r#"
                const meta = { id: "l2_temp", kind: "hla", input_decoder: "l1_i2c_bytes" };
                function decode(ctx) {
                    if (ctx.frames.length >= 2) {
                        const raw = ((ctx.frames[0].fields.v << 8) | ctx.frames[1].fields.v) >> 4;
                        ctx.emit({
                            start_sample: ctx.frames[0].start_sample,
                            end_sample: ctx.frames[1].end_sample,
                            frame_type: "temp",
                            label: (raw * 0.0625).toFixed(1) + " C",
                            fields: { c: raw * 0.0625, optional_undef: undefined }
                        });
                    }
                }
            "#,
            "run_immediately": true,
            "input_channels": { "scl": 5, "sda": 6 }
        }),
    )
    .await;
    assert_eq!(l2["result"]["frames"][0]["label"], "25.5 C");

    // 9. Atomic rollback + preserved logs on failed load_script_decoder(run_immediately: true)
    let fail_load = rpc(
        &mut engine,
        json!({
            "jsonrpc": "2.0",
            "id": 18,
            "method": "tools/call",
            "params": {
                "name": "load_script_decoder",
                "arguments": {
                    "source": r#"
                        const meta = { id: "broken_atomic" };
                        function decode(ctx) { ctx.log("TRACE_BEFORE_THROW"); throw new Error("boom"); }
                    "#,
                    "run_immediately": true
                }
            }
        }),
    )
    .await;
    assert_eq!(fail_load["result"]["isError"], true);
    let err_text = fail_load["result"]["content"][0]["text"].as_str().unwrap();
    assert!(err_text.contains("TRACE_BEFORE_THROW"));
    let decs = call_tool(&mut engine, 19, "list_decoders", json!({})).await;
    assert!(!decs["script_js"]
        .as_array()
        .unwrap()
        .iter()
        .any(|d| d["id"] == "broken_atomic"));

    // 10. Session management (rename, markers, sidecar roundtrip, multi-slot diff, export_decoded)
    let _ = call_tool(
        &mut engine,
        20,
        "manage_session",
        json!({ "action": "rename_channels", "channels": { "0": "DEBUG_UART" } }),
    )
    .await;
    let marker = call_tool(
        &mut engine,
        21,
        "manage_session",
        json!({ "action": "add_marker", "sample": 50, "label": "PWM Glitch" }),
    )
    .await;
    assert_eq!(marker["marker"]["id"], "M1");

    let tmp_dir = std::env::temp_dir().join(format!("bus_badger_mcp_v2_{}", std::process::id()));
    // `save_capture`/`export_decoded` refuse to replace existing files; clear leftovers.
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir).unwrap();
    let sr_path = tmp_dir.join("with_markers.sr");
    let csv_path = tmp_dir.join("decoded.csv");

    call_tool(
        &mut engine,
        22,
        "save_capture",
        json!({ "path": sr_path.to_string_lossy(), "format": "sr" }),
    )
    .await;
    let reloaded = call_tool(
        &mut engine,
        23,
        "load_capture",
        json!({ "path": sr_path.to_string_lossy(), "slot": "reloaded" }),
    )
    .await;
    assert_eq!(reloaded["channels"][0]["name"], "DEBUG_UART");
    assert_eq!(reloaded["markers"].as_array().unwrap().len(), 1);
    assert_eq!(reloaded["markers"][0]["label"], "PWM Glitch");

    let diff = call_tool(
        &mut engine,
        24,
        "manage_session",
        json!({ "action": "diff_captures", "slot_a": "baseline", "slot_b": "reloaded" }),
    )
    .await;
    assert_eq!(diff["channels"][0]["changed"], false);

    let exp = call_tool(
        &mut engine,
        25,
        "export_decoded",
        json!({
            "decoder": "uart",
            "channels": { "rx": 0 },
            "options": { "baud": 115200 },
            "path": csv_path.to_string_lossy(),
            "format": "csv"
        }),
    )
    .await;
    assert_eq!(exp["exported_frames"], 19);
    assert!(csv_path.is_file());

    // 11. Activity summary for load_script_decoder captures real id + script_id + jump_sample
    let ev = bus_badger_mcp::activity::build_activity_event(
        "load_script_decoder",
        &json!({ "run_immediately": true }),
        &Ok(json!({
            "loaded": { "id": "l2_temp" },
            "result": { "total_frames": 1, "frames": [{ "start_sample": 700 }] }
        })),
        1.5,
    );
    assert!(ev.summary.contains("'l2_temp'"));
    assert_eq!(ev.script_id.as_deref(), Some("l2_temp"));
    assert_eq!(ev.jump_sample, Some(700));

    let _ = std::fs::remove_dir_all(&tmp_dir);
}
