use crate::registry::{
    ChannelDecl, DecodeRequest, DecoderError, DecoderMeta, OptionDecl, ProtocolDecoder, Result,
};
use bus_badger_core::{CaptureStore, DecodedFrame, FrameSeverity};
use serde_json::json;

pub struct OneWireDecoder;

fn rom_command_name(cmd: u8) -> Option<&'static str> {
    match cmd {
        0xF0 => Some("SEARCH ROM"),
        0x33 => Some("READ ROM"),
        0x55 => Some("MATCH ROM"),
        0xCC => Some("SKIP ROM"),
        0xEC => Some("ALARM SEARCH"),
        0x3C => Some("OVERDRIVE SKIP ROM"),
        0x69 => Some("OVERDRIVE MATCH ROM"),
        _ => None,
    }
}

struct TimingThresholds {
    reset_min_us: f64,
    presence_wait_max_us: f64,
    presence_min_us: f64,
    presence_max_us: f64,
    bit_zero_min_us: f64,
    bit_min_us: f64,
}

impl TimingThresholds {
    fn for_speed(overdrive: bool) -> Self {
        if overdrive {
            Self {
                reset_min_us: 40.0,
                presence_wait_max_us: 20.0,
                presence_min_us: 4.0,
                presence_max_us: 40.0,
                bit_zero_min_us: 4.0,
                bit_min_us: 0.3,
            }
        } else {
            Self {
                reset_min_us: 300.0,
                presence_wait_max_us: 120.0,
                presence_min_us: 30.0,
                presence_max_us: 300.0,
                bit_zero_min_us: 30.0,
                bit_min_us: 0.5,
            }
        }
    }
}

impl ProtocolDecoder for OneWireDecoder {
    fn meta(&self) -> DecoderMeta {
        DecoderMeta {
            id: "onewire".into(),
            name: "1-Wire (Dallas/Maxim)".into(),
            description: "1-Wire single-wire serial bus decoder supporting Standard & Overdrive speeds, Reset/Presence detection, and ROM commands".into(),
            tier: "rust".into(),
            channels: vec![ChannelDecl {
                id: "owr".into(),
                name: "1-Wire DQ".into(),
                required: true,
                description: "Open-drain 1-Wire data line (idle high)".into(),
            }],
            options: vec![OptionDecl {
                id: "speed".into(),
                name: "Bus Speed".into(),
                description: "1-Wire timing mode".into(),
                default: json!("standard"),
                choices: vec![json!("standard"), json!("overdrive")],
            }],
        }
    }

    fn decode(&self, capture: &CaptureStore, request: &DecodeRequest) -> Result<Vec<DecodedFrame>> {
        let ch = request.required_channel("owr")?;
        let speed = request.option_str("speed", "standard")?;
        let overdrive = match speed {
            "standard" => false,
            "overdrive" => true,
            other => {
                return Err(DecoderError::InvalidOption(
                    "speed".into(),
                    format!("unsupported speed '{other}' (expected 'standard' or 'overdrive')"),
                ))
            }
        };

        let start = request.start_sample.unwrap_or(0);
        let end = request
            .end_sample
            .unwrap_or(capture.sample_count())
            .min(capture.sample_count());
        if start >= end {
            return Ok(Vec::new());
        }

        let sr = capture.sample_rate() as f64;
        if sr <= 0.0 {
            return Ok(Vec::new());
        }
        let thresholds = TimingThresholds::for_speed(overdrive);

        // Extract all low pulses `(fall_sample, rise_sample)` in [start, end).
        let edges = capture.edges_in_range(ch, start, end, None)?;
        let mut pulses: Vec<(u64, u64)> = Vec::new();
        let mut low_start: Option<u64> = if capture.sample_at(ch, start)? == 0 {
            Some(start)
        } else {
            None
        };
        for e in edges {
            if e.level == 0 {
                if low_start.is_none() {
                    low_start = Some(e.sample);
                }
            } else if let Some(ls) = low_start.take() {
                if e.sample > ls {
                    pulses.push((ls, e.sample));
                }
            }
        }

        let mut frames = Vec::new();
        let mut bit_buf: u8 = 0;
        let mut bit_count: u8 = 0;
        let mut byte_start: u64 = 0;
        let mut expect_rom_cmd = false;

        let mut idx = 0;
        while idx < pulses.len() {
            let (p_start, p_end) = pulses[idx];
            let dur_us = ((p_end - p_start) as f64 / sr) * 1e6;

            // Reject sub-microsecond glitches below minimum valid slot width.
            if dur_us < thresholds.bit_min_us {
                idx += 1;
                continue;
            }

            if dur_us >= thresholds.reset_min_us {
                // Any partial byte before a reset is discarded.
                bit_buf = 0;
                bit_count = 0;

                // Check next pulse for a slave presence detect pulse.
                let mut presence = false;
                let mut presence_us: Option<f64> = None;
                let mut frame_end = p_end;

                if idx + 1 < pulses.len() {
                    let (n_start, n_end) = pulses[idx + 1];
                    let gap_us = ((n_start - p_end) as f64 / sr) * 1e6;
                    let n_dur_us = ((n_end - n_start) as f64 / sr) * 1e6;
                    if gap_us <= thresholds.presence_wait_max_us
                        && n_dur_us >= thresholds.presence_min_us
                        && n_dur_us <= thresholds.presence_max_us
                    {
                        presence = true;
                        presence_us = Some((n_dur_us * 100.0).round() / 100.0);
                        frame_end = n_end;
                        idx += 1; // Consume presence pulse
                    }
                }

                expect_rom_cmd = presence;
                let severity = if presence {
                    FrameSeverity::Info
                } else {
                    FrameSeverity::Warning
                };
                let label = if presence {
                    "RESET + PRESENCE".to_string()
                } else {
                    "RESET (NO PRESENCE)".to_string()
                };

                frames.push(
                    DecodedFrame::new(p_start, frame_end, "reset", label)
                        .with_severity(severity)
                        .with_field("presence", json!(presence))
                        .with_field("reset_us", json!((dur_us * 100.0).round() / 100.0))
                        .with_field("presence_us", json!(presence_us))
                        .with_field("speed", json!(speed)),
                );

                idx += 1;
                continue;
            }

            // Data bit slot (LSB-first): short low pulse = 1, long low pulse = 0.
            let bit = u8::from(dur_us < thresholds.bit_zero_min_us);
            if bit_count == 0 {
                byte_start = p_start;
            }
            bit_buf |= bit << bit_count;
            bit_count += 1;

            if bit_count == 8 {
                let value = bit_buf;
                let hex = format!("0x{value:02X}");
                let rom_cmd = if expect_rom_cmd {
                    expect_rom_cmd = false;
                    rom_command_name(value)
                } else {
                    None
                };

                let (frame_type, label, severity) = if let Some(name) = rom_cmd {
                    ("rom_command", format!("{name} ({hex})"), FrameSeverity::Info)
                } else {
                    ("data", hex.clone(), FrameSeverity::Normal)
                };

                let mut frame = DecodedFrame::new(byte_start, p_end, frame_type, label)
                    .with_severity(severity)
                    .with_field("value", json!(value))
                    .with_field("hex", json!(hex));
                if let Some(cmd) = rom_cmd {
                    frame = frame.with_field("command", json!(cmd));
                }
                frames.push(frame);

                bit_buf = 0;
                bit_count = 0;
            }

            idx += 1;
        }

        Ok(frames)
    }
}
