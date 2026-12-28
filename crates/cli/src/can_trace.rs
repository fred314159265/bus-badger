//! The text form of the CAN decoder's `detail=fields|bits` output: one line per frame field,
//! the bits on the wire, what is wrong with them, and the received and expected CRC.

use bus_badger_core::DecodedFrame;
use serde_json::Value;
use std::collections::BTreeMap;
use std::fmt::Write;

const INDENT: &str = "    ";
const DEFAULT_BITRATE: f64 = 500_000.0;

/// How the `WIRE` column marks stuff bits. Printed once, above the frames.
pub const WIRE_LEGEND: &str = "Wire bits: 0/1 as sampled (dominant/recessive), (x) dynamic stuff bit, [x] fixed stuff bit, {x} stuff bit placed by recovery. Phase: N nominal, D data bitrate.";

pub fn has_bits(frame: &DecodedFrame) -> bool {
    frame
        .fields
        .get("can_trace")
        .is_some_and(|trace| trace["bits"].is_object())
}

/// The lines to print below a frame. Empty for a frame without CAN detail, so that the
/// default output is not changed.
pub fn describe(frame: &DecodedFrame) -> String {
    let mut out = String::new();
    if frame.fields.get("recovered") == Some(&Value::Bool(true)) {
        let original = frame.fields.get("original_error").and_then(Value::as_str);
        let _ = writeln!(
            out,
            "{INDENT}Recovered by the adaptive retry. The strict decode failed with: {}",
            original.unwrap_or("unknown error")
        );
    }
    if frame.fields.get("fd_variant").and_then(Value::as_str) == Some("non_iso") {
        let _ = writeln!(out, "{INDENT}Decoded as non-ISO (Bosch) CAN FD");
    }
    if let Some(trace) = frame.fields.get("can_trace") {
        describe_trace(&mut out, trace, frame);
        describe_crc(&mut out, frame);
    }
    out
}

fn describe_trace(out: &mut String, trace: &Value, frame: &DecodedFrame) {
    let bits = WireBits::parse(&trace["bits"]);
    let _ = write!(
        out,
        "{INDENT}{:<14} {:<12} {:<12} {:<12}",
        "FIELD", "START", "END", "VALUE"
    );
    if bits.is_some() {
        let _ = write!(out, " {:<5} {:<23} WIRE", "PHASE", "SAMPLED AT");
    }
    end_line(out);

    for field in trace["fields"].as_array().into_iter().flatten() {
        let name = field["name"].as_str().unwrap_or("?");
        let start = field["start_sample"].as_u64().unwrap_or(0);
        let end = field["end_sample"].as_u64().unwrap_or(start);
        let value = field["value"]
            .as_u64()
            .map_or_else(|| "-".to_string(), |v| format_value(name, v, frame));
        let _ = write!(out, "{INDENT}{name:<14} {start:<12} {end:<12} {value:<12}");
        if let Some(bits) = &bits {
            let _ = write!(out, " {}", bits.within(start, end));
        }
        end_line(out);
        if let Some(issue) = field["issue"].as_str() {
            let _ = write!(out, "{INDENT}  ! {name}: {issue}");
            if let Some(at) = field["error_sample"].as_u64() {
                let _ = write!(out, " (at sample {at})");
            }
            end_line(out);
        }
    }
}

/// End a line of padded columns without leaving trailing spaces.
fn end_line(out: &mut String) {
    out.truncate(out.trim_end_matches(' ').len());
    out.push('\n');
}

fn crc_bits(frame: &DecodedFrame) -> u64 {
    frame.fields.get("crc_bits").and_then(Value::as_u64)
        .filter(|width| matches!(width, 17 | 21))
        .unwrap_or(15)
}

fn format_crc(crc: u64, bits: u64) -> String {
    format!("0x{crc:0width$X}", width = bits.div_ceil(4) as usize)
}

