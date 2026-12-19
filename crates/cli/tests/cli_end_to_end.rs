//! End-to-end integration tests spawning the compiled `bus-badger-cli` binary.

use serde_json::Value;
use std::path::PathBuf;
use std::process::Command;

fn cli_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_bus-badger-cli"))
}

fn run_cli_json(args: &[&str]) -> Value {
    let out = Command::new(cli_bin())
        .args(args)
        .output()
        .expect("failed to execute bus-badger-cli");
    assert!(
        out.status.success(),
        "CLI {:?} failed (status={:?}):\nstdout: {}\nstderr: {}",
        args,
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("CLI output must be valid JSON")
}

#[test]
fn cli_end_to_end_doctor_devices_capture_info_glitches_and_decoders() {
    // 1. `doctor --json` verifies all 3 drivers and all 6 bundled DSLogic FPGA bitstreams
    let doctor = run_cli_json(&["doctor", "--json"]);
    assert_eq!(doctor["ok"], Value::Bool(true));
    let bitstreams = doctor["dslogic_bitstreams"].as_array().unwrap();
    assert_eq!(bitstreams.len(), 6);
    for b in bitstreams {
        assert_eq!(b["available"], Value::Bool(true));
        assert!(b["size_bytes"].as_u64().unwrap() > 100_000);
    }
    assert!(doctor["fx2lafw_profiles"].as_array().unwrap().len() >= 6);

    // 2. `devices --json` lists demo, dslogic, fx2lafw drivers
    let devices = run_cli_json(&["devices", "--json"]);
    let driver_ids: Vec<&str> = devices["drivers"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|d| d["id"].as_str())
        .collect();
    assert!(driver_ids.contains(&"demo"));
    assert!(driver_ids.contains(&"dslogic"));
    assert!(driver_ids.contains(&"fx2lafw"));

    // 3. `decoders --json` lists uart, spi, i2c
    let decoders = run_cli_json(&["decoders", "--json"]);
    let dec_ids: Vec<&str> = decoders["native_rust"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|d| d["id"].as_str())
        .collect();
    assert!(dec_ids.contains(&"uart"));
    assert!(dec_ids.contains(&"spi"));
    assert!(dec_ids.contains(&"i2c"));

    // 4. `capture` -> save `.sr`
    let tmp_dir = std::env::temp_dir().join(format!("bus_badger_cli_test_{}", std::process::id()));
    std::fs::create_dir_all(&tmp_dir).unwrap();
    let sr_path = tmp_dir.join("cli_demo.sr");
    let sr_str = sr_path.to_string_lossy().to_string();

    let cap = run_cli_json(&[
        "capture",
        "--device",
        "demo",
        "--rate",
        "1000000",
        "--samples",
        "200000",
        "--output",
        &sr_str,
        "--json",
    ]);
    assert_eq!(cap["sample_count"], 200_000);
    assert!(sr_path.is_file());

    // 5. `info`
    let info = run_cli_json(&["info", &sr_str, "--json"]);
    assert_eq!(info["sample_rate"], 1_000_000);
    assert_eq!(info["num_channels"], 8);

    // 6. `edges`
    let edges = run_cli_json(&["edges", &sr_str, "-c", "0", "-l", "10", "--json"]);
    assert!(!edges.as_array().unwrap().is_empty());

    // 7. `glitches` finds injected 1-sample spike on D7
    let glitches = run_cli_json(&[
        "glitches",
        &sr_str,
        "--channels",
        "7",
        "--mode",
        "single",
        "--json",
    ]);
    assert!(glitches["count"].as_u64().unwrap() >= 1);

    // 8. `decode` Tier-1 native Rust UART
    let uart = run_cli_json(&[
        "decode",
        &sr_str,
        "--decoder",
        "uart",
        "--channel",
        "rx=0",
        "--option",
        "baud=115200",
        "--json",
    ]);
    let uart_str: String = uart["frames"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|f| f["frame_type"] == "data")
        .filter_map(|f| f["fields"]["value"].as_u64())
        .map(|b| b as u8 as char)
        .collect();
    assert!(uart_str.contains("Hello Bus Badger!"));

    // 9. `decode` Tier-2 JS HLA (`examples/decoders/tmp102_hla.js`) stacked on I2C
    let workspace_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf();
    let script_path = workspace_root.join("examples/decoders/tmp102_hla.js");
    let script_str = script_path.to_string_lossy().to_string();

    let hla = run_cli_json(&[
        "decode",
        &sr_str,
        "--script",
        &script_str,
        "--input-channel",
        "scl=5",
        "--input-channel",
        "sda=6",
        "--json",
    ]);
    assert!(
        hla["total_frames"].as_u64().unwrap() >= 1,
        "expected TMP102 HLA frames: {hla}"
    );

    let _ = std::fs::remove_dir_all(&tmp_dir);
}
