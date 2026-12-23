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
use common::{
    can_fd_crc_field, can_fd_reference_bits, golden_names, load_capture, load_golden, run_decoder,
    Golden,
};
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
            "break" => {
                // Deliberate difference: sigrok first reports the start of a break as a 0x00
                // byte with a frame error and then, once the line is released, the break
                // itself over the same span. We report the break only.
                let covered = out.last().is_some_and(|prev: &Event| {
                    prev.facts.starts_with("data v=0x00") && prev.facts.ends_with("framing_ok=false")
                        && prev.positions[0].1 == u(ev, "s")
                });
                assert!(covered, "oracle break without its leading 0x00 frame error: {ev}");
                out.pop();
                // Both tools: from the falling edge to the edge where the line is released.
                out.push(
                    Event::new("break")
                        .at("start", u(ev, "s"), UART_START_TOLERANCE)
                        .at("end", u(ev, "e"), UART_START_TOLERANCE),
                );
            }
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

/// Every `incomplete_word` warning we emit on the SPI captures: `(case, start sample, bits)`.
/// The oracle has no counterpart, so these come from inspecting the captures.
///
/// `mx25l1605d_probe.sr` begins with CS already asserted, one bit into the flash chip's
/// 0x9F (RDID) command: both decoders see 0x3F as the first word, every word of that first
/// transaction is shifted by one bit, and seven clock pulses are left over when CS rises.
const SPI_INCOMPLETE_WORDS: &[(&str, u64, u64)] = &[("spi_mx25l1605d_probe", 90, 7)];

fn check_spi_incomplete_words(golden: &Golden, frames: &[DecodedFrame]) -> Result<(), String> {
    let actual: Vec<(u64, u64)> = frames
        .iter()
        .filter(|f| f.frame_type == "incomplete_word")
        .map(|f| (f.start_sample, field_u64(f, "bits")))
        .collect();
    let expected: Vec<(u64, u64)> = SPI_INCOMPLETE_WORDS
        .iter()
        .filter(|(case, _, _)| *case == golden.name)
        .map(|(_, start, bits)| (*start, *bits))
        .collect();
    if actual == expected {
        Ok(())
    } else {
        Err(format!(
            "{}: incomplete_word warnings (start, bits): expected {expected:?}, got {actual:?}",
            golden.name
        ))
    }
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
            // Deliberate difference: bits left over when CS is deasserted in the middle of a
            // word. libsigrokdecode drops them without a word; we report them. They are not
            // part of the sequence comparison, but they are not ignored either: see
            // `SPI_INCOMPLETE_WORDS`.
            "incomplete_word" => {}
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
/// falling edge, we re-anchor on falling edges near an expected bit boundary) and use
/// different default sample points (70 % vs. 75 %). A quarter of a bit time covers that.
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
                return Event::new(can_fd_frame_facts(
                    u(ev, "id"),
                    ev["ext"].as_bool().expect("ext"),
                    ev["brs"].as_bool().expect("brs"),
                    ev["esi"].as_bool().expect("esi"),
                    u(ev, "dlc"),
                    &value_list(&ev["data"]),
                    u(ev, "crc"),
                    ev["crc_type"].as_str().expect("crc_type"),
                    ev["ack"].as_bool().expect("ack"),
                ))
                .at("start", u(ev, "s"), 0)
                .at("end", u(ev, "e"), end_tolerance);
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
            "can_fd_frame" => {
                let data = value_list(&f.fields["data"]);
                let crc_bits = field_u64(f, "crc_bits") as u32;
                // The oracle reports the CRC field as transmitted, fixed stuff bits and all.
                // Rebuild that from what we decoded; it only works for a field without
                // errors, which is what `can_fd_frame` says it is.
                assert!(field_bool(f, "stuff_count_parity_ok") && field_bool(f, "fixed_stuff_ok"));
                let crc_field = can_fd_crc_field(
                    can_fd_last_bit_before_crc_field(field_u64(f, "dlc"), &data),
                    field_u64(f, "stuff_count") as u8,
                    field_u64(f, "crc"),
                    crc_bits,
                );
                Event::new(can_fd_frame_facts(
                    field_u64(f, "id"),
                    field_bool(f, "extended"),
                    field_bool(f, "brs"),
                    field_bool(f, "esi"),
                    field_u64(f, "dlc"),
                    &data,
                    crc_field,
                    &format!("CRC-{crc_bits}"),
                    field_bool(f, "ack"),
                ))
                .at("start", f.start_sample, 0)
                .at("end", f.end_sample, end_tolerance)
            }
            other => Event::new(format!("{other} ({})", f.label)).at("start", f.start_sample, 0),
        })
        .collect()
}