/// Identifiers, data bytes and the CRC in hex; flags, lengths and counts in decimal.
fn format_value(name: &str, value: u64, frame: &DecodedFrame) -> String {
    let is_data_byte = name
        .strip_prefix('D')
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
    match name {
        "ID" => format!("0x{value:03X}"),
        "ID_EXT" => format!("0x{value:05X}"),
        "CRC" => format_crc(value, crc_bits(frame)),
        _ if is_data_byte => format!("0x{value:02X}"),
        _ => value.to_string(),
    }
}

fn describe_crc(out: &mut String, frame: &DecodedFrame) {
    let crc = |id: &str| frame.fields.get(id).and_then(Value::as_u64);
    let (Some(received), Some(expected)) = (crc("crc"), crc("crc_expected")) else {
        return;
    };
    let bits = crc_bits(frame);
    let _ = writeln!(
        out,
        "{INDENT}CRC-{bits}: received {}, expected {} ({})",
        format_crc(received, bits),
        format_crc(expected, bits),
        if received == expected { "match" } else { "MISMATCH" }
    );
}

/// The parallel bit arrays of a `detail=bits` trace.
struct WireBits<'a> {
    samples: Vec<u64>,
    values: &'a [u8],
    kinds: &'a [u8],
    phases: &'a [u8],
}

impl<'a> WireBits<'a> {
    fn parse(bits: &'a Value) -> Option<Self> {
        let samples = bits["samples"].as_array()?;
        let samples: Vec<u64> = samples.iter().filter_map(Value::as_u64).collect();
        let (values, kinds, phases) = (
            bits["values"].as_str()?.as_bytes(),
            bits["kinds"].as_str()?.as_bytes(),
            bits["phases"].as_str()?.as_bytes(),
        );
        let parallel = [values, kinds, phases].iter().all(|s| s.len() == samples.len());
        parallel.then_some(Self { samples, values, kinds, phases })
    }

    /// The phase, first and last sample point and wire bits of the bits sampled in
    /// `[start, end)`.
    fn within(&self, start: u64, end: u64) -> String {
        let from = self.samples.partition_point(|&s| s < start);
        let to = self.samples.partition_point(|&s| s < end).max(from);
        if from == to {
            return format!("{:<5} {:<23} -", "-", "-");
        }
        let mut phases = String::new();
        for &phase in &self.phases[from..to] {
            let phase = char::from(phase);
            if !phases.contains(phase) {
                if !phases.is_empty() {
                    phases.push('/');
                }
                phases.push(phase);
            }
        }
        let mut wire = String::new();
        for (&value, &kind) in self.values[from..to].iter().zip(&self.kinds[from..to]) {
            let value = char::from(value);
            let _ = match kind {
                b's' => write!(wire, "({value})"),
                b'f' => write!(wire, "[{value}]"),
                b'r' => write!(wire, "{{{value}}}"),
                _ => write!(wire, "{value}"),
            };
        }
        let (first, last) = (self.samples[from], self.samples[to - 1]);
        let sampled = if first == last {
            first.to_string()
        } else {
            format!("{first}..{last}")
        };
        format!("{phases:<5} {sampled:<23} {wire}")
    }
}

