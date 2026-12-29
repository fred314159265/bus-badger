use crate::capture::{
    run_capture_core, stop_capture_core, summarize_capture, CaptureProgressSink, RunCaptureRequest,
    CAPTURE_CANCELLED,
};
use crate::capture_files::rename_channel_core;
use crate::decode::{
    run_native_decoder_core, run_script_decoder_core, upstream_key, ScriptDecodeRequest,
    UpstreamKind, UpstreamNode, DESKTOP_MAX_DECODE_FRAMES, MAX_CHAIN_DEPTH,
};
use crate::mcp_bridge::{
    build_activity_self_test_event, run_mcp_activity_tailer, ACTIVITY_SELF_TEST_TOOL,
};
use crate::quit::{QuitGuard, QUIT_ACK_TIMEOUT};
use crate::recovery;
use crate::recovery_commands::{back_up_capture_core, restore_capture_core};
use crate::state::{
    ActiveCapture, DesktopState, FrameCache, PartialSource, SharedStore, FRAME_CACHE_MAX_FRAMES,
    PARTIAL_SOURCE_PREFIX, PATH_NOT_ALLOWED_PREFIX, SHARED_TARGET_PREFIX,
};
use crate::user_files::{
    read_text_file_core, spawn_file_watcher, watch_js_file_core, write_binary_file_core,
    write_text_file_core,
};
use crate::waveform::{find_nearest_edge_in_store, pack_bins_batch, NearestEdgeResult};
use bus_badger_core::load_sr_with_session;
use bus_badger_core::{
    pack_bins, save_sr_with_session, CaptureStore, DecodedFrame, GlitchMode, TriggerSpec,
};
use bus_badger_driver_api::{CaptureConfig, DeviceInfo, DriverRegistry};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

#[tokio::test]
async fn desktop_state_initializes_with_default_drivers_and_decoders() {
    let state = DesktopState::new();
    let driver_ids: Vec<String> = state
        .drivers
        .list_drivers()
        .into_iter()
        .map(|d| d.id)
        .collect();
    assert!(driver_ids.iter().any(|id| id == "demo"));
    assert!(driver_ids.iter().any(|id| id == "dslogic"));
    assert!(driver_ids.iter().any(|id| id == "fx2lafw"));

    let devices = state.drivers.scan_all().await;
    assert!(!devices.is_empty());
    let decoders = state.decoders.list();
    assert!(decoders.iter().any(|d| d.id == "uart"));
    assert!(decoders.iter().any(|d| d.id == "spi"));
    assert!(decoders.iter().any(|d| d.id == "i2c"));
    assert!(decoders.iter().any(|d| d.id == "can"));
    assert!(decoders.iter().any(|d| d.id == "onewire"));
    assert!(decoders.iter().any(|d| d.id == "i2s"));
    assert!(decoders.iter().any(|d| d.id == "swd"));
}

#[test]
fn desktop_decoder_config_matches_rust_registry() {
    let ts = include_str!("../../src/utils/decoderConfig.ts");
    for meta in bus_badger_decoders::default_registry().list() {
        let id_marker = format!("id: \"{}\"", meta.id);
        assert!(
            ts.contains(&id_marker),
            "decoderConfig.ts is missing decoder '{id_marker}'"
        );
        for ch in &meta.channels {
            let ch_marker = format!("id: \"{}\"", ch.id);
            assert!(
                ts.contains(&ch_marker),
                "decoderConfig.ts is missing channel '{}' for decoder '{}'",
                ch.id,
                meta.id
            );
        }
        for opt in &meta.options {
            let opt_marker = format!("id: \"{}\"", opt.id);
            assert!(
                ts.contains(&opt_marker),
                "decoderConfig.ts is missing option '{}' for decoder '{}'",
                opt.id,
                meta.id
            );
        }
    }
}

