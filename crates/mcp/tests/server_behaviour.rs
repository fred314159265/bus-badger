//! MCP server behaviour that needs more than one request line or a scripted device:
//! protocol negotiation and batching per revision, cancellation of a running capture or
//! decode, the decode frame cap, session limits, the decode cache, capture warnings, and
//! the no-overwrite rule.
//!
//! No hardware is involved: captures come from the synthetic `demo` driver or from the
//! scripted driver below.

use async_trait::async_trait;
use bus_badger_core::{CaptureStore, TriggerSpec};
use bus_badger_driver_api::{
    CaptureConfig, CaptureMode, CaptureProgressCallback, DeviceCapabilities, DeviceInfo,
    DriverError, DriverRegistry, LogicDevice, LogicDriver, Result, TriggerCapabilities,
};
use bus_badger_core::DecodedFrame;
use bus_badger_decoders::{
    DecodeControl, DecodeProgress, DecodeRequest, DecodeSummary, DecoderMeta, FrameSink,
    ProtocolDecoder,
};
use bus_badger_mcp::{
    handle_raw_line, run_server, DecodeQuery, DecodeRunControl, McpConnection, SessionEngine,
    TRUNCATION_CANCELLED, TRUNCATION_FRAME_LIMIT,
};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, Lines, ReadHalf, WriteHalf};

// ---------------------------------------------------------------------------------------
// Scripted capture driver
// ---------------------------------------------------------------------------------------

#[derive(Clone, Default)]
struct Script {
    hardware_triggers: bool,
    software_triggers: bool,
    /// Warnings the device reports after each capture.
    warnings: Vec<String>,
    /// Stop reason stamped on every returned capture.
    stop_reason: Option<&'static str>,
    /// `capture_streaming` only returns once its cancel flag is set.
    block_until_cancelled: bool,
    /// Set as soon as a blocking capture is running.
    started: Arc<AtomicBool>,
    /// How many captures ran to the point of returning samples.
    finished: Arc<AtomicUsize>,
}

struct ScriptedDriver {
    id: &'static str,
    script: Script,
}

impl ScriptedDriver {
    fn info(&self) -> DeviceInfo {
        DeviceInfo {
            id: format!("{}:scripted", self.id),
            driver_id: self.id.into(),
            vendor: "Test".into(),
            model: "scripted analyzer".into(),
            serial: None,
            usb_vid_pid: None,
            capabilities: DeviceCapabilities {
                max_channels: 2,
                presets: vec![],
                voltage_threshold: None,
                supports_rle: false,
                supports_external_clock: false,
                supports_glitch_filter: false,
                triggers: TriggerCapabilities {
                    hardware_triggers: self.script.hardware_triggers,
                    max_stages: 1,
                    supports_pre_trigger_ratio: false,
                    software_triggers: self.script.software_triggers,
                },
            },
        }
    }
}

#[async_trait]
impl LogicDriver for ScriptedDriver {
    fn id(&self) -> &'static str {
        self.id
    }
    fn name(&self) -> &'static str {
        self.id
    }
    fn description(&self) -> &'static str {
        "scripted capture driver"
    }
    async fn scan(&self) -> Result<Vec<DeviceInfo>> {
        Ok(vec![self.info()])
    }
    async fn open(&self, device_id: &str) -> Result<Box<dyn LogicDevice>> {
        if device_id != self.info().id {
            return Err(DriverError::DeviceNotFound(device_id.to_string()));
        }
        Ok(Box::new(ScriptedDevice {
            info: self.info(),
            script: self.script.clone(),
            pending_warnings: Vec::new(),
        }))
    }
}

struct ScriptedDevice {
    info: DeviceInfo,
    script: Script,
    pending_warnings: Vec<String>,
}

impl ScriptedDevice {
    fn samples(&mut self, config: &CaptureConfig, count: u64) -> Result<CaptureStore> {
        let mut store = CaptureStore::with_default_channels(config.sample_rate, 2)?;
        store.fill_range(0, 0, count, true)?;
        store.set_stop_reason(self.script.stop_reason);
        self.pending_warnings = self.script.warnings.clone();
        self.script.finished.fetch_add(1, Ordering::SeqCst);
        Ok(store)
    }
}

#[async_trait]
impl LogicDevice for ScriptedDevice {
    fn info(&self) -> &DeviceInfo {
        &self.info
    }

    async fn capture(&mut self, config: &CaptureConfig) -> Result<CaptureStore> {
        self.samples(config, config.sample_count)
    }

    async fn capture_streaming(
        &mut self,
        config: &CaptureConfig,
        _live_store: Option<Arc<RwLock<CaptureStore>>>,
        cancel: Arc<AtomicBool>,
        _on_progress: Option<CaptureProgressCallback>,
    ) -> Result<CaptureStore> {
        if !self.script.block_until_cancelled {
            return self.samples(config, config.sample_count);
        }
        self.script.started.store(true, Ordering::SeqCst);
        // Like the real drivers: poll the flag between transfers, then hand back the
        // samples acquired so far.
        while !cancel.load(Ordering::Relaxed) {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        self.samples(config, config.sample_count / 2)
    }

    fn take_capture_warnings(&mut self) -> Vec<String> {
        std::mem::take(&mut self.pending_warnings)
    }
}

fn engine_with(id: &'static str, script: Script) -> SessionEngine {
    let mut registry = DriverRegistry::new();
    registry.register(ScriptedDriver { id, script });
    SessionEngine::new(registry, bus_badger_decoders::default_registry())
}

fn config(sample_count: u64, trigger: bool) -> CaptureConfig {
    let trigger = trigger.then(|| {
        serde_json::from_value::<TriggerSpec>(json!({
            "stages": [{ "conditions": { "0": "rising" }, "repeat_count": 1 }],
            "pre_trigger_ratio": 0.1
        }))
        .expect("trigger spec")
    });
    CaptureConfig {
        sample_rate: 1_000_000,
        sample_count,
        mode: CaptureMode::Stream,
        continuous: false,
        memory_limit_bytes: None,
        compress_stream: true,
        allow_disk_spool: false,
        disk_spool_limit_bytes: None,
        enabled_channels: vec![],
        voltage_threshold: None,
        rle_compression: false,
        trigger,
        options: BTreeMap::new(),
    }
}

// ---------------------------------------------------------------------------------------
// JSON-RPC helpers
// ---------------------------------------------------------------------------------------

fn tool_call(id: u64, name: &str, arguments: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "tools/call",
        "params": { "name": name, "arguments": arguments }
    })
}

/// Call a tool and return `(is_error, text)`.
async fn call(engine: &mut SessionEngine, name: &str, arguments: Value) -> (bool, String) {
    let resp = handle_raw_line(engine, &tool_call(1, name, arguments).to_string())
        .await
        .expect("response");
    let result = &resp["result"];
    assert!(result.is_object(), "expected a tool result, got {resp}");
    (
        result["isError"].as_bool().expect("isError"),
        result["content"][0]["text"].as_str().expect("text").to_string(),
    )
}

async fn call_ok(engine: &mut SessionEngine, name: &str, arguments: Value) -> Value {
    let (is_error, text) = call(engine, name, arguments).await;
    assert!(!is_error, "tool {name} failed: {text}");
    serde_json::from_str(&text).expect("tool JSON payload")
}

async fn call_err(engine: &mut SessionEngine, name: &str, arguments: Value) -> String {
    let (is_error, text) = call(engine, name, arguments).await;
    assert!(is_error, "tool {name} unexpectedly succeeded: {text}");
    text
}

fn scratch_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "bus_badger_mcp_behaviour_{tag}_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

// ---------------------------------------------------------------------------------------
// Capture warnings
// ---------------------------------------------------------------------------------------

#[tokio::test]
async fn software_triggered_devices_do_not_get_a_trigger_ignored_warning() {
    // fx2lafw-style device: no hardware trigger, but the driver triggers in software.
    let mut soft = engine_with(
        "softtrig",
        Script {
            software_triggers: true,
            ..Script::default()
        },
    );
    let summary = soft
        .capture_into_slot("default", "softtrig", &config(1000, true))
        .await
        .unwrap();
    assert!(
        summary.warnings.is_empty(),
        "a honoured software trigger must not be reported as ignored: {:?}",
        summary.warnings
    );

    let mut hard = engine_with(
        "hardtrig",
        Script {
            hardware_triggers: true,
            ..Script::default()
        },
    );
    let summary = hard
        .capture_into_slot("default", "hardtrig", &config(1000, true))
        .await
        .unwrap();
    assert!(summary.warnings.is_empty(), "{:?}", summary.warnings);

    // A device with no trigger support of either kind still gets the warning.
    let mut none = engine_with("notrig", Script::default());
    let summary = none
        .capture_into_slot("default", "notrig", &config(1000, true))
        .await
        .unwrap();
    assert_eq!(summary.warnings.len(), 1, "{:?}", summary.warnings);
    assert!(summary.warnings[0].contains("trigger specification was ignored"));

    // ...and so does the real `demo` driver through the MCP tool.
    let mut demo = SessionEngine::with_defaults();
    let payload = call_ok(
        &mut demo,
        "capture",
        json!({
            "device": "demo",
            "sample_count": 1000,
            "trigger": { "stages": [{ "conditions": { "0": "rising" }, "repeat_count": 1 }] }
        }),
    )
    .await;
    let warnings = payload["warnings"].as_array().expect("warnings");
    assert!(warnings
        .iter()
        .any(|w| w.as_str().unwrap().contains("trigger specification was ignored")));
}

