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
    let bitstreams = doctor["dslogic_bitstreams"].as_array().unwrap();
    assert_eq!(bitstreams.len(), 6);
    for b in bitstreams {
        assert_eq!(b["available"], Value::Bool(true));
        assert!(b["size_bytes"].as_u64().unwrap() > 100_000);
    }
    assert!(doctor["fx2lafw_profiles"].as_array().unwrap().len() >= 6);
    // `ok` comes from the drivers' own checks. Whether it is true depends on the machine
    // running the test (an analyzer may be plugged in and busy, or USB enumeration may be
    // unavailable), so assert that it is consistent with the reported problems instead.
    let scan_errors = doctor["scan_errors"].as_array().unwrap();
    let issues = doctor["issues"].as_array().unwrap();
    assert_eq!(
        doctor["ok"],
        Value::Bool(scan_errors.is_empty() && issues.is_empty()),
        "`ok` must be true exactly when nothing is reported: {doctor}"
    );
    let driver_diags = doctor["driver_diagnostics"].as_array().unwrap();
    assert_eq!(driver_diags.len(), 3);
    let demo_check = doctor["device_checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["device_id"] == "demo:default")
        .expect("demo device must be probed");
    assert_eq!(demo_check["status"], "ok");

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

fn assert_no_raw_serial_values(value: &Value) {
    match value {
        Value::Object(map) => {
            for (key, v) in map {
                if key == "serial" || key == "serial_number" {
                    assert_eq!(v, &Value::Null, "raw serial value leaked at key {key}");
                }
                assert_no_raw_serial_values(v);
            }
        }
        Value::Array(items) => {
            for item in items {
                assert_no_raw_serial_values(item);
            }
        }
        _ => {}
    }
}

fn zip_u16(bytes: &[u8], offset: usize) -> usize {
    u16::from_le_bytes([bytes[offset], bytes[offset + 1]]) as usize
}

fn zip_u32(bytes: &[u8], offset: usize) -> usize {
    u32::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ]) as usize
}

/// Minimal DEFLATE (RFC 1951) decoder sufficient for the small ZIP entries the
/// CLI writes; the integration test cannot depend on the `zip` crate directly.
struct BitReader<'a> {
    data: &'a [u8],
    bit_pos: usize,
}

impl BitReader<'_> {
    fn read_bit(&mut self) -> u32 {
        let byte = self.data[self.bit_pos / 8];
        let bit = u32::from((byte >> (self.bit_pos % 8)) & 1);
        self.bit_pos += 1;
        bit
    }

    fn read_bits(&mut self, count: u32) -> u32 {
        let mut value = 0u32;
        for i in 0..count {
            value |= self.read_bit() << i;
        }
        value
    }

    fn align_to_byte(&mut self) {
        self.bit_pos = self.bit_pos.div_ceil(8) * 8;
    }
}

struct Huffman {
    codes: std::collections::HashMap<(u8, u32), u16>,
}

impl Huffman {
    fn build(lengths: &[u8]) -> Self {
        let max_bits = lengths.iter().copied().max().unwrap_or(0) as usize;
        let mut counts = vec![0u32; max_bits + 1];
        for &len in lengths {
            if len > 0 {
                counts[len as usize] += 1;
            }
        }
        let mut next_code = vec![0u32; max_bits + 1];
        let mut code = 0u32;
        for bits in 1..=max_bits {
            code = (code + counts[bits - 1]) << 1;
            next_code[bits] = code;
        }
        let mut codes = std::collections::HashMap::new();
        for (symbol, &len) in lengths.iter().enumerate() {
            if len > 0 {
                let c = next_code[len as usize];
                next_code[len as usize] += 1;
                codes.insert((len, c), symbol as u16);
            }
        }
        Self { codes }
    }

    fn decode(&self, reader: &mut BitReader<'_>) -> u16 {
        let mut code = 0u32;
        let mut len = 0u8;
        loop {
            code = (code << 1) | reader.read_bit();
            len += 1;
            if let Some(&symbol) = self.codes.get(&(len, code)) {
                return symbol;
            }
            assert!(len <= 15, "invalid Huffman code");
        }
    }
}

fn inflate(data: &[u8]) -> Vec<u8> {
    const LENGTH_BASE: [usize; 29] = [
        3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115,
        131, 163, 195, 227, 258,
    ];
    const LENGTH_EXTRA: [u32; 29] = [
        0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
    ];
    const DIST_BASE: [usize; 30] = [
        1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
        2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
    ];
    const DIST_EXTRA: [u32; 30] = [
        0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12,
        13, 13,
    ];

    let mut reader = BitReader { data, bit_pos: 0 };
    let mut out: Vec<u8> = Vec::new();
    loop {
        let bfinal = reader.read_bits(1);
        let btype = reader.read_bits(2);
        match btype {
            0 => {
                reader.align_to_byte();
                let byte_pos = reader.bit_pos / 8;
                let len = zip_u16(data, byte_pos);
                let start = byte_pos + 4;
                out.extend_from_slice(&data[start..start + len]);
                reader.bit_pos = (start + len) * 8;
            }
            1 | 2 => {
                let (lit_lengths, dist_lengths) = if btype == 1 {
                    let mut lit = vec![0u8; 288];
                    for (i, len) in lit.iter_mut().enumerate() {
                        *len = match i {
                            0..=143 => 8,
                            144..=255 => 9,
                            256..=279 => 7,
                            _ => 8,
                        };
                    }
                    (lit, vec![5u8; 32])
                } else {
                    let hlit = reader.read_bits(5) as usize + 257;
                    let hdist = reader.read_bits(5) as usize + 1;
                    let hclen = reader.read_bits(4) as usize + 4;
                    const ORDER: [usize; 19] = [
                        16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
                    ];
                    let mut cl_lengths = vec![0u8; 19];
                    for &idx in ORDER.iter().take(hclen) {
                        cl_lengths[idx] = reader.read_bits(3) as u8;
                    }
                    let cl_huffman = Huffman::build(&cl_lengths);
                    let total = hlit + hdist;
                    let mut lengths = vec![0u8; total];
                    let mut i = 0usize;
                    while i < total {
                        match cl_huffman.decode(&mut reader) {
                            sym @ 0..=15 => {
                                lengths[i] = sym as u8;
                                i += 1;
                            }
                            16 => {
                                let prev = lengths[i - 1];
                                let repeat = 3 + reader.read_bits(2) as usize;
                                for _ in 0..repeat {
                                    lengths[i] = prev;
                                    i += 1;
                                }
                            }
                            17 => {
                                let repeat = 3 + reader.read_bits(3) as usize;
                                i += repeat;
                            }
                            18 => {
                                let repeat = 11 + reader.read_bits(7) as usize;
                                i += repeat;
                            }
                            sym => panic!("invalid code-length symbol {sym}"),
                        }
                    }
                    let dist = lengths.split_off(hlit);
                    (lengths, dist)
                };
                let lit_huffman = Huffman::build(&lit_lengths);
                let dist_huffman = Huffman::build(&dist_lengths);
                loop {
                    match lit_huffman.decode(&mut reader) {
                        sym @ 0..=255 => out.push(sym as u8),
                        256 => break,
                        sym @ 257..=285 => {
                            let idx = (sym - 257) as usize;
                            let length =
                                LENGTH_BASE[idx] + reader.read_bits(LENGTH_EXTRA[idx]) as usize;
                            let dist_symbol = dist_huffman.decode(&mut reader) as usize;
                            assert!(dist_symbol < 30, "invalid distance symbol {dist_symbol}");
                            let distance = DIST_BASE[dist_symbol]
                                + reader.read_bits(DIST_EXTRA[dist_symbol]) as usize;
                            assert!(distance <= out.len(), "distance beyond output");
                            for _ in 0..length {
                                let byte = out[out.len() - distance];
                                out.push(byte);
                            }
                        }
                        sym => panic!("invalid literal/length symbol {sym}"),
                    }
                }
            }
            other => panic!("invalid DEFLATE block type {other}"),
        }
        if bfinal == 1 {
            break;
        }
    }
    out
}

