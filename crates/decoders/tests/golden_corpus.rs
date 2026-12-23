//! Golden corpus: real logic-analyzer captures decoded by Bus Badger and compared against
//! libsigrokdecode (an independent implementation) frame by frame.
//!
//! * Captures: `tests/fixtures/<protocol>/*.sr`, vendored from the public-domain sigrok-dumps
//!   collection (provenance per file in `tests/fixtures/README.md`).
//! * Expectations: `tests/fixtures/golden/*.json`. Each file names the capture, our decoder id,
//!   channel mapping and options, how the oracle output was produced, and the oracle's decoded
//!   facts in a normalised form (`events`).
//!
//! The mapping between the two tools' vocabularies lives in the `normalise_*` functions below.
//! Every place where the tools legitimately differ (frame anchoring, diagnostics only one of
//! them emits) is spelled out there, next to the code that implements it.

mod common;

use bus_badger_core::DecodedFrame;
use common::{golden_names, load_capture, load_golden, run_decoder, Golden};
use serde_json::Value;

/// One decoded fact in the vocabulary shared by both tools.
#[derive(Debug, Clone, PartialEq)]
struct Event {
    /// Kind plus every decoded value, e.g. `data v=0x48 framing_ok=true`.
    /// Compared for exact equality.
    facts: String,
    /// Named sample positions with the tolerance (in samples) allowed for each.
    positions: Vec<(&'static str, u64, u64)>,
}

impl Event {
    fn new(facts: impl Into<String>) -> Self {
        Self {
            facts: facts.into(),
            positions: Vec::new(),
        }
    }

    fn at(mut self, name: &'static str, sample: u64, tolerance: u64) -> Self {
        self.positions.push((name, sample, tolerance));
        self
    }