// ---- CAN FD ----
//
// Deliberate difference: libsigrokdecode does not take the CAN FD CRC field apart. Its "CRC-17
// sequence" / "CRC-21 sequence" value is the whole field as transmitted: a fixed stuff bit,
// the stuff count (3 bits, Gray coded) and its parity bit, then the CRC with a fixed stuff bit
// before every group of four bits (27 or 32 bits in total). It verifies none of it. We report
// stuff count, parity, CRC and the validity of the fixed stuff bits separately and check all
// of them. To compare, the transmitted field is rebuilt from our decoded values
// (`common::can_fd_crc_field`); and `can_fd_real_frames_carry_the_crc_the_standard_prescribes`
// computes what the field must be from the frame contents alone, independently of both
// decoders.

#[allow(clippy::too_many_arguments)]
fn can_fd_frame_facts(
    id: u64,
    ext: bool,
    brs: bool,
    esi: bool,
    dlc: u64,
    data: &[u64],
    crc_field: u64,
    crc_type: &str,
    ack: bool,
) -> String {
    format!(
        "fd_frame id=0x{id:X} ext={ext} brs={brs} esi={esi} dlc={dlc} data=[{}] crc_field=0x{crc_field:X} ({crc_type}) ack={ack}",
        hex_list(data)
    )
}

/// The last bit of the data field (of the DLC when there is no data): the bit the first
/// fixed stuff bit of the CRC field is the inverse of.
fn can_fd_last_bit_before_crc_field(dlc: u64, data: &[u64]) -> u8 {
    (data.last().copied().unwrap_or(dlc) & 1) as u8
}

/// CRC-15 of a CAN frame for the test side, written as polynomial long division so that it
/// shares no code (and no algorithm shape) with the decoder under test or with the oracle:
/// append 15 zero bits and XOR the generator x^15+x^14+x^10+x^8+x^7+x^4+x^3+1 in wherever a
/// leading 1 remains.
fn reference_crc15(message_bits: &[u8]) -> u16 {
    const GENERATOR: [u8; 16] = [1, 1, 0, 0, 0, 1, 0, 1, 1, 0, 0, 1, 1, 0, 0, 1];
    let mut work = message_bits.to_vec();
    work.extend([0u8; 15]);
    for i in 0..message_bits.len() {
        if work[i] == 1 {
            for (j, g) in GENERATOR.iter().enumerate() {
                work[i + j] ^= g;
            }
        }
    }
    work[message_bits.len()..]
        .iter()
        .fold(0u16, |crc, &bit| (crc << 1) | u16::from(bit))
}

/// The CRC a CAN 2.0 frame with these contents must carry.
fn can_frame_crc(id: u64, ext: bool, rtr: bool, dlc: u64, data: &[u64]) -> u16 {
    let field = |value: u64, width: u32| (0..width).rev().map(move |i| ((value >> i) & 1) as u8);
    let mut bits = vec![0u8]; // SOF
    if ext {
        bits.extend(field(id >> 18, 11));
        bits.extend([1, 1]); // SRR, IDE
        bits.extend(field(id, 18));
    } else {
        bits.extend(field(id, 11));
    }
    // Standard: RTR, IDE, r0. Extended: RTR, r1, r0.
    bits.extend([u8::from(rtr), 0, 0]);
    bits.extend(field(dlc, 4));
    for byte in data {
        bits.extend(field(*byte, 8));
    }
    reference_crc15(&bits)
}