#[tokio::test]
async fn driver_capture_warnings_reach_every_capture_summary() {
    let script = Script {
        software_triggers: true,
        warnings: vec!["Pre-trigger history was capped at 8000000 samples.".into()],
        ..Script::default()
    };

    let mut engine = engine_with("warny", script.clone());
    let summary = engine
        .capture_into_slot("default", "warny", &config(1000, true))
        .await
        .unwrap();
    assert_eq!(
        summary.warnings,
        vec!["Pre-trigger history was capped at 8000000 samples.".to_string()]
    );

    // The cancellable path (CLI Ctrl+C, MCP) reports them too; it used to return none.
    let mut engine = engine_with("warny", script);
    let summary = engine
        .capture_cancellable(
            "warny",
            &config(1000, true),
            Arc::new(AtomicBool::new(false)),
        )
        .await
        .unwrap();
    assert_eq!(summary.warnings.len(), 1, "{:?}", summary.warnings);
}

#[tokio::test]
async fn a_capture_that_ended_on_a_fault_always_carries_a_warning() {
    // The driver stamps a fault stop reason but has nothing to say about it.
    let mut engine = engine_with(
        "faulty",
        Script {
            stop_reason: Some("usb_error"),
            ..Script::default()
        },
    );
    let summary = engine
        .capture_into_slot("default", "faulty", &config(1000, false))
        .await
        .unwrap();
    assert_eq!(summary.stop_reason.as_deref(), Some("usb_error"));
    assert_eq!(summary.warnings.len(), 1, "{:?}", summary.warnings);
    assert!(summary.warnings[0].contains("usb_error"), "{:?}", summary.warnings);

    // The driver explains the fault itself: its wording comes first.
    let mut engine = engine_with(
        "faulty",
        Script {
            stop_reason: Some("usb_error"),
            warnings: vec!["Capture ended early with 500 of 1000 samples: bulk IN failed.".into()],
            ..Script::default()
        },
    );
    let summary = engine
        .capture_into_slot("default", "faulty", &config(1000, false))
        .await
        .unwrap();
    assert_eq!(summary.warnings.len(), 2, "{:?}", summary.warnings);
    assert!(summary.warnings[0].starts_with("Capture ended early"));
    // The driver's notes may be about something else, so the fault is always named.
    assert!(summary.warnings[1].contains("usb_error"), "{:?}", summary.warnings);
    assert!(summary.warnings[1].contains("of the requested 1000"), "{:?}", summary.warnings);

    // An open-ended capture has no requested length to compare with.
    let open_ended = CaptureConfig {
        continuous: true,
        ..config(1000, false)
    };
    let summary = engine
        .capture_into_slot("default", "faulty", &open_ended)
        .await
        .unwrap();
    assert!(summary.warnings[1].contains("usb_error"), "{:?}", summary.warnings);
    assert!(!summary.warnings[1].contains("requested"), "{:?}", summary.warnings);
}

// ---------------------------------------------------------------------------------------
// Protocol: version negotiation, unknown tools, batches
// ---------------------------------------------------------------------------------------

async fn initialize(conn: &mut McpConnection, engine: &mut SessionEngine, version: &str) -> Value {
    conn.handle_line(
        engine,
        &json!({
            "jsonrpc": "2.0", "id": 0, "method": "initialize",
            "params": { "protocolVersion": version }
        })
        .to_string(),
    )
    .await
    .expect("initialize response")
}

#[tokio::test]
async fn an_unsupported_protocol_version_is_answered_with_the_latest_supported_one() {
    let mut engine = SessionEngine::with_defaults();

    for unsupported in ["1999-01-01", "2099-12-31", "not-a-version"] {
        let mut conn = McpConnection::new();
        let init = initialize(&mut conn, &mut engine, unsupported).await;
        assert_eq!(
            init["result"]["protocolVersion"], "2025-06-18",
            "requested {unsupported}"
        );
        assert_eq!(conn.protocol_version(), Some("2025-06-18"));
    }

    // A supported version is echoed back unchanged.
    for supported in ["2024-11-05", "2025-03-26", "2025-06-18"] {
        let mut conn = McpConnection::new();
        let init = initialize(&mut conn, &mut engine, supported).await;
        assert_eq!(init["result"]["protocolVersion"], supported);
        assert_eq!(conn.protocol_version(), Some(supported));
    }
}

#[tokio::test]
async fn every_advertised_tool_has_a_handler_and_unknown_names_are_protocol_errors() {
    let mut engine = SessionEngine::with_defaults();
    let tools = handle_raw_line(
        &mut engine,
        &json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}).to_string(),
    )
    .await
    .unwrap();
    let names: Vec<String> = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_string())
        .collect();
    assert!(names.len() >= 17);

    for name in &names {
        // Empty arguments make most tools fail validation, which is fine: the point is
        // that the call reaches the tool instead of being rejected as unknown.
        let resp = handle_raw_line(&mut engine, &tool_call(2, name, json!({})).to_string())
            .await
            .unwrap();
        assert!(resp.get("error").is_none(), "{name}: {resp}");
        let text = resp["result"]["content"][0]["text"].as_str().unwrap();
        assert!(!text.contains("has no handler"), "{name}: {text}");
    }

    for bad in [json!("no_such_tool"), json!(""), json!(42), Value::Null] {
        let resp = handle_raw_line(
            &mut engine,
            &json!({
                "jsonrpc": "2.0", "id": 3, "method": "tools/call",
                "params": { "name": bad, "arguments": {} }
            })
            .to_string(),
        )
        .await
        .unwrap();
        assert_eq!(resp["error"]["code"], -32602, "{resp}");
        assert!(resp.get("result").is_none(), "{resp}");
    }
}

#[tokio::test]
async fn batches_are_accepted_only_under_the_revision_that_defines_them() {
    let mut engine = SessionEngine::with_defaults();
    let batch = json!([
        { "jsonrpc": "2.0", "id": 1, "method": "ping" },
        { "jsonrpc": "2.0", "method": "notifications/initialized" },
        { "jsonrpc": "2.0", "id": "two", "method": "tools/list" }
    ])
    .to_string();

    // Before `initialize`, and under the revisions without batching, a batch is one
    // Invalid Request error.
    let mut conn = McpConnection::new();
    let resp = conn.handle_line(&mut engine, &batch).await.unwrap();
    assert_eq!(resp["error"]["code"], -32600, "{resp}");
    for version in ["2024-11-05", "2025-06-18"] {
        let mut conn = McpConnection::new();
        initialize(&mut conn, &mut engine, version).await;
        let resp = conn.handle_line(&mut engine, &batch).await.unwrap();
        assert!(resp.is_object(), "{version}: {resp}");
        assert_eq!(resp["error"]["code"], -32600, "{version}: {resp}");
        assert!(
            resp["error"]["message"].as_str().unwrap().contains(version),
            "{resp}"
        );
    }

    // 2025-03-26 requires servers to accept batches.
    let mut conn = McpConnection::new();
    initialize(&mut conn, &mut engine, "2025-03-26").await;
    let resp = conn.handle_line(&mut engine, &batch).await.unwrap();
    let responses = resp.as_array().expect("array of responses");
    assert_eq!(responses.len(), 2, "one response per request, none for the notification");
    assert_eq!(responses[0]["id"], 1);
    assert_eq!(responses[0]["result"], json!({}));
    assert_eq!(responses[1]["id"], "two");
    assert!(responses[1]["result"]["tools"].is_array());

    // Notifications only: nothing to send back.
    let only_notifications = json!([
        { "jsonrpc": "2.0", "method": "notifications/initialized" },
        { "jsonrpc": "2.0", "method": "notifications/cancelled", "params": { "requestId": 99 } }
    ])
    .to_string();
    assert!(conn.handle_line(&mut engine, &only_notifications).await.is_none());

    // Empty batch: a single Invalid Request, as JSON-RPC 2.0 specifies.
    let resp = conn.handle_line(&mut engine, "[]").await.unwrap();
    assert!(resp.is_object());
    assert_eq!(resp["error"]["code"], -32600);

    // Invalid members are answered individually; `initialize` may not be batched.
    let mixed = json!([
        7,
        { "jsonrpc": "2.0", "id": 5, "method": "initialize", "params": { "protocolVersion": "2025-06-18" } },
        { "jsonrpc": "2.0", "id": 6, "method": "ping" }
    ])
    .to_string();
    let resp = conn.handle_line(&mut engine, &mixed).await.unwrap();
    let responses = resp.as_array().unwrap();
    assert_eq!(responses.len(), 3);
    assert_eq!(responses[0]["error"]["code"], -32600);
    assert_eq!(responses[1]["id"], 5);
    assert_eq!(responses[1]["error"]["code"], -32600);
    assert_eq!(responses[2]["result"], json!({}));
    assert_eq!(
        conn.protocol_version(),
        Some("2025-03-26"),
        "a batched initialize must not renegotiate"
    );
}

// ---------------------------------------------------------------------------------------
// The server loop: cancellation and responsiveness
// ---------------------------------------------------------------------------------------

struct Client {
    to_server: WriteHalf<DuplexStream>,
    from_server: Lines<BufReader<ReadHalf<DuplexStream>>>,
    server: tokio::task::JoinHandle<std::io::Result<()>>,
}

impl Client {
    fn start(engine: SessionEngine) -> Self {
        let (client_side, server_side) = tokio::io::duplex(1 << 20);
        let (server_read, server_write) = tokio::io::split(server_side);
        let (client_read, client_write) = tokio::io::split(client_side);
        // A LocalSet is not needed: the engine and its devices are `Send`.
        let server = tokio::spawn(run_server(engine, server_read, server_write));
        Self {
            to_server: client_write,
            from_server: BufReader::new(client_read).lines(),
            server,
        }
    }

