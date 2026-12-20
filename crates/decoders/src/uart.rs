use crate::registry::{
    ChannelDecl, DecodeRequest, DecoderError, DecoderMeta, OptionDecl, ProtocolDecoder, Result,
};
use bus_badger_core::{CaptureStore, DecodedFrame, FrameSeverity};
use serde_json::json;

pub struct UartDecoder;

impl ProtocolDecoder for UartDecoder {
    fn meta(&self) -> DecoderMeta {
        DecoderMeta {
            id: "uart".into(),
            name: "UART / Async Serial".into(),
            description: "Asynchronous serial decoder (configurable baud, data bits, parity, stop bits, polarity)".into(),
            tier: "rust".into(),
            channels: vec![ChannelDecl {
                id: "rx".into(),
                name: "RX / Data".into(),
                required: true,
                description: "Serial data line".into(),
            }],
            options: vec![
                OptionDecl {
                    id: "baud".into(),
                    name: "Baud Rate".into(),
                    description: "Bit rate in bits/second".into(),
                    default: json!(115200),
                    choices: vec![],
                },
                OptionDecl {
                    id: "data_bits".into(),
                    name: "Data Bits".into(),
                    description: "Bits per frame (5..=9)".into(),
                    default: json!(8),
                    choices: vec![json!(5), json!(6), json!(7), json!(8), json!(9)],
                },
                OptionDecl {
                    id: "parity".into(),
                    name: "Parity".into(),
                    description: "Parity mode".into(),
                    default: json!("none"),
                    choices: vec![json!("none"), json!("even"), json!("odd")],
                },
                OptionDecl {
                    id: "stop_bits".into(),
                    name: "Stop Bits".into(),
                    description: "Number of stop bits (1 or 2)".into(),
                    default: json!(1),
                    choices: vec![json!(1), json!(2)],
                },
                OptionDecl {
                    id: "bit_order".into(),
                    name: "Bit Order".into(),
                    description: "Transmission bit order".into(),
                    default: json!("lsb"),
                    choices: vec![json!("lsb"), json!("msb")],
                },
                OptionDecl {
                    id: "invert".into(),
                    name: "Invert Polarity".into(),
                    description: "Invert signal (idle low, start high)".into(),
                    default: json!(false),
                    choices: vec![json!(false), json!(true)],
                },
            ],
        }
    }