    fn describe(&self) -> String {
        let pos: Vec<String> = self
            .positions
            .iter()
            .map(|(n, s, _)| format!("{n}={s}"))
            .collect();
        format!("{} @ {}", self.facts, pos.join(" "))
    }
}

fn u(ev: &Value, key: &str) -> u64 {
    ev[key]
        .as_u64()
        .unwrap_or_else(|| panic!("golden event {ev} has no unsigned '{key}'"))
}

fn kind(ev: &Value) -> &str {
    ev["k"].as_str().expect("golden event has a kind")
}

fn field_u64(frame: &DecodedFrame, key: &str) -> u64 {
    frame
        .fields
        .get(key)
        .and_then(Value::as_u64)
        .unwrap_or_else(|| panic!("frame {frame:?} has no unsigned field '{key}'"))
}

fn field_bool(frame: &DecodedFrame, key: &str) -> bool {
    frame
        .fields
        .get(key)
        .and_then(Value::as_bool)
        .unwrap_or_else(|| panic!("frame {frame:?} has no boolean field '{key}'"))
}

fn hex_list(values: &[u64]) -> String {
    values
        .iter()
        .map(|v| format!("{v:02X}"))
        .collect::<Vec<_>>()
        .join(" ")
}

fn value_list(v: &Value) -> Vec<u64> {
    v.as_array()
        .map(|a| a.iter().filter_map(Value::as_u64).collect())
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------------------------
// UART
// ---------------------------------------------------------------------------------------------

/// Position tolerances for UART, in samples.
///
/// Both tools anchor a frame on the first sample of the start bit and end it one frame length
/// later, but they round fractional bit times differently (sigrok works from `ceil`ed
/// per-bit sample points and `int(bit_width / 2)` half-bit offsets; we round
/// `start + bits * bit_width` once). That is worth at most one sample at each end.
const UART_START_TOLERANCE: u64 = 1;
const UART_END_TOLERANCE: u64 = 2;

fn normalise_uart_expected(golden: &Golden) -> Vec<Event> {
    let parity = golden.options.get("parity").and_then(Value::as_str).unwrap_or("none") != "none";
    let mut out = Vec::new();
    for ev in &golden.events {
        match kind(ev) {
            "data" => {
                let parity_ok = if parity {
                    format!(" parity_ok={}", ev["parity_ok"].as_bool().expect("parity_ok"))
                } else {
                    String::new()
                };
                out.push(
                    Event::new(format!(
                        "data v=0x{:02X}{parity_ok} framing_ok={}",
                        u(ev, "v"),
                        ev["framing_ok"].as_bool().expect("framing_ok")
                    ))
                    .at("start", u(ev, "s"), UART_START_TOLERANCE)
                    .at("end", u(ev, "e"), UART_END_TOLERANCE),
                );
            }
            // Deliberate difference: when a falling edge is not followed by a low level at the
            // start-bit sample point, sigrok annotates a "Frame error" and moves on. We treat
            // that as a noise spike and emit nothing, so the event has no counterpart.
            "false_start" => {}
            "break" => out.push(
                Event::new("break")
                    .at("start", u(ev, "s"), UART_START_TOLERANCE)
                    .at("end", u(ev, "e"), UART_START_TOLERANCE),
            ),
            other => panic!("unknown uart golden event kind '{other}'"),
        }
    }
    out
}

fn normalise_uart_actual(golden: &Golden, frames: &[DecodedFrame]) -> Vec<Event> {
    let parity = golden.options.get("parity").and_then(Value::as_str).unwrap_or("none") != "none";
    frames
        .iter()
        .map(|f| match f.frame_type.as_str() {
            "data" | "parity_error" | "framing_error" => {
                let parity_ok = if parity {
                    format!(" parity_ok={}", field_bool(f, "parity_ok"))
                } else {
                    String::new()
                };
                Event::new(format!(
                    "data v=0x{:02X}{parity_ok} framing_ok={}",
                    field_u64(f, "value"),
                    field_bool(f, "framing_ok")
                ))
                .at("start", f.start_sample, UART_START_TOLERANCE)
                .at("end", f.end_sample, UART_END_TOLERANCE)
            }
            "break" => Event::new("break")
                .at("start", f.start_sample, UART_START_TOLERANCE)
                .at("end", f.end_sample, UART_START_TOLERANCE),
            other => panic!("unmapped uart frame type '{other}': {f:?}"),
        })
        .collect()
}

// ---------------------------------------------------------------------------------------------
// SPI
// ---------------------------------------------------------------------------------------------

fn spi_word_facts(mosi: Option<u64>, miso: Option<u64>) -> String {
    let mut s = String::from("word");
    if let Some(v) = mosi {
        s.push_str(&format!(" mosi=0x{v:02X}"));
    }
    if let Some(v) = miso {
        s.push_str(&format!(" miso=0x{v:02X}"));
    }
    s
}

fn spi_transfer_facts(mosi: Option<&Value>, miso: Option<&Value>) -> String {
    let mut s = String::from("transfer");
    if let Some(v) = mosi {
        s.push_str(&format!(" mosi=[{}]", hex_list(&value_list(v))));
    }
    if let Some(v) = miso {
        s.push_str(&format!(" miso=[{}]", hex_list(&value_list(v))));
    }
    s
}

fn normalise_spi_expected(golden: &Golden) -> Vec<Event> {
    golden
        .events
        .iter()
        .map(|ev| match kind(ev) {
            "word" => {
                // Both tools start a word on its first sampling clock edge: exact match.
                let mut e = Event::new(spi_word_facts(ev["mosi"].as_u64(), ev["miso"].as_u64()))
                    .at("start", u(ev, "s"), 0);
                // sigrok ends a word one (extrapolated) bit time after the last sampling edge;
                // we end it right after that edge. The comparable position is the last
                // sampling edge itself, which the oracle reports as the start of its last bit.
                if let Some(last) = ev["last"].as_u64() {
                    e = e.at("last_edge", last, 0);
                }
                e
            }
            // A transfer is the CS-asserted window: exact match on both edges.
            "transfer" => Event::new(spi_transfer_facts(ev.get("mosi"), ev.get("miso")))
                .at("start", u(ev, "s"), 0)
                .at("end", u(ev, "e"), 0),
            other => panic!("unknown spi golden event kind '{other}'"),
        })
        .collect()
}

fn normalise_spi_actual(golden: &Golden, frames: &[DecodedFrame]) -> Vec<Event> {
    let oracle_has_transfers = golden.events.iter().any(|e| kind(e) == "transfer");
    let oracle_has_last_edge = golden.events.iter().any(|e| e.get("last").is_some());
    let mut out = Vec::new();
    for f in frames {
        match f.frame_type.as_str() {
            "transfer" => {
                let mut e = Event::new(spi_word_facts(
                    f.fields.get("mosi").and_then(Value::as_u64),
                    f.fields.get("miso").and_then(Value::as_u64),
                ))
                .at("start", f.start_sample, 0);
                if oracle_has_last_edge {
                    e = e.at("last_edge", f.end_sample - 1, 0);
                }
                out.push(e);
            }
            // Our "transaction" frame is sigrok's "transfer" annotation. Some oracle dumps
            // were recorded with only the per-word annotation class enabled; there is nothing
            // to compare transactions against in those.
            "transaction" if oracle_has_transfers => out.push(
                Event::new(spi_transfer_facts(
                    f.fields.get("mosi_words"),
                    f.fields.get("miso_words"),
                ))
                .at("start", f.start_sample, 0)
                .at("end", f.end_sample, 0),
            ),
            "transaction" => {}
            other => panic!("unmapped spi frame type '{other}': {f:?}"),
        }
    }
    // The oracle dump lists words before the transfer that contains them only once the
    // transfer ends; order both sides the same way (by start, words before transfers).
    out.sort_by_key(|e| (e.positions[0].1, e.facts.starts_with("transfer")));
    out
}

// ---------------------------------------------------------------------------------------------
// I2C
// ---------------------------------------------------------------------------------------------

fn normalise_i2c_expected(golden: &Golden) -> Vec<Event> {
    golden
        .events
        .iter()
        .map(|ev| match kind(ev) {
            // START / repeated START / STOP are the SDA edge sample in both tools.
            k @ ("start" | "repeated_start" | "stop") => Event::new(k).at("at", u(ev, "s"), 0),
            // Bytes: both tools start on the SCL rising edge of the first bit. sigrok splits
            // the byte into address / R-W / ACK annotations; ours is one frame that ends right
            // after the SCL rising edge of the ACK clock, so that edge is the common anchor.
            "address" => Event::new(format!(
                "address addr=0x{:02X} rw={} ack={}",
                u(ev, "addr"),
                ev["rw"].as_str().expect("rw"),
                ev["ack"].as_bool().expect("ack")
            ))
            .at("start", u(ev, "s"), 0)
            .at("ack_edge", u(ev, "ack_s"), 0),
            "data" => Event::new(format!(
                "data v=0x{:02X} ack={}",
                u(ev, "v"),
                ev["ack"].as_bool().expect("ack")
            ))
            .at("start", u(ev, "s"), 0)
            .at("ack_edge", u(ev, "ack_s"), 0),
            other => panic!("unknown i2c golden event kind '{other}'"),
        })
        .collect()
}

fn normalise_i2c_actual(_golden: &Golden, frames: &[DecodedFrame]) -> Vec<Event> {
    frames
        .iter()
        .map(|f| match f.frame_type.as_str() {
            k @ ("start" | "repeated_start" | "stop") => Event::new(k).at("at", f.start_sample, 0),
            "address" => Event::new(format!(
                "address addr=0x{:02X} rw={} ack={}",
                field_u64(f, "address"),
                f.fields["rw"].as_str().expect("rw"),
                field_bool(f, "ack")
            ))
            .at("start", f.start_sample, 0)
            .at("ack_edge", f.end_sample - 1, 0),
            "data" => Event::new(format!(
                "data v=0x{:02X} ack={}",
                field_u64(f, "value"),
                field_bool(f, "ack")
            ))
            .at("start", f.start_sample, 0)
            .at("ack_edge", f.end_sample - 1, 0),
            other => panic!("unmapped i2c frame type '{other}': {f:?}"),
        })
        .collect()
}


// ---------------------------------------------------------------------------------------------
// CAN
// ---------------------------------------------------------------------------------------------

/// Position tolerances for CAN, in samples.
///
/// Both tools put the frame start on the first dominant sample of SOF: exact match. The end
/// is "one bit-time remainder after the sample point of the 7th EOF bit", and the two tools
/// re-synchronise their bit clocks differently along the way (sigrok re-anchors on every
/// falling edge, we re-anchor on every edge near an expected bit boundary) and use different
/// default sample points (70 % vs. 75 %). A quarter of a bit time covers that.
fn can_end_tolerance(golden: &Golden, sample_rate: u64) -> u64 {
    let bitrate = golden.options["bitrate"].as_u64().expect("bitrate option");
    (sample_rate / bitrate / 4).max(1)
}

fn can_frame_facts(
    id: u64,
    ext: bool,
    rtr: bool,
    dlc: u64,
    data: &[u64],
    crc: u64,
    ack: bool,
) -> String {
    format!(
        "frame id=0x{id:X} ext={ext} rtr={rtr} dlc={dlc} data=[{}] crc=0x{crc:04X} ack={ack}",
        hex_list(data)
    )
}

fn normalise_can_expected(golden: &Golden, end_tolerance: u64) -> Vec<Event> {
    golden
        .events
        .iter()
        .map(|ev| {
            assert_eq!(kind(ev), "frame", "unknown can golden event kind");
            if ev["fd"].as_bool() == Some(true) {
                // Deliberate difference: sigrok decodes CAN FD; this decoder is CAN 2.0 only
                // and must say so explicitly instead of reporting a CRC or stuff error.
                return Event::new("can_fd_frame_not_supported").at("start", u(ev, "s"), 0);
            }
            Event::new(can_frame_facts(
                u(ev, "id"),
                ev["ext"].as_bool().expect("ext"),
                ev["rtr"].as_bool().expect("rtr"),
                u(ev, "dlc"),
                &value_list(&ev["data"]),
                u(ev, "crc"),
                ev["ack"].as_bool().expect("ack"),
            ))
            .at("start", u(ev, "s"), 0)
            .at("end", u(ev, "e"), end_tolerance)
        })
        .collect()
}

fn normalise_can_actual(frames: &[DecodedFrame], end_tolerance: u64) -> Vec<Event> {
    frames
        .iter()
        .map(|f| match f.frame_type.as_str() {
            "can_frame" | "crc_error" | "form_error" => Event::new(can_frame_facts(
                field_u64(f, "id"),
                field_bool(f, "extended"),
                field_bool(f, "rtr"),
                field_u64(f, "dlc"),
                &value_list(&f.fields["data"]),
                field_u64(f, "crc"),
                field_bool(f, "ack"),
            ))
            .at("start", f.start_sample, 0)
            .at("end", f.end_sample, end_tolerance),
            "can_fd" => Event::new("can_fd_frame_not_supported").at("start", f.start_sample, 0),
            other => Event::new(format!("{other} ({})", f.label)).at("start", f.start_sample, 0),
        })
        .collect()
}

// ---------------------------------------------------------------------------------------------
// 1-Wire
// ---------------------------------------------------------------------------------------------

/// sigrok names for the ROM commands, mapped onto ours.
fn onewire_command_name(sigrok: &str) -> String {
    match sigrok {
        "Conditional search ROM" => "ALARM SEARCH".to_string(),
        other => other.to_uppercase(),
    }
}

/// The oracle's link layer yields bits; `regen_goldens.py` groups them LSB-first into bytes
/// after each reset, which is exactly the framing our decoder applies. ROM command names come
/// from the oracle's network layer.
///
/// Positions: resets and bytes start on the falling edge of the reset pulse / first bit slot
/// in both tools (exact). Ends are not comparable: sigrok reports nominal slot ends, we
/// report the edge where the bus was actually released. Instead we require our byte to end
/// after the oracle's last bit slot started (`last_bit`, checked in `check_onewire_case`).
fn normalise_onewire_expected(events: &[Value]) -> Vec<Event> {
    events
        .iter()
        .map(|ev| match kind(ev) {
            "reset" => Event::new(format!(
                "reset presence={}",
                ev["presence"].as_bool().expect("presence")
            ))
            .at("start", u(ev, "s"), 0),
            "byte" => {
                let cmd = ev["cmd"]
                    .as_str()
                    .map(|c| format!(" cmd={}", onewire_command_name(c)))
                    .unwrap_or_default();
                Event::new(format!("byte v=0x{:02X}{cmd}", u(ev, "v"))).at("start", u(ev, "s"), 0)
            }
            other => panic!("unknown onewire golden event kind '{other}'"),
        })
        .collect()
}

fn normalise_onewire_actual(frames: &[&DecodedFrame]) -> Vec<Event> {
    frames
        .iter()
        .map(|f| match f.frame_type.as_str() {
            "reset" => Event::new(format!("reset presence={}", field_bool(f, "presence")))
                .at("start", f.start_sample, 0),
            "rom_command" => Event::new(format!(
                "byte v=0x{:02X} cmd={}",
                field_u64(f, "value"),
                f.fields["command"].as_str().expect("command")
            ))
            .at("start", f.start_sample, 0),
            "data" => Event::new(format!("byte v=0x{:02X}", field_u64(f, "value")))
                .at("start", f.start_sample, 0),
            other => panic!("unmapped onewire frame type '{other}': {f:?}"),
        })
        .collect()
}

/// What `check_onewire_case` could not compare against the oracle.
struct OnewireUnverified {
    /// Our byte frames inside stretches where the oracle discarded time slots.
    in_dropped_slot_stretches: Vec<DecodedFrame>,
    /// Our byte frames whose last time slot is cut off by the end of the capture.
    cut_by_capture_end: Vec<DecodedFrame>,
    /// Every byte value we decoded, in order.
    all_bytes: Vec<u8>,
}

/// Compare a 1-Wire case. Returns our frames the oracle has no opinion on (see below), so the
/// caller can check them against the specification / the device's own CRC instead.
fn check_onewire_case(name: &str) -> Result<OnewireUnverified, String> {
    let golden = load_golden(name);
    let capture = load_capture(&golden.capture);
    let frames = run_decoder(&golden);

    // Oracle defect, not ours: sigrok discards every time slot whose successor starts less
    // than 60 us after it ("Time slot not long enough ... Don't output invalid bit"), so after
    // the first such slot its bit stream for that reset-delimited segment is missing bits and
    // its byte grouping is meaningless. In the OWFS captures the "short slots" are 1-sample
    // chatter glitches on the rising edge of ordinary slots. `regen_goldens.py` marks the
    // point with an `oracle_dropped_slots` event; from there until the next reset we have no
    // oracle.
    let mut expected_events: Vec<Value> = Vec::new();
    let mut blind: Vec<(u64, u64)> = Vec::new();
    for (i, ev) in golden.events.iter().enumerate() {
        if kind(ev) == "oracle_dropped_slots" {
            let until = golden.events[i + 1..]
                .iter()
                .find(|e| kind(e) == "reset")
                .map(|e| u(e, "s"))
                .unwrap_or(u64::MAX);
            blind.push((u(ev, "s"), until));
        } else {
            expected_events.push(ev.clone());
        }
    }
    let in_blind = |f: &DecodedFrame| {
        f.frame_type != "reset"
            && blind.iter().any(|(lo, hi)| f.end_sample > *lo && f.start_sample < *hi)
    };

    let mut comparable: Vec<&DecodedFrame> = frames.iter().filter(|f| !in_blind(f)).collect();

    // Deliberate difference: sigrok only reports a bit once its whole 60 us time slot has
    // been seen, so a byte whose last slot is cut off by the end of the capture is missing
    // from the oracle. We decide each bit at the 15 us sample point and therefore still
    // report that byte. Only the very last frame can be affected, and only when the capture
    // ends less than one slot after it.
    let expected = normalise_onewire_expected(&expected_events);
    let slot_samples = capture.sample_rate() * 60 / 1_000_000;
    let mut cut_by_capture_end = Vec::new();
    if comparable.len() == expected.len() + 1 {
        let last = comparable[comparable.len() - 1];
        if last.frame_type != "reset" && capture.sample_count() - last.end_sample < slot_samples {
            cut_by_capture_end.push(last.clone());
            comparable.pop();
        }
    }

    let actual = normalise_onewire_actual(&comparable);
    compare(&golden, &expected, &actual)?;

    for (ev, frame) in expected_events.iter().zip(&comparable) {
        if kind(ev) == "byte" && frame.end_sample <= u(ev, "last") {
            return Err(format!(
                "{name}: byte frame {frame:?} ends before the oracle's last bit slot starts ({})",
                u(ev, "last")
            ));
        }
    }
    Ok(OnewireUnverified {
        in_dropped_slot_stretches: frames.iter().filter(|f| in_blind(f)).cloned().collect(),
        cut_by_capture_end,
        all_bytes: frames
            .iter()
            .filter(|f| f.frame_type != "reset")
            .map(|f| field_u64(f, "value") as u8)
            .collect(),
    })
}

/// Dallas/Maxim 1-Wire CRC-8 (X^8 + X^5 + X^4 + 1), as computed by the devices themselves.
fn dallas_crc8(bytes: &[u8]) -> u8 {
    let mut crc = 0u8;
    for &byte in bytes {
        let mut b = byte;
        for _ in 0..8 {
            let mix = (crc ^ b) & 1;
            crc >>= 1;
            if mix != 0 {
                crc ^= 0x8C;
            }
            b >>= 1;
        }
    }
    crc
}

// ---------------------------------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------------------------------

fn compare(golden: &Golden, expected: &[Event], actual: &[Event]) -> Result<(), String> {
    let context = |events: &[Event], idx: usize| -> String {
        let lo = idx.saturating_sub(3);
        let hi = (idx + 3).min(events.len());
        (lo..hi)
            .map(|i| {
                format!(
                    "      {} [{i}] {}",
                    if i == idx { ">>" } else { "  " },
                    events[i].describe()
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    };

    for (idx, (exp, act)) in expected.iter().zip(actual).enumerate() {
        let mut problem = None;
        if exp.facts != act.facts {
            problem = Some("decoded values differ".to_string());
        } else {
            for ((name, e, tol), (_, a, _)) in exp.positions.iter().zip(&act.positions) {
                if e.abs_diff(*a) > *tol {
                    problem = Some(format!(
                        "position '{name}' differs by {} samples (tolerance {tol})",
                        e.abs_diff(*a)
                    ));
                    break;
                }
            }
            if exp.positions.len() != act.positions.len() {
                problem = Some("different set of positions".to_string());
            }
        }
        if let Some(problem) = problem {
            return Err(format!(
                "{}: event #{idx}: {problem}\n    oracle (libsigrokdecode):\n{}\n    bus-badger ({}):\n{}",
                golden.name,
                context(expected, idx),
                golden.decoder,
                context(actual, idx)
            ));
        }
    }
    if expected.len() != actual.len() {
        let idx = expected.len().min(actual.len());
        return Err(format!(
            "{}: oracle has {} events, bus-badger has {}; first unmatched event is #{idx}\n    oracle (libsigrokdecode):\n{}\n    bus-badger ({}):\n{}",
            golden.name,
            expected.len(),
            actual.len(),
            context(expected, idx.min(expected.len().saturating_sub(1))),
            golden.decoder,
            context(actual, idx.min(actual.len().saturating_sub(1)))
        ));
    }
    Ok(())
}

fn check_case(name: &str) -> Result<(), String> {
    let golden = load_golden(name);
    if golden.decoder == "onewire" {
        return check_onewire_case(name).map(|_| ());
    }
    let capture = load_capture(&golden.capture);
    let mut frames = run_decoder(&golden);
    if let Some(limit) = golden.compare_until {
        // The golden file stores only the first part of a long oracle dump.
        frames.retain(|f| f.start_sample <= limit);
    }
    let (expected, actual) = match golden.decoder.as_str() {
        "uart" => (
            normalise_uart_expected(&golden),
            normalise_uart_actual(&golden, &frames),
        ),
        "spi" => (
            normalise_spi_expected(&golden),
            normalise_spi_actual(&golden, &frames),
        ),
        "i2c" => (
            normalise_i2c_expected(&golden),
            normalise_i2c_actual(&golden, &frames),
        ),
        "can" => {
            let tol = can_end_tolerance(&golden, capture.sample_rate());
            (
                normalise_can_expected(&golden, tol),
                normalise_can_actual(&frames, tol),
            )
        }
        other => panic!("no normaliser for decoder '{other}'"),
    };
    let (expected, actual) = match golden.compare_from {
        // See `compare_from_reason` in the golden file for why the head is not comparable.
        Some(from) => (
            expected.into_iter().filter(|e| e.positions[0].1 >= from).collect(),
            actual.into_iter().filter(|e| e.positions[0].1 >= from).collect(),
        ),
        None => (expected, actual),
    };
    assert!(
        !expected.is_empty(),
        "{name}: golden file contains no comparable events"
    );
    compare(&golden, &expected, &actual)
}

/// Golden cases that are known to disagree with the oracle because of a decoder defect that
/// has not been fixed yet, with the reason. A listed case MUST still fail: as soon as the
/// defect is fixed the test demands that the entry is removed, so this list cannot go stale
/// and cannot be used to hide a regression.
const KNOWN_DEFECTS: &[(&str, &str)] = &[
    (
        "i2c_rtc_ds1307_200khz",
        "an SDA edge in the same sample as an SCL rising edge is decoded as START/STOP",
    ),
    (
        "uart_trekstor_ebr30_a_break_and_garbage",
        "break condition is reported as a 0x00 framing error instead of a break",
    ),
    (
        "can_nmea2000_250k_undersampled",
        "bit sampling point is rounded up into the next bit at 2 samples per bit",
    ),
    (
        "can_fd_std_without_brs_8",
        "CAN FD frames are decoded as garbage CAN 2.0 frames / stuff errors",
    ),
    (
        "can_fd_ext_brs_8",
        "CAN FD frames are decoded as garbage CAN 2.0 frames / stuff errors",
    ),
];

fn check_cases(names: &[&str]) {
    let mut failures = Vec::new();
    for name in names {
        let known = KNOWN_DEFECTS.iter().find(|(n, _)| n == name);
        match (check_case(name), known) {
            (Ok(()), None) => {}
            (Err(e), None) => failures.push(e),
            (Err(_), Some((_, reason))) => {
                eprintln!("KNOWN DEFECT, golden case '{name}' still disagrees with the oracle: {reason}");
            }
            (Ok(()), Some(_)) => failures.push(format!(
                "{name}: now agrees with the oracle; remove it from KNOWN_DEFECTS"
            )),
        }
    }
    assert!(
        failures.is_empty(),
        "{} of {} golden cases failed:\n\n{}",
        failures.len(),
        names.len(),
        failures.join("\n\n")
    );
}

const UART_CASES: &[&str] = &[
    "uart_hello_world_8n1_115200",
    "uart_hello_world_7o1_115200",
    "uart_hello_world_7o1_115200_decoded_as_even",
    "uart_es51978_2400_7o1",
    "uart_count_19200_9n1",
    "uart_trekstor_ebr30_a_break_and_garbage",
];

const SPI_CASES: &[&str] = &[
    "spi_atmega32_mode0",
    "spi_mx25l1605d_probe",
    "spi_count_lsb_first",
    "spi_16bit_words",
    "spi_cc1101_burst_read",
];

const I2C_CASES: &[&str] = &[
    "i2c_rtc_ds1307_200khz",
    "i2c_wii_nunchuk_init",
    "i2c_bh1750_hresolutionmode",
];

const CAN_CASES: &[&str] = &[
    "can_mcp2515_125k_std_id222_5bytes",
    "can_mcp2515_125k_ext_id11223344_7bytes",
    "can_mcp2515_125k_bus_load_25percent",
    "can_nmea2000_250k_undersampled",
    "can_fd_std_without_brs_8",
    "can_fd_ext_brs_8",
];

const ONEWIRE_CASES: &[&str] = &[
    "onewire_owfs_ds18b20",
    "onewire_owfs_owdir",
    "onewire_owfs_ds28ea00",
    "onewire_2xds18b20",
];

#[test]
fn uart_matches_libsigrokdecode_on_real_captures() {
    check_cases(UART_CASES);
}

#[test]
fn spi_matches_libsigrokdecode_on_real_captures() {
    check_cases(SPI_CASES);
}

#[test]
fn i2c_matches_libsigrokdecode_on_real_captures() {
    check_cases(I2C_CASES);
}

#[test]
fn can_matches_libsigrokdecode_on_real_captures() {
    check_cases(CAN_CASES);
}

#[test]
fn onewire_matches_libsigrokdecode_on_real_captures() {
    check_cases(ONEWIRE_CASES);
}

/// The parts of the 1-Wire captures the oracle cannot vouch for, checked another way.
///
/// Both OWFS captures end in the middle of the last time slot of a "Read Scratchpad" (0xBE)
/// reply, so libsigrokdecode never reports the ninth scratchpad byte. That byte is the CRC-8
/// the sensor computed over the other eight, which gives an oracle that is independent of
/// both decoders: if we sampled any of the 72 bits wrongly the CRC would not match.
#[test]
fn onewire_bytes_the_oracle_cannot_see_match_the_devices_own_crc() {
    for name in ["onewire_owfs_ds18b20", "onewire_owfs_ds28ea00"] {
        let unverified = check_onewire_case(name).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(
            unverified.cut_by_capture_end.len(),
            1,
            "{name}: expected exactly the final scratchpad byte to be cut by the capture end"
        );
        let n = unverified.all_bytes.len();
        let scratchpad = &unverified.all_bytes[n - 9..];
        assert_eq!(
            unverified.all_bytes[n - 10],
            0xBE,
            "{name}: the capture should end with a Read Scratchpad reply"
        );
        assert_eq!(
            dallas_crc8(&scratchpad[..8]),
            scratchpad[8],
            "{name}: scratchpad {scratchpad:02X?} fails the sensor's CRC-8"
        );
    }

    // Stretches where libsigrokdecode discarded slots (DS18B20 capture only): after the
    // Convert T command (0x44) the master polls the bus with read slots until the conversion
    // has finished. Not oracle-verified: the expectation comes from inspecting the waveform,
    // where every one of those slots is a plain ~12 us read-1 pulse, some of them with a
    // 1-sample glitch on the rising edge (the glitches are what the oracle trips over).
    let ds18b20 = check_onewire_case("onewire_owfs_ds18b20").unwrap_or_else(|e| panic!("{e}"));
    assert!(!ds18b20.in_dropped_slot_stretches.is_empty());
    for frame in &ds18b20.in_dropped_slot_stretches {
        assert_eq!(
            field_u64(frame, "value"),
            0xFF,
            "poll slot byte in the oracle-blind stretch: {frame:?}"
        );
    }
    for name in ["onewire_owfs_owdir", "onewire_owfs_ds28ea00", "onewire_2xds18b20"] {
        let unverified = check_onewire_case(name).unwrap_or_else(|e| panic!("{e}"));
        assert!(
            unverified.in_dropped_slot_stretches.is_empty(),
            "{name}: the oracle is expected to cover the whole capture"
        );
    }
}

/// Every golden file must be exercised by exactly one test, so a newly added (or renamed)
/// expectation can never be silently skipped.
#[test]
fn every_golden_file_is_covered_by_a_test() {
    let on_disk = golden_names();
    let mut covered: Vec<String> = UART_CASES
        .iter()
        .chain(SPI_CASES)
        .chain(I2C_CASES)
        .chain(CAN_CASES)
        .chain(ONEWIRE_CASES)
        .map(|s| s.to_string())
        .collect();
    covered.sort();
    assert_eq!(on_disk, covered, "golden files on disk vs. cases listed in this test file");
}
