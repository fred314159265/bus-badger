//! Showing in the app what MCP clients do, and what they are allowed to.

use std::path::PathBuf;
use std::time::Duration;

#[tauri::command]
pub(crate) fn get_recent_mcp_activity(limit: Option<usize>) -> Vec<bus_badger_mcp::McpActivityEvent> {
    let Some(path) = bus_badger_mcp::activity::default_activity_log_path() else {
        return Vec::new();
    };
    let (events, _) = bus_badger_mcp::activity::read_recent_activity(&path, limit.unwrap_or(20));
    events
}

#[tauri::command]
pub(crate) fn get_mcp_allow_live_capture() -> bool {
    bus_badger_mcp::is_live_hardware_capture_allowed()
}

#[tauri::command]
pub(crate) fn set_mcp_allow_live_capture(allow: bool) -> Result<bool, String> {
    bus_badger_mcp::write_live_hardware_capture_policy(allow)
        .map_err(|e| format!("failed to persist MCP policy: {e}"))?;
    Ok(allow)
}

/// Label written to the shared activity log by the "Test Tool Call" button. It is
/// deliberately not the name of a real MCP tool, and carries no capture numbers, so
/// the entry can never be mistaken for an agent's tool call.
pub(crate) const ACTIVITY_SELF_TEST_TOOL: &str = "activity_log_self_test";

pub(crate) fn build_activity_self_test_event() -> bus_badger_mcp::McpActivityEvent {
    let mut event = bus_badger_mcp::activity::build_activity_event(
        ACTIVITY_SELF_TEST_TOOL,
        &serde_json::json!({}),
        &Ok(serde_json::json!({})),
        0.0,
    );
    event.summary =
        "Desktop self-test of the MCP activity log (not an agent tool call)".to_string();
    event
}

/// Append a clearly labelled self-test event to the shared NDJSON log so the
/// "Test Tool Call" button exercises the live tailer end-to-end in Tauri.
#[tauri::command]
pub(crate) fn record_test_mcp_activity() -> Result<bool, String> {
    let Some(path) = bus_badger_mcp::activity::default_activity_log_path() else {
        return Ok(false);
    };
    let event = build_activity_self_test_event();
    bus_badger_mcp::activity::append_activity_event(&path, &event)
        .map_err(|e| format!("failed to record test MCP activity: {e}"))?;
    Ok(true)
}

pub(crate) async fn run_mcp_activity_tailer<F>(
    path: PathBuf,
    initial_offset: u64,
    poll_interval: Duration,
    mut on_event: F,
) where
    F: FnMut(bus_badger_mcp::McpActivityEvent) + Send + 'static,
{
    let mut offset = initial_offset;
    loop {
        tokio::time::sleep(poll_interval).await;
        let (events, next_offset) =
            bus_badger_mcp::activity::read_activity_since(&path, offset);
        offset = next_offset;
        for ev in events {
            on_event(ev);
        }
    }
}