/// What an undersampled CAN capture was checked against, for the test that pins the numbers.
#[derive(Debug, PartialEq)]
struct UndersampledCanSummary {
    oracle_frames: usize,
    oracle_crc_valid: usize,
    ours_valid: usize,
    ours_valid_not_in_oracle: usize,
}

/// Comparison for a CAN capture in which the oracle itself is not reliable.
///
/// `nmea2000_fuel_flow_gps_snippet.sr` is 250 kbit/s sampled at 500 kHz: two samples per
/// bit, on a real bus with slow recessive edges. A good part of the frames cannot be
/// recovered from those samples by any decoder, and libsigrokdecode's CAN decoder checks
/// neither the CRC nor bit stuffing, so it reports every one of them as a normal frame with
/// whatever bits it sampled. Comparing the full sequence would test agreement on garbage.
///
/// The frame's own CRC-15 is the arbiter instead (computed here by `reference_crc15`,
/// independent of both decoders):
///  * every oracle frame whose contents match its CRC is a correctly received frame and we
///    must report the same contents at the same position;
///  * every frame we report as valid must carry a correct CRC;
///  * frames where the oracle's contents fail the CRC are not compared.
fn check_can_undersampled_case(name: &str) -> Result<UndersampledCanSummary, String> {
    let golden = load_golden(name);
    let capture = load_capture(&golden.capture);
    let frames = run_decoder(&golden);
    let end_tolerance = can_end_tolerance(&golden, capture.sample_rate());
    let mut problems = Vec::new();

    let mut oracle_crc_valid = Vec::new();
    for ev in &golden.events {
        assert_eq!(kind(ev), "frame");
        let (id, ext, rtr) = (
            u(ev, "id"),
            ev["ext"].as_bool().expect("ext"),
            ev["rtr"].as_bool().expect("rtr"),
        );
        let data = value_list(&ev["data"]);
        let (Some(dlc), Some(crc)) = (ev["dlc"].as_u64(), ev["crc"].as_u64()) else {
            continue; // the oracle lost the frame before the CRC field
        };
        if u64::from(can_frame_crc(id, ext, rtr, dlc, &data)) != crc {
            continue;
        }
        let start = u(ev, "s");
        oracle_crc_valid.push(start);

        let expected = can_frame_facts(id, ext, rtr, dlc, &data, crc, ev["ack"].as_bool().expect("ack"));
        // The oracle flags a dominant CRC or ACK delimiter with a warning; for us that is a
        // form error (same contents, different frame type).
        let oracle_form_warning = ev["warnings"]
            .as_array()
            .is_some_and(|w| w.iter().any(|t| t.as_str().is_some_and(|t| t.contains("delimiter"))));
        let expected_type = if oracle_form_warning { "form_error" } else { "can_frame" };

        let Some(ours) = frames.iter().find(|f| f.start_sample == start) else {
            problems.push(format!("@{start}: oracle has CRC-valid {expected}; we have no frame there"));
            continue;
        };
        let actual = match ours.frame_type.as_str() {
            "can_frame" | "crc_error" | "form_error" => can_frame_facts(
                field_u64(ours, "id"),
                field_bool(ours, "extended"),
                field_bool(ours, "rtr"),
                field_u64(ours, "dlc"),
                &value_list(&ours.fields["data"]),
                field_u64(ours, "crc"),
                field_bool(ours, "ack"),
            ),
            other => format!("{other} ({})", ours.label),
        };
        if actual != expected || ours.frame_type != expected_type {
            problems.push(format!(
                "@{start}: oracle has CRC-valid {expected_type} {expected}
      we have {} {actual}",
                ours.frame_type
            ));
        } else if ours.end_sample.abs_diff(u(ev, "e")) > end_tolerance {
            problems.push(format!(
                "@{start}: frame end {} vs oracle {} (tolerance {end_tolerance})",
                ours.end_sample,
                u(ev, "e")
            ));
        }
    }

    let mut ours_valid = 0;
    let mut ours_valid_not_in_oracle = 0;
    for f in &frames {
        let computed_crc = || {
            can_frame_crc(
                field_u64(f, "id"),
                field_bool(f, "extended"),
                field_bool(f, "rtr"),
                field_u64(f, "dlc"),
                &value_list(&f.fields["data"]),
            )
        };
        match f.frame_type.as_str() {
            "can_frame" | "form_error" => {
                let computed = computed_crc();
                if u64::from(computed) != field_u64(f, "crc") {
                    problems.push(format!(
                        "@{}: we report '{}' as CRC-valid, but its contents have CRC 0x{computed:04X}",
                        f.start_sample, f.label
                    ));
                }
                if f.frame_type == "can_frame" {
                    ours_valid += 1;
                    if !oracle_crc_valid.contains(&f.start_sample) {
                        ours_valid_not_in_oracle += 1;
                    }
                }
            }
            "crc_error" => {
                if u64::from(computed_crc()) == field_u64(f, "crc") {
                    problems.push(format!(
                        "@{}: we report '{}' as a CRC error, but its CRC is correct",
                        f.start_sample, f.label
                    ));
                }
            }
            "stuff_error" | "error_frame" | "overload_frame" => {}
            other => problems.push(format!("@{}: unexpected frame type '{other}'", f.start_sample)),
        }
    }

    if problems.is_empty() {
        Ok(UndersampledCanSummary {
            oracle_frames: golden.events.len(),
            oracle_crc_valid: oracle_crc_valid.len(),
            ours_valid,
            ours_valid_not_in_oracle,
        })
    } else {
        Err(format!("{name}: {} problems:\n    {}", problems.len(), problems.join("\n    ")))
    }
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
// Decoders compared event by event in the oracle's own shape (I2S, SWD)
// ---------------------------------------------------------------------------------------------
//
// For these protocols both tools place every position on a clock edge, so there are no
// tolerances: our frames are converted into exactly the JSON events `regen_goldens.py` writes
// and must be equal to them. That also allows long dumps to be checked in full without storing
// them: the golden file holds the first events plus the event count and a digest of the whole
// dump (`oracle_digest`), and the same digest is computed over our events.

fn event(pairs: &[(&str, Value)]) -> Value {
    Value::Object(pairs.iter().map(|(k, v)| (k.to_string(), v.clone())).collect())
}

/// One event as canonical JSON: sorted keys, no spaces (the form `regen_goldens.py` digests).
fn canonical_line(event: &Value) -> String {
    let sorted: std::collections::BTreeMap<&String, &Value> =
        event.as_object().expect("event is an object").iter().collect();
    serde_json::to_string(&sorted).expect("event serialises")
}

fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0000_0100_0000_01B3);
    }
    hash
}

