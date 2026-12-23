//! `doctor` must report what the drivers actually found: scan failures, host prerequisites
//! and per-device access problems, each with a specific fix, and an honest `ok`.

use async_trait::async_trait;
use bus_badger_core::CaptureStore;
use bus_badger_driver_api::{
    AccessStatus, CaptureConfig, DeviceCapabilities, DeviceDiagnostic, DeviceInfo,
    DiagnosticCheck, DriverError, DriverRegistry, LogicDevice, LogicDriver, Result,
    TriggerCapabilities,
};
use bus_badger_mcp::{handle_raw_line, SessionEngine};
use serde_json::{json, Value};

fn device(driver_id: &str, id: &str) -> DeviceInfo {
    DeviceInfo {
        id: id.into(),
        driver_id: driver_id.into(),
        vendor: "Test".into(),
        model: format!("{driver_id} analyzer"),
        serial: None,
        usb_vid_pid: Some("1234:5678".into()),
        capabilities: DeviceCapabilities {
            max_channels: 8,
            presets: vec![],
            voltage_threshold: None,
            supports_rle: false,
            supports_external_clock: false,
            supports_glitch_filter: false,
            triggers: TriggerCapabilities {
                hardware_triggers: false,
                max_stages: 0,
                supports_pre_trigger_ratio: false,
                software_triggers: false,
            },
        },
    }
}

/// A driver whose every observable behaviour is scripted.
struct ScriptedDriver {
    id: &'static str,
    scan: std::result::Result<Vec<DeviceInfo>, &'static str>,
    /// Probe verdict per device id; devices not listed probe `Ok`.
    probes: Vec<(&'static str, AccessStatus, &'static str, &'static str)>,
    checks: Vec<DiagnosticCheck>,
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
        "scripted test driver"
    }
    async fn scan(&self) -> Result<Vec<DeviceInfo>> {
        match &self.scan {
            Ok(devices) => Ok(devices.clone()),
            Err(msg) => Err(DriverError::Hardware((*msg).to_string())),
        }
    }
    async fn open(&self, device_id: &str) -> Result<Box<dyn LogicDevice>> {
        Err(DriverError::DeviceNotFound(device_id.to_string()))
    }
    async fn probe_access(&self, device: &DeviceInfo) -> DeviceDiagnostic {
        match self.probes.iter().find(|(id, ..)| *id == device.id) {
            Some((_, status, detail, fix)) => {
                DeviceDiagnostic::failed(device, *status, *detail, *fix)
            }
            None => DeviceDiagnostic::ok(device, "opened and claimed"),
        }
    }
    fn host_checks(&self) -> Vec<DiagnosticCheck> {
        self.checks.clone()
    }
}

#[allow(dead_code)]
struct Unused;
#[async_trait]
impl LogicDevice for Unused {
    fn info(&self) -> &DeviceInfo {
        unreachable!()
    }
    async fn capture(&mut self, _: &CaptureConfig) -> Result<CaptureStore> {
        unreachable!()
    }
}

fn engine_with(drivers: Vec<ScriptedDriver>) -> SessionEngine {
    let mut registry = DriverRegistry::new();
    for d in drivers {
        registry.register(d);
    }
    SessionEngine::new(registry, bus_badger_decoders::default_registry())
}

fn healthy(id: &'static str, device_id: &'static str) -> ScriptedDriver {
    ScriptedDriver {
        id,
        scan: Ok(vec![device(id, device_id)]),
        probes: vec![],
        checks: vec![DiagnosticCheck {
            id: "blob".into(),
            ok: true,
            detail: "blob present".into(),
            fix: None,
        }],
    }
}

async fn mcp_doctor(engine: &mut SessionEngine) -> Value {
    let req = json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": { "name": "doctor", "arguments": {} }
    });
    let resp = handle_raw_line(engine, &req.to_string()).await.unwrap();
    assert_eq!(resp["result"]["isError"], json!(false), "{resp}");
    serde_json::from_str(resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
}

#[tokio::test]
async fn doctor_is_ok_only_when_every_driver_and_device_checks_out() {
    let mut engine = engine_with(vec![healthy("alpha", "alpha:1"), healthy("beta", "beta:1")]);
    let report = mcp_doctor(&mut engine).await;
    assert_eq!(report["ok"], json!(true));
    assert_eq!(report["scan_errors"], json!([]));
    assert_eq!(report["issues"], json!([]));
    let checks = report["device_checks"].as_array().unwrap();
    assert_eq!(checks.len(), 2);
    assert!(checks.iter().all(|c| c["status"] == "ok"));
    // Pre-existing fields are still present for older consumers.
    for key in [
        "os",
        "arch",
        "allow_live_hardware_capture",
        "drivers",
        "native_decoders",
        "script_decoders",
        "dslogic_bitstreams",
        "fx2lafw_profiles",
        "detected_devices",
        "usb_hint",
    ] {
        assert!(report.get(key).is_some(), "legacy doctor field `{key}` is missing");
    }
}