    async fn send(&mut self, message: Value) {
        let mut line = message.to_string();
        line.push('\n');
        self.to_server.write_all(line.as_bytes()).await.unwrap();
        self.to_server.flush().await.unwrap();
    }

    async fn recv(&mut self) -> Value {
        let line = tokio::time::timeout(Duration::from_secs(20), self.from_server.next_line())
            .await
            .expect("timed out waiting for a server message")
            .unwrap()
            .expect("server closed its output");
        serde_json::from_str(&line).unwrap()
    }

    /// Close the input and return every remaining message once the server has exited.
    async fn finish(mut self) -> Vec<Value> {
        self.to_server.shutdown().await.unwrap();
        drop(self.to_server);
        let mut rest = Vec::new();
        while let Some(line) =
            tokio::time::timeout(Duration::from_secs(20), self.from_server.next_line())
                .await
                .expect("timed out draining server output")
                .unwrap()
        {
            rest.push(serde_json::from_str(&line).unwrap());
        }
        tokio::time::timeout(Duration::from_secs(20), self.server)
            .await
            .expect("server did not exit")
            .unwrap()
            .unwrap();
        rest
    }
}

async fn wait_for(flag: &AtomicBool) {
    tokio::time::timeout(Duration::from_secs(20), async {
        while !flag.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("the capture never started");
}

/// A blocking capture device registered under the `demo` driver id, so the live-hardware
/// policy (which reads the developer's real environment and policy file) does not apply.
fn blocking_engine() -> (SessionEngine, Script) {
    let script = Script {
        block_until_cancelled: true,
        ..Script::default()
    };
    (engine_with("demo", script.clone()), script)
}

#[tokio::test]
async fn a_running_capture_is_cancelled_by_notifications_cancelled_and_gets_no_response() {
    let (engine, script) = blocking_engine();
    let mut client = Client::start(engine);

    client
        .send(json!({
            "jsonrpc": "2.0", "id": 0, "method": "initialize",
            "params": { "protocolVersion": "2025-06-18" }
        }))
        .await;
    assert_eq!(client.recv().await["id"], 0);

    client
        .send(tool_call(7, "capture", json!({ "device": "demo", "sample_count": 4000 })))
        .await;
    wait_for(&script.started).await;

    // The server still answers pings while the capture is running...
    client
        .send(json!({ "jsonrpc": "2.0", "id": 8, "method": "ping" }))
        .await;
    let pong = client.recv().await;
    assert_eq!(pong["id"], 8, "{pong}");
    assert_eq!(pong["result"], json!({}));
    assert_eq!(script.finished.load(Ordering::SeqCst), 0, "capture must still be running");

    // ...queues other requests behind it, ignores cancellations of unknown requests...
    client
        .send(tool_call(9, "get_capture_info", json!({})))
        .await;
    client
        .send(json!({
            "jsonrpc": "2.0", "method": "notifications/cancelled",
            "params": { "requestId": 12345 }
        }))
        .await;
    client
        .send(json!({ "jsonrpc": "2.0", "id": 10, "method": "ping" }))
        .await;
    assert_eq!(client.recv().await["id"], 10);
    assert_eq!(script.finished.load(Ordering::SeqCst), 0, "capture must still be running");

    // ...and stops the capture when its own id is cancelled.
    client
        .send(json!({
            "jsonrpc": "2.0", "method": "notifications/cancelled",
            "params": { "requestId": 7, "reason": "user pressed stop" }
        }))
        .await;

    // The next message is the queued request's response: the cancelled capture produced
    // no response and stored nothing.
    let info = client.recv().await;
    assert_eq!(info["id"], 9, "{info}");
    assert_eq!(info["result"]["isError"], true, "{info}");
    assert!(
        info["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("no active capture"),
        "{info}"
    );
    assert_eq!(script.finished.load(Ordering::SeqCst), 1, "the device was stopped");

    let rest = client.finish().await;
    assert!(rest.is_empty(), "unexpected extra messages: {rest:?}");
}

#[tokio::test]
async fn cancelling_a_queued_request_drops_it_before_it_runs() {
    let (engine, script) = blocking_engine();
    let mut client = Client::start(engine);

    client
        .send(tool_call(1, "capture", json!({ "device": "demo", "sample_count": 4000 })))
        .await;
    wait_for(&script.started).await;

    client
        .send(json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }))
        .await;
    client
        .send(tool_call(3, "list_decoders", json!({})))
        .await;
    client
        .send(json!({
            "jsonrpc": "2.0", "method": "notifications/cancelled", "params": { "requestId": 2 }
        }))
        .await;
    // A ping round-trip proves the server has read everything sent so far.
    client
        .send(json!({ "jsonrpc": "2.0", "id": 4, "method": "ping" }))
        .await;
    assert_eq!(client.recv().await["id"], 4);

    client
        .send(json!({
            "jsonrpc": "2.0", "method": "notifications/cancelled", "params": { "requestId": 1 }
        }))
        .await;

    let next = client.recv().await;
    assert_eq!(next["id"], 3, "request 2 was cancelled while queued: {next}");
    assert_eq!(next["result"]["isError"], false);
    let rest = client.finish().await;
    assert!(rest.is_empty(), "unexpected extra messages: {rest:?}");
}

#[tokio::test]
async fn input_ending_does_not_cancel_requests_that_were_already_sent() {
    // `printf '...' | bus-badger-cli mcp` style use: every line gets its answer even though
    // stdin is closed long before the work is done.
    let mut client = Client::start(SessionEngine::with_defaults());
    client
        .send(json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": { "protocolVersion": "2025-06-18" }
        }))
        .await;
    client
        .send(tool_call(2, "capture", json!({ "device": "demo", "sample_count": 20000 })))
        .await;
    client
        .send(tool_call(3, "get_capture_info", json!({})))
        .await;
    client.to_server.write_all(b"{broken json\n").await.unwrap();

    let all = client.finish().await;
    let ids: Vec<&Value> = all.iter().map(|m| &m["id"]).collect();
    assert_eq!(ids, vec![&json!(1), &json!(2), &json!(3), &Value::Null], "{all:?}");
    assert_eq!(all[1]["result"]["isError"], false, "{}", all[1]);
    assert_eq!(all[2]["result"]["isError"], false, "{}", all[2]);
    assert_eq!(all[3]["error"]["code"], -32700);
}

// ---------------------------------------------------------------------------------------
// Session limits and the decode cache
// ---------------------------------------------------------------------------------------