/// What to do about frames whose trace the decoder left out because the decoded range holds
/// more frames than it traces; `None` when nothing was left out. `options` are the options
/// the CAN decoder ran with.
pub fn omitted_hint(
    frames: &[DecodedFrame],
    sample_rate: u64,
    options: &BTreeMap<String, Value>,
) -> Option<String> {
    let mut omitted = frames
        .iter()
        .filter(|f| f.fields.get("can_trace_omitted") == Some(&Value::Bool(true)));
    let first = omitted.next()?;
    let bitrate = options.get("bitrate").and_then(Value::as_f64).unwrap_or(DEFAULT_BITRATE);
    // The decoder is sure of a frame start only after seven recessive bits, and at least
    // ten (ACK delimiter, EOF, intermission) precede one that follows another frame.
    let lead_in = (9.0 * sample_rate as f64 / bitrate).ceil() as u64;
    Some(format!(
        "{} shown frame(s) have no field trace: the decoder traces only the first frames of the range it decodes. To trace the first of them, add --start-sample {} --end-sample {}",
        1 + omitted.count(),
        first.start_sample.saturating_sub(lead_in),
        first.end_sample
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn frame(fields: Value) -> DecodedFrame {
        let mut frame = DecodedFrame::new(1000, 2000, "can_frame", "0x123");
        frame.fields = serde_json::from_value(fields).unwrap();
        frame
    }

    #[test]
    fn a_frame_without_detail_adds_nothing() {
        let plain = frame(json!({ "id": 291, "crc": 1, "crc_expected": 2 }));
        assert_eq!(describe(&plain), "");
        assert!(!has_bits(&plain));
        assert_eq!(omitted_hint(&[plain], 1_000_000, &BTreeMap::new()), None);
    }

    #[test]
    fn stuff_bits_phases_issues_and_the_crc_pair_are_shown() {
        let traced = frame(json!({
            "crc": 0x1ABC, "crc_expected": 0x0ABC, "crc_bits": 17,
            "recovered": true, "original_error": "stuff error in D0", "fd_variant": "non_iso",
            "can_trace": {
                "fields": [
                    { "name": "BRS", "start_sample": 0, "end_sample": 20, "value": 1 },
                    { "name": "D0", "start_sample": 20, "end_sample": 40, "value": 10,
                      "issue": "six equal bits", "error_sample": 35 },
                    { "name": "CRC", "start_sample": 40, "end_sample": 50, "value": 0x1ABC,
                      "issue": "CRC mismatch" }
                ],
                "bits": {
                    "samples": [5, 15, 22, 27, 32, 37],
                    "values": "010110", "kinds": "..sfr.", "phases": "NDDDDD"
                }
            }
        }));
        let text = describe(&traced);
        let line = |name: &str| {
            text.lines()
                .find(|l| l.trim_start().starts_with(name))
                .unwrap_or_else(|| panic!("no {name} line in:\n{text}"))
                .split_whitespace()
                .collect::<Vec<_>>()
        };
        assert_eq!(line("BRS"), ["BRS", "0", "20", "1", "N/D", "5..15", "01"]);
        assert_eq!(line("D0"), ["D0", "20", "40", "0x0A", "D", "22..37", "(0)[1]{1}0"]);
        assert_eq!(line("CRC "), ["CRC", "40", "50", "0x01ABC", "-", "-", "-"]);
        assert!(text.contains("! D0: six equal bits (at sample 35)\n"), "{text}");
        assert!(text.contains("! CRC: CRC mismatch\n"), "{text}");
        assert!(
            text.contains("CRC-17: received 0x01ABC, expected 0x00ABC (MISMATCH)"),
            "{text}"
        );
        assert!(text.contains("failed with: stuff error in D0"), "{text}");
        assert!(text.contains("non-ISO"), "{text}");
        assert!(text.lines().all(|l| l == l.trim_end()), "{text}");
        assert!(has_bits(&traced));
    }

    #[test]
    fn a_partial_field_without_a_value_and_malformed_bits_are_tolerated() {
        let traced = frame(json!({
            "can_trace": {
                "fields": [{ "name": "DLC", "start_sample": 5, "end_sample": 9, "issue": "cut" }],
                "bits": { "samples": [6, 7], "values": "0", "kinds": ".", "phases": "N" }
            }
        }));
        let text = describe(&traced);
        assert!(text.contains("DLC") && text.contains("! DLC: cut"), "{text}");
        assert!(!text.contains("WIRE") && !text.contains("CRC-"), "{text}");
    }

    #[test]
    fn omitted_traces_come_with_a_window_that_starts_before_the_frame() {
        let traced = frame(json!({ "can_trace": { "fields": [] } }));
        let omitted = frame(json!({ "can_trace_omitted": true }));
        let options = BTreeMap::from([("bitrate".to_string(), json!(100_000))]);
        let hint =
            omitted_hint(&[traced, omitted.clone(), omitted], 1_000_000, &options).unwrap();
        assert!(hint.starts_with("2 shown frame(s)"), "{hint}");
        assert!(hint.ends_with("--start-sample 910 --end-sample 2000"), "{hint}");
    }
}
