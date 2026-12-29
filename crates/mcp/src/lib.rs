#![recursion_limit = "256"]

pub mod activity;
pub mod server;
pub mod session;

pub use activity::{
    is_live_hardware_capture_allowed, write_live_hardware_capture_policy, McpActivityEvent,
    McpPolicy,
};
pub use server::{handle_raw_line, run_server, run_stdio_server, McpConnection};
pub use session::{
    normalize_export_format, AllDecodersInfo, CaptureSummary, DecodeCacheStats, DecodeJob, DecodeQuery, DecodeRunControl,
    DecodeRunResult, DecodeTruncation, DoctorDiagnosis, DoctorIssue, ExportJob, SessionEngine,
    SessionError, SessionMarker, DEFAULT_MAX_CAPTURE_SLOTS, TRUNCATION_CANCELLED,
    TRUNCATION_FRAME_LIMIT,
};

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    async fn call_tool(engine: &mut SessionEngine, name: &str, arguments: Value) -> Value {
        let req = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": name, "arguments": arguments }
        });
        let resp = handle_raw_line(engine, &req.to_string())
            .await
            .expect("response");
        let is_err = resp["result"]["isError"].as_bool().unwrap_or(true);
        let text = resp["result"]["content"][0]["text"].as_str().unwrap_or("");
        assert!(!is_err, "tool {name} failed: {text}");
        serde_json::from_str(text).expect("valid JSON tool payload")
    }

    #[tokio::test]
    async fn dense_clock_pulses_are_paged_as_trace_detail_only() {
        let mut engine = SessionEngine::with_defaults();
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../decoders/tests/fixtures/spi/mx25l1605d_probe.sr");
        call_tool(&mut engine, "load_capture", json!({"path":path})).await;
        let mut args = json!({"decoder":"spi","channels":{"cs":0,"miso":1,"clk":2,"mosi":3},
            "format":"full","limit":150,"frame_type":"transfer"});
        let summary = call_tool(&mut engine, "run_decoder", args.clone()).await;
        assert_eq!(summary["bus_summary"]["single_sample_clock_pulses"], 7077);
        assert_eq!(summary["returned_frames"], 150);
        assert!(summary.get("page_limited").is_none());
        assert!(!summary["frames"].to_string().contains("\"pulses\""));
        args["options"] = json!({"detail":"bits"});
        let page = call_tool(&mut engine, "run_decoder", args.clone()).await;
        assert_eq!(page["bus_summary"], summary["bus_summary"]);
        assert_eq!(page["page_limited"]["reason"], "clock_trace_size");
        let next = page["page_limited"]["next_offset"].as_u64().unwrap() as usize;
        assert_eq!(next, page["frames"].as_array().unwrap().len());
        args["offset"] = json!(next);
        let rest = call_tool(&mut engine, "run_decoder", args).await;
        assert_eq!(rest["frames"][0]["start_sample"], summary["frames"][next]["start_sample"]);
    }

    #[tokio::test]
    async fn clocked_summary_survives_filtering_and_trace_bits_are_not_search_hits() {
        let mut engine = SessionEngine::with_defaults();
        call_tool(&mut engine, "capture",
            json!({"device":"demo","sample_rate":4_000_000,"sample_count":200_000})).await;
        for format in ["full","compact","summary"] {
            let res=call_tool(&mut engine,"run_decoder",json!({
                "decoder":"i2c","channels":{"scl":5,"sda":6},"format":format,
                "options":{"detail":"bits","min_setup_ns":10000},"query":"R/W"
            })).await;
            assert_eq!(res["total_frames"],0);
            assert_eq!(res["bus_summary"]["addresses"]["0x48"]["read"],1);
            assert_eq!(res["bus_summary"]["addresses"]["0x48"]["write"],1);
            assert_eq!(res["bus_summary"]["addresses"]["0x48"]["nack"],0);
            assert!(res["bus_summary"]["issues"]["setup_short"].as_u64().unwrap()>0);
        }
    }

    #[tokio::test]
    async fn full_llm_workflow_capture_decode_and_hot_reload_hla() {
        let mut engine = SessionEngine::with_defaults();

        // 1. Capture synthetic mixed-protocol waveform
        let cap = call_tool(
            &mut engine,
            "capture",
            json!({ "device": "demo", "sample_rate": 1_000_000, "sample_count": 200_000 }),
        )
        .await;
        assert_eq!(cap["num_channels"], json!(8));

        // 2. Decode UART natively in Rust -> "Hello Bus Badger!\r\n"
        let uart = call_tool(
            &mut engine,
            "run_decoder",
            json!({
                "decoder": "uart",
                "channels": { "rx": 0 },
                "options": { "baud": 115200 }
            }),
        )
        .await;
        let text: String = uart["frames"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f["fields"]["value"].as_u64().unwrap() as u8 as char)
            .collect();
        assert_eq!(text, "Hello Bus Badger!\r\n");

        // 3. Decode SPI natively in Rust -> JEDEC ID [0xEF, 0x40, 0x18]
        let spi = call_tool(
            &mut engine,
            "run_decoder",
            json!({
                "decoder": "spi",
                "channels": { "clk": 1, "mosi": 2, "miso": 3, "cs": 4 },
                "frame_type": "transaction"
            }),
        )
        .await;
        assert_eq!(spi["frames"][0]["fields"]["miso_words"], json!([0xFF, 0xEF, 0x40, 0x18]));

        // 4. LLM writes & hot-loads a TMP102 I2C High-Level Analyzer in JS and runs it immediately!
        let hla_res = call_tool(
            &mut engine,
            "load_script_decoder",
            json!({
                "source": r#"
                    const meta = {
                        id: "tmp102-temp",
                        name: "TMP102 Temperature Sensor",
                        kind: "hla",
                        input_decoder: "i2c"
                    };
                    function decode(ctx) {
                        let reading = false;
                        const bytes = [];
                        for (const f of ctx.frames) {
                            if (f.frame_type === "address") {
                                reading = (f.fields.address === 0x48 && f.fields.rw === "read");
                            } else if (f.frame_type === "data" && reading) {
                                bytes.push(f);
                            }
                        }
                        if (bytes.length >= 2) {
                            const raw = ((bytes[0].fields.value << 8) | bytes[1].fields.value) >> 4;
                            const celsius = raw * 0.0625;
                            ctx.emit({
                                start: bytes[0].start_sample,
                                end: bytes[1].end_sample,
                                type: "temperature",
                                label: `${celsius.toFixed(1)} C`,
                                fields: { celsius }
                            });
                        }
                    }
                "#,
                "run_immediately": true,
                "input_channels": { "scl": 5, "sda": 6 }
            }),
        )
        .await;
        assert_eq!(hla_res["result"]["frames"][0]["label"], json!("25.5 C"));
        assert_eq!(hla_res["result"]["frames"][0]["fields"]["celsius"], json!(25.5));
    }

    #[tokio::test]
    async fn mcp_protocol_lifecycle_and_jsonrpc_error_handling() {
        let mut engine = SessionEngine::with_defaults();

        // initialize
        let init = handle_raw_line(
            &mut engine,
            &json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}).to_string(),
        )
        .await
        .unwrap();
        assert_eq!(init["result"]["serverInfo"]["name"], json!("bus-badger-mcp"));

        // ping
        let ping = handle_raw_line(
            &mut engine,
            &json!({"jsonrpc": "2.0", "id": 2, "method": "ping"}).to_string(),
        )
        .await
        .unwrap();
        assert_eq!(ping["result"], json!({}));

        // notification (no `id`) returns None
        let notif = handle_raw_line(
            &mut engine,
            &json!({"jsonrpc": "2.0", "method": "notifications/initialized"}).to_string(),
        )
        .await;
        assert!(notif.is_none());

        // tools/list advertises all 17 tools including capture, doctor, inspect_bus, measure_timing, manage_session
        let tools = handle_raw_line(
            &mut engine,
            &json!({"jsonrpc": "2.0", "id": 3, "method": "tools/list"}).to_string(),
        )
        .await
        .unwrap();
        let list = tools["result"]["tools"].as_array().unwrap();
        assert_eq!(list.len(), 17);
        assert!(list.iter().any(|t| t["name"] == "find_glitches"));
        assert!(list.iter().any(|t| t["name"] == "doctor"));
        assert!(list.iter().any(|t| t["name"] == "inspect_bus"));
        assert!(list.iter().any(|t| t["name"] == "measure_timing"));
        assert!(list.iter().any(|t| t["name"] == "manage_session"));
        assert!(list.iter().any(|t| t["name"] == "export_decoded"));

        // Parse error -> -32700
        let parse_err = handle_raw_line(&mut engine, "{not valid json")
            .await
            .unwrap();
        assert_eq!(parse_err["error"]["code"], json!(-32700));

        // Unknown method -> -32601
        let unknown_method = handle_raw_line(
            &mut engine,
            &json!({"jsonrpc": "2.0", "id": 4, "method": "no/such/method"}).to_string(),
        )
        .await
        .unwrap();
        assert_eq!(unknown_method["error"]["code"], json!(-32601));

        // Unknown tool -> JSON-RPC protocol error -32602 (not a tool result with `isError`),
        // as the MCP tools specification requires.
        let unknown_tool = handle_raw_line(
            &mut engine,
            &json!({
                "jsonrpc": "2.0",
                "id": 5,
                "method": "tools/call",
                "params": { "name": "does_not_exist", "arguments": {} }
            })
            .to_string(),
        )
        .await
        .unwrap();
        assert_eq!(unknown_tool["error"]["code"], json!(-32602));
        assert_eq!(
            unknown_tool["error"]["message"],
            json!("Unknown tool: does_not_exist")
        );
        assert!(unknown_tool.get("result").is_none());
    }

    #[tokio::test]
    async fn mcp_waveform_inspection_persistence_and_script_lifecycle() {
        let mut engine = SessionEngine::with_defaults();

        // Capture with Phase 2 trigger & enabled_channels schema accepted cleanly
        let cap = call_tool(
            &mut engine,
            "capture",
            json!({
                "device": "demo",
                "sample_rate": 1_000_000,
                "sample_count": 50_000,
                "enabled_channels": [0, 1, 2, 3],
                "rle_compression": false,
                "trigger": {
                    "stages": [{ "conditions": { "0": "falling" }, "repeat_count": 1 }],
                    "pre_trigger_ratio": 0.1
                }
            }),
        )
        .await;
        assert_eq!(cap["sample_count"], json!(50_000));

        // get_capture_info
        let info = call_tool(&mut engine, "get_capture_info", json!({})).await;
        assert_eq!(info["sample_rate"], json!(1_000_000));

        // query_waveform_bins
        let bins = call_tool(
            &mut engine,
            "query_waveform_bins",
            json!({ "channel": 0, "start_sample": 0, "end_sample": 50_000, "num_bins": 64 }),
        )
        .await;
        assert_eq!(bins["bins"].as_array().unwrap().len(), 64);

        // inspect_edges
        let edges = call_tool(
            &mut engine,
            "inspect_edges",
            json!({ "channel": 0, "start_sample": 0, "end_sample": 50_000, "limit": 10 }),
        )
        .await;
        assert!(!edges["edges"].as_array().unwrap().is_empty());
        assert!(edges["edges"].as_array().unwrap().len() <= 10);

        // save_capture (.sr) and load_capture roundtrip
        let tmp_sr = std::env::temp_dir().join("bus_badger_mcp_roundtrip.sr");
        // `save_capture` refuses to replace an existing file; clear leftovers of an aborted run.
        let _ = std::fs::remove_file(&tmp_sr);
        let saved = call_tool(
            &mut engine,
            "save_capture",
            json!({ "path": tmp_sr.to_string_lossy(), "format": "sr" }),
        )
        .await;
        assert_eq!(saved["saved"], json!(tmp_sr.to_string_lossy()));
        assert_eq!(saved["format"], json!("sr"));

        let loaded = call_tool(
            &mut engine,
            "load_capture",
            json!({ "path": tmp_sr.to_string_lossy() }),
        )
        .await;
        let _ = std::fs::remove_file(&tmp_sr);
        assert_eq!(loaded["sample_count"], json!(50_000));

        // Load and delete a script decoder
        let _ = call_tool(
            &mut engine,
            "load_script_decoder",
            json!({
                "source": r#"
                    const meta = { id: "ephemeral-dec", name: "Ephemeral", kind: "protocol", channels: [{ id: "d", name: "D", required: true }] };
                    function decode(ctx) {}
                "#
            }),
        )
        .await;
        let list_before = call_tool(&mut engine, "list_decoders", json!({})).await;
        assert!(list_before["script_js"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["id"] == json!("ephemeral-dec")));

        let del = call_tool(
            &mut engine,
            "delete_script_decoder",
            json!({ "id": "ephemeral-dec" }),
        )
        .await;
        assert_eq!(del["removed"], json!(true));

        let list_after = call_tool(&mut engine, "list_decoders", json!({})).await;
        assert!(!list_after["script_js"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["id"] == json!("ephemeral-dec")));
    }

    #[test]
    fn mcp_activity_log_append_tail_partial_and_truncation() {
        let path = std::env::temp_dir().join(format!(
            "bus_badger_mcp_activity_test_{}.ndjson",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);

        // Missing file returns empty + offset 0
        let (empty, off0) = activity::read_activity_since(&path, 0);
        assert!(empty.is_empty());
        assert_eq!(off0, 0);

        // Append two events
        let ev1 = activity::build_activity_event(
            "capture",
            &json!({ "device": "demo" }),
            &Ok(json!({ "sample_count": 10000, "sample_rate": 1_000_000 })),
            1.25,
        );
        let ev2 = activity::build_activity_event(
            "run_decoder",
            &json!({ "decoder": "can" }),
            &Ok(json!({ "frames": [{ "start_sample": 420 }] })),
            0.55,
        );
        activity::append_activity_event(&path, &ev1).unwrap();
        let (batch1, off1) = activity::read_activity_since(&path, off0);
        assert_eq!(batch1.len(), 1);
        assert_eq!(batch1[0].tool, "capture");
        assert!(off1 > 0);

        // Append partial line without newline -> must not advance past partial line
        {
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
            f.write_all(b"{\"id\":\"partial\"").unwrap();
        }
        let (batch_partial, off_partial) = activity::read_activity_since(&path, off1);
        assert!(batch_partial.is_empty());
        assert_eq!(off_partial, off1);

        // Append a newline and another event so offset grows well beyond a single event
        {
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
            f.write_all(b"\n").unwrap();
        }
        activity::append_activity_event(&path, &ev1).unwrap();
        let (batch_after_nl, off_large) = activity::read_activity_since(&path, off_partial);
        assert_eq!(batch_after_nl.len(), 1);
        assert!(off_large > off1);

        // Truncate/reset file and append ev2 (file len < off_large) -> tailer recovers from offset 0
        std::fs::write(&path, "").unwrap();
        activity::append_activity_event(&path, &ev2).unwrap();
        let (batch2, _off2) = activity::read_activity_since(&path, off_large);
        assert_eq!(batch2.len(), 1);
        assert_eq!(batch2[0].tool, "run_decoder");
        assert_eq!(batch2[0].jump_sample, Some(420));

        // read_recent_activity returns most recent first
        activity::append_activity_event(&path, &ev1).unwrap();
        let (recent, _) = activity::read_recent_activity(&path, 1);
        assert_eq!(recent.len(), 1);
        assert_eq!(recent[0].tool, "capture");

        let _ = std::fs::remove_file(&path);
    }
}