fn zip_entries(bytes: &[u8]) -> Vec<(String, Vec<u8>)> {
    let eocd = bytes
        .windows(4)
        .rposition(|w| w == [0x50, 0x4b, 0x05, 0x06])
        .expect("missing ZIP end-of-central-directory record");
    let total = zip_u16(bytes, eocd + 10);
    let mut pos = zip_u32(bytes, eocd + 16);
    let mut entries = Vec::new();
    for _ in 0..total {
        assert_eq!(
            zip_u32(bytes, pos),
            0x0201_4b50,
            "bad central directory signature"
        );
        let method = zip_u16(bytes, pos + 10);
        let compressed_size = zip_u32(bytes, pos + 20);
        let name_len = zip_u16(bytes, pos + 28);
        let extra_len = zip_u16(bytes, pos + 30);
        let comment_len = zip_u16(bytes, pos + 32);
        let local_offset = zip_u32(bytes, pos + 42);
        let name = String::from_utf8_lossy(&bytes[pos + 46..pos + 46 + name_len]).into_owned();
        assert_eq!(
            zip_u32(bytes, local_offset),
            0x0403_4b50,
            "bad local file header signature for {name}"
        );
        let local_name_len = zip_u16(bytes, local_offset + 26);
        let local_extra_len = zip_u16(bytes, local_offset + 28);
        let data_start = local_offset + 30 + local_name_len + local_extra_len;
        let compressed = &bytes[data_start..data_start + compressed_size];
        let data = match method {
            0 => compressed.to_vec(),
            8 => inflate(compressed),
            other => panic!("unsupported ZIP compression method {other}"),
        };
        entries.push((name, data));
        pos += 46 + name_len + extra_len + comment_len;
    }
    entries
}

