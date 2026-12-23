//! MCP server behaviour that needs more than one request line or a scripted device:
//! protocol negotiation and batching per revision, cancellation of a running capture,
//! session limits, the decode cache, capture warnings, and the no-overwrite rule.
//!
//! No hardware is involved: captures come from the synthetic `demo` driver or from the
//! scripted driver below.

use async_trait::async_trait;
use bus_badger_core::{CaptureStore, TriggerSpec};
use bus_badger_driver_api::{
    CaptureConfig, CaptureMode, CaptureProgressCallback, DeviceCapabilities, DeviceInfo,
    DriverError, DriverRegistry, LogicDevice, LogicDriver, Result, TriggerCapabilities,
};
use bus_badger_mcp::{handle_raw_line, run_server, McpConnection, SessionEngine};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;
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

    // When the driver explains the fault itself, its wording is used and not duplicated.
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
    assert_eq!(summary.warnings.len(), 1, "{:?}", summary.warnings);
    assert!(summary.warnings[0].starts_with("Capture ended early"));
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