#[tokio::test]
async fn oversized_captures_and_too_many_slots_are_refused_with_clear_errors() {
    let mut engine = SessionEngine::with_defaults();

    // Far beyond the default cap: refused before anything is allocated.
    let err = call_err(
        &mut engine,
        "capture",
        json!({ "device": "demo", "sample_count": 4_000_000_000_000u64 }),
    )
    .await;
    assert!(err.contains("sample_count"), "{err}");
    assert!(err.contains("at most 256000000"), "{err}");
    assert!(err.contains("BUS_BADGER_MCP_MAX_CAPTURE_SAMPLES"), "{err}");

    assert_eq!(engine.max_capture_slots(), bus_badger_mcp::DEFAULT_MAX_CAPTURE_SLOTS);
    engine.set_max_capture_slots(2);
    for slot in ["a", "b"] {
        call_ok(
            &mut engine,
            "capture",
            json!({ "device": "demo", "sample_count": 2000, "slot": slot }),
        )
        .await;
    }
    let err = call_err(
        &mut engine,
        "capture",
        json!({ "device": "demo", "sample_count": 2000, "slot": "c" }),
    )
    .await;
    assert!(err.contains("capture slot limit reached"), "{err}");
    assert!(err.contains("maximum 2"), "{err}");
    assert!(err.contains("delete_capture"), "{err}");

    // Loading a file into a new slot is subject to the same cap.
    let dir = scratch_dir("slots");
    let saved = dir.join("a.sr");
    call_ok(&mut engine, "save_capture", json!({ "path": saved.to_string_lossy() })).await;
    let err = call_err(
        &mut engine,
        "load_capture",
        json!({ "path": saved.to_string_lossy(), "slot": "c" }),
    )
    .await;
    assert!(err.contains("capture slot limit reached"), "{err}");

    // Replacing an existing slot is always possible, and deleting one frees room.
    call_ok(
        &mut engine,
        "capture",
        json!({ "device": "demo", "sample_count": 2000, "slot": "a" }),
    )
    .await;
    call_ok(
        &mut engine,
        "manage_session",
        json!({ "action": "delete_capture", "slot": "b" }),
    )
    .await;
    call_ok(
        &mut engine,
        "capture",
        json!({ "device": "demo", "sample_count": 2000, "slot": "c" }),
    )
    .await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn paging_a_decode_reuses_the_cached_result_until_the_capture_changes() {
    let mut engine = SessionEngine::with_defaults();
    let capture = json!({
        "device": "demo", "sample_count": 200_000, "options": { "scenario": "uart" }
    });
    call_ok(&mut engine, "capture", capture.clone()).await;
    let decode = |offset: usize| {
        json!({
            "decoder": "uart", "channels": { "rx": 0 }, "options": { "baud": 115200 },
            "offset": offset, "limit": 3
        })
    };

    let page1 = call_ok(&mut engine, "run_decoder", decode(0)).await;
    assert!(page1["total_frames"].as_u64().unwrap() > 6, "{page1}");
    let after_first = engine.decode_cache_stats();
    assert_eq!((after_first.hits, after_first.misses), (0, 1));
    assert_eq!(after_first.entries, 1);

    // Another page and a filtered view of the same decode: no new decoder run.
    let page2 = call_ok(&mut engine, "run_decoder", decode(3)).await;
    let mut filtered = decode(0);
    filtered["frame_type"] = json!("data");
    call_ok(&mut engine, "run_decoder", filtered).await;
    let stats = engine.decode_cache_stats();
    assert_eq!((stats.hits, stats.misses), (2, 1));

    // The cached pages are exactly what a fresh decode of the same capture returns.
    let mut fresh = SessionEngine::with_defaults();
    call_ok(&mut fresh, "capture", capture.clone()).await;
    assert_eq!(call_ok(&mut fresh, "run_decoder", decode(3)).await, page2);
    assert_ne!(page1["frames"], page2["frames"]);

    // Different decoder options are a different decode.
    let mut other = decode(0);
    other["options"] = json!({ "baud": 9600 });
    call_ok(&mut engine, "run_decoder", other).await;
    assert_eq!(engine.decode_cache_stats().misses, 2);

    // Replacing the capture in the slot invalidates what was decoded from the old samples.
    call_ok(
        &mut engine,
        "capture",
        json!({ "device": "demo", "sample_count": 100_000, "options": { "scenario": "i2c" } }),
    )
    .await;
    assert_eq!(engine.decode_cache_stats().entries, 0);
    let replaced = call_ok(&mut engine, "run_decoder", decode(0)).await;
    assert_eq!(engine.decode_cache_stats().misses, 3);
    assert_ne!(
        replaced["total_frames"], page1["total_frames"],
        "the new capture has no UART traffic and must be decoded afresh"
    );

    // Loading or deleting a script decoder drops cached results too (a stack may use it).
    assert_eq!(engine.decode_cache_stats().entries, 1);
    call_ok(
        &mut engine,
        "load_script_decoder",
        json!({ "source": "const meta = { id: 'noop' }; function decode(ctx) {}" }),
    )
    .await;
    assert_eq!(engine.decode_cache_stats().entries, 0);
}

// ---------------------------------------------------------------------------------------
// save_capture / export_decoded never clobber a file by default
// ---------------------------------------------------------------------------------------

#[tokio::test]
async fn save_and_export_refuse_to_overwrite_unless_asked() {
    let mut engine = SessionEngine::with_defaults();
    call_ok(
        &mut engine,
        "capture",
        json!({ "device": "demo", "sample_count": 50_000, "options": { "scenario": "uart" } }),
    )
    .await;
    let dir = scratch_dir("overwrite");

    for (tool, file, extra) in [
        ("save_capture", "precious.sr", json!({ "format": "sr" })),
        ("save_capture", "precious.vcd", json!({ "format": "vcd" })),
        (
            "export_decoded",
            "precious.csv",
            json!({ "decoder": "uart", "channels": { "rx": 0 }, "format": "csv" }),
        ),
    ] {
        let path = dir.join(file);
        std::fs::write(&path, b"precious user data").unwrap();
        let mut args = extra.clone();
        args["path"] = json!(path.to_string_lossy());

        // Default: refuse, and leave the file exactly as it was.
        let err = call_err(&mut engine, tool, args.clone()).await;
        assert!(err.contains("refusing to overwrite existing file"), "{tool}: {err}");
        assert!(err.contains("overwrite: true"), "{tool}: {err}");
        assert_eq!(std::fs::read(&path).unwrap(), b"precious user data", "{tool}");

        // `overwrite: false` is the same as leaving it out.
        args["overwrite"] = json!(false);
        call_err(&mut engine, tool, args.clone()).await;
        assert_eq!(std::fs::read(&path).unwrap(), b"precious user data", "{tool}");

        // Explicit opt-in replaces it.
        args["overwrite"] = json!(true);
        call_ok(&mut engine, tool, args.clone()).await;
        assert_ne!(std::fs::read(&path).unwrap(), b"precious user data", "{tool}");

        // A new path needs no flag.
        let fresh = dir.join(format!("new-{file}"));
        let mut args = extra;
        args["path"] = json!(fresh.to_string_lossy());
        call_ok(&mut engine, tool, args).await;
        assert!(std::fs::metadata(&fresh).unwrap().len() > 0, "{tool}");
    }

    // A save that fails validation leaves no empty placeholder behind.
    let never = dir.join("never.bin");
    call_err(
        &mut engine,
        "save_capture",
        json!({ "path": never.to_string_lossy(), "format": "bin" }),
    )
    .await;
    assert!(!never.exists());
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn file_writing_tools_are_annotated_as_destructive_and_document_overwrite() {
    let mut engine = SessionEngine::with_defaults();
    let tools = handle_raw_line(
        &mut engine,
        &json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}).to_string(),
    )
    .await
    .unwrap();
    let tools = tools["result"]["tools"].as_array().unwrap().clone();
    for name in ["save_capture", "export_decoded"] {
        let tool = tools.iter().find(|t| t["name"] == name).expect(name);
        assert_eq!(tool["annotations"]["readOnlyHint"], false, "{name}");
        assert_eq!(tool["annotations"]["destructiveHint"], true, "{name}");
        assert_eq!(tool["annotations"]["idempotentHint"], false, "{name}");
        assert_eq!(
            tool["inputSchema"]["properties"]["overwrite"]["type"], "boolean",
            "{name}"
        );
    }
}

// ---------------------------------------------------------------------------------------
// Loaded-file warnings and the activity log
// ---------------------------------------------------------------------------------------

/// A sigrok `.sr` archive with one logic channel, four samples, and no `samplerate` line.
fn sr_without_sample_rate() -> Vec<u8> {
    use std::io::Write;
    let metadata = "[global]\nsigrok version=0.5.2\n\n[device 1]\ncapturefile=logic-1\n\
                    total probes=1\nprobe1=A\nunitsize=1\n";
    let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let members: [(&str, &[u8]); 3] = [
        ("version", b"2"),
        ("metadata", metadata.as_bytes()),
        ("logic-1-1", &[0, 1, 0, 1]),
    ];
    for (name, data) in members {
        zip.start_file(name, zip::write::SimpleFileOptions::default())
            .unwrap();
        zip.write_all(data).unwrap();
    }
    zip.finish().unwrap().into_inner()
}

#[tokio::test]
async fn problems_found_while_loading_a_file_are_reported_in_the_summary() {
    let dir = scratch_dir("load_warnings");
    let path = dir.join("no_rate.sr");
    std::fs::write(&path, sr_without_sample_rate()).unwrap();

    let mut engine = engine_with("scripted", Script::default());
    let loaded = call_ok(
        &mut engine,
        "load_capture",
        json!({ "path": path.to_string_lossy() }),
    )
    .await;
    let warnings: Vec<&str> = loaded["warnings"]
        .as_array()
        .expect("warnings array")
        .iter()
        .map(|w| w.as_str().unwrap())
        .collect();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains("sample rate"), "{warnings:?}");

    // Later looks at the same capture keep saying so.
    let info = call_ok(&mut engine, "get_capture_info", json!({})).await;
    assert_eq!(info["warnings"], loaded["warnings"]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn tool_activity_is_logged_only_where_the_connection_says_so() {
    let dir = scratch_dir("activity_log");
    let log = dir.join("activity.ndjson");
    let request = tool_call(1, "list_decoders", json!({})).to_string();

    // A plain connection (what `run_server` and these tests use) writes no activity file.
    let mut engine = engine_with("scripted", Script::default());
    McpConnection::new()
        .handle_line(&mut engine, &request)
        .await
        .expect("response");
    assert!(!log.exists());

    // A connection given a log path appends one event per tool call to exactly that file.
    let mut conn = McpConnection::new().with_activity_log(Some(log.clone()));
    for _ in 0..2 {
        conn.handle_line(&mut engine, &request).await.expect("response");
    }
    let events: Vec<Value> = std::fs::read_to_string(&log)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).expect("NDJSON event"))
        .collect();
    assert_eq!(events.len(), 2);
    assert!(events.iter().all(|e| e["tool"] == "list_decoders"));
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------------------
// Decoding: cancellation, the frame cap, declared frame types
// ---------------------------------------------------------------------------------------

#[derive(Clone, Default)]
struct Gate {
    /// Set as soon as a decode has reached the decoder.
    started: Arc<AtomicBool>,
    /// The decoder waits for this before it decodes anything.
    release: Arc<AtomicBool>,
    /// How many decodes reached the decoder.
    runs: Arc<AtomicUsize>,
}

impl Gate {
    fn close(&self) {
        self.started.store(false, Ordering::SeqCst);
        self.release.store(false, Ordering::SeqCst);
    }
    fn open(&self) {
        self.release.store(true, Ordering::SeqCst);
    }
    fn runs(&self) -> usize {
        self.runs.load(Ordering::SeqCst)
    }
}

/// The UART decoder under the id `gated`. A streaming decode waits at the gate and then
/// decodes like UART, under the controls it was called with: a test can hold a decode
/// "running" for as long as it likes without depending on how fast the machine is.
struct GatedDecoder {
    uart: Arc<dyn ProtocolDecoder>,
    gate: Gate,
}

impl ProtocolDecoder for GatedDecoder {
    fn meta(&self) -> DecoderMeta {
        let mut meta = self.uart.meta();
        meta.id = "gated".into();
        meta
    }

    fn decode(
        &self,
        capture: &CaptureStore,
        request: &DecodeRequest,
    ) -> bus_badger_decoders::Result<Vec<DecodedFrame>> {
        self.uart.decode(capture, request)
    }