#[tokio::test]
async fn doctor_surfaces_scan_errors_instead_of_reporting_no_devices() {
    let mut engine = engine_with(vec![
        ScriptedDriver {
            id: "broken",
            scan: Err("USB device enumeration failed: /sys/bus/usb/devices/ not found"),
            probes: vec![],
            checks: vec![],
        },
        healthy("alpha", "alpha:1"),
    ]);
    let report = mcp_doctor(&mut engine).await;

    // A driver that cannot even enumerate is a failure, not an empty device list.
    assert_eq!(report["ok"], json!(false));
    let errs = report["scan_errors"].as_array().unwrap();
    assert_eq!(errs.len(), 1);
    assert_eq!(errs[0]["driver_id"], "broken");
    assert!(errs[0]["error"].as_str().unwrap().contains("/sys/bus/usb/devices/ not found"));
    // The healthy driver's device is still reported.
    assert_eq!(report["detected_devices"].as_array().unwrap().len(), 1);
    assert_eq!(report["device_checks"][0]["device_id"], "alpha:1");
    let issue = &report["issues"][0];
    assert_eq!(issue["kind"], "scan_error");
    assert_eq!(issue["driver_id"], "broken");
    assert!(issue["fix"].as_str().is_some_and(|f| !f.is_empty()));
}

#[tokio::test]
async fn doctor_classifies_each_device_with_its_own_fix() {
    let mut engine = engine_with(vec![ScriptedDriver {
        id: "usb",
        scan: Ok(vec![
            device("usb", "usb:ok"),
            device("usb", "usb:denied"),
            device("usb", "usb:busy"),
            device("usb", "usb:zadig"),
            device("usb", "usb:nofw"),
            device("usb", "usb:weird"),
        ]),
        probes: vec![
            ("usb:denied", AccessStatus::PermissionDenied, "EACCES", "install udev rules"),
            ("usb:busy", AccessStatus::Busy, "claimed elsewhere", "close the other app"),
            ("usb:zadig", AccessStatus::WrongOsDriver, "libusbK bound", "bind WinUSB"),
            ("usb:nofw", AccessStatus::FirmwareMissing, "no firmware", "install firmware"),
            ("usb:weird", AccessStatus::Other, "pipe error", "replug"),
        ],
        checks: vec![],
    }]);
    let report = mcp_doctor(&mut engine).await;
    assert_eq!(report["ok"], json!(false));

    let by_id = |id: &str| -> Value {
        report["device_checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["device_id"] == id)
            .unwrap_or_else(|| panic!("no device check for {id}"))
            .clone()
    };
    assert_eq!(by_id("usb:ok")["status"], "ok");
    assert!(by_id("usb:ok").get("fix").is_none());
    for (id, status, fix) in [
        ("usb:denied", "permission_denied", "install udev rules"),
        ("usb:busy", "busy", "close the other app"),
        ("usb:zadig", "wrong_os_driver", "bind WinUSB"),
        ("usb:nofw", "firmware_missing", "install firmware"),
        ("usb:weird", "other", "replug"),
    ] {
        let check = by_id(id);
        assert_eq!(check["status"], status, "{id}");
        assert_eq!(check["fix"], fix, "{id}");
    }

    // One issue per failing device, carrying that device's own fix.
    let issues = report["issues"].as_array().unwrap();
    assert_eq!(issues.len(), 5);
    let busy = issues.iter().find(|i| i["device_id"] == "usb:busy").unwrap();
    assert_eq!(busy["kind"], "busy");
    assert_eq!(busy["fix"], "close the other app");
}

#[tokio::test]
async fn doctor_fails_on_a_missing_host_prerequisite_even_with_no_device_attached() {
    let mut engine = engine_with(vec![ScriptedDriver {
        id: "fpga",
        scan: Ok(vec![]),
        probes: vec![],
        checks: vec![DiagnosticCheck {
            id: "bitstream:x".into(),
            ok: false,
            detail: "bitstream x.bin is missing".into(),
            fix: Some("reinstall".into()),
        }],
    }]);
    let report = mcp_doctor(&mut engine).await;
    assert_eq!(report["ok"], json!(false));
    assert_eq!(report["issues"][0]["kind"], "host_check");
    assert_eq!(report["issues"][0]["summary"], "bitstream x.bin is missing");
    assert_eq!(report["issues"][0]["fix"], "reinstall");
}

#[tokio::test]
async fn real_driver_registry_reports_bundled_bitstreams_through_the_generic_hook() {
    // No hardware is attached in CI; this exercises the real drivers' host checks and the
    // demo driver's default probe through the same generic path.
    let engine = SessionEngine::with_defaults();
    let diagnosis = engine.diagnose().await;
    let dslogic = diagnosis
        .drivers
        .iter()
        .find(|d| d.driver_id == "dslogic")
        .expect("dslogic driver diagnostics");
    assert_eq!(dslogic.checks.len(), 6, "one bitstream check per DSLogic revision");
    assert!(dslogic.checks.iter().all(|c| c.ok));
    let demo = diagnosis
        .drivers
        .iter()
        .find(|d| d.driver_id == "demo")
        .expect("demo driver diagnostics");
    assert_eq!(demo.devices.len(), 1);
    assert_eq!(demo.devices[0].status, AccessStatus::Ok);
}