#[tokio::test]
async fn mcp_activity_tailer_streams_new_events_live() {
    let path = std::env::temp_dir().join(format!(
        "bus_badger_tauri_mcp_tail_{}.ndjson",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&path);

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let handle = tokio::spawn(run_mcp_activity_tailer(
        path.clone(),
        0,
        Duration::from_millis(25),
        move |ev| {
            let _ = tx.send(ev);
        },
    ));

    let ev = bus_badger_mcp::activity::build_activity_event(
        "find_glitches",
        &serde_json::json!({}),
        &Ok(serde_json::json!({ "glitches": [{ "start_sample": 12345 }] })),
        0.42,
    );
    bus_badger_mcp::activity::append_activity_event(&path, &ev).unwrap();

    let received = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .expect("tailer should stream appended MCP activity")
        .unwrap();
    assert_eq!(received.tool, "find_glitches");
    assert_eq!(received.jump_sample, Some(12345));

    handle.abort();
    let _ = std::fs::remove_file(&path);
}

#[tokio::test]
async fn desktop_backend_capture_summarize_glitches_and_sr_session_roundtrip() {
    let state = DesktopState::new();
    let mut dev = state.drivers.open_device("demo").await.unwrap();
    let mut store = dev.capture(&CaptureConfig::default()).await.unwrap();
    store.build_pyramids();
    let info = summarize_capture("tab-1".into(), &store, None);
    assert_eq!(info.channels.len(), 8);
    assert_eq!(info.sample_rate, 1_000_000);

    let bins = store.query_bins(0, 0, store.sample_count(), 64).unwrap();
    assert_eq!(pack_bins(&bins).len(), 64 * 4);

    // Verify pulse inspection and viewport activity bounds on the demo capture
    let activity = store
        .channel_viewport_activity(&[0, 1], 0, (store.sample_count() / 4).max(1))
        .unwrap();
    assert_eq!(activity.len(), 2);
    if let Some(first_edge) = activity[0].first_visible_edge {
        let pulse = store.inspect_pulse_at(0, first_edge).unwrap().unwrap();
        assert_eq!(pulse.start_sample, first_edge);
        assert!(pulse.width_samples > 0);
    }

    let glitches = store
        .find_glitches(&[7], GlitchMode::SingleSample, 20)
        .unwrap();
    assert!(!glitches.is_empty());

    let tmp = std::env::temp_dir().join(format!(
        "bus_badger_tauri_roundtrip_{}.sr",
        std::process::id()
    ));
    let session_meta = r#"{"markers":[{"label":"M1","sample":1234}]}"#;
    save_sr_with_session(&store, &tmp, Some(session_meta)).unwrap();
    let (reloaded, loaded_meta) = load_sr_with_session(&tmp).unwrap();
    assert_eq!(reloaded.sample_count(), store.sample_count());
    assert_eq!(loaded_meta.as_deref(), Some(session_meta));
    let _ = std::fs::remove_file(&tmp);
}

#[tokio::test]
async fn js_file_watcher_detects_in_place_and_atomic_rename_edits() {
    let dir = std::env::temp_dir().join(format!(
        "bus_badger_js_watch_test_{}",
        std::process::id()
    ));
    let _ = std::fs::create_dir_all(&dir);
    let file = dir.join("decoder.js");
    let initial = "// v1\nexport const decoder = { id: 't', name: 'T', kind: 'hla', input: 'i2c', decode() {} };\n";
    // The text-file commands only touch paths the user picked in a dialog.
    let state = DesktopState::new();
    state.grant_path(&file, true, true);
    let file_str = file.to_string_lossy().into_owned();
    write_text_file_core(&state, &file_str, initial).unwrap();
    assert_eq!(read_text_file_core(&state, &file_str).unwrap(), initial);

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let handle = spawn_file_watcher(
        file.clone(),
        initial.to_string(),
        Duration::from_millis(25),
        move |next| {
            let _ = tx.send(next);
        },
    );

    // 1. In-place edit (same length as initial to test hash detection)
    let v2 = "// v2\nexport const decoder = { id: 't', name: 'T', kind: 'hla', input: 'i2c', decode() {} };\n";
    std::fs::write(&file, v2).unwrap();
    let got_v2 = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .expect("watcher should detect v2 edit")
        .unwrap();
    assert_eq!(got_v2, v2);

    // 2. Atomic write-and-rename edit (common in VS Code / Vim / Claude Code)
    let v3 = "// v3 atomic\nexport const decoder = { id: 't', name: 'T', kind: 'hla', input: 'spi', decode() {} };\n";
    let staging = dir.join("decoder.js.tmp");
    std::fs::write(&staging, v3).unwrap();
    std::fs::rename(&staging, &file).unwrap();
    let got_v3 = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .expect("watcher should detect atomic rename edit")
        .unwrap();
    assert_eq!(got_v3, v3);

    handle.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

// ------------------------------------------------------------------
// Session lifecycle
// ------------------------------------------------------------------

fn small_store(samples: u64) -> CaptureStore {
    let mut store = CaptureStore::with_default_channels(1_000_000, 2).unwrap();
    store.fill_range(0, 0, samples, false).unwrap();
    store.fill_range(0, samples / 4, samples / 2, true).unwrap();
    store.fill_range(1, 0, samples, true).unwrap();
    store.build_pyramids();
    store
}

fn demo_request(session_id: &str, sample_count: u64) -> RunCaptureRequest {
    RunCaptureRequest {
        session_id: session_id.to_string(),
        device: "demo:default".to_string(),
        sample_rate: 1_000_000,
        sample_count,
        mode: None,
        continuous: false,
        memory_limit_bytes: None,
        allow_disk_spool: None,
        disk_spool_limit_bytes: None,
        rle_enabled: false,
        voltage_threshold_v: None,
        enabled_channels: Vec::new(),
        trigger: None,
        trigger_timeout_ms: None,
        capture_id: None,
    }
}

fn temp_dir(tag: &str) -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "bus_badger_desktop_{tag}_{}_{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[tokio::test]
async fn close_session_frees_store_cancel_token_and_only_its_own_watchers() {
    let state = DesktopState::new();
    state.insert_session("tab-a".into(), small_store(400)).unwrap();
    state.insert_session("tab-b".into(), small_store(400)).unwrap();
    let weak_a = Arc::downgrade(&state.get_session("tab-a").unwrap());

    let cancel_a = Arc::new(AtomicBool::new(false));
    state
        .active_captures
        .lock()
        .unwrap()
        .insert(
            "tab-a".into(),
            ActiveCapture {
                capture_id: None,
                cancel: cancel_a.clone(),
            },
        );

    // Both tabs watch a script under the *same* analyzer id (starter analyzers share ids).
    let dir = temp_dir("close_session");
    let file = dir.join("decoder.js");
    std::fs::write(&file, "// v1").unwrap();
    state.grant_path(&file, true, false);
    let file_str = file.to_string_lossy().into_owned();
    for sid in ["tab-a", "tab-b"] {
        watch_js_file_core(
            &state,
            sid.to_string(),
            "an-tmp102".to_string(),
            &file_str,
            Duration::from_millis(25),
            |_| {},
        )
        .unwrap();
    }
    assert_eq!(state.watchers.lock().unwrap().len(), 2);

    assert!(state.close_session("tab-a"));

    assert!(state.get_session("tab-a").is_err());
    assert!(state.get_view_session("tab-a").is_err());
    assert!(weak_a.upgrade().is_none(), "closed capture store must be freed");
    assert!(cancel_a.load(Ordering::Relaxed), "in-flight capture must be cancelled");
    assert!(!state.active_captures.lock().unwrap().contains_key("tab-a"));
    {
        let watchers = state.watchers.lock().unwrap();
        assert_eq!(watchers.len(), 1);
        assert!(watchers.contains_key(&("tab-b".to_string(), "an-tmp102".to_string())));
    }
    // The other tab is untouched, and closing twice is a harmless no-op.
    assert!(state.get_session("tab-b").is_ok());
    assert!(!state.close_session("tab-a"));

    state.close_session("tab-b");
    assert!(state.watchers.lock().unwrap().is_empty());
    assert!(state.sessions.read().unwrap().is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn failed_capture_keeps_the_previous_capture_committed() {
    let state = DesktopState::new();
    let sink: CaptureProgressSink = Arc::new(|_| {});

    let first = run_capture_core(&state, demo_request("tab-1", 20_000), sink.clone())
        .await
        .unwrap();
    assert_eq!(first.sample_count, 20_000);
    let before = state.get_session("tab-1").unwrap();
    let (_, cache_before) = state.get_session_with_cache("tab-1").unwrap();

    // The demo generator rejects a zero-sample request after the live store is published.
    let err = run_capture_core(&state, demo_request("tab-1", 0), sink.clone())
        .await
        .unwrap_err();
    assert!(err.contains("sample_count"), "unexpected error: {err}");

    let after = state.get_session("tab-1").unwrap();
    assert!(
        Arc::ptr_eq(&before, &after),
        "a failed capture must not replace the committed capture"
    );
    assert!(Arc::ptr_eq(&after, &state.get_view_session("tab-1").unwrap()));
    assert_eq!(after.read().unwrap().sample_count(), 20_000);
    let (_, cache_after) = state.get_session_with_cache("tab-1").unwrap();
    assert!(
        Arc::ptr_eq(&cache_before, &cache_after),
        "decoded frames of the surviving capture stay valid"
    );
    assert!(state.sessions.read().unwrap()["tab-1"].live.is_none());
    assert!(state.active_captures.lock().unwrap().is_empty());

    // A successful re-capture does replace it and starts a fresh frame cache.
    let second = run_capture_core(&state, demo_request("tab-1", 30_000), sink)
        .await
        .unwrap();
    assert_eq!(second.sample_count, 30_000);
    let replaced = state.get_session("tab-1").unwrap();
    assert!(!Arc::ptr_eq(&before, &replaced));
    let (_, cache_new) = state.get_session_with_cache("tab-1").unwrap();
    assert!(!Arc::ptr_eq(&cache_before, &cache_new));
}

#[tokio::test]
async fn an_unsaved_capture_is_restored_by_the_next_run() {
    let root = temp_dir("recovery").join("recovery");
    let state_with_recovery = || {
        let mut state = DesktopState::new();
        state.recovery = Arc::new(recovery::RecoveryStore::new(Some(root.clone())));
        state
    };
    let read = |_: &str, path: &Path| {
        load_sr_with_session(path)
            .map(|(store, _)| store)
            .map_err(|e| e.to_string())
    };
    let original = root.with_file_name("mixed.sr");
    std::fs::write(&original, b"more than was loaded").unwrap();

    let state = state_with_recovery();
    let nothing = back_up_capture_core(&state, "tab-1".into(), "A".into(), "{}".into());
    assert!(nothing.await.is_err(), "no capture, nothing to back up");
    state.insert_session("tab-1".into(), small_store(400)).unwrap();
    state
        .protect_partial_source("tab-1", PartialSource::new(&original).unwrap())
        .unwrap();
    let session = r#"{"markers":[]}"#;
    for name in ["SCL", "SCL_RENAMED"] {
        rename_channel_core(&state, "tab-1".into(), 0, name.into()).await.unwrap();
        back_up_capture_core(&state, "tab-1".into(), "Mixed".into(), session.into())
            .await
            .unwrap();
    }
    drop(state);
    // The drive with the original on it is not connected at the next start.
    let unplugged = root.with_file_name("unplugged");
    std::fs::create_dir(&unplugged).unwrap();
    std::fs::rename(&original, unplugged.join("mixed.sr")).unwrap();

    let state = state_with_recovery();
    let (offered, _) = state.recovery.offer().unwrap();
    assert_eq!(offered.len(), 1);
    let id = offered[0].id.clone();
    let failed = restore_capture_core(&state, &id, "tab-2", |_, _| Err("disk error".into()));
    assert_eq!(failed.await.unwrap_err(), "disk error");
    assert!(state.get_session("tab-2").is_err());

    // The failure did not use the backup up.
    let info = restore_capture_core(&state, &id, "tab-2", read).await.unwrap();
    assert_eq!((info.session_id.as_str(), info.sample_count), ("tab-2", 400));
    assert_eq!(info.session_json.as_deref(), Some(session));
    let restored = state.get_session("tab-2").unwrap();
    assert_eq!(restored.read().unwrap().channels()[0].name, "SCL_RENAMED");
    // Once it is back, the file it was partly loaded from is still protected.
    std::fs::rename(unplugged.join("mixed.sr"), &original).unwrap();
    let refused = state.check_save_target("tab-2", &original, &[]).unwrap_err();
    assert!(refused.starts_with(PARTIAL_SOURCE_PREFIX), "{refused}");
    state.recovery.forget("tab-2").unwrap();
    drop(state);
    assert!(state_with_recovery().recovery.offer().unwrap().0.is_empty());
    let _ = std::fs::remove_dir_all(root.parent().unwrap());
}

/// A driver whose `open` blocks until the test lets it finish.
struct SlowOpenDriver {
    opening: Arc<tokio::sync::Notify>,
    finish_open: Arc<tokio::sync::Notify>,
    captures: Arc<Mutex<Vec<CaptureConfig>>>,
}

fn slow_device_info() -> DeviceInfo {
    serde_json::from_value(serde_json::json!({
        "id": "slow:1",
        "driver_id": "slow",
        "vendor": "Test",
        "model": "Slow",
        "capabilities": {
            "max_channels": 2,
            "presets": [],
            "supports_rle": false,
            "supports_external_clock": false,
            "supports_glitch_filter": false,
            "triggers": {
                "hardware_triggers": true,
                "max_stages": 1,
                "supports_pre_trigger_ratio": true
            }
        }
    }))
    .unwrap()
}

struct SlowOpenDevice {
    info: DeviceInfo,
    captures: Arc<Mutex<Vec<CaptureConfig>>>,
}

#[async_trait::async_trait]
impl bus_badger_driver_api::LogicDevice for SlowOpenDevice {
    fn info(&self) -> &DeviceInfo {
        &self.info
    }
    async fn capture(
        &mut self,
        config: &CaptureConfig,
    ) -> bus_badger_driver_api::Result<CaptureStore> {
        self.captures.lock().unwrap().push(config.clone());
        Ok(small_store(100))
    }
}

#[async_trait::async_trait]
impl bus_badger_driver_api::LogicDriver for SlowOpenDriver {
    fn id(&self) -> &'static str {
        "slow"
    }
    fn name(&self) -> &'static str {
        "slow"
    }
    fn description(&self) -> &'static str {
        "slow to open"
    }
    async fn scan(&self) -> bus_badger_driver_api::Result<Vec<DeviceInfo>> {
        Ok(vec![slow_device_info()])
    }
    async fn open(
        &self,
        _device_id: &str,
    ) -> bus_badger_driver_api::Result<Box<dyn bus_badger_driver_api::LogicDevice>> {
        self.opening.notify_one();
        self.finish_open.notified().await;
        Ok(Box::new(SlowOpenDevice {
            info: slow_device_info(),
            captures: Arc::clone(&self.captures),
        }))
    }
}

#[tokio::test]
async fn stop_and_close_reach_a_capture_that_is_still_opening_its_device() {
    for close_tab in [false, true] {
        let opening = Arc::new(tokio::sync::Notify::new());
        let finish_open = Arc::new(tokio::sync::Notify::new());
        let captures = Arc::new(Mutex::new(Vec::new()));
        let mut drivers = DriverRegistry::default();
        drivers.register(SlowOpenDriver {
            opening: Arc::clone(&opening),
            finish_open: Arc::clone(&finish_open),
            captures: Arc::clone(&captures),
        });
        let state = DesktopState::with_drivers(drivers);
        let mut request = demo_request("tab-1", 100);
        request.device = "slow".into();
        request.capture_id = Some("run-2".into());

        let capture = run_capture_core(&state, request, Arc::new(|_| {}));
        let stop = async {
            opening.notified().await;
            // A Stop meant for an earlier capture of this tab, delivered late.
            assert!(!stop_capture_core(&state, "tab-1", Some("run-1")));
            let active = |s: &DesktopState| {
                let map = s.active_captures.lock().unwrap();
                map["tab-1"].cancel.load(Ordering::Relaxed)
            };
            assert!(!active(&state));
            if close_tab {
                state.close_session("tab-1");
            } else {
                assert!(
                    stop_capture_core(&state, "tab-1", Some("run-2")),
                    "Stop must find the capture while the device opens"
                );
            }
            finish_open.notify_one();
        };
        let (result, ()) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(capture, stop)
        })
        .await
        .expect("a stopped capture must end");

        assert_eq!(result.unwrap_err(), CAPTURE_CANCELLED);
        assert!(captures.lock().unwrap().is_empty(), "nothing may be acquired");
        assert!(state.sessions.read().unwrap().is_empty());
        assert!(state.active_captures.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn trigger_timeout_reaches_the_driver_only_with_a_trigger() {
    for (trigger, expected) in [(true, Some(Value::from(0u64))), (false, None)] {
        let finish_open = Arc::new(tokio::sync::Notify::new());
        finish_open.notify_one();
        let captures = Arc::new(Mutex::new(Vec::new()));
        let mut drivers = DriverRegistry::default();
        drivers.register(SlowOpenDriver {
            opening: Arc::new(tokio::sync::Notify::new()),
            finish_open,
            captures: Arc::clone(&captures),
        });
        let state = DesktopState::with_drivers(drivers);
        let mut request = demo_request("tab-1", 100);
        request.device = "slow".into();
        request.trigger = trigger.then(|| TriggerSpec {
            stages: Vec::new(),
            pre_trigger_ratio: 0.1,
        });
        request.trigger_timeout_ms = Some(0);
        run_capture_core(&state, request, Arc::new(|_| {})).await.unwrap();
        let seen = captures.lock().unwrap();
        assert_eq!(seen[0].options.get("trigger_timeout_ms").cloned(), expected);
    }
}

#[test]
fn a_partly_loaded_file_is_never_a_save_target_for_its_session() {
    let state = DesktopState::new();
    let dir = temp_dir("partial_source");
    std::fs::create_dir(dir.join("sub")).unwrap();
    let source = dir.join("bench.sr");
    std::fs::write(&source, b"x").unwrap();
    state
        .protect_partial_source("tab-1", PartialSource::new(&source).unwrap())
        .unwrap();

    let mut aliases = vec![source.clone(), dir.join("sub").join("..").join("bench.sr")];
    #[cfg(unix)]
    {
        let link = dir.join("link.sr");
        std::os::unix::fs::symlink(&source, &link).unwrap();
        aliases.push(link);
    }
    let hard = dir.join("hard.sr");
    std::fs::hard_link(&source, &hard).unwrap();
    aliases.push(hard);
    let refuses = |alias: &Path| {
        let err = state.check_save_target("tab-1", alias, &[]).unwrap_err();
        assert!(err.starts_with(PARTIAL_SOURCE_PREFIX), "{err}");
    };
    aliases.iter().for_each(|alias| refuses(alias));
    state.check_save_target("tab-1", &dir.join("other.sr"), &[]).unwrap();
    state.check_save_target("tab-2", &source, &[]).unwrap();

    // Renaming the file while it is open does not make it safe to replace.
    let renamed = dir.join("renamed.sr");
    std::fs::rename(&source, &renamed).unwrap();
    refuses(&renamed);
    refuses(&source);
    state.close_session("tab-1");
    assert!(state.partial_sources.lock().unwrap().is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_file_saved_from_another_tab_is_not_a_save_target() {
    let state = DesktopState::new();
    let dir = temp_dir("shared_target");
    std::fs::create_dir(dir.join("sub")).unwrap();
    let saved = dir.join("bench.sr");
    std::fs::write(&saved, b"x").unwrap();
    let hard = dir.join("hard.sr");
    std::fs::hard_link(&saved, &hard).unwrap();
    let others = [saved.to_string_lossy().into_owned()];
    for alias in [&saved, &dir.join("sub").join("..").join("bench.sr"), &hard] {
        let err = state.check_save_target("tab-2", alias, &others).unwrap_err();
        assert!(err.starts_with(SHARED_TARGET_PREFIX), "{err}");
    }
    state.check_save_target("tab-2", &dir.join("new.sr"), &others).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn quitting_asks_only_about_unsaved_work_and_never_traps_the_user() {
    let guard = QuitGuard::default();
    let t0 = Instant::now();
    assert!(!guard.must_ask(t0), "nothing unsaved: close right away");

    guard.report(Some(true));
    assert!(guard.must_ask(t0));
    assert!(guard.must_ask(t0 + Duration::from_secs(1)));
    // The frontend never reacted: the next request goes through.
    assert!(!guard.must_ask(t0 + QUIT_ACK_TIMEOUT));

    // A frontend that shows its dialog keeps being asked, however late.
    guard.acknowledge();
    let later = t0 + Duration::from_secs(600);
    assert!(guard.must_ask(later));
    guard.acknowledge();
    assert!(guard.must_ask(later + Duration::from_secs(600)));

    // Only a UI that is there can say that backups are not needed any more.
    for (reported, settled) in [(Some(true), false), (Some(false), true), (None, false)] {
        guard.report(reported);
        assert_eq!(guard.settled.load(Ordering::Relaxed), settled, "{reported:?}");
    }
    assert!(!guard.must_ask(later), "nobody left to ask");
}

#[tokio::test]
async fn failed_first_capture_leaves_no_session_behind() {
    let state = DesktopState::new();
    let sink: CaptureProgressSink = Arc::new(|_| {});
    assert!(run_capture_core(&state, demo_request("tab-new", 0), sink)
        .await
        .is_err());
    assert!(state.sessions.read().unwrap().is_empty());
    assert!(state.active_captures.lock().unwrap().is_empty());
}

#[test]
fn live_acquisition_is_previewed_then_discarded_on_failure() {
    let state = DesktopState::new();
    state.insert_session("tab-1".into(), small_store(400)).unwrap();
    let committed = state.get_session("tab-1").unwrap();

    let live: SharedStore = Arc::new(RwLock::new(
        CaptureStore::with_default_channels(1_000_000, 2).unwrap(),
    ));
    let has_data = state.begin_live_capture("tab-1", Arc::clone(&live)).unwrap();

    // Armed but nothing acquired yet: the waveform still shows the previous capture.
    assert!(Arc::ptr_eq(&state.get_view_session("tab-1").unwrap(), &committed));
    // Decoders / save keep operating on the committed capture throughout.
    assert!(Arc::ptr_eq(&state.get_session("tab-1").unwrap(), &committed));

    // Samples arrive: live streaming preview switches to the new acquisition.
    live.write().unwrap().fill_range(0, 0, 64, true).unwrap();
    assert!(Arc::ptr_eq(&state.get_view_session("tab-1").unwrap(), &live));
    assert!(has_data.load(Ordering::Relaxed));

    // Drivers move the data out of the shared store while finalizing; the view must
    // not flip back to the old capture in that window.
    *live.write().unwrap() = CaptureStore::with_default_channels(1_000_000, 1).unwrap();
    assert!(Arc::ptr_eq(&state.get_view_session("tab-1").unwrap(), &live));
    assert!(Arc::ptr_eq(&state.get_session("tab-1").unwrap(), &committed));

    // The acquisition fails: previous capture is what the tab shows again.
    assert!(state.finish_live_capture("tab-1", &live, None).unwrap());
    assert!(Arc::ptr_eq(&state.get_view_session("tab-1").unwrap(), &committed));
    assert_eq!(committed.read().unwrap().sample_count(), 400);
}

#[test]
fn capture_finishing_after_close_does_not_resurrect_the_session() {
    let state = DesktopState::new();
    let live: SharedStore = Arc::new(RwLock::new(
        CaptureStore::with_default_channels(1_000_000, 2).unwrap(),
    ));
    state.begin_live_capture("tab-1", Arc::clone(&live)).unwrap();
    assert!(state.close_session("tab-1"));

    let committed = state
        .finish_live_capture("tab-1", &live, Some(small_store(400)))
        .unwrap();
    assert!(!committed);
    assert!(state.sessions.read().unwrap().is_empty());

    // A stale acquisition also cannot overwrite a newer one on the same session.
    let newer: SharedStore = Arc::new(RwLock::new(
        CaptureStore::with_default_channels(1_000_000, 2).unwrap(),
    ));
    state.begin_live_capture("tab-2", Arc::clone(&live)).unwrap();
    state.begin_live_capture("tab-2", Arc::clone(&newer)).unwrap();
    assert!(!state
        .finish_live_capture("tab-2", &live, Some(small_store(400)))
        .unwrap());
    assert!(state.get_session("tab-2").is_err());
    assert!(state
        .finish_live_capture("tab-2", &newer, Some(small_store(800)))
        .unwrap());
    assert_eq!(
        state.get_session("tab-2").unwrap().read().unwrap().sample_count(),
        800
    );
}

#[tokio::test]
async fn rename_channel_updates_committed_store_and_tolerates_missing_session() {
    let state = DesktopState::new();
    state.insert_session("tab-1".into(), small_store(400)).unwrap();
    rename_channel_core(&state, "tab-1".into(), 1, "SDA".into())
        .await
        .unwrap();
    assert_eq!(
        state.get_session("tab-1").unwrap().read().unwrap().channels()[1].name,
        "SDA"
    );
    // Out-of-range channel is a real error; an unknown session is not.
    assert!(rename_channel_core(&state, "tab-1".into(), 99, "X".into())
        .await
        .is_err());
    rename_channel_core(&state, "no-such-tab".into(), 0, "X".into())
        .await
        .unwrap();
}

// ------------------------------------------------------------------
// Path-restricted file commands
// ------------------------------------------------------------------

#[tokio::test]
async fn file_commands_reject_paths_the_user_did_not_pick() {
    let state = DesktopState::new();
    let dir = temp_dir("path_grants");
    let secret = dir.join("secret.txt");
    std::fs::write(&secret, "do not leak").unwrap();
    let secret_str = secret.to_string_lossy().into_owned();
    let fresh = dir.join("out.png");
    let fresh_str = fresh.to_string_lossy().into_owned();

    // Nothing was picked yet: every command refuses, and nothing is touched on disk.
    for err in [
        read_text_file_core(&state, &secret_str).unwrap_err(),
        write_text_file_core(&state, &secret_str, "overwritten").unwrap_err(),
        write_binary_file_core(&state, &fresh_str, &[1, 2, 3]).unwrap_err(),
        watch_js_file_core(
            &state,
            "tab-1".into(),
            "an-1".into(),
            &secret_str,
            Duration::from_millis(25),
            |_| {},
        )
        .unwrap_err(),
        read_text_file_core(&state, "relative/path.txt").unwrap_err(),
    ] {
        assert!(err.starts_with(PATH_NOT_ALLOWED_PREFIX), "unexpected error: {err}");
    }
    assert_eq!(std::fs::read_to_string(&secret).unwrap(), "do not leak");
    assert!(!fresh.exists());
    assert!(state.watchers.lock().unwrap().is_empty());

    // An open-dialog pick grants read only.
    state.grant_path(&secret, true, false);
    assert_eq!(read_text_file_core(&state, &secret_str).unwrap(), "do not leak");
    assert!(write_text_file_core(&state, &secret_str, "overwritten").is_err());
    assert_eq!(std::fs::read_to_string(&secret).unwrap(), "do not leak");

    // A save-dialog pick grants write to exactly that destination, even before it exists.
    state.grant_path(&fresh, false, true);
    write_binary_file_core(&state, &fresh_str, &[0x89, b'P', b'N', b'G']).unwrap();
    assert_eq!(std::fs::read(&fresh).unwrap(), vec![0x89, b'P', b'N', b'G']);
    assert!(read_text_file_core(&state, &fresh_str).is_err());
    let sibling = dir.join("other.png").to_string_lossy().into_owned();
    assert!(write_binary_file_core(&state, &sibling, &[1]).is_err());
    // `..` tricks resolve to the real target, which was never granted.
    let sneaky = dir
        .join("sub")
        .join("..")
        .join("other.png")
        .to_string_lossy()
        .into_owned();
    assert!(write_binary_file_core(&state, &sneaky, &[1]).is_err());

    // A watched file stays readable through its watch registration.
    let script = dir.join("decoder.js");
    std::fs::write(&script, "// v1").unwrap();
    let script_str = script.to_string_lossy().into_owned();
    state.grant_path(&script, true, false);
    let source = watch_js_file_core(
        &state,
        "tab-1".into(),
        "an-1".into(),
        &script_str,
        Duration::from_millis(25),
        |_| {},
    )
    .unwrap();
    assert_eq!(source, "// v1");
    state.path_grants.lock().unwrap().read.clear();
    assert_eq!(read_text_file_core(&state, &script_str).unwrap(), "// v1");
    state.close_session("tab-1");
    assert!(read_text_file_core(&state, &script_str).is_err());

    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn granted_path_swapped_for_a_symlink_is_refused() {
    let state = DesktopState::new();
    let dir = temp_dir("path_symlink");
    let secret = dir.join("secret.txt");
    std::fs::write(&secret, "do not leak").unwrap();
    let picked = dir.join("notes.js");
    std::fs::write(&picked, "// mine").unwrap();
    state.grant_path(&picked, true, true);
    let picked_str = picked.to_string_lossy().into_owned();
    assert_eq!(read_text_file_core(&state, &picked_str).unwrap(), "// mine");

    std::fs::remove_file(&picked).unwrap();
    std::os::unix::fs::symlink(&secret, &picked).unwrap();
    assert!(read_text_file_core(&state, &picked_str).is_err());
    assert!(write_text_file_core(&state, &picked_str, "pwned").is_err());
    assert_eq!(std::fs::read_to_string(&secret).unwrap(), "do not leak");
    let _ = std::fs::remove_dir_all(&dir);
}

// ------------------------------------------------------------------
// Parent-chain script decoding
// ------------------------------------------------------------------

const TMP102_HLA: &str = include_str!("../../../../examples/decoders/tmp102_hla.js");

/// Raw JS protocol decoder: one frame per pulse on `sig`.
const EDGE_PROTOCOL: &str = r#"
const meta = {
  id: "edge-proto",
  name: "Edge Protocol",
  kind: "protocol",
  channels: [{ id: "sig", name: "Signal", required: true }]
};
function decode(ctx) {
  const edges = ctx.edges("sig");
  for (let i = 0; i + 1 < edges.length && i < 40; i++) {
ctx.emit({ start: edges[i].sample, end: edges[i + 1].sample, type: "pulse", label: "p" + i });
  }
}
"#;

/// HLA whose `meta.input_decoder` names a native decoder that is deliberately *not*
/// the parent the UI stacked it on.
const SUMMARY_HLA: &str = r#"
const meta = { id: "summary-hla", name: "Summary", kind: "hla", input_decoder: "uart" };
function decode(ctx) {
  if (ctx.frames.length === 0) return;
  const first = ctx.frames[0];
  const last = ctx.frames[ctx.frames.length - 1];
  ctx.emit({
start: first.start_sample,
end: last.end_sample,
type: "summary",
label: ctx.frames.length + "x " + first.frame_type
  });
}
"#;

/// HLA stacked on another HLA.
const RELABEL_HLA: &str = r#"
const meta = { id: "relabel-hla", name: "Relabel", kind: "hla", input_decoder: "summary-hla" };
function decode(ctx) {
  for (const f of ctx.frames) {
ctx.emit({ start: f.start_sample, end: f.end_sample, type: "relabel", label: "[" + f.label + "]" });
  }
}
"#;

async fn demo_store() -> CaptureStore {
    let state = DesktopState::new();
    let mut dev = state.drivers.open_device("demo").await.unwrap();
    let mut store = dev.capture(&CaptureConfig::default()).await.unwrap();
    store.build_pyramids();
    store
}

fn channel_map(pairs: &[(&str, usize)]) -> BTreeMap<String, usize> {
    pairs.iter().map(|(k, v)| (k.to_string(), *v)).collect()
}

fn native_node(analyzer_id: &str, decoder_id: &str, channels: &[(&str, usize)]) -> UpstreamNode {
    UpstreamNode {
        analyzer_id: analyzer_id.to_string(),
        kind: UpstreamKind::Native,
        decoder_id: Some(decoder_id.to_string()),
        source: None,
        channels: channel_map(channels),
        options: BTreeMap::new(),
        parent: None,
    }
}

fn script_node(
    analyzer_id: &str,
    source: &str,
    channels: &[(&str, usize)],
    parent: Option<UpstreamNode>,
) -> UpstreamNode {
    UpstreamNode {
        analyzer_id: analyzer_id.to_string(),
        kind: UpstreamKind::Script,
        decoder_id: None,
        source: Some(source.to_string()),
        channels: channel_map(channels),
        options: BTreeMap::new(),
        parent: parent.map(Box::new),
    }
}

fn script_request(analyzer_id: &str, source: &str, parent: Option<UpstreamNode>) -> ScriptDecodeRequest {
    ScriptDecodeRequest {
        session_id: "tab-1".to_string(),
        analyzer_id: analyzer_id.to_string(),
        source: source.to_string(),
        channels: BTreeMap::new(),
        options: BTreeMap::new(),
        parent,
    }
}

#[tokio::test]
async fn hla_runs_on_the_native_parent_and_reuses_its_cached_frames() {
    let store = demo_store().await;
    let decoders = bus_badger_decoders::default_registry();
    let cache = Mutex::new(FrameCache::default());
    let i2c_channels = channel_map(&[("scl", 5), ("sda", 6)]);

    // The UI decodes the native parent first; that result lands in the cache.
    let native = run_native_decoder_core(
        &store,
        &decoders,
        &cache,
        "i2c",
        i2c_channels.clone(),
        BTreeMap::new(),
        None,
        DESKTOP_MAX_DECODE_FRAMES,
    )
    .unwrap();
    assert!(!native.frames.is_empty());
    assert!(!native.truncated);
    assert!(!native.cancelled);
    assert_eq!(cache.lock().unwrap().len(), 1);

    let parent = native_node("an-i2c", "i2c", &[("scl", 5), ("sda", 6)]);
    let (res, compiled) = run_script_decoder_core(
        &store,
        &decoders,
        &cache,
        &script_request("an-tmp102", TMP102_HLA, Some(parent.clone())),
    );
    assert!(res.ok, "diagnostic: {:?}", res.diagnostic);
    assert!(compiled.is_some());
    assert_eq!(res.upstream_frame_count, native.frames.len());
    assert!(res.frames.iter().any(|f| f.frame_type == "temperature"));
    // Only the HLA's own output was added: the parent was not decoded a second time.
    assert_eq!(cache.lock().unwrap().len(), 2);

    // Proof of reuse: swap the cached parent output for a sentinel and the HLA sees it.
    let sentinel = Arc::new(vec![
        DecodedFrame::new(10, 20, "address", "sentinel"),
        DecodedFrame::new(20, 30, "stop", "sentinel"),
    ]);
    cache.lock().unwrap().insert(upstream_key(&parent), sentinel);
    let (res2, _) = run_script_decoder_core(
        &store,
        &decoders,
        &cache,
        &script_request("an-tmp102", TMP102_HLA, Some(parent)),
    );
    assert!(res2.ok);
    assert_eq!(res2.upstream_frame_count, 2);

    // A native run with different pins is a different recipe and is decoded for real.
    let other = run_native_decoder_core(
        &store,
        &decoders,
        &cache,
        "i2c",
        channel_map(&[("scl", 6), ("sda", 5)]),
        BTreeMap::new(),
        None,
        DESKTOP_MAX_DECODE_FRAMES,
    );
    if let Ok(other) = other {
        assert!(other.frames.iter().all(|f| f.label != "sentinel"));
    }
}

#[tokio::test]
async fn hla_runs_on_a_js_protocol_parent_not_on_meta_input_decoder() {
    let store = demo_store().await;
    let decoders = bus_badger_decoders::default_registry();
    let cache = Mutex::new(FrameCache::default());

    // SUMMARY_HLA's meta names native "uart", but the UI stacked it on a JS protocol
    // decoder. The old backend re-decoded "uart" with empty pins and fed it nothing.
    let parent = script_node("an-edges", EDGE_PROTOCOL, &[("sig", 1)], None);
    let (res, _) = run_script_decoder_core(
        &store,
        &decoders,
        &cache,
        &script_request("an-summary", SUMMARY_HLA, Some(parent)),
    );
    assert!(res.ok, "diagnostic: {:?}", res.diagnostic);
    assert!(res.upstream_frame_count > 0);
    assert_eq!(res.frames.len(), 1);
    assert_eq!(
        res.frames[0].label,
        format!("{}x pulse", res.upstream_frame_count)
    );

    // With no parent configured the script gets no upstream frames at all.
    let (orphan, _) = run_script_decoder_core(
        &store,
        &decoders,
        &cache,
        &script_request("an-summary", SUMMARY_HLA, None),
    );
    assert!(orphan.ok);
    assert_eq!(orphan.upstream_frame_count, 0);
    assert!(orphan.frames.is_empty());
}

#[tokio::test]
async fn hla_stacks_on_another_hla_through_the_full_chain() {
    let store = demo_store().await;
    let decoders = bus_badger_decoders::default_registry();
    let cache = Mutex::new(FrameCache::default());

    let edges = script_node("an-edges", EDGE_PROTOCOL, &[("sig", 1)], None);
    let summary = script_node("an-summary", SUMMARY_HLA, &[], Some(edges));
    // Cold cache: the whole chain (protocol -> HLA -> HLA) is executed by the backend.
    let (res, _) = run_script_decoder_core(
        &store,
        &decoders,
        &cache,
        &script_request("an-relabel", RELABEL_HLA, Some(summary.clone())),
    );
    assert!(res.ok, "diagnostic: {:?}", res.diagnostic);
    assert_eq!(res.upstream_frame_count, 1);
    assert_eq!(res.frames.len(), 1);
    assert!(res.frames[0].label.starts_with('[') && res.frames[0].label.ends_with("x pulse]"));
    // edges + summary + relabel
    assert_eq!(cache.lock().unwrap().len(), 3);

    // Editing the grandparent's pins changes every recipe key below it.
    let edges_moved = script_node("an-edges", EDGE_PROTOCOL, &[("sig", 2)], None);
    let summary_moved = script_node("an-summary", SUMMARY_HLA, &[], Some(edges_moved));
    assert_ne!(upstream_key(&summary), upstream_key(&summary_moved));
}

#[tokio::test]
async fn stacking_cycles_and_broken_parents_become_diagnostics() {
    let store = demo_store().await;
    let decoders = bus_badger_decoders::default_registry();
    let cache = Mutex::new(FrameCache::default());

    // an-a -> an-b -> an-a
    let loop_back = script_node("an-a", SUMMARY_HLA, &[], None);
    let b = script_node("an-b", SUMMARY_HLA, &[], Some(loop_back));
    let (res, compiled) = run_script_decoder_core(
        &store,
        &decoders,
        &cache,
        &script_request("an-a", SUMMARY_HLA, Some(b)),
    );
    assert!(!res.ok);
    assert!(compiled.is_none());
    let diag = res.diagnostic.unwrap();
    assert_eq!(diag.kind, "stacking");
    assert!(diag.message.contains("cycle"), "{}", diag.message);
    assert_eq!(cache.lock().unwrap().len(), 0, "nothing runs for a cyclic stack");

    // Absurdly deep stacks are refused up front as well.
    let mut deep = script_node("an-0", EDGE_PROTOCOL, &[("sig", 1)], None);
    for i in 1..=MAX_CHAIN_DEPTH {
        deep = script_node(&format!("an-{i}"), SUMMARY_HLA, &[], Some(deep));
    }
    let (res, _) = run_script_decoder_core(
        &store,
        &decoders,
        &cache,
        &script_request("an-top", SUMMARY_HLA, Some(deep)),
    );
    assert_eq!(res.diagnostic.unwrap().kind, "stacking");

    // A parent that cannot run is reported against the child instead of feeding it nothing.
    let broken = script_node("an-broken", "this is not javascript (", &[], None);
    let (res, _) = run_script_decoder_core(
        &store,
        &decoders,
        &cache,
        &script_request("an-child", SUMMARY_HLA, Some(broken)),
    );
    assert!(!res.ok);
    let diag = res.diagnostic.unwrap();
    assert_eq!(diag.kind, "upstream");
    assert!(diag.message.contains("an-broken"), "{}", diag.message);

    let unknown = native_node("an-x", "no-such-decoder", &[]);
    let (res, _) = run_script_decoder_core(
        &store,
        &decoders,
        &cache,
        &script_request("an-child", SUMMARY_HLA, Some(unknown)),
    );
    assert_eq!(res.diagnostic.unwrap().kind, "upstream");
}

#[test]
fn activity_self_test_event_is_not_disguised_as_a_real_tool_call() {
    let event = build_activity_self_test_event();
    assert_eq!(event.tool, ACTIVITY_SELF_TEST_TOOL);
    assert_ne!(event.tool, "get_capture_info");
    assert!(event.summary.contains("not an agent tool call"));
    assert_eq!(event.jump_sample, None);
    assert_eq!(event.script_id, None);
}

#[test]
fn frame_cache_evicts_oldest_entries_and_skips_oversized_results() {
    let mut cache = FrameCache::default();
    let frames = |n: usize| {
        Arc::new(
            (0..n as u64)
                .map(|i| DecodedFrame::new(i, i + 1, "x", "x"))
                .collect::<Vec<_>>(),
        )
    };
    cache.insert("a".into(), frames(10));
    cache.insert("b".into(), frames(10));
    assert_eq!(cache.len(), 2);
    // Re-inserting a key replaces it without double counting.
    cache.insert("a".into(), frames(20));
    assert_eq!(cache.total_frames, 30);
    // Force the budget: the oldest entry ("b") goes first.
    cache.total_frames = FRAME_CACHE_MAX_FRAMES;
    cache.insert("c".into(), frames(5));
    assert!(cache.get("b").is_none());
    assert!(cache.get("c").is_some());
}

#[test]
fn pack_bins_batch_encodes_multiple_channels_compactly() {
    let mut store = CaptureStore::new(
        1_000_000,
        vec![
            bus_badger_core::ChannelInfo::new(0, "CH0"),
            bus_badger_core::ChannelInfo::new(1, "CH1"),
        ],
    )
    .unwrap();
    for (i, &word) in [0x01u8, 0x02, 0x03, 0x00].iter().enumerate() {
        store.set_sample(0, i as u64, (word & 1) != 0).unwrap();
        store.set_sample(1, i as u64, (word & 2) != 0).unwrap();
    }
    store.build_pyramids();

    let bytes = pack_bins_batch(&store, &[0, 1], 0, 4, 64).unwrap();
    // Header: 4 bytes channel count + 2 * (8 bytes ch/len + 4 * 4 bytes bins) = 52 bytes
    assert_eq!(bytes.len(), 4 + 2 * (8 + 4 * 4));
    assert_eq!(u32::from_le_bytes(bytes[0..4].try_into().unwrap()), 2);
    assert_eq!(u32::from_le_bytes(bytes[4..8].try_into().unwrap()), 0);
    assert_eq!(u32::from_le_bytes(bytes[8..12].try_into().unwrap()), 4);
    assert_eq!(u32::from_le_bytes(bytes[28..32].try_into().unwrap()), 1);
    assert_eq!(u32::from_le_bytes(bytes[32..36].try_into().unwrap()), 4);
}

fn nearest_edge_store() -> CaptureStore {
    let mut store = CaptureStore::new(
        1_000_000,
        vec![
            bus_badger_core::ChannelInfo::new(0, "CH0"),
            bus_badger_core::ChannelInfo::new(1, "CH1"),
        ],
    )
    .unwrap();
    // CH0 edges: 50 (level 1), 100 (level 0)
    store.fill_range(0, 0, 200, false).unwrap();
    store.fill_range(0, 50, 100, true).unwrap();
    // CH1 edges: 80 (level 1), 130 (level 0)
    store.fill_range(1, 0, 200, false).unwrap();
    store.fill_range(1, 80, 130, true).unwrap();
    store.build_pyramids();
    store
}

#[test]
fn find_nearest_edge_single_channel_picks_nearest_prev_or_next() {
    let store = nearest_edge_store();
    // Closer to the previous edge (50) than the next edge (100).
    assert_eq!(
        find_nearest_edge_in_store(&store, &[0], 70, 100),
        Some(NearestEdgeResult {
            channel: 0,
            sample: 50,
            level: 1,
        })
    );
    // Closer to the next edge (100) than the previous edge (50).
    assert_eq!(
        find_nearest_edge_in_store(&store, &[0], 85, 100),
        Some(NearestEdgeResult {
            channel: 0,
            sample: 100,
            level: 0,
        })
    );
    // Equidistant: the tiebreaker prefers the higher sample.
    assert_eq!(
        find_nearest_edge_in_store(&store, &[0], 75, 100),
        Some(NearestEdgeResult {
            channel: 0,
            sample: 100,
            level: 0,
        })
    );
}

#[test]
fn find_nearest_edge_multi_channel_picks_closest_across_channels() {
    let store = nearest_edge_store();
    // CH0's nearest is 50 (dist 20); CH1's next edge 80 is dist 10.
    assert_eq!(
        find_nearest_edge_in_store(&store, &[0, 1], 70, 100),
        Some(NearestEdgeResult {
            channel: 1,
            sample: 80,
            level: 1,
        })
    );
}

#[test]
fn find_nearest_edge_exact_hit_on_edge_sample() {
    let store = nearest_edge_store();
    assert_eq!(
        find_nearest_edge_in_store(&store, &[0, 1], 80, 0),
        Some(NearestEdgeResult {
            channel: 1,
            sample: 80,
            level: 1,
        })
    );
}

#[test]
fn find_nearest_edge_out_of_tolerance_returns_none() {
    let store = nearest_edge_store();
    // Both CH0 edges (50, 100) lie outside [60, 80].
    assert_eq!(find_nearest_edge_in_store(&store, &[0], 70, 10), None);
    // No edge within tolerance of the tail, and no next edge exists.
    assert_eq!(find_nearest_edge_in_store(&store, &[0, 1], 180, 10), None);
}

#[test]
fn find_nearest_edge_skips_out_of_range_channel() {
    let store = nearest_edge_store();
    assert_eq!(find_nearest_edge_in_store(&store, &[99], 70, 100), None);
    // Out-of-range channels are skipped; valid ones still resolve.
    assert_eq!(
        find_nearest_edge_in_store(&store, &[99, 0], 70, 100),
        Some(NearestEdgeResult {
            channel: 0,
            sample: 50,
            level: 1,
        })
    );
}

#[tokio::test]
async fn run_native_decoder_core_respects_max_frames_without_caching() {
    let store = demo_store().await;
    let decoders = bus_badger_decoders::default_registry();
    let cache = Mutex::new(FrameCache::default());
    let res = run_native_decoder_core(
        &store,
        &decoders,
        &cache,
        "i2c",
        channel_map(&[("scl", 5), ("sda", 6)]),
        BTreeMap::new(),
        None,
        3,
    )
    .unwrap();
    assert_eq!(res.frames.len(), 3);
    assert!(res.truncated);
    assert_eq!(res.stop_reason, Some("frame_limit"));
    assert!(!res.cancelled);
    assert_eq!(res.max_frames, 3);
    assert_eq!(cache.lock().unwrap().len(), 0, "truncated result must not be cached");
}

#[tokio::test]
async fn run_native_decoder_core_respects_cancel_flag_without_caching() {
    let store = demo_store().await;
    let decoders = bus_badger_decoders::default_registry();
    let cache = Mutex::new(FrameCache::default());
    let flag = AtomicBool::new(true);
    let res = run_native_decoder_core(
        &store,
        &decoders,
        &cache,
        "i2c",
        channel_map(&[("scl", 5), ("sda", 6)]),
        BTreeMap::new(),
        Some(&flag),
        DESKTOP_MAX_DECODE_FRAMES,
    )
    .unwrap();
    assert!(res.frames.is_empty());
    assert!(res.truncated);
    assert_eq!(res.stop_reason, Some("cancelled"));
    assert!(res.cancelled);
    assert_eq!(cache.lock().unwrap().len(), 0, "cancelled result must not be cached");
}

#[test]
fn begin_decode_supersedes_previous_and_close_session_cancels_tab_decodes() {
    let state = DesktopState::new();
    state.insert_session("tab-1".into(), small_store(100)).unwrap();
    state.insert_session("tab-2".into(), small_store(100)).unwrap();

    let first = state.begin_decode("tab-1", "an-1");
    let second = state.begin_decode("tab-1", "an-1");
    assert!(first.load(Ordering::Relaxed), "superseded decode must be cancelled");
    assert!(!second.load(Ordering::Relaxed));

    // Finishing the stale token must not clear the newer entry.
    state.finish_decode("tab-1", "an-1", &first);
    assert_eq!(state.active_decodes.lock().unwrap().len(), 1);

    let other_tab = state.begin_decode("tab-2", "an-1");
    assert_eq!(state.cancel_decode("tab-1", Some("missing")), 0);
    assert!(state.close_session("tab-1"));
    assert!(second.load(Ordering::Relaxed), "close_session must cancel tab decodes");
    assert!(!other_tab.load(Ordering::Relaxed), "other tab's decode must be untouched");
    state.finish_decode("tab-2", "an-1", &other_tab);
}

#[test]
fn can_inspection_passes_wire_detail_through_without_retaining_it() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../crates/decoders/tests/fixtures/can/can_fd_std_brs_8.sr");
    let (store, _) = load_sr_with_session(&path).unwrap();
    let decoders = bus_badger_decoders::default_registry();
    let cache = Mutex::new(FrameCache::default());
    let res = run_native_decoder_core(
        &store,
        &decoders,
        &cache,
        "can",
        channel_map(&[("rx", 0)]),
        BTreeMap::from([
            ("bitrate".into(), Value::from(1_000_000)),
            ("detail".into(), Value::from("bits")),
        ]),
        None,
        DESKTOP_MAX_DECODE_FRAMES,
    )
    .unwrap();
    assert_eq!(res.frames.len(), 1);
    let frames = serde_json::to_value(&res.frames).unwrap();
    assert_eq!(frames[0]["fields"]["crc"], 0x1b77f);
    let trace = &frames[0]["fields"]["can_trace"];
    assert_eq!(trace["fields"][0]["name"], "SOF");
    assert!(trace["bits"]["samples"].as_array().unwrap().len() > 100);
    assert_eq!(cache.lock().unwrap().len(), 0);
}

#[test]
fn selected_can_trace_is_anchored_to_the_requested_frame() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../crates/decoders/tests/fixtures/can/can_fd_std_brs_8.sr");
    let (store, _) = load_sr_with_session(&path).unwrap();
    let decoders = bus_badger_decoders::default_registry();
    let inspect = |start| {
        crate::decode::inspect_can_frame_core(
            &store,
            &decoders,
            channel_map(&[("rx", 0)]),
            BTreeMap::from([("bitrate".into(), Value::from(1_000_000))]),
            start,
            9031,
        )
        .unwrap()
    };
    assert!(inspect(1014).unwrap()["bits"]["values"].is_string());
    assert!(inspect(1015).is_none());
}

#[test]
fn uart_inspection_uses_resolved_baud_and_recovers_omitted_detail() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../crates/decoders/tests/fixtures/uart/trekstor_ebr30_a_uart.sr");
    let (store, _) = load_sr_with_session(&path).unwrap();
    let decoders = bus_badger_decoders::default_registry();
    let cache = Mutex::new(FrameCache::default());
    let mut options = BTreeMap::from([
        ("auto_baud".into(), Value::from(true)),
        ("detail".into(), Value::from("bits")),
    ]);
    let result = run_native_decoder_core(&store, &decoders, &cache, "uart",
        channel_map(&[("rx", 1)]), options.clone(), None, 520).unwrap();
    assert_eq!(cache.lock().unwrap().len(), 0);
    let frames = serde_json::to_value(&result.frames).unwrap();
    let frame = &frames[515];
    assert_eq!(frame["fields"]["uart_trace_omitted"], true);
    options.insert("baud".into(), frame["fields"]["baud"].clone());
    let detail = crate::decode::inspect_uart_frame_core(&store, &decoders, 1, options,
        frame["start_sample"].as_u64().unwrap(), frame["end_sample"].as_u64().unwrap())
        .unwrap().unwrap();
    assert_eq!(detail["value"], frame["fields"]["value"]);
    assert_eq!(detail["uart_trace"]["bits"][9]["name"], "Stop");
}

#[test]
fn uart_inspection_preserves_stop_after_a_late_glitch() {
    let mut store = bus_badger_core::CaptureStore::with_default_channels(1_000_000, 1).unwrap();
    store.fill_range(0, 0, 400, true).unwrap();
    for start in (100..280).step_by(40) {
        store.fill_range(0, start, start + 20, false).unwrap();
    }
    store.fill_range(0, 294, 296, false).unwrap();
    let fields = crate::decode::inspect_uart_frame_core(
        &store, &bus_badger_decoders::default_registry(), 0,
        BTreeMap::from([("baud".into(), Value::from(50_000))]), 100, 300,
    ).unwrap().unwrap();
    assert_eq!(fields["value"], 0x55);
    assert_eq!(fields["uart_trace"]["bits"][9]["end_sample"], 300);
}

#[test]
fn clocked_traces_stay_out_of_desktop_cache() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../crates/decoders/tests/fixtures/i2c/bh1750_hresolutionmode.sr");
    let (store, _) = load_sr_with_session(&path).unwrap();
    let decoders = bus_badger_decoders::default_registry();
    let cache = Mutex::new(FrameCache::default());
    let result = run_native_decoder_core(&store, &decoders, &cache, "i2c",
        channel_map(&[("scl", 0), ("sda", 1)]),
        BTreeMap::from([("detail".into(),Value::from("bits"))]), None, 500).unwrap();
    assert_eq!(result.frames[1].fields["clock_trace"]["bits"][8]["sample"], 1047);
    assert_eq!(cache.lock().unwrap().len(), 0);
}

#[test]
fn selected_clocked_word_replays_only_its_wire_bits() {
    let decoders = bus_badger_decoders::default_registry();
    for (decoder, path, channels, anchor, start, end, n) in [
        ("i2c", "i2c/bh1750_hresolutionmode.sr", channel_map(&[("scl", 0), ("sda", 1)]),
         1000, 1055, 1096, 9),
        ("spi", "spi/spi-count-lsb.sr", channel_map(&[("clk", 0), ("mosi", 2), ("cs", 1)]),
         9, 9, 40, 8),
        // An incomplete word is replayed up to the original boundary.
        ("spi", "spi/spi-count-lsb.sr", channel_map(&[("clk", 0), ("mosi", 2), ("cs", 1)]),
         9, 9, 21, 3),
    ] {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../crates/decoders/tests/fixtures").join(path);
        let (store, _) = load_sr_with_session(&path).unwrap();
        let inspect = |s| crate::decode::inspect_clock_frame_core(
            &store, &decoders, decoder, channels.clone(), BTreeMap::new(), (anchor, s, end)
        ).unwrap();
        let trace = inspect(start).unwrap();
        assert_eq!(trace["bits"].as_array().unwrap().len(), n);
        assert_eq!(trace["bits"][0]["sample"], start);
        assert!(trace["bits"][n-1]["sample"].as_u64().unwrap() < end);
        assert!(inspect(start+1).is_none());
    }
}

#[test]
fn selected_spi_word_replays_short_pulses_on_both_outer_edges() {
    let mut store = bus_badger_core::CaptureStore::with_default_channels(1_000_000, 3).unwrap();
    let mut samples = vec![4, 0];
    samples.extend([1, 0].repeat(8));
    samples.push(4);
    store.push_interleaved_bytes(&samples, 1);
    let decoders = bus_badger_decoders::default_registry();
    for phase in [0, 1] {
        let start = 2 + phase;
        let trace = crate::decode::inspect_clock_frame_core(&store, &decoders, "spi",
            channel_map(&[("clk",0),("mosi",1),("cs",2)]),
            BTreeMap::from([("cpha".into(), Value::from(phase))]), (start, start, start+15)
        ).unwrap().unwrap();
        let pulses = trace["pulses"].as_array().unwrap();
        assert_eq!(pulses.len(), 15);
        assert_eq!(pulses[0]["sample"], 2);
        assert_eq!(pulses[14]["sample"], 16);
    }
}

#[test]
fn selected_swd_and_onewire_replay_match_the_original_samples() {
    let decoders = bus_badger_decoders::default_registry();
    for (decoder, path, channels) in [
        ("swd", "swd/ftdi_init_write_0xabbabeeb.sr", channel_map(&[("swclk", 0), ("swdio", 1)])),
        ("onewire", "onewire/ds18b20.sr", channel_map(&[("owr", 0)])),
    ] {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../crates/decoders/tests/fixtures").join(path);
        let (store, _) = load_sr_with_session(&path).unwrap();
        let cache = Mutex::new(FrameCache::default());
        let result = run_native_decoder_core(&store, &decoders, &cache, decoder, channels.clone(),
            BTreeMap::from([("detail".into(), Value::from("bits"))]), None, 500).unwrap();
        let mut anchor = 0;
        let mut count = 0;
        for frame in result.frames.iter() {
            if decoder == "onewire" || frame.frame_type == "request" { anchor = frame.start_sample; }
            if let Some(trace) = frame.fields.get("clock_trace") {
                let replay = crate::decode::inspect_clock_frame_core(&store, &decoders, decoder,
                    channels.clone(), BTreeMap::new(), (anchor, frame.start_sample, frame.end_sample)).unwrap();
                assert_eq!(replay.as_ref(), Some(trace), "{decoder} @{}", frame.start_sample);
                count += 1;
            }
        }
        assert!(count > 90);
    }
}