    fn decode_stream(
        &self,
        capture: &CaptureStore,
        request: &DecodeRequest,
        sink: &mut dyn FrameSink,
        control: DecodeControl<'_>,
    ) -> bus_badger_decoders::Result<DecodeSummary> {
        self.gate.runs.fetch_add(1, Ordering::SeqCst);
        self.gate.started.store(true, Ordering::SeqCst);
        let deadline = Instant::now() + Duration::from_secs(20);
        while !self.gate.release.load(Ordering::SeqCst) {
            assert!(Instant::now() < deadline, "the gate was never opened");
            std::thread::sleep(Duration::from_millis(1));
        }
        self.uart.decode_stream(capture, request, sink, control)
    }
}

/// The real demo driver plus the gated decoder.
fn gated_engine() -> (SessionEngine, Gate) {
    let gate = Gate::default();
    let mut decoders = bus_badger_decoders::default_registry();
    let uart = decoders.get("uart").expect("uart decoder");
    decoders.register(GatedDecoder {
        uart,
        gate: gate.clone(),
    });
    let engine = SessionEngine::new(bus_badger_drivers::default_registry(), decoders);
    (engine, gate)
}

fn demo_uart_capture() -> Value {
    json!({ "device": "demo", "sample_count": 200_000, "options": { "scenario": "uart" } })
}

fn uart_decode_args(decoder: &str) -> Value {
    json!({ "decoder": decoder, "channels": { "rx": 0 }, "options": { "baud": 115200 } })
}

fn with(mut args: Value, extra: Value) -> Value {
    for (key, value) in extra.as_object().expect("object") {
        args[key.as_str()] = value.clone();
    }
    args
}

/// The JSON payload of a successful tool response.
fn payload(response: &Value) -> Value {
    assert_eq!(response["result"]["isError"], false, "{response}");
    serde_json::from_str(response["result"]["content"][0]["text"].as_str().expect("text"))
        .expect("tool JSON payload")
}

fn cancel_notification(request_id: u64) -> Value {
    json!({
        "jsonrpc": "2.0", "method": "notifications/cancelled",
        "params": { "requestId": request_id }
    })
}

impl Client {
    /// A ping round trip: proves the server is responsive and has read everything sent.
    async fn ping(&mut self, id: u64) {
        self.send(json!({ "jsonrpc": "2.0", "id": id, "method": "ping" })).await;
        let pong = self.recv().await;
        assert_eq!(pong["id"], id, "{pong}");
        assert_eq!(pong["result"], json!({}));
    }
}

#[tokio::test]
async fn a_running_decode_is_cancelled_by_notifications_cancelled_and_nothing_is_cached() {
    let (engine, gate) = gated_engine();
    let mut client = Client::start(engine);
    client.send(tool_call(1, "capture", demo_uart_capture())).await;
    payload(&client.recv().await);

    client
        .send(tool_call(7, "run_decoder", uart_decode_args("gated")))
        .await;
    wait_for(&gate.started).await;

    // The decode runs off the server's thread: pings are answered while it is busy...
    client.ping(8).await;
    // ...other requests wait their turn...
    client.send(tool_call(9, "get_capture_info", json!({}))).await;
    // ...and its cancellation is seen while it is still running.
    client.send(cancel_notification(7)).await;
    client.ping(10).await;
    assert_eq!(gate.runs(), 1);

    // Let the decoder go on: it finds the cancel flag set and stops. The cancelled request
    // gets no response, so the next message answers the queued request.
    gate.open();
    let info = client.recv().await;
    assert_eq!(info["id"], 9, "{info}");
    assert_eq!(payload(&info)["sample_count"], 200_000);

    // Nothing was cached for the cancelled run: the same request decodes again, completely.
    client
        .send(tool_call(11, "run_decoder", uart_decode_args("gated")))
        .await;
    let complete = client.recv().await;
    assert_eq!(complete["id"], 11, "{complete}");
    let complete = payload(&complete);
    assert_eq!(complete["truncated"], false, "{complete}");
    assert!(complete.get("truncation").is_none(), "{complete}");
    assert!(complete["total_frames"].as_u64().unwrap() > 6, "{complete}");
    assert_eq!(gate.runs(), 2, "the cancelled run must not answer later requests");

    // That complete result is cached as usual.
    client
        .send(tool_call(12, "run_decoder", uart_decode_args("gated")))
        .await;
    assert_eq!(payload(&client.recv().await), complete);
    assert_eq!(gate.runs(), 2);

    let rest = client.finish().await;
    assert!(rest.is_empty(), "unexpected extra messages: {rest:?}");
}