#[test]
fn cli_doctor_bundle_writes_valid_zip() {
    let tmp_dir =
        std::env::temp_dir().join(format!("bus_badger_cli_bundle_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir).unwrap();
    let bundle_path = tmp_dir.join("diagnostics.zip");
    let bundle_str = bundle_path.to_string_lossy().to_string();

    // `--include-capture` without `--bundle` is rejected with a clear error.
    let rejected = Command::new(cli_bin())
        .args(["doctor", "--include-capture", "capture.sr"])
        .output()
        .expect("failed to execute bus-badger-cli");
    assert!(!rejected.status.success());
    assert!(
        String::from_utf8_lossy(&rejected.stderr).contains("--include-capture requires --bundle"),
        "stderr: {}",
        String::from_utf8_lossy(&rejected.stderr)
    );

    let out = Command::new(cli_bin())
        .args(["doctor", "--bundle", &bundle_str, "--json"])
        .output()
        .expect("failed to execute bus-badger-cli");
    assert!(
        out.status.success(),
        "doctor --bundle failed (status={:?}):\nstdout: {}\nstderr: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let result: Value = serde_json::from_slice(&out.stdout).expect("bundle result must be JSON");
    assert!(result["size_bytes"].as_u64().unwrap() > 0);
    let result_entries: Vec<&str> = result["entries"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(result_entries.contains(&"doctor.json"));
    assert!(result_entries.contains(&"manifest.json"));

    let bytes = std::fs::read(&bundle_path).unwrap();
    assert_eq!(&bytes[..4], b"PK\x03\x04");
    assert_eq!(bytes.len() as u64, result["size_bytes"].as_u64().unwrap());

    let entries = zip_entries(&bytes);
    let names: Vec<&str> = entries.iter().map(|(n, _)| n.as_str()).collect();
    assert!(names.contains(&"doctor.json"), "entries: {names:?}");
    assert!(names.contains(&"manifest.json"), "entries: {names:?}");

    let doctor_text = entries
        .iter()
        .find(|(n, _)| n == "doctor.json")
        .map(|(_, data)| String::from_utf8_lossy(data).into_owned())
        .unwrap();
    let doctor: Value = serde_json::from_str(&doctor_text).unwrap();
    assert_eq!(
        doctor["version"],
        Value::String(env!("CARGO_PKG_VERSION").to_string())
    );
    assert_eq!(
        doctor["os"],
        Value::String(std::env::consts::OS.to_string())
    );
    assert_eq!(
        doctor["arch"],
        Value::String(std::env::consts::ARCH.to_string())
    );
    assert_no_raw_serial_values(&doctor);

    let manifest_text = entries
        .iter()
        .find(|(n, _)| n == "manifest.json")
        .map(|(_, data)| String::from_utf8_lossy(data).into_owned())
        .unwrap();
    let manifest: Value = serde_json::from_str(&manifest_text).unwrap();
    assert_eq!(manifest["schema"], "bus-badger-diagnostics/v1");
    assert_eq!(
        manifest["version"],
        Value::String(env!("CARGO_PKG_VERSION").to_string())
    );

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn cli_doctor_prints_the_packaged_udev_rules() {
    let out = Command::new(cli_bin())
        .args(["doctor", "--print-udev-rules"])
        .output()
        .expect("failed to execute bus-badger-cli");
    assert!(out.status.success());
    let printed = String::from_utf8(out.stdout).unwrap();

    // Byte-identical to the file packagers ship, so piping it to /etc/udev/rules.d works.
    let packaged = std::fs::read_to_string(
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../packaging/linux/60-bus-badger.rules"),
    )
    .expect("packaging/linux/60-bus-badger.rules must exist")
    // The file is pinned to LF by packaging/.gitattributes; tolerate a converted checkout.
    .replace("\r\n", "\n");
    assert_eq!(printed, packaged);
    assert!(!printed.contains('\r'), "udev rules must use LF line endings");

    assert!(printed.contains("TAG+=\"uaccess\""));
    assert!(!printed.contains("0666"));
    assert!(printed.contains("ATTR{idVendor}==\"2a0e\""));

    // It is a standalone action: combining it with report flags is a usage error.
    let conflict = Command::new(cli_bin())
        .args(["doctor", "--print-udev-rules", "--json"])
        .output()
        .unwrap();
    assert!(!conflict.status.success());
}

struct CliRun {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

fn run_cli(args: &[&str]) -> CliRun {
    let out = Command::new(cli_bin())
        .args(args)
        .output()
        .expect("failed to execute bus-badger-cli");
    CliRun {
        code: out.status.code(),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

/// A fresh scratch directory holding one demo capture saved as `.sr`.
fn demo_capture(tag: &str) -> (PathBuf, String) {
    let dir = std::env::temp_dir().join(format!("bus_badger_cli_{tag}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let sr = dir.join("demo.sr").to_string_lossy().to_string();
    run_cli_json(&["capture", "--device", "demo", "--samples", "200000", "-o", &sr, "--json"]);
    (dir, sr)
}

#[test]
fn cli_glitches_accepts_the_documented_hyphenated_mode_names() {
    let (dir, sr) = demo_capture("glitch_modes");
    let count = |mode: &str| -> u64 {
        let out = run_cli_json(&["glitches", &sr, "--channels", "7", "--mode", mode, "--json"]);
        out["count"].as_u64().unwrap()
    };

    // The README documents `--mode single-sample`; it used to be rejected.
    let single = count("single");
    assert!(single >= 1);
    for alias in ["single-sample", "single_sample"] {
        assert_eq!(count(alias), single, "{alias}");
    }
    let runt = count("runt");
    for alias in ["runt-ratio", "runt_ratio"] {
        assert_eq!(count(alias), runt, "{alias}");
    }
    let max_ns = count("max-ns");
    for alias in ["max_ns", "max-width-ns", "max_width_ns"] {
        assert_eq!(count(alias), max_ns, "{alias}");
    }
    let max_samples = count("max-samples");
    for alias in ["max_samples", "max-width-samples", "max_width_samples"] {
        assert_eq!(count(alias), max_samples, "{alias}");
    }

    let bad = run_cli(&["glitches", &sr, "--mode", "sideways"]);
    assert_eq!(bad.code, Some(1));
    assert!(bad.stderr.contains("unsupported glitch mode 'sideways'"), "{}", bad.stderr);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cli_capture_reports_warnings_on_stderr_in_text_mode() {
    // The demo generator has no trigger support, so a trigger produces a warning.
    let args = ["capture", "--device", "demo", "--samples", "2000", "--trigger", "0=r"];
    let text = run_cli(&args);
    assert_eq!(text.code, Some(0), "{}", text.stderr);
    assert!(
        text.stderr.contains("warning: ")
            && text.stderr.contains("trigger specification was ignored"),
        "the capture warning must reach the user: stderr={:?}",
        text.stderr
    );
    assert!(!text.stdout.contains("warning"), "stdout stays clean: {}", text.stdout);
    assert!(text.stdout.contains("Samples: 2000"));

    // JSON mode carries the same warnings in the document instead.
    let mut json_args = args.to_vec();
    json_args.push("--json");
    let json = run_cli_json(&json_args);
    let warnings = json["warnings"].as_array().expect("warnings array");
    assert!(warnings
        .iter()
        .any(|w| w.as_str().unwrap().contains("trigger specification was ignored")));

    // No warning, no noise.
    let quiet = run_cli(&["capture", "--device", "demo", "--samples", "2000"]);
    assert_eq!(quiet.code, Some(0));
    assert!(!quiet.stderr.contains("warning"), "{}", quiet.stderr);
}

#[test]
fn cli_errors_are_json_documents_when_json_is_requested() {
    // Runtime failure with --json: stdout is a JSON error document, exit code 1.
    let failed = run_cli(&["info", "/definitely/not/here.sr", "--json"]);
    assert_eq!(failed.code, Some(1));
    let doc: Value = serde_json::from_str(&failed.stdout)
        .unwrap_or_else(|e| panic!("stdout must be JSON ({e}): {:?}", failed.stdout));
    assert_eq!(doc["ok"], Value::Bool(false));
    assert_eq!(doc["error"]["kind"], "error");
    assert!(!doc["error"]["message"].as_str().unwrap().is_empty());
    assert!(!doc["error"]["causes"].as_array().unwrap().is_empty());
    assert!(!failed.stderr.contains("Error:"), "{}", failed.stderr);

    // Same failure without --json: plain text on stderr, nothing on stdout.
    let plain = run_cli(&["info", "/definitely/not/here.sr"]);
    assert_eq!(plain.code, Some(1));
    assert!(plain.stdout.is_empty(), "{}", plain.stdout);
    assert!(plain.stderr.starts_with("Error: "), "{}", plain.stderr);

    // Other subcommands follow the same rule.
    for args in [
        vec!["capture", "--device", "no-such-device", "--json"],
        vec!["decode", "/definitely/not/here.sr", "--decoder", "uart", "--json"],
        vec!["doctor", "--include-capture", "capture.sr", "--json"],
        vec!["capture", "--trigger-timeout", "0.2s", "--json"],
    ] {
        let run = run_cli(&args);
        assert_eq!(run.code, Some(1), "{args:?}: {}", run.stderr);
        let doc: Value = serde_json::from_str(&run.stdout)
            .unwrap_or_else(|e| panic!("{args:?}: stdout must be JSON ({e}): {:?}", run.stdout));
        assert_eq!(doc["ok"], Value::Bool(false), "{args:?}");
    }

    // Argument errors keep clap's exit code 2 and are JSON too when --json was passed.
    let usage = run_cli(&["capture", "--rate", "fast", "--json"]);
    assert_eq!(usage.code, Some(2));
    let doc: Value = serde_json::from_str(&usage.stdout).expect("usage error as JSON");
    assert_eq!(doc["error"]["kind"], "usage");
    assert!(doc["error"]["message"].as_str().unwrap().contains("--rate"));
    let usage_plain = run_cli(&["capture", "--rate", "fast"]);
    assert_eq!(usage_plain.code, Some(2));
    assert!(usage_plain.stdout.is_empty());
    assert!(usage_plain.stderr.contains("--rate"));

    // Help is not an error, with or without --json.
    let help = run_cli(&["capture", "--help", "--json"]);
    assert_eq!(help.code, Some(0));
    assert!(help.stdout.contains("--trigger-timeout"));
}

#[test]
fn cli_convert_exports_an_existing_capture_and_never_clobbers_by_default() {
    let (dir, sr) = demo_capture("convert");
    let path = |name: &str| dir.join(name).to_string_lossy().to_string();

    let vcd = path("out.vcd");
    let summary = run_cli_json(&["convert", &sr, &vcd, "--json"]);
    assert_eq!(summary["format"], "vcd");
    assert_eq!(summary["sample_count"], 200_000);
    assert_eq!(summary["num_channels"], 8);
    let vcd_text = std::fs::read_to_string(&vcd).unwrap();
    assert!(vcd_text.contains("$timescale") && vcd_text.contains("$enddefinitions"));

    let csv = path("out.csv");
    let text = run_cli(&["convert", &sr, &csv]);
    assert_eq!(text.code, Some(0), "{}", text.stderr);
    assert!(text.stdout.starts_with("Converted "), "{}", text.stdout);
    assert!(std::fs::metadata(&csv).unwrap().len() > 0);

    // `--format` overrides the extension; .sr to .sr keeps the capture intact.
    let odd = path("out.dat");
    run_cli_json(&["convert", &sr, &odd, "--format", "sr", "--json"]);
    let info = run_cli_json(&["info", &odd, "--json"]);
    assert_eq!(info["sample_count"], 200_000);
    assert_eq!(info["sample_rate"], 1_000_000);

    // An existing output is left alone unless --force is passed.
    std::fs::write(&csv, "precious").unwrap();
    let refused = run_cli(&["convert", &sr, &csv]);
    assert_eq!(refused.code, Some(1));
    assert!(refused.stderr.contains("refusing to overwrite existing file"), "{}", refused.stderr);
    assert!(refused.stderr.contains("--force"), "{}", refused.stderr);
    assert_eq!(std::fs::read_to_string(&csv).unwrap(), "precious");
    // That includes converting a file onto itself.
    let onto_itself = run_cli(&["convert", &sr, &sr]);
    assert_eq!(onto_itself.code, Some(1));
    assert_eq!(run_cli_json(&["info", &sr, "--json"])["sample_count"], 200_000);

    let forced = run_cli(&["convert", &sr, &csv, "--force"]);
    assert_eq!(forced.code, Some(0), "{}", forced.stderr);
    assert_ne!(std::fs::read_to_string(&csv).unwrap(), "precious");

    // Unknown or missing formats fail without leaving a file behind.
    let no_ext = path("noext");
    let run = run_cli(&["convert", &sr, &no_ext]);
    assert_eq!(run.code, Some(1));
    assert!(run.stderr.contains("cannot infer the output format"), "{}", run.stderr);
    let bad = path("out.wav");
    let run = run_cli(&["convert", &sr, &bad]);
    assert_eq!(run.code, Some(1));
    assert!(run.stderr.contains("unsupported export format 'wav'"), "{}", run.stderr);
    assert!(!std::path::Path::new(&no_ext).exists() && !std::path::Path::new(&bad).exists());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cli_capture_accepts_a_trigger_timeout() {
    let ok = run_cli(&["capture", "--device", "demo", "--samples", "2000", "--trigger-timeout", "30s"]);
    assert_eq!(ok.code, Some(0), "{}", ok.stderr);

    let too_short = run_cli(&["capture", "--device", "demo", "--trigger-timeout", "250ms"]);
    assert_eq!(too_short.code, Some(1));
    assert!(too_short.stderr.contains("the minimum is 1s"), "{}", too_short.stderr);

    let twice = run_cli(&[
        "capture", "--device", "demo", "--trigger-timeout", "30s",
        "--option", "trigger_timeout_ms=5000",
    ]);
    assert_eq!(twice.code, Some(1));
    assert!(twice.stderr.contains("pass only one"), "{}", twice.stderr);
}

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

#[test]
fn problems_found_while_loading_a_file_are_shown_to_the_user() {
    let dir = std::env::temp_dir().join(format!("bus_badger_cli_load_warn_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("no_rate.sr").to_string_lossy().to_string();
    std::fs::write(&path, sr_without_sample_rate()).unwrap();

    // Text mode: the warning goes to stderr, for every command that reads a capture.
    for args in [
        vec!["info", path.as_str()],
        vec!["edges", path.as_str(), "--channel", "0"],
        vec!["glitches", path.as_str()],
    ] {
        let run = run_cli(&args);
        assert_eq!(run.code, Some(0), "{args:?}: {}", run.stderr);
        assert!(
            run.stderr.contains("warning:") && run.stderr.contains("sample rate"),
            "{args:?}: {}",
            run.stderr
        );
    }

    // `info --json` carries it in the document instead of printing it twice.
    let json = run_cli(&["info", path.as_str(), "--json"]);
    assert_eq!(json.code, Some(0), "{}", json.stderr);
    let doc: Value = serde_json::from_str(&json.stdout).expect("info JSON");
    assert_eq!(doc["warnings"].as_array().unwrap().len(), 1);
    assert!(!json.stderr.contains("warning:"), "{}", json.stderr);
    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------------------
// decode: --max-frames, progress, Ctrl+C
// ---------------------------------------------------------------------------------------

/// The demo capture's PWM channel read as UART: a frame every 100 samples, so there is
/// plenty to cut off.
const BUSY_DECODE: [&str; 7] = ["-d", "uart", "-c", "rx=7", "--option", "baud=115200", "--limit=3"];

#[test]
fn cli_decode_max_frames_stops_the_decoder_and_says_the_output_is_incomplete() {
    let (dir, sr) = demo_capture("decode_max_frames");
    let decode = |extra: &[&str]| {
        let mut args = vec!["decode", sr.as_str()];
        args.extend(BUSY_DECODE);
        args.extend(extra);
        run_cli(&args)
    };

    // Without a cap: everything, no note.
    let complete = decode(&["--json"]);
    assert_eq!(complete.code, Some(0), "{}", complete.stderr);
    let doc: Value = serde_json::from_str(&complete.stdout).expect("JSON");
    assert_eq!(doc["truncated"], false);
    assert!(doc.get("truncation").is_none(), "{doc}");
    let total = doc["total_frames"].as_u64().unwrap();
    assert!(total > 1000, "{doc}");
    assert!(complete.stderr.is_empty(), "{}", complete.stderr);

    // With a cap: the first frames, marked as truncated in the JSON and noted on stderr.
    let capped = decode(&["--max-frames", "5", "--json"]);
    assert_eq!(capped.code, Some(0), "{}", capped.stderr);
    let doc: Value = serde_json::from_str(&capped.stdout).expect("JSON");
    assert_eq!(doc["truncated"], true, "{doc}");
    assert_eq!(doc["truncation"]["reason"], "frame_limit", "{doc}");
    assert_eq!(doc["truncation"]["max_frames"], 5, "{doc}");
    assert_eq!(doc["total_frames"], 5, "{doc}");
    assert_eq!(doc["returned_frames"], 3, "{doc}");
    assert!(
        doc["truncation"]["decoded_until_sample"].as_u64().unwrap() < 200_000,
        "{doc}"
    );
    assert!(capped.stderr.contains("--max-frames 5"), "{}", capped.stderr);
    assert!(capped.stderr.contains("incomplete"), "{}", capped.stderr);

    // The same in text mode: the note is on stderr, the frames on stdout.
    let text = decode(&["--max-frames", "5"]);
    assert_eq!(text.code, Some(0), "{}", text.stderr);
    assert!(text.stdout.contains("5 frame(s) (3 shown)"), "{}", text.stdout);
    assert!(text.stderr.contains("--max-frames 5"), "{}", text.stderr);

    // A cap of zero frames is a usage error, as JSON when asked for.
    let zero = decode(&["--max-frames", "0", "--json"]);
    assert_eq!(zero.code, Some(2));
    let doc: Value = serde_json::from_str(&zero.stdout).expect("usage error as JSON");
    assert_eq!(doc["error"]["kind"], "usage");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cli_decode_progress_goes_to_stderr_and_only_when_asked_for_or_on_a_terminal() {
    let (dir, sr) = demo_capture("decode_progress");
    let decode = |extra: &[&str]| {
        let mut args = vec!["decode", sr.as_str()];
        args.extend(BUSY_DECODE);
        args.extend(extra);
        run_cli(&args)
    };

    // stderr is a pipe here, so the default (`auto`) shows nothing.
    let quiet = decode(&["--json"]);
    assert_eq!(quiet.code, Some(0));
    assert!(!quiet.stderr.contains("Decoding"), "{}", quiet.stderr);

    // `always` reports as plain lines, and stdout is still exactly one JSON document.
    let shown = decode(&["--progress", "always", "--json"]);
    assert_eq!(shown.code, Some(0));
    assert!(
        shown.stderr.lines().any(|l| l.starts_with("Decoding: 0% (sample 0 of 200000")),
        "{}",
        shown.stderr
    );
    assert!(!shown.stderr.contains('\r'), "no in-place updates off a terminal");
    let doc: Value = serde_json::from_str(&shown.stdout).expect("JSON");
    assert_eq!(doc["truncated"], false);

    let never = decode(&["--progress", "never"]);
    assert_eq!(never.code, Some(0));
    assert!(never.stderr.is_empty(), "{}", never.stderr);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Ctrl+C during `decode`, without depending on timing.
///
/// The script decoder is given as a FIFO. Opening it for writing here returns once the CLI
/// has opened it for reading, which it does after installing its Ctrl+C handling and
/// loading the capture; it then waits for the script text. The test sends SIGINT, waits for
/// the CLI to acknowledge it on stderr, and only then delivers the script. The decode that
/// follows starts with the interrupt already requested and has to stop cleanly.
#[cfg(unix)]
#[test]
fn cli_decode_interrupted_by_ctrl_c_prints_what_it_has_and_exits_130() {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::process::Stdio;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    const SCRIPT: &str = r#"
const meta = {
    id: "seen_bytes", name: "Seen bytes", kind: "hla", input_decoder: "uart",
    channels: [], options: []
};
function decode(ctx) {
    for (const f of ctx.frames) {
        ctx.emit({ start: f.start_sample, end: f.end_sample, type: "seen", label: "seen", fields: {} });
    }
}
"#;

    let (dir, sr) = demo_capture("decode_interrupt");
    for json in [true, false] {
        let fifo = dir.join(format!("script_{json}.js"));
        assert!(Command::new("mkfifo").arg(&fifo).status().expect("mkfifo").success());
        let mut args = vec![
            "decode", sr.as_str(), "--script", fifo.to_str().unwrap(),
            "--input-channel", "rx=7", "--input-option", "baud=115200",
        ];
        if json {
            args.push("--json");
        }
        let mut child = Command::new(cli_bin())
            .args(&args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("failed to start bus-badger-cli");
        let pid = child.id().to_string();

        // Should the CLI never get as far as reading the script, do not hang: end it and
        // open the FIFO's other end so that the open below returns.
        let done = Arc::new(AtomicBool::new(false));
        let watchdog = {
            let (done, fifo, pid) = (Arc::clone(&done), fifo.clone(), pid.clone());
            std::thread::spawn(move || {
                for _ in 0..600 {
                    if done.load(Ordering::SeqCst) {
                        return;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
                let _ = Command::new("kill").args(["-KILL", &pid]).status();
                let _ = std::fs::File::open(&fifo);
            })
        };

        let mut script_pipe = std::fs::OpenOptions::new()
            .write(true)
            .open(&fifo)
            .expect("open the script FIFO");
        assert!(Command::new("kill").args(["-INT", &pid]).status().expect("kill").success());

        let mut stderr = BufReader::new(child.stderr.take().unwrap());
        let mut acknowledged = false;
        let mut line = String::new();
        while stderr.read_line(&mut line).expect("read stderr") > 0 {
            if line.contains("Interrupted: stopping") {
                acknowledged = true;
                break;
            }
            line.clear();
        }
        assert!(acknowledged, "the CLI did not acknowledge Ctrl+C");

        script_pipe.write_all(SCRIPT.as_bytes()).unwrap();
        drop(script_pipe);

        let mut stdout = String::new();
        child.stdout.take().unwrap().read_to_string(&mut stdout).unwrap();
        let mut rest = String::new();
        stderr.read_to_string(&mut rest).unwrap();
        let status = child.wait().unwrap();
        done.store(true, Ordering::SeqCst);
        watchdog.join().unwrap();

        assert_eq!(status.code(), Some(130), "json={json}\nstdout: {stdout}\nstderr: {rest}");
        assert!(
            rest.contains("Interrupted: decoding stopped at sample 0 of 200000 (0 frame(s) decoded)"),
            "json={json}: {rest}"
        );
        assert!(rest.contains("incomplete"), "json={json}: {rest}");
        assert!(!rest.contains("Error"), "json={json}: {rest}");
        if json {
            // Exactly one JSON document, and it says why it is short.
            let doc: Value = serde_json::from_str(&stdout)
                .unwrap_or_else(|e| panic!("stdout must be JSON ({e}): {stdout:?}"));
            assert_eq!(doc["decoder_id"], "seen_bytes", "{doc}");
            assert_eq!(doc["truncated"], true, "{doc}");
            assert_eq!(doc["truncation"]["reason"], "cancelled", "{doc}");
            assert_eq!(doc["total_frames"], 0, "{doc}");
            assert!(doc.get("ok").is_none(), "not an error document: {doc}");
        } else {
            assert!(stdout.starts_with("Decoder `seen_bytes`: 0 frame(s) (0 shown)"), "{stdout}");
        }
    }

    // The same command left alone decodes everything and exits 0.
    let script = dir.join("script.js");
    std::fs::write(&script, SCRIPT).unwrap();
    let complete = run_cli(&[
        "decode", sr.as_str(), "--script", script.to_str().unwrap(),
        "--input-channel", "rx=7", "--input-option", "baud=115200", "--json",
    ]);
    assert_eq!(complete.code, Some(0), "{}", complete.stderr);
    let doc: Value = serde_json::from_str(&complete.stdout).expect("JSON");
    assert_eq!(doc["truncated"], false);
    assert!(doc["total_frames"].as_u64().unwrap() > 1000, "{doc}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cli_capture_checks_the_output_before_opening_the_device() {
    let dir = std::env::temp_dir().join(format!("bus_badger_cli_capout_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = |name: &str| dir.join(name).to_string_lossy().to_string();
    let existing = path("existing.sr");
    std::fs::write(&existing, "precious").unwrap();

    // The device does not exist, so an error about the output proves the output came first.
    let missing_folder = path("no/such/out.sr");
    let below_a_file = path("existing.sr/out.sr");
    let folder = dir.to_string_lossy().to_string();
    let (wav, sr) = (path("out.wav"), path("out.sr"));
    let (slash, dot, file_slash) = (path("sub/"), path("sub/."), path("existing.sr/"));
    for (args, expected) in [
        (vec!["-o", &wav], "unsupported export format 'wav'"),
        (vec!["-o", &sr, "--format", "wav"], "unsupported export format 'wav'"),
        (vec!["-o", &missing_folder], "cannot access the folder"),
        (vec!["-o", &below_a_file], "cannot"),
        (vec!["-o", &folder, "--format", "sr", "--force"], "it is a folder"),
        (vec!["-o", &slash], "names a folder"),
        (vec!["-o", &dot, "--format", "sr"], "names a folder"),
        (vec!["-o", &file_slash, "--format", "sr", "--force"], "names a folder"),
        (vec!["-o", &existing], "refusing to overwrite existing file"),
    ] {
        let mut full = vec!["capture", "--device", "no-such-device"];
        full.extend(args);
        let run = run_cli(&full);
        assert_eq!(run.code, Some(1), "{full:?}");
        assert!(run.stderr.contains(expected), "{full:?}: {}", run.stderr);
        full.push("--json");
        let run = run_cli(&full);
        assert_eq!(run.code, Some(1), "{full:?}");
        let doc: Value = serde_json::from_str(&run.stdout).expect("JSON error document");
        assert!(doc["error"]["message"].as_str().unwrap().contains(expected), "{doc}");
    }
    assert_eq!(std::fs::read_to_string(&existing).unwrap(), "precious");

    // --force replaces the file; the hint says so. Relative names and other formats work.
    let refused = run_cli(&["capture", "-n", "2000", "-o", &existing]);
    assert!(refused.stderr.contains("pass --force to replace it"), "{}", refused.stderr);
    run_cli_json(&["capture", "-n", "2000", "-o", &existing, "--force", "--json"]);
    assert_eq!(run_cli_json(&["info", &existing, "--json"])["sample_count"], 2000);
    let relative = Command::new(cli_bin())
        .current_dir(&dir)
        .args(["capture", "-n", "2000", "-o", "relative.CSV"])
        .output()
        .unwrap();
    assert!(relative.status.success(), "{}", String::from_utf8_lossy(&relative.stderr));
    assert!(std::fs::read_to_string(path("relative.CSV")).unwrap().contains(','));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cli_glitches_says_when_and_where_results_are_cut_off() {
    let dir = std::env::temp_dir().join(format!("bus_badger_cli_cut_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let sr = dir.join("noisy.sr").to_string_lossy().to_string();
    let mut store = bus_badger_core::CaptureStore::with_default_channels(1_000_000, 2).unwrap();
    for ch in 0..2 {
        store.fill_range(ch, 0, 1_000, false).unwrap();
    }
    for i in 0..50 {
        store.set_sample(0, 10 + i * 4, true).unwrap();
    }
    store.set_sample(1, 900, true).unwrap();
    bus_badger_core::save_sr(&store, &sr).unwrap();

    let args = ["glitches", &sr, "--mode", "single-sample", "--limit", "10"];
    let text = run_cli(&args);
    assert_eq!(text.code, Some(0), "{}", text.stderr);
    assert!(text.stdout.contains("Glitches found: 51 (10 shown"), "{}", text.stdout);
    assert!(text.stdout.contains("first 9 of 50"), "{}", text.stdout);
    assert!(text.stdout.contains("@900..901"), "the quiet channel is listed: {}", text.stdout);

    let json = run_cli_json(&[&args[..], &["--json"]].concat());
    assert_eq!(json["count"], 10);
    assert_eq!(json["truncated"], true);
    assert_eq!(json["truncated_channels"], serde_json::json!([0]));
    assert_eq!(json["channels"][0]["found"], 50);
    assert_eq!(json["channels"][1]["returned"], 1);

    let complete = run_cli(&["glitches", &sr, "--mode", "single-sample"]);
    assert!(complete.stdout.contains("Glitches found: 51\n"), "{}", complete.stdout);
    let _ = std::fs::remove_dir_all(&dir);
}

fn can_fixture(name: &str) -> String {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../decoders/tests/fixtures/can")
        .join(name)
        .to_string_lossy()
        .into_owned()
}

/// The arguments that decode a CAN capture, with extra ones appended.
fn can_args<'a>(sr: &'a str, channel: &'a str, bitrate: &'a str, extra: &[&'a str]) -> Vec<&'a str> {
    let mut args = vec!["decode", sr, "-d", "can", "-c", channel, "--option", bitrate];
    args.extend(extra);
    args
}

#[test]
fn cli_can_options_are_discoverable() {
    let decoders = run_cli_json(&["decoders", "--json"]);
    let native = decoders["native_rust"].as_array().unwrap();
    let text = run_cli(&["decoders"]);
    assert_eq!(text.code, Some(0), "{}", text.stderr);
    // The text listing names every option the registry declares, with its default.
    for decoder in native {
        for option in decoder["options"].as_array().unwrap() {
            let id = option["id"].as_str().unwrap();
            let default = match &option["default"] {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            assert!(
                text.stdout.contains(&format!("--option {id}={default}")),
                "{} option {id} is not listed:\n{}",
                decoder["id"],
                text.stdout
            );
        }
    }
    let can = native.iter().find(|d| d["id"] == "can").unwrap();
    for id in ["detail", "fd_variant", "recovery"] {
        assert!(
            can["options"].as_array().unwrap().iter().any(|o| o["id"] == id),
            "can should declare {id}"
        );
    }

    let help = run_cli(&["decode", "--help"]).stdout;
    for expected in ["--start-sample", "--end-sample", "detail=", "decoders"] {
        assert!(help.contains(expected), "`{expected}` missing from:\n{help}");
    }
}

#[test]
fn cli_can_summary_output_has_no_trace() {
    let sr = can_fixture("can_fd_std_brs_8.sr");
    let text = run_cli(&can_args(&sr, "rx=0", "bitrate=1000000", &[]));
    assert_eq!(text.code, Some(0), "{}", text.stderr);
    assert_eq!(text.stdout.lines().count(), 3, "{}", text.stdout);
    let json = run_cli_json(&can_args(&sr, "rx=0", "bitrate=1000000", &["--json"]));
    assert!(json["frames"][0]["fields"].get("can_trace").is_none(), "{json}");
}

#[test]
fn cli_can_detail_shows_fields_bits_and_the_crc_pair() {
    let sr = can_fixture("can_fd_std_brs_8.sr");
    let json = run_cli_json(&can_args(
        &sr,
        "rx=0",
        "bitrate=1000000",
        &["--option", "detail=bits", "--json"],
    ));
    let fields = &json["frames"][0]["fields"];
    let trace = &fields["can_trace"];
    let spans = trace["fields"].as_array().expect("trace fields");
    let bits = &trace["bits"];
    let samples = bits["samples"].as_array().unwrap();
    for parallel in ["values", "kinds", "phases"] {
        assert_eq!(bits[parallel].as_str().unwrap().len(), samples.len(), "{parallel}");
    }

    let text = run_cli(&can_args(&sr, "rx=0", "bitrate=1000000", &["--option", "detail=bits"]));
    assert_eq!(text.code, Some(0), "{}", text.stderr);
    for span in spans {
        let (name, start, end) = (&span["name"], &span["start_sample"], &span["end_sample"]);
        let listed = text.stdout.lines().any(|line| {
            line.trim_start().starts_with(name.as_str().unwrap())
                && line.contains(&start.to_string())
                && line.contains(&end.to_string())
        });
        assert!(listed, "{span} is not listed in:\n{}", text.stdout);
    }
    let crc = format!(
        "CRC-17: received 0x{:05X}, expected 0x{:05X} (match)",
        fields["crc"].as_u64().unwrap(),
        fields["crc_expected"].as_u64().unwrap()
    );
    assert!(text.stdout.contains(&crc), "`{crc}` missing from:\n{}", text.stdout);

    // `fields` is the same table without the wire bits.
    let text = run_cli(&can_args(&sr, "rx=0", "bitrate=1000000", &["--option", "detail=fields"]));
    assert!(text.stdout.contains(&crc), "{}", text.stdout);
    assert!(!text.stdout.contains("WIRE"), "{}", text.stdout);
}

#[test]
fn cli_can_detail_marks_a_crc_mismatch() {
    let dir = std::env::temp_dir().join(format!("bus_badger_cli_can_crc_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let bad = dir.join("bad_crc.sr").to_string_lossy().to_string();
    let store = bus_badger_core::load_sr(can_fixture("can_fd_std_without_brs_8.sr")).unwrap();
    // Invert one 1 Mbit/s bit (100 samples) of the payload, choosing one that leaves the bit
    // stuffing intact so that only the CRC notices.
    let request = bus_badger_decoders::DecodeRequest::new()
        .with_channel("rx", 0)
        .with_option("bitrate", serde_json::json!(1_000_000));
    let corrupted = (30..90)
        .find_map(|bit| {
            let mut copy = store.clone();
            let start = 1014 + bit * 100;
            let level = copy.sample_at(0, start + 50).unwrap();
            copy.fill_range(0, start, start + 100, level == 0).unwrap();
            let frames = bus_badger_decoders::default_registry()
                .decode("can", &copy, &request)
                .unwrap();
            (frames.first()?.frame_type == "crc_error").then_some(copy)
        })
        .expect("some payload bit breaks only the CRC");
    bus_badger_core::save_sr(&corrupted, &bad).unwrap();

    let text = run_cli(&can_args(&bad, "rx=0", "bitrate=1000000", &["--option", "detail=fields"]));
    assert_eq!(text.code, Some(0), "{}", text.stderr);
    assert!(text.stdout.contains("(MISMATCH)"), "{}", text.stdout);
    assert!(
        text.stdout.lines().any(|l| l.trim_start().starts_with("! ")),
        "the CRC field carries an issue:\n{}",
        text.stdout
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cli_decode_window_targets_one_frame() {
    let sr = can_fixture("mcp2515dm-bm-125kbits_msg_222_5bytes.sr");
    let all = run_cli_json(&can_args(&sr, "rx=2", "bitrate=125000", &["--json"]));
    let frames = all["frames"].as_array().unwrap();
    assert_eq!(frames.len(), 3);
    let start = (frames[1]["start_sample"].as_u64().unwrap() - 300).to_string();
    let end = frames[1]["end_sample"].to_string();

    let window = ["--start-sample", start.as_str(), "--end-sample", end.as_str(), "--json"];
    let one = run_cli_json(&can_args(&sr, "rx=2", "bitrate=125000", &window));
    assert_eq!(one["total_frames"], 1, "{one}");
    assert_eq!(one["frames"][0], frames[1]);

    let reversed = ["--start-sample", end.as_str(), "--end-sample", start.as_str(), "--json"];
    let run = run_cli(&can_args(&sr, "rx=2", "bitrate=125000", &reversed));
    assert_ne!(run.code, Some(0));
    let doc: Value = serde_json::from_str(&run.stdout).expect("error as JSON");
    assert!(doc["error"]["message"].as_str().unwrap().contains("--start-sample"), "{doc}");
}

#[test]
fn cli_can_frames_beyond_the_trace_budget_can_be_targeted_with_the_printed_window() {
    let dir = std::env::temp_dir().join(format!("bus_badger_cli_can_budget_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let sr = dir.join("busy.sr").to_string_lossy().to_string();

    // One recorded frame repeated back to back, with only the three-bit intermission between
    // the copies: the least idle time the printed window has to work with.
    let one = bus_badger_core::load_sr(can_fixture("can_fd_std_brs_8.sr")).unwrap();
    let (frame_start, frame_end) = (1014, 9031);
    let mut runs = Vec::new();
    let mut run_start = frame_start;
    for at in frame_start + 1..=frame_end {
        let level = one.sample_at(0, run_start).unwrap();
        if at == frame_end || one.sample_at(0, at).unwrap() != level {
            runs.push((run_start - frame_start, at - frame_start, level != 0));
            run_start = at;
        }
    }
    let copies = 515;
    let period = frame_end - frame_start + 300;
    let mut store =
        bus_badger_core::CaptureStore::with_default_channels(one.sample_rate(), 1).unwrap();
    store.fill_range(0, 0, 2_000 + copies * period, true).unwrap();
    for copy in 0..copies {
        let at = 1_000 + copy * period;
        for &(start, end, high) in &runs {
            store.fill_range(0, at + start, at + end, high).unwrap();
        }
    }
    bus_badger_core::save_sr(&store, &sr).unwrap();

    let detail = ["--option", "detail=fields", "--limit", "1000"];
    let all = run_cli(&can_args(&sr, "rx=0", "bitrate=1000000", &detail));
    assert_eq!(all.code, Some(0), "{}", all.stderr);
    let hint = all.stdout.lines().last().unwrap();
    assert!(hint.starts_with("3 shown frame(s) have no field trace"), "{hint}");

    let window: Vec<&str> = hint[hint.find("--start-sample").unwrap()..].split(' ').collect();
    let mut args = can_args(&sr, "rx=0", "bitrate=1000000", &detail);
    args.extend(window);
    args.push("--json");
    let target = run_cli_json(&args);
    assert_eq!(target["total_frames"], 1, "{target}");
    let frame = &target["frames"][0];
    assert_eq!(frame["start_sample"], 1_000 + 512 * period);
    assert_eq!(frame["frame_type"], "can_fd_frame");
    assert!(frame["fields"]["can_trace"]["fields"].is_array(), "{frame}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn uart_wire_detail_has_sample_positions_and_parity_diagnostics() {
    let file = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../decoders/tests/fixtures/uart/hello_world_7o1_115200.sr");
    let args = ["decode", file.to_str().unwrap(), "-d", "uart", "-c", "rx=0",
        "--option", "data_bits=7", "--option", "parity=even", "--option", "detail=bits",
        "--option", "auto_baud=true"];
    let out = run_cli(&args);
    assert_eq!(out.code, Some(0), "{}", out.stderr);
    for part in ["115200 baud (auto", "% fit", "Start", "Parity mismatch (expected", "Stop", " @ "] {
        assert!(out.stdout.contains(part), "{part}");
    }
}

#[test]
fn uart_text_reports_filtered_auto_baud_duplex_and_incomplete_words() {
    let dir = std::env::temp_dir().join(format!("bus_badger_cli_uart_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("uart.sr");
    let mut store = bus_badger_core::CaptureStore::with_default_channels(1_000_000, 2).unwrap();
    for ch in 0..2 {
        store.fill_range(ch, 0, 4200, true).unwrap();
        for start in (100..4100).step_by(40) {
            store.fill_range(ch, start, start + 20, false).unwrap();
        }
    }
    bus_badger_core::save_sr(&store, &path).unwrap();
    let base = ["decode", path.to_str().unwrap(), "-d", "uart", "-c", "rx=0", "-c", "tx=1"];
    let result = run_cli(&[&base[..], &["--option", "auto_baud=true", "--frame-type", "framing_error"]].concat());
    assert_eq!(result.code, Some(0), "{}", result.stderr);
    assert!(result.stdout.contains("0 frame(s)"));
    assert!(result.stdout.contains("50000 baud (auto") && result.stdout.contains("ambiguous rate"), "{}", result.stdout);
    let result = run_cli(&[&base[..], &["--option", "baud=50000", "--option", "detail=bits", "--end-sample", "410"]].concat());
    for label in ["RX 'U'", "TX 'U'", "missing D4"] {
        assert!(result.stdout.contains(label), "{}", result.stdout);
    }
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn uart_trace_budget_hint_replays_the_omitted_word() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../decoders/tests/fixtures/uart/uart_count_19200_9n1.sr");
    let mut args = vec!["decode", path.to_str().unwrap(), "-d", "uart", "-c", "rx=0",
        "--option", "detail=bits", "--option", "data_bits=9", "--limit", "600"];
    let all = run_cli(&[&args[..], &["--option", "auto_baud=true"]].concat());
    assert_eq!(all.code, Some(0), "{}", all.stderr);
    let hint = all.stdout.lines().last().unwrap();
    assert!(hint.contains("UART bit detail limited to 512 frames"), "{hint}");
    args.extend(hint[hint.find("--start-sample").unwrap()..].split_whitespace());
    args.push("--json");
    let result = run_cli_json(&args);
    assert_eq!(result["total_frames"], 1);
    assert_eq!(result["frames"][0]["fields"]["uart_trace"]["bits"][9]["name"], "D8");
}

#[test]
fn uart_retry_hint_ignores_script_fields_without_a_baud() {
    let (dir, sr) = demo_capture("uart_hint_script");
    let script = dir.join("forwarder.js");
    std::fs::write(&script, r#"
        const meta = { id: "forwarder", kind: "hla", input_decoder: "uart" };
        function decode(ctx) {
            for (const f of ctx.frames) {
                ctx.emit({ start: f.start_sample, end: f.end_sample, type: "partial",
                    label: "forwarded", fields: { uart_trace_omitted: true } });
            }
        }
    "#).unwrap();
    let result = run_cli(&[
        "decode", &sr, "--script", script.to_str().unwrap(), "--input-channel", "rx=0",
    ]);
    let _ = std::fs::remove_dir_all(dir);
    assert_eq!(result.code, Some(0), "{}", result.stderr);
    assert!(result.stdout.contains("forwarded"), "{}", result.stdout);
    assert!(!result.stdout.contains("UART bit detail limited"));
}

#[test]
fn clocked_cli_locates_timing_issues_and_displays_both_wires() {
    let (dir, sr) = demo_capture("clocked_detail");
    let output = run_cli(&["decode", &sr, "-d", "spi", "-c", "clk=1", "-c", "mosi=2",
        "-c", "miso=3", "-c", "cs=4", "--option", "detail=bits", "--option", "min_high_ns=100000"]);
    assert_eq!(output.code, Some(0), "{}", output.stderr);
    assert!(output.stdout.contains("MOSI=1 MISO=1"));
    assert!(output.stdout.contains("high_short @"));
    assert!(output.stdout.contains("in decode window"));
    assert!(output.stdout.contains("CS setup"));
    assert!(run_cli(&["decode", "--help"]).stdout.contains("trace_start_sample"));
    assert!(!run_cli(&["capture", "--help"]).stdout.contains("trace_start_sample"));
    let moved = run_cli(&["decode", &sr, "-d", "spi", "-c", "clk=1", "-c", "mosi=2",
        "--option", "detail=bits", "--option", "trace_start_sample=40000"]);
    assert_eq!(moved.code, Some(0));
    assert!(!moved.stdout.contains("Bit detail omitted"));
    let result = run_cli_json(&["decode", &sr, "-d", "i2c", "-c", "scl=5", "-c", "sda=6",
        "--option", "transactions=true", "--json"]);
    assert_eq!(result["bus_summary"]["addresses"]["0x48"]["read"], 1);
    assert_eq!(result["frame_type_counts"]["transaction"], 1);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn spi_cli_distinguishes_short_pulses_from_words_and_counts_clipping_once() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../decoders/tests/fixtures/spi/cc1101-burst-read.sr");
    let mut args = vec!["decode", path.to_str().unwrap(), "-d", "spi", "-c", "clk=1",
        "-c", "mosi=0", "-c", "miso=2", "-c", "cs=5"];
    let text = run_cli(&args);
    assert_eq!(text.code, Some(0), "{}", text.stderr);
    assert!(text.stdout.contains("13 pulses across 8 words"));
    assert!(text.stdout.contains("First pulse per word"));
    args.extend(["--option", "detail=bits"]);
    assert!(run_cli(&args).stdout.contains("high @531, high @535"));
    args.extend(["--start-sample", "521", "--end-sample", "546",
        "--frame-type", "partial_capture", "--json"]);
    let result = run_cli_json(&args);
    let summary = &result["bus_summary"];
    assert_eq!(summary["issues"]["single_sample_clock"], 1);
    assert_eq!(summary["single_sample_clock_pulses"], 2);
    assert_eq!(summary["issues"]["alignment_unknown"], 1);
    assert_eq!(summary["issues"]["range_end"], 1);
    let word = &result["frames"][0]["fields"];
    assert_eq!(word["miso_bits"], "110011");
    assert_eq!(word["mosi_bits"], "000000");
    let issues = word["issues"].as_array().unwrap();
    assert!(issues.iter().any(|i| i["code"] == "alignment_unknown" && i["sample"] == 521));
    assert!(issues.iter().any(|i| i["code"] == "range_end" && i["sample"] == 545));
    let short = issues.iter().find(|i| i["code"] == "single_sample_clock").unwrap();
    assert_eq!(short["count"], 2);
    assert_eq!(word["clock_trace"]["pulses"][0]["sample"], 531);
    assert_eq!(word["clock_trace"]["pulses"][1]["sample"], 535);
}