    fn decode(&self, capture: &CaptureStore, request: &DecodeRequest) -> Result<Vec<DecodedFrame>> {
        let ch = request.required_channel("rx")?;
        let baud = request.option_u64("baud", 115_200)?;
        if baud == 0 {
            return Err(DecoderError::InvalidOption(
                "baud".into(),
                "must be > 0".into(),
            ));
        }
        let data_bits = request.option_u64("data_bits", 8)? as u32;
        if !(5..=9).contains(&data_bits) {
            return Err(DecoderError::InvalidOption(
                "data_bits".into(),
                "must be between 5 and 9".into(),
            ));
        }
        let parity = request.option_str("parity", "none")?;
        let has_parity = match parity {
            "none" => false,
            "even" | "odd" => true,
            other => {
                return Err(DecoderError::InvalidOption(
                    "parity".into(),
                    format!("unsupported parity '{other}'"),
                ))
            }
        };
        let stop_bits = request.option_u64("stop_bits", 1)?;
        let msb_first = match request.option_str("bit_order", "lsb")? {
            "lsb" => false,
            "msb" => true,
            other => {
                return Err(DecoderError::InvalidOption(
                    "bit_order".into(),
                    format!("unsupported bit_order '{other}'"),
                ))
            }
        };
        let invert = request.option_bool("invert", false)?;

        let start = request.start_sample.unwrap_or(0);
        let end = request
            .end_sample
            .unwrap_or(capture.sample_count())
            .min(capture.sample_count());
        if start >= end {
            return Ok(Vec::new());
        }

        let bit_samples = capture.sample_rate() as f64 / baud as f64;
        let start_edge_level = u8::from(invert); // Normal idle=1, start=0; inverted idle=0, start=1

        // Use fast bit-parallel edge scan to skip idle spans in O(words).
        let edges = capture.edges_in_range(ch, start, end, None)?;
        let mut frames: Vec<DecodedFrame> = Vec::new();
        let mut min_next_sample = start;

        for edge in edges {
            if edge.sample < min_next_sample || edge.level != start_edge_level {
                continue;
            }

            let frame_start = edge.sample;
            let sample_at_bit = |bit_index: f64| -> Result<Option<u8>> {
                let idx = (frame_start as f64 + bit_samples * (bit_index + 0.5)).round() as u64;
                if idx >= end {
                    return Ok(None);
                }
                let raw = capture.sample_at(ch, idx)?;
                Ok(Some(if invert { raw ^ 1 } else { raw }))
            };

            // Verify start bit center is still 0 (reject narrow noise glitches).
            let Some(start_val) = sample_at_bit(0.0)? else {
                break;
            };
            if start_val != 0 {
                continue;
            }

            // Sample data bits
            let mut value: u16 = 0;
            let mut ones: u32 = 0;
            let mut truncated = false;
            for i in 0..data_bits {
                let Some(bit) = sample_at_bit(1.0 + i as f64)? else {
                    truncated = true;
                    break;
                };
                if bit != 0 {
                    ones += 1;
                    let shift = if msb_first { data_bits - 1 - i } else { i };
                    value |= 1u16 << shift;
                }
            }
            if truncated {
                break;
            }

            // Optional parity check
            let mut parity_ok = true;
            let mut cursor_bit = 1.0 + data_bits as f64;
            if has_parity {
                let Some(pbit) = sample_at_bit(cursor_bit)? else {
                    break;
                };
                let total_ones = ones + u32::from(pbit != 0);
                parity_ok = match parity {
                    "even" => total_ones.is_multiple_of(2),
                    "odd" => !total_ones.is_multiple_of(2),
                    _ => true,
                };
                cursor_bit += 1.0;
            }

            // Stop bit check
            let Some(stop_val) = sample_at_bit(cursor_bit)? else {
                break;
            };
            let framing_ok = stop_val == 1;

            let total_bits = cursor_bit + stop_bits as f64;
            let frame_end = (frame_start as f64 + bit_samples * total_bits)
                .round()
                .min(end as f64) as u64;

            let ascii = if value <= 0x7F {
                let ch_byte = value as u8;
                if ch_byte.is_ascii_graphic() || ch_byte == b' ' {
                    Some((ch_byte as char).to_string())
                } else {
                    match ch_byte {
                        b'\r' => Some("\\r".to_string()),
                        b'\n' => Some("\\n".to_string()),
                        b'\t' => Some("\\t".to_string()),
                        _ => None,
                    }
                }
            } else {
                None
            };

            let hex = format!("0x{value:02X}");
            let label = match &ascii {
                Some(a) => format!("'{a}' ({hex})"),
                None => hex.clone(),
            };

            let (frame_type, severity) = if !framing_ok {
                ("framing_error", FrameSeverity::Error)
            } else if !parity_ok {
                ("parity_error", FrameSeverity::Error)
            } else {
                ("data", FrameSeverity::Normal)
            };

            let mut frame = DecodedFrame::new(frame_start, frame_end, frame_type, label)
                .with_severity(severity)
                .with_field("value", json!(value))
                .with_field("hex", json!(hex))
                .with_field("framing_ok", json!(framing_ok))
                .with_field("parity_ok", json!(parity_ok));
            if let Some(a) = ascii {
                frame = frame.with_field("ascii", json!(a));
            }
            if let Some(prev) = frames.last_mut() {
                if prev.end_sample > frame.start_sample {
                    prev.end_sample = frame.start_sample;
                }
            }
            frames.push(frame);

            if framing_ok {
                // Advance past center of first stop bit so next start edge can be caught even with slight baud drift.
                min_next_sample =
                    (frame_start as f64 + bit_samples * (cursor_bit + 0.5)).round() as u64;
            } else {
                min_next_sample = frame_end;
            }
        }

        Ok(frames)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn baud_mismatch_produces_no_overlapping_frames_and_reports_framing_errors() {
        // Synthesize 115200-baud 8N1 traffic at 1_152_000 samples/s (10 samples/bit).
        let sample_rate = 1_152_000u64;
        let bit_len = sample_rate / 115_200;
        let bytes: &[u8] = b"Hello, UART!";
        let total = bit_len * 20 * (bytes.len() as u64 + 2);
        let mut store = CaptureStore::with_default_channels(sample_rate, 1).unwrap();
        store.fill_range(0, 0, total, true).unwrap();

        let mut cursor = bit_len * 4;
        for &byte in bytes {
            let emit = |store: &mut CaptureStore, cursor: &mut u64, high: bool| {
                store.fill_range(0, *cursor, *cursor + bit_len, high).unwrap();
                *cursor += bit_len;
            };
            emit(&mut store, &mut cursor, false); // start
            for i in 0..8 {
                emit(&mut store, &mut cursor, ((byte >> i) & 1) != 0);
            }
            emit(&mut store, &mut cursor, true); // stop
            emit(&mut store, &mut cursor, true); // idle
            cursor += bit_len;
        }

        // Decode at the wrong baud (9600): framing errors expected, no overlaps.
        let req = DecodeRequest::new()
            .with_channel("rx", 0)
            .with_option("baud", json!(9600));
        let frames = UartDecoder.decode(&store, &req).unwrap();

        assert!(!frames.is_empty(), "expected at least one (mis)decoded frame");
        for pair in frames.windows(2) {
            assert!(
                pair[0].end_sample <= pair[1].start_sample,
                "overlapping frames: {:?} then {:?}",
                pair[0],
                pair[1]
            );
        }
        assert!(
            frames.iter().any(|f| f.frame_type == "framing_error"
                || f.fields.get("framing_ok") == Some(&json!(false))),
            "expected framing errors to still be reported: {frames:?}"
        );
    }
}