#[tokio::test]
async fn a_cancelled_export_writes_no_file_and_a_cancelled_script_test_run_registers_nothing() {
    let dir = scratch_dir("cancelled_decode");
    let csv = dir.join("frames.csv");
    let (engine, gate) = gated_engine();
    let mut client = Client::start(engine);
    client.send(tool_call(1, "capture", demo_uart_capture())).await;
    payload(&client.recv().await);

    // export_decoded
    let export = with(
        uart_decode_args("gated"),
        json!({ "path": csv.to_string_lossy(), "format": "csv" }),
    );
    client.send(tool_call(2, "export_decoded", export.clone())).await;
    wait_for(&gate.started).await;
    client.ping(3).await;
    client.send(tool_call(4, "list_decoders", json!({}))).await;
    client.send(cancel_notification(2)).await;
    client.ping(5).await;
    gate.open();
    let listed = client.recv().await;
    assert_eq!(listed["id"], 4, "the cancelled export must not be answered: {listed}");
    assert!(!csv.exists(), "a cancelled export must not leave a file behind");

    // load_script_decoder with run_immediately, stacked on the gated decoder
    let script = r#"
const meta = {
    id: "gated_hla",
    name: "Gated HLA",
    kind: "hla",
    input_decoder: "gated",
    channels: [],
    options: []
};
function decode(ctx) {
    for (const f of ctx.frames) {
        if (f.frame_type === "data") {
            ctx.emit({ start: f.start_sample, end: f.end_sample, type: "seen", label: "seen", fields: {} });
        }
    }
}
"#;
    let load = json!({
        "source": script, "run_immediately": true,
        "input_channels": { "rx": 0 }, "input_options": { "baud": 115200 }
    });
    gate.close();
    client.send(tool_call(6, "load_script_decoder", load.clone())).await;
    wait_for(&gate.started).await;
    client.send(tool_call(7, "list_decoders", json!({}))).await;
    client.send(cancel_notification(6)).await;
    client.ping(8).await;
    gate.open();
    let listed = client.recv().await;
    assert_eq!(listed["id"], 7, "the cancelled load must not be answered: {listed}");
    assert_eq!(
        payload(&listed)["script_js"],
        json!([]),
        "a script whose test run was cancelled must not be registered"
    );

    // With nothing cancelled, both do their work.
    client.send(tool_call(9, "load_script_decoder", load)).await;
    let loaded = payload(&client.recv().await);
    assert_eq!(loaded["loaded"]["id"], "gated_hla", "{loaded}");
    assert!(loaded["result"]["total_frames"].as_u64().unwrap() > 6, "{loaded}");
    assert_eq!(loaded["result"]["truncated"], false, "{loaded}");

    client.send(tool_call(10, "export_decoded", export)).await;
    let exported = payload(&client.recv().await);
    assert!(exported.get("truncated").is_none(), "{exported}");
    let rows = std::fs::read_to_string(&csv).unwrap().lines().count() as u64 - 1;
    assert_eq!(exported["exported_frames"].as_u64(), Some(rows), "{exported}");
    assert!(rows > 6);

    let rest = client.finish().await;
    assert!(rest.is_empty(), "unexpected extra messages: {rest:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_decode_cancelled_part_way_reports_how_far_it_got_and_is_not_cached() {
    let mut engine = SessionEngine::with_defaults();
    call_ok(&mut engine, "capture", demo_uart_capture()).await;
    let query = DecodeQuery {
        decoder_id: "uart".into(),
        channels: BTreeMap::from([("rx".to_string(), 0)]),
        options: BTreeMap::from([("baud".to_string(), json!(115200))]),
        limit: 10_000,
        ..DecodeQuery::default()
    };

    // Set the cancel flag from the progress callback, once a few frames are out.
    let cancel = Arc::new(AtomicBool::new(false));
    let flag = cancel.clone();
    let control = DecodeRunControl {
        cancel: Some(cancel),
        max_frames: None,
        progress: Some(Box::new(move |progress: DecodeProgress| {
            if progress.frames_emitted >= 3 {
                flag.store(true, Ordering::SeqCst);
            }
        })),
    };
    let partial = engine.prepare_decode(&query).unwrap().run(control).unwrap();
    assert!(partial.truncated);
    let truncation = partial.truncation.clone().expect("truncation details");
    assert_eq!(truncation.reason, TRUNCATION_CANCELLED);
    assert!(truncation.is_cancelled());
    assert_eq!(truncation.max_frames, None);
    assert_eq!(truncation.decoded_frames, partial.total_frames);
    assert!(truncation.decoded_frames >= 3, "{truncation:?}");
    assert!(truncation.decoded_until_sample < truncation.range_end_sample, "{truncation:?}");
    assert_eq!(truncation.range_end_sample, 200_000);
    assert!(truncation.message.contains("cancelled"), "{truncation:?}");
    assert_eq!(engine.decode_cache_stats().entries, 0, "a cancelled decode is not cached");

    // The uninterrupted decode has more frames, and starts with the same ones.
    let complete = engine.run_decoder_advanced(&query).unwrap();
    assert!(!complete.truncated);
    assert!(complete.truncation.is_none());
    assert!(complete.total_frames > partial.total_frames);
    assert_eq!(complete.frames[..partial.frames.len()], partial.frames[..]);
    assert_eq!(engine.decode_cache_stats().entries, 1);
}

#[tokio::test]
async fn the_frame_cap_truncates_a_decode_and_every_result_format_says_so() {
    let dir = scratch_dir("frame_cap");
    let mut engine = SessionEngine::with_defaults();
    call_ok(&mut engine, "capture", demo_uart_capture()).await;
    let args = uart_decode_args("uart");

    for format in ["full", "compact", "summary"] {
        let capped = call_ok(
            &mut engine,
            "run_decoder",
            with(args.clone(), json!({ "max_frames": 5, "format": format })),
        )
        .await;
        assert_eq!(capped["truncated"], true, "{format}: {capped}");
        let truncation = &capped["truncation"];
        assert_eq!(truncation["reason"], TRUNCATION_FRAME_LIMIT, "{format}: {capped}");
        assert_eq!(truncation["max_frames"], 5, "{format}: {capped}");
        assert_eq!(truncation["decoded_frames"], 5, "{format}: {capped}");
        assert_eq!(truncation["range_end_sample"], 200_000, "{format}: {capped}");
        assert!(
            truncation["decoded_until_sample"].as_u64().unwrap() < 200_000,
            "{format}: {capped}"
        );
        let message = truncation["message"].as_str().unwrap();
        assert!(message.contains("frame cap of 5 frames"), "{message}");
        assert_eq!(capped["total_frames"], 5, "{format}: {capped}");
    }
    // One decoder run served the three formats.
    let stats = engine.decode_cache_stats();
    assert_eq!((stats.misses, stats.hits), (1, 2));

    // The capped result does not answer a request without that cap...
    let complete = call_ok(&mut engine, "run_decoder", args.clone()).await;
    assert_eq!(complete["truncated"], false, "{complete}");
    assert!(complete.get("truncation").is_none(), "{complete}");
    let total = complete["total_frames"].as_u64().unwrap();
    assert!(total > 5, "{complete}");
    assert_eq!(engine.decode_cache_stats().misses, 2);

    // ...the complete result answers any cap it fits in, without another run...
    let fits = call_ok(
        &mut engine,
        "run_decoder",
        with(args.clone(), json!({ "max_frames": total })),
    )
    .await;
    assert_eq!(fits, complete);
    assert_eq!(engine.decode_cache_stats().misses, 2);

    // ...and a cap it does not fit in is honoured again.
    let capped = call_ok(
        &mut engine,
        "run_decoder",
        with(args.clone(), json!({ "max_frames": total - 1 })),
    )
    .await;
    assert_eq!(capped["truncated"], true, "{capped}");
    assert_eq!(capped["total_frames"].as_u64(), Some(total - 1), "{capped}");

    // A capped export writes what was decoded and says that it is not everything.
    let csv = dir.join("capped.csv");
    let exported = call_ok(
        &mut engine,
        "export_decoded",
        with(
            args.clone(),
            json!({ "path": csv.to_string_lossy(), "format": "csv", "max_frames": 4 }),
        ),
    )
    .await;
    assert_eq!(exported["truncated"], true, "{exported}");
    assert_eq!(exported["truncation"]["reason"], TRUNCATION_FRAME_LIMIT, "{exported}");
    assert_eq!(exported["exported_frames"], 4, "{exported}");
    assert_eq!(std::fs::read_to_string(&csv).unwrap().lines().count(), 1 + 4);

    // Caps outside the allowed range are refused rather than silently changed.
    for bad in [json!(0), json!(5_000_001u64)] {
        let err = call_err(
            &mut engine,
            "run_decoder",
            with(args.clone(), json!({ "max_frames": bad })),
        )
        .await;
        assert!(err.contains("max_frames"), "{err}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn list_decoders_reports_the_frame_types_each_decoder_declares() {
    let mut engine = SessionEngine::with_defaults();
    let listed = call_ok(&mut engine, "list_decoders", json!({})).await;
    let registry = bus_badger_decoders::default_registry();
    let native = listed["native_rust"].as_array().unwrap();
    assert_eq!(native.len(), registry.list().len());

    let mut by_id = BTreeMap::new();
    for decoder in native {
        let id = decoder["id"].as_str().expect("decoder id");
        let listed_types: Vec<&str> = decoder["emitted_frame_types"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t.as_str().unwrap())
            .collect();
        // The list is the decoder's own declaration, which the decoders' tests check
        // against what the decoder emits (`crates/decoders/tests/frame_types.rs`).
        assert_eq!(listed_types, registry.frame_types(id).unwrap(), "{id}");
        assert!(!listed_types.is_empty(), "{id}");
        assert_eq!(bus_badger_mcp::session::emitted_frame_types_for_native(id), listed_types);
        by_id.insert(id.to_string(), listed_types);
    }

    // The entries the old hand-written table did not have.
    for (id, frame_type) in [
        ("uart", "break"),
        ("spi", "incomplete_word"),
        ("i2c", "incomplete_byte"),
        ("can", "can_fd"),
        ("can", "can_fd_frame"),
        ("can", "error_frame"),
        ("can", "overload_frame"),
        ("i2s", "left"),
        ("swd", "transaction"),
    ] {
        assert!(by_id[id].contains(&frame_type), "{id} should list {frame_type}: {:?}", by_id[id]);
    }
    assert!(by_id.values().all(|types| types.contains(&"unknown_option")));
    assert!(bus_badger_mcp::session::emitted_frame_types_for_native("no_such_decoder").is_empty());
}

#[tokio::test]
async fn an_export_cancelled_after_its_decode_finished_still_writes_nothing() {
    let dir = scratch_dir("late_cancel");
    let csv = dir.join("frames.csv");
    let mut engine = SessionEngine::with_defaults();
    call_ok(&mut engine, "capture", demo_uart_capture()).await;
    let query = DecodeQuery {
        decoder_id: "uart".into(),
        channels: BTreeMap::from([("rx".to_string(), 0)]),
        options: BTreeMap::from([("baud".to_string(), json!(115200))]),
        limit: usize::MAX,
        ..DecodeQuery::default()
    };
    // The decode is in the cache, so the export below has a complete result at once...
    let complete = engine.run_decoder_advanced(&query).unwrap();
    assert!(!complete.truncated);

    // ...but it was cancelled, so it must not write the file.
    let cancelled = DecodeRunControl {
        cancel: Some(Arc::new(AtomicBool::new(true))),
        ..DecodeRunControl::default()
    };
    let outcome = engine
        .prepare_export(&query, &csv, "csv", false)
        .unwrap()
        .run(cancelled)
        .unwrap();
    assert!(outcome.is_none());
    assert!(!csv.exists());

    // Not cancelled, the same export goes through.
    let written = engine
        .prepare_export(&query, &csv, "csv", false)
        .unwrap()
        .run(DecodeRunControl::default())
        .unwrap()
        .expect("export summary");
    assert_eq!(written["exported_frames"], complete.total_frames);
    assert!(csv.exists());
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------------------
// Glitch paging, marker persistence, trigger wait
// ---------------------------------------------------------------------------------------

#[tokio::test]
async fn glitch_counts_cover_quiet_channels_behind_a_noisy_one() {
    const NOISY: u64 = 60_000;
    let dir = scratch_dir("glitch_paging");
    let path = dir.join("noisy.sr");
    let mut store = CaptureStore::with_default_channels(1_000_000, 3).unwrap();
    let len = NOISY * 4 + 100;
    for ch in 0..3 {
        store.fill_range(ch, 0, len, false).unwrap();
    }
    for i in 0..NOISY {
        store.set_sample(0, 10 + i * 4, true).unwrap();
    }
    store.set_sample(1, len - 20, true).unwrap();
    bus_badger_core::save_sr(&store, &path).unwrap();

    let mut engine = SessionEngine::with_defaults();
    call_ok(&mut engine, "load_capture", json!({ "path": path })).await;
    let page = |offset: u64, channels: Value| {
        json!({ "mode": "single_sample", "offset": offset, "limit": 2000, "channels": channels })
    };
    let first = call_ok(&mut engine, "find_glitches", page(0, json!([]))).await;
    assert_eq!(first["per_channel_counts"], json!({ "0": NOISY, "1": 1 }));
    assert_eq!(first["total_matches"], NOISY + 1);
    assert_eq!(first["pageable_matches"], 50_000);
    assert_eq!(first["truncated"], true);
    assert_eq!(first["truncated_channels"], json!([0]));
    assert!(first.get("lower_bound_channels").is_none());

    // The last page ends with the quiet channel's glitch, and pages do not overlap.
    let last = call_ok(&mut engine, "find_glitches", page(48_000, json!([]))).await;
    let glitches = last["glitches"].as_array().unwrap();
    assert_eq!(glitches.len(), 2000);
    assert_eq!(glitches[1999]["channel"], 1);
    let before = call_ok(&mut engine, "find_glitches", page(46_000, json!([]))).await;
    let start = |g: &Value| g["start_sample"].as_u64().unwrap();
    assert_eq!(start(&before["glitches"][1999]) + 4, start(&glitches[0]));

    let quiet = call_ok(&mut engine, "find_glitches", page(0, json!([1, 2]))).await;
    assert_eq!(quiet["truncated"], false);
    assert_eq!(quiet["total_matches"], 1);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Save a small capture with `session` as its sidecar.
fn sr_with_session(path: &std::path::Path, session: &Value) {
    let mut store = CaptureStore::with_default_channels(1_000_000, 1).unwrap();
    store.fill_range(0, 0, 1000, false).unwrap();
    bus_badger_core::save_sr_with_session(&store, path, Some(&session.to_string())).unwrap();
}

fn saved_session(path: &std::path::Path) -> Value {
    let (_, session) = bus_badger_core::load_sr_with_session(path).unwrap();
    serde_json::from_str(&session.expect("sidecar")).unwrap()
}

async fn session_action(engine: &mut SessionEngine, args: Value) -> Value {
    call_ok(engine, "manage_session", args).await
}

#[tokio::test]
async fn deleting_the_last_marker_survives_saving_and_reloading() {
    let dir = scratch_dir("marker_delete");
    let (before, after) = (dir.join("before.sr"), dir.join("after.sr"));
    let session = json!({
        "version": 3,
        "cursors": { "a": 5 },
        "markers": [{ "id": "M1", "label": "only", "sample": 10, "channel": 0 }],
        "analyzers": [{ "id": "uart" }]
    });
    sr_with_session(&before, &session);

    let mut engine = SessionEngine::with_defaults();
    call_ok(&mut engine, "load_capture", json!({ "path": before })).await;
    session_action(&mut engine, json!({ "action": "remove_marker", "id": "M1" })).await;
    call_ok(&mut engine, "save_capture", json!({ "path": after, "format": "sr" })).await;

    let reloaded = call_ok(&mut engine, "load_capture", json!({ "path": after })).await;
    assert!(reloaded.get("markers").is_none(), "{}", reloaded["markers"]);
    let mut expected = session;
    expected["markers"] = json!([]);
    assert_eq!(saved_session(&after), expected);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn marker_ids_stay_unique_even_if_the_file_has_duplicate_or_missing_ones() {
    let dir = scratch_dir("marker_ids");
    let (before, after) = (dir.join("before.sr"), dir.join("after.sr"));
    let unreadable = json!({ "id": "odd", "sample": "soon" });
    sr_with_session(
        &before,
        &json!({
            "markers": [
                { "id": "M2", "label": "first", "sample": 10, "channel": 0 },
                { "id": "M2", "label": "second", "sample": 20 },
                { "label": "no id", "sample": 30 },
                unreadable,
            ]
        }),
    );

    let mut engine = SessionEngine::with_defaults();
    let loaded = call_ok(&mut engine, "load_capture", json!({ "path": before })).await;
    let ids = |markers: &Value| -> Vec<String> {
        let ids = markers.as_array().unwrap().iter();
        ids.map(|m| m["id"].as_str().unwrap().to_string()).collect()
    };
    let loaded_ids = ids(&loaded["markers"]);
    assert_eq!(loaded_ids[0], "M2");
    let unique: std::collections::BTreeSet<_> = loaded_ids.iter().collect();
    assert_eq!(unique.len(), 3, "{loaded_ids:?}");

    // New markers get ids of their own, and removing one removes only that one.
    let mut all = loaded_ids.clone();
    for sample in [40, 50] {
        let added = session_action(
            &mut engine,
            json!({ "action": "add_marker", "sample": sample, "label": "new" }),
        )
        .await;
        all.push(added["marker"]["id"].as_str().unwrap().to_string());
    }
    assert_eq!(all.iter().collect::<std::collections::BTreeSet<_>>().len(), 5, "{all:?}");
    session_action(&mut engine, json!({ "action": "remove_marker", "id": all[1] })).await;
    all.remove(1);

    call_ok(&mut engine, "save_capture", json!({ "path": after, "format": "sr" })).await;
    let reloaded = call_ok(&mut engine, "load_capture", json!({ "path": after })).await;
    assert_eq!(ids(&reloaded["markers"]), all);
    let saved = saved_session(&after);
    // What this server does not understand is still in the file.
    assert_eq!(saved["markers"][0]["channel"], 0);
    assert_eq!(saved["markers"].as_array().unwrap().last(), Some(&unreadable));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn an_added_marker_does_not_collide_with_a_loaded_one() {
    // One marker, `M2` (M1 was deleted before saving): the next id used to be `M2` as well.
    let dir = scratch_dir("marker_collision");
    let path = dir.join("m2.sr");
    sr_with_session(&path, &json!({ "markers": [{ "id": "M2", "label": "a", "sample": 1 }] }));
    let mut engine = SessionEngine::with_defaults();
    call_ok(&mut engine, "load_capture", json!({ "path": path })).await;
    let add = json!({ "action": "add_marker", "sample": 9, "label": "b" });
    let added = session_action(&mut engine, add).await;
    assert_eq!(added["marker"]["id"], "M3");
    session_action(&mut engine, json!({ "action": "remove_marker", "id": "M2" })).await;
    assert_eq!(engine.list_markers().unwrap().len(), 1);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn marker_ids_stay_clear_of_entries_the_server_cannot_read() {
    let dir = scratch_dir("marker_ids_unreadable");
    let (before, after) = (dir.join("before.sr"), dir.join("after.sr"));
    sr_with_session(
        &before,
        &json!({
            "markers": [
                { "id": "M1", "sample": 10 },
                { "id": "M1", "sample": 10.5 },
                { "id": "M3", "sample": "soon" },
            ]
        }),
    );
    let mut engine = SessionEngine::with_defaults();
    call_ok(&mut engine, "load_capture", json!({ "path": before })).await;
    for sample in [40, 50, 60] {
        let add = json!({ "action": "add_marker", "sample": sample, "label": "new" });
        session_action(&mut engine, add).await;
    }
    call_ok(&mut engine, "save_capture", json!({ "path": after, "format": "sr" })).await;
    let saved = saved_session(&after);
    let entries = saved["markers"].as_array().unwrap();
    let ids: std::collections::BTreeSet<_> =
        entries.iter().map(|m| m["id"].as_str().unwrap()).collect();
    assert_eq!((entries.len(), ids.len()), (6, 6), "{entries:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn an_mcp_capture_cannot_ask_for_an_endless_trigger_wait() {
    let mut engine = SessionEngine::with_defaults();
    let args = |ms: Value| {
        json!({ "device": "demo", "sample_count": 1000, "options": { "trigger_timeout_ms": ms } })
    };
    // The drivers would quietly use their default for anything but an integer.
    for ms in [
        json!(0),
        json!(86_400_001),
        json!(u64::MAX),
        json!(-1),
        json!(5000.0),
        json!("5000"),
    ] {
        let err = call_err(&mut engine, "capture", args(ms)).await;
        assert!(err.contains("trigger_timeout_ms"), "{err}");
        assert!(engine.active_slot_name().is_none());
    }
    call_ok(&mut engine, "capture", args(json!(86_400_000))).await;
}

// ---------------------------------------------------------------------------------------
// CAN detail
// ---------------------------------------------------------------------------------------

fn can_fixture(name: &str) -> String {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../decoders/tests/fixtures/can")
        .join(name)
        .to_string_lossy()
        .into_owned()
}

/// A script decoder that emits `frames` frames carrying a `can_trace` of about 4 KB each, so
/// that paging and caching can be tested on more trace data than the fixtures hold.
async fn load_traced_decoder(engine: &mut SessionEngine, frames: usize) {
    let source = format!(
        "const meta = {{ id: 'traced' }};
         function decode(ctx) {{
             for (let i = 0; i < {frames}; i++) {{
                 ctx.emit({{
                     start_sample: i * 10, end_sample: i * 10 + 10, frame_type: 'can_frame',
                     label: 'frame ' + i,
                     fields: {{
                         id: 291,
                         can_trace: {{
                             fields: [{{ name: 'SOF', start_sample: 0, end_sample: 1 }}],
                             bits: {{ values: '01'.repeat(2000) }}
                         }}
                     }}
                 }});
             }}
         }}"
    );
    call_ok(engine, "load_script_decoder", json!({ "source": source })).await;
}

#[tokio::test]
async fn decoder_options_are_described_where_an_agent_looks_for_them() {
    let mut engine = SessionEngine::with_defaults();
    let init = handle_raw_line(
        &mut engine,
        &json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {} }).to_string(),
    )
    .await
    .unwrap();
    let instructions = init["result"]["instructions"].as_str().unwrap();
    for expected in ["detail", "fd_variant", "recovery", "can_trace", "start_sample"] {
        assert!(instructions.contains(expected), "`{expected}` missing from {instructions}");
    }

    let listed = handle_raw_line(
        &mut engine,
        &json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }).to_string(),
    )
    .await
    .unwrap();
    let run_decoder = listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "run_decoder")
        .unwrap();
    let options = run_decoder["inputSchema"]["properties"]["options"]["description"]
        .as_str()
        .unwrap();
    // Every option of every native decoder, from the decoders' own declarations.
    for meta in bus_badger_decoders::default_registry().list() {
        let entry = options
            .lines()
            .find(|line| line.starts_with(&format!("{}:", meta.id)))
            .unwrap_or_else(|| panic!("{} is missing from {options}", meta.id));
        for option in &meta.options {
            assert!(entry.contains(&format!("{}=", option.id)), "{}: {entry}", option.id);
        }
    }
    let can = options.lines().find(|line| line.starts_with("can:")).unwrap();
    for expected in ["detail=", "bits", "fd_variant=", "non_iso", "recovery=", "adaptive"] {
        assert!(can.contains(expected), "`{expected}` missing from {can}");
    }
}

#[tokio::test]
async fn can_detail_reaches_full_results_and_leaves_compact_and_summary_alone() {
    let mut engine = SessionEngine::with_defaults();
    call_ok(&mut engine, "load_capture", json!({ "path": can_fixture("can_fd_std_brs_8.sr") })).await;
    let args = |detail: &str, format: &str| {
        json!({
            "decoder": "can", "channels": { "rx": 0 }, "format": format,
            "options": { "bitrate": 1_000_000, "detail": detail }
        })
    };

    let full = call_ok(&mut engine, "run_decoder", args("bits", "full")).await;
    let fields = &full["frames"][0]["fields"];
    assert_eq!(fields["crc"], fields["crc_expected"], "{fields}");
    assert_eq!(fields["crc_bits"], 17);
    let trace = &fields["can_trace"];
    assert!(trace["fields"].as_array().unwrap().iter().any(|f| f["name"] == "CRC"), "{trace}");
    let count = trace["bits"]["samples"].as_array().unwrap().len();
    assert_eq!(trace["bits"]["values"].as_str().unwrap().len(), count);
    assert!(full.get("page_limited").is_none(), "one frame always fits: {full}");

    let fields_only = call_ok(&mut engine, "run_decoder", args("fields", "full")).await;
    let trace = &fields_only["frames"][0]["fields"]["can_trace"];
    assert!(trace["fields"].is_array() && trace["bits"].is_null(), "{trace}");

    let summary_detail = call_ok(&mut engine, "run_decoder", args("summary", "full")).await;
    assert!(summary_detail["frames"][0]["fields"].get("can_trace").is_none());

    for format in ["compact", "summary"] {
        let plain = call_ok(&mut engine, "run_decoder", args("summary", format)).await;
        let detailed = call_ok(&mut engine, "run_decoder", args("bits", format)).await;
        assert_eq!(plain, detailed, "{format}");
        assert!(!detailed.to_string().contains("can_trace"), "{detailed}");
    }
}

#[tokio::test]
async fn paging_real_can_detail_reaches_every_frame_once() {
    let mut engine = SessionEngine::with_defaults();
    let path = can_fixture("mcp2515dm-bm-125kbits_bus_load_25percent.sr");
    call_ok(&mut engine, "load_capture", json!({ "path": path })).await;
    let args = json!({
        "decoder": "can", "channels": { "rx": 2 },
        "options": { "bitrate": 125_000, "detail": "bits" }, "limit": 5
    });
    let mut starts = Vec::new();
    loop {
        let page =
            call_ok(&mut engine, "run_decoder", with(args.clone(), json!({ "offset": starts.len() })))
                .await;
        let frames = page["frames"].as_array().unwrap();
        assert!(!frames.is_empty(), "{page}");
        for frame in frames {
            assert!(frame["fields"]["can_trace"]["bits"].is_object(), "{frame}");
            starts.push(frame["start_sample"].as_u64().unwrap());
        }
        if page["has_more"] == false {
            assert_eq!(page["total_frames"], starts.len());
            break;
        }
    }
    assert!(starts.len() >= 14, "{starts:?}");
    assert!(starts.windows(2).all(|p| p[0] < p[1]), "{starts:?}");
}

#[tokio::test]
async fn a_page_of_traces_is_cut_to_a_bounded_size_and_says_where_to_continue() {
    let mut engine = SessionEngine::with_defaults();
    call_ok(&mut engine, "capture", demo_uart_capture()).await;
    load_traced_decoder(&mut engine, 50).await;

    let mut seen = 0u64;
    let mut pages = 0;
    loop {
        let args = json!({ "decoder": "traced", "offset": seen });
        let page = call_ok(&mut engine, "run_decoder", args).await;
        assert!(page.to_string().len() < 128 * 1024, "{} bytes", page.to_string().len());
        let frames = page["frames"].as_array().unwrap();
        assert_eq!(page["returned_frames"], frames.len());
        assert_eq!(page["total_frames"], 50);
        assert_eq!(frames[0]["label"], format!("frame {seen}"));
        seen += frames.len() as u64;
        pages += 1;
        if page["has_more"] == false {
            assert!(page.get("page_limited").is_none(), "{}", page["page_limited"]);
            break;
        }
        assert_eq!(page["page_limited"]["next_offset"], seen);
    }
    assert_eq!(seen, 50);
    assert!(pages > 1);

    // Rows without the traces are not cut.
    let args = json!({ "decoder": "traced", "format": "compact" });
    let compact = call_ok(&mut engine, "run_decoder", args).await;
    assert_eq!(compact["returned_frames"], 50);
    assert_eq!(compact["has_more"], false);
}

#[tokio::test]
async fn a_text_search_does_not_look_inside_can_traces() {
    let mut engine = SessionEngine::with_defaults();
    call_ok(&mut engine, "capture", demo_uart_capture()).await;
    load_traced_decoder(&mut engine, 2).await;
    for (query, matches) in [("0101", 0), ("SOF", 0), ("\"id\":291", 2), ("frame 1", 1)] {
        let args = json!({ "decoder": "traced", "query": query, "format": "summary" });
        let found = call_ok(&mut engine, "run_decoder", args).await;
        assert_eq!(found["total_frames"], matches, "{query}");
    }
}

#[tokio::test]
async fn only_small_can_detail_results_are_cached() {
    let mut engine = SessionEngine::with_defaults();
    call_ok(&mut engine, "capture", demo_uart_capture()).await;
    let args = json!({ "decoder": "traced", "limit": 1 });

    load_traced_decoder(&mut engine, 3).await;
    call_ok(&mut engine, "run_decoder", args.clone()).await;
    assert_eq!(engine.decode_cache_stats().entries, 1);

    load_traced_decoder(&mut engine, 100).await;
    let first = call_ok(&mut engine, "run_decoder", args.clone()).await;
    assert_eq!(engine.decode_cache_stats().entries, 0);
    // Asking again decodes again, with the same answer.
    assert_eq!(call_ok(&mut engine, "run_decoder", args).await, first);
}

#[tokio::test]
async fn uart_trace_paging_search_and_auto_baud() {
    let mut engine = SessionEngine::with_defaults();
    let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../decoders/tests/fixtures/uart/uart_count_19200_9n1.sr");
    call_ok(&mut engine, "load_capture", json!({ "path": path })).await;
    let mut args = json!({"decoder":"uart", "channels":{"rx":0}, "format":"full",
        "options":{"auto_baud":true, "detail":"bits", "data_bits":9}});
    let page = call_ok(&mut engine, "run_decoder", args.clone()).await;
    assert_eq!(page["page_limited"]["reason"], "uart_trace_size");
    assert_eq!(page["page_limited"]["next_offset"], page["returned_frames"]);
    assert_eq!(page["frames"][0]["fields"]["baud"], 19200);
    assert_eq!(page["frames"][0]["fields"]["uart_trace"]["bits"][9]["name"], "D8");
    args["query"] = json!("start_sample");
    for (format, option) in [("full", json!(true)), ("compact", json!("yes")), ("summary", json!(1)), ("summary", json!("true"))] {
        args["options"]["auto_baud"] = option;
        args["format"] = json!(format);
        let empty = call_ok(&mut engine, "run_decoder", args.clone()).await;
        assert_eq!(empty["total_frames"], 0);
        assert_eq!(empty["uart_auto_baud"]["baud"], 19200);
        assert_eq!(empty["uart_auto_baud"]["baud_confidence"], page["frames"][0]["fields"]["baud_confidence"]);
        assert_eq!(empty["uart_auto_baud"]["baud_ambiguous"], false);
    }
}

#[tokio::test]
async fn uart_duplex_text_keeps_simultaneous_directions_separate() {
    let dir = scratch_dir("uart_duplex");
    let path = dir.join("uart.sr");
    let mut store = CaptureStore::with_default_channels(1_000_000, 2).unwrap();
    for (ch, &value) in b"AB".iter().enumerate() {
        store.fill_range(ch, 0, 400, true).unwrap();
        for i in 0..9 {
            let at = 100 + i * 20;
            store.fill_range(ch, at, at + 20, i != 0 && value & (1 << (i-1)) != 0).unwrap();
        }
    }
    bus_badger_core::save_sr(&store, &path).unwrap();
    let mut engine = SessionEngine::with_defaults();
    call_ok(&mut engine, "load_capture", json!({ "path": path })).await;
    for format in ["full", "compact", "summary"] {
        let args = json!({"decoder":"uart", "channels":{"rx":0,"tx":1}, "options":{"baud":50000}, "format":format});
        let page = call_ok(&mut engine, "run_decoder", args).await;
        assert_eq!(page["uart_text"], "RX: A\nTX: B");
        assert!(page.get("uart_auto_baud").is_none());
    }
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn uart_trace_paging_identifies_the_field_forwarded_by_a_script() {
    let mut engine = SessionEngine::with_defaults();
    call_ok(&mut engine, "capture", demo_uart_capture()).await;
    let source = r#"
        const meta = {id: 'forwarded'};
        function decode(ctx) {
            for (let i = 0; i < 20; i++) {
                ctx.emit({start_sample:i, end_sample:i+1, frame_type:'word', label:'data',
                    fields:{uart_trace:{bits:'01'.repeat(2000)}}});
            }
        }"#;
    call_ok(&mut engine, "load_script_decoder", json!({"source":source})).await;
    let page = call_ok(&mut engine, "run_decoder", json!({"decoder":"forwarded"})).await;
    assert_eq!(page["page_limited"]["reason"], "uart_trace_size");
    assert_eq!(page["page_limited"]["next_offset"], page["returned_frames"]);
}