/// Compare our events with the oracle's: the stored events one by one, then (when the golden
/// file has one) the count and digest of the whole dump.
fn compare_exact(golden: &Golden, actual: &[Value]) -> Result<(), String> {
    let name = &golden.name;
    let in_stored_part = |ev: &&Value| golden.compare_until.is_none_or(|limit| u(ev, "s") <= limit);
    let head: Vec<&Value> = actual.iter().filter(in_stored_part).collect();
    for (idx, (exp, act)) in golden.events.iter().zip(&head).enumerate() {
        if canonical_line(exp) != canonical_line(act) {
            let context = |events: &[&Value]| {
                (idx.saturating_sub(2)..(idx + 3).min(events.len()))
                    .map(|i| format!("      {} [{i}] {}", if i == idx { ">>" } else { "  " }, canonical_line(events[i])))
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            return Err(format!(
                "{name}: event #{idx} differs\n    oracle (libsigrokdecode):\n{}\n    bus-badger ({}):\n{}",
                context(&golden.events.iter().collect::<Vec<_>>()),
                golden.decoder,
                context(&head)
            ));
        }
    }
    if golden.events.len() != head.len() {
        let idx = golden.events.len().min(head.len());
        return Err(format!(
            "{name}: oracle has {} stored events, bus-badger has {} in the same span; first unmatched: oracle {:?}, bus-badger {:?}",
            golden.events.len(),
            head.len(),
            golden.events.get(idx).map(canonical_line),
            head.get(idx).map(|e| canonical_line(e)),
        ));
    }
    if let Some(digest) = &golden.oracle_digest {
        let text: String = actual.iter().map(|e| canonical_line(e) + "\n").collect();
        let ours = format!("{:016x}", fnv1a64(text.as_bytes()));
        if actual.len() != digest.events || ours != digest.fnv1a64 {
            return Err(format!(
                "{name}: the stored events match, but the whole dump does not: oracle has {} events with digest {}, bus-badger has {} events with digest {ours}",
                digest.events,
                digest.fnv1a64,
                actual.len()
            ));
        }
    } else {
        assert!(golden.compare_until.is_none(), "{name}: truncated golden file without a digest");
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// I2S
// ---------------------------------------------------------------------------------------------

/// Both tools: a word runs from the falling SCK edge before its first bit to the falling SCK
/// edge after its last bit, and (with no word size configured) consists of every bit clocked
/// between two WS changes. No deliberate differences.
fn i2s_actual_events(frames: &[DecodedFrame]) -> Vec<Value> {
    frames
        .iter()
        .map(|f| match f.frame_type.as_str() {
            k @ ("left" | "right") => event(&[
                ("k", k.into()),
                ("s", f.start_sample.into()),
                ("e", f.end_sample.into()),
                ("v", field_u64(f, "value").into()),
            ]),
            // sigrok's wording for the same condition.
            "word_length_mismatch" => event(&[
                ("k", "warning".into()),
                ("s", f.start_sample.into()),
                ("e", f.end_sample.into()),
                (
                    "text",
                    format!(
                        "Received {}-bit word, expected {}-bit word",
                        field_u64(f, "bits"),
                        field_u64(f, "previous_bits")
                    )
                    .into(),
                ),
            ]),
            other => panic!("unmapped i2s frame type '{other}': {f:?}"),
        })
        .collect()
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
    if CAN_UNDERSAMPLED_CASES.contains(&name) {
        return check_can_undersampled_case(name).map(|_| ());
    }
    if golden.decoder == "i2s" {
        return compare_exact(&golden, &i2s_actual_events(&run_decoder(&golden)));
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
        "spi" => {
            check_spi_incomplete_words(&golden, &frames)?;
            (
                normalise_spi_expected(&golden),
                normalise_spi_actual(&golden, &frames),
            )
        }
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
    "can_fd_std_brs_8",
    "can_fd_std_without_brs_64",
    "can_fd_std_brs_64",
    "can_fd_ext_without_brs_8",
    "can_fd_ext_brs_8",
    "can_fd_ext_without_brs_64",
    "can_fd_ext_brs_64",
];

/// The CAN FD captures: one frame each, sent by a PEAK PCAN-USB Pro FD in ISO mode.
const CAN_FD_CASES: &[&str] = &[
    "can_fd_std_without_brs_8",
    "can_fd_std_brs_8",
    "can_fd_std_without_brs_64",
    "can_fd_std_brs_64",
    "can_fd_ext_without_brs_8",
    "can_fd_ext_brs_8",
    "can_fd_ext_without_brs_64",
    "can_fd_ext_brs_64",
];

/// CAN cases compared by `check_can_undersampled_case` instead of event by event.
const CAN_UNDERSAMPLED_CASES: &[&str] = &["can_nmea2000_250k_undersampled"];

const ONEWIRE_CASES: &[&str] = &[
    "onewire_owfs_ds18b20",
    "onewire_owfs_owdir",
    "onewire_owfs_ds28ea00",
    "onewire_2xds18b20",
];

const I2S_CASES: &[&str] = &["i2s_2ch_32bit_8khz_no_samplerate", "i2s_2ch_32bit_8khz"];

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

#[test]
fn i2s_matches_libsigrokdecode_on_real_captures() {
    check_cases(I2S_CASES);
}

/// Pins how much of the undersampled NMEA 2000 capture is actually verified, so that the
/// comparison in `check_can_undersampled_case` cannot quietly become vacuous.
#[test]
fn can_undersampled_capture_recovers_every_frame_the_oracle_received_intact() {
    let summary = check_can_undersampled_case("can_nmea2000_250k_undersampled")
        .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(
        summary,
        UndersampledCanSummary {
            // Of the 125 frames the oracle reports, only 73 have contents that match their
            // own CRC. All 73 are matched by `check_can_undersampled_case`.
            oracle_frames: 125,
            oracle_crc_valid: 73,
            // We recover 74 intact frames: 71 of those 73 (the other two have a dominant CRC
            // delimiter and are form errors for us, a warning for the oracle), plus three
            // that the oracle sampled wrongly. Those three are not oracle-verified; they are
            // vouched for by their CRC only.
            ours_valid: 74,
            ours_valid_not_in_oracle: 3,
        }
    );
}

/// Known-answer test for CRC-17, CRC-21, the stuff count and the fixed stuff bits against
/// real hardware: for each real CAN FD frame, the CRC field the standard prescribes for its
/// contents (computed by `common::can_fd_reference_bits`, which shares nothing with the decoder)
/// must be the field that was on the wire (as the oracle read it), and the decoder must have
/// taken that field apart correctly.
#[test]
fn can_fd_real_frames_carry_the_crc_the_standard_prescribes() {
    let (mut crc17_frames, mut crc21_frames) = (0, 0);
    for name in CAN_FD_CASES {
        let golden = load_golden(name);
        let frames = run_decoder(&golden);
        assert_eq!((golden.events.len(), frames.len()), (1, 1), "{name}");
        let (ev, frame) = (&golden.events[0], &frames[0]);
        let data = value_list(&ev["data"]);
        let expected = can_fd_reference_bits(
            u(ev, "id") as u32,
            ev["ext"].as_bool().unwrap(),
            ev["brs"].as_bool().unwrap(),
            ev["esi"].as_bool().unwrap(),
            u(ev, "dlc") as u8,
            &data.iter().map(|b| *b as u8).collect::<Vec<u8>>(),
        );
        let stuff_bits = expected.stuff_bits;
        assert_eq!(
            u(ev, "crc"),
            expected.crc_field,
            "{name}: CRC field on the wire (oracle) vs. the one computed from the frame contents"
        );

        assert_eq!(frame.frame_type, "can_fd_frame", "{name}: {frame:?}");
        assert_eq!(frame.severity, bus_badger_core::FrameSeverity::Normal, "{name}");
        assert_eq!(field_u64(frame, "stuff_bits") as usize, stuff_bits, "{name}");
        assert_eq!(field_u64(frame, "stuff_count") as usize, stuff_bits % 8, "{name}");
        assert_eq!(field_u64(frame, "stuff_count_expected") as usize, stuff_bits % 8, "{name}");
        assert_eq!(field_u64(frame, "crc"), field_u64(frame, "crc_expected"), "{name}");
        for flag in ["crc_ok", "stuff_count_ok", "stuff_count_parity_ok", "fixed_stuff_ok", "form_ok", "ack"] {
            assert!(field_bool(frame, flag), "{name}: {flag}");
        }
        assert_eq!(field_u64(frame, "length") as usize, data.len(), "{name}");
        match field_u64(frame, "crc_bits") {
            17 => crc17_frames += 1,
            21 => crc21_frames += 1,
            other => panic!("{name}: crc_bits {other}"),
        }
    }
    // Four frames with 8 data bytes (CRC-17) and four with 64 (CRC-21).
    assert_eq!((crc17_frames, crc21_frames), (4, 4));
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
        .chain(I2S_CASES)
        .map(|s| s.to_string())
        .collect();
    covered.sort();
    assert_eq!(on_disk, covered, "golden files on disk vs. cases listed in this test file");
}
