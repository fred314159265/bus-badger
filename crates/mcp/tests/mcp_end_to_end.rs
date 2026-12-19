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
}
