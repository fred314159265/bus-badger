use crate::registry::{
    ChannelDecl, DecodeRequest, DecoderError, DecoderMeta, OptionDecl, ProtocolDecoder, Result,
};
use crate::stream::{self, DecodeControl, DecodeSummary, Emitter, Flow, FrameSink};
use bus_badger_core::{CaptureStore, DecodedFrame, EdgeCursor, FrameSeverity};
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

/// 1-Wire timing model (Maxim/Analog Devices AN126 / AN937 and the DS18B20 / DS2431 data
/// sheets), per bus speed.
///
/// A time slot starts on a falling edge. The master decides the bit value by sampling the bus
/// a fixed time after that edge: within 15 us at standard speed (tLOW1 <= 15 us for a
/// write-1 / read slot, tRDV = 15 us for the slave's answer) and within 2 us in overdrive.
/// A slave that answers 0 only has to hold the bus low until that sample point, and real
/// devices release it shortly after (a DS18B20 holds for roughly 26-30 us), so the level at
/// the sample point is the only thing that distinguishes a slave's 0 from a 1.
struct TimingThresholds {
    reset_min_us: f64,
    presence_wait_max_us: f64,
    presence_min_us: f64,
    presence_max_us: f64,
    /// Offset of the master sample point from the falling edge that starts the slot.
    sample_point_us: f64,
    /// Minimum time-slot length (tSLOT min). Edges inside a slot belong to that slot.
    slot_min_us: f64,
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
                sample_point_us: 2.0,
                slot_min_us: 6.0,
                bit_min_us: 0.3,
            }
        } else {
            Self {
                reset_min_us: 300.0,
                presence_wait_max_us: 120.0,
                presence_min_us: 30.0,
                presence_max_us: 300.0,
                sample_point_us: 15.0,
                slot_min_us: 60.0,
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
        let result = self.decode_frames(capture, request).map(|frames| {
            crate::registry::with_unknown_option_warnings(&self.meta(), capture, request, frames)
        });
        // While both implementations exist, every decode in the unit tests is checked
        // against the streaming path.
        #[cfg(test)]
        stream::assert_stream_matches(self, capture, request, &result);
        result
    }

    fn decode_stream(
        &self,
        capture: &CaptureStore,
        request: &DecodeRequest,
        sink: &mut dyn FrameSink,
        control: DecodeControl<'_>,
    ) -> Result<DecodeSummary> {
        let cfg = OneWireConfig::parse(capture, request)?;
        stream::run(&self.meta(), capture, request, sink, control, |start, end, out| {
            let mut pulses = LowPulses::new(capture, cfg.ch, start, end)?;
            let result = stream_onewire(capture, &cfg, end, &mut pulses, out);
            out.note_edge_buffer(pulses.cursor.peak_buffered_edges());
            result
        })
    }
}

impl OneWireDecoder {
    fn decode_frames(&self, capture: &CaptureStore, request: &DecodeRequest) -> Result<Vec<DecodedFrame>> {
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

        let sr = capture.sample_rate() as f64;
        let thresholds = TimingThresholds::for_speed(overdrive);
        let sample_offset = (thresholds.sample_point_us * 1e-6 * sr).round() as u64;
        let slot_samples = (thresholds.slot_min_us * 1e-6 * sr).round() as u64;
        if sample_offset < 2 {
            let min_rate = (2.0 / (thresholds.sample_point_us * 1e-6)).ceil() as u64;
            return Err(DecoderError::InvalidOption(
                "speed".into(),
                format!(
                    "sample rate {} Hz is too low for {speed}-speed 1-Wire (need >= {min_rate} Hz to resolve the {} us bit sample point)",
                    capture.sample_rate(),
                    thresholds.sample_point_us
                ),
            ));
        }

        let start = request.start_sample.unwrap_or(0);
        let end = request
            .end_sample
            .unwrap_or(capture.sample_count())
            .min(capture.sample_count());
        if start >= end {
            return Ok(Vec::new());
        }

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
        // First sample after the current time slot. Low pulses that start before it are part
        // of that slot (edge chatter, or the slave taking over the bus), not new slots.
        let mut slot_end: u64 = 0;

        let mut idx = 0;
        while idx < pulses.len() {
            let (p_start, p_end) = pulses[idx];
            let dur_us = ((p_end - p_start) as f64 / sr) * 1e6;

            if dur_us >= thresholds.reset_min_us {
                // Any partial byte before a reset is discarded.
                bit_buf = 0;
                bit_count = 0;
                slot_end = 0;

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

            // Still inside the previous time slot: not a new bit.
            if p_start < slot_end {
                idx += 1;
                continue;
            }

            // Reject sub-microsecond glitches below minimum valid slot width.
            if dur_us < thresholds.bit_min_us {
                idx += 1;
                continue;
            }

            // Data bit slot (LSB-first). The bit is the bus level at the master sample point.
            let sample_pos = p_start + sample_offset;
            if sample_pos >= end {
                break;
            }
            let bit = capture.sample_at(ch, sample_pos)?;
            slot_end = p_start + slot_samples;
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

/// Validated 1-Wire options and the timing derived from them.
struct OneWireConfig {
    ch: usize,
    speed: &'static str,
    thresholds: TimingThresholds,
    /// Sample rate in Hz.
    sr: f64,
    /// Master sample point, in samples after the falling edge of a slot.
    sample_offset: u64,
    /// Minimum slot length in samples.
    slot_samples: u64,
}

impl OneWireConfig {
    fn parse(capture: &CaptureStore, request: &DecodeRequest) -> Result<Self> {
        let ch = request.required_channel("owr")?;
        let (speed, overdrive) = match request.option_str("speed", "standard")? {
            "standard" => ("standard", false),
            "overdrive" => ("overdrive", true),
            other => {
                return Err(DecoderError::InvalidOption(
                    "speed".into(),
                    format!("unsupported speed '{other}' (expected 'standard' or 'overdrive')"),
                ))
            }
        };

        let sr = capture.sample_rate() as f64;
        let thresholds = TimingThresholds::for_speed(overdrive);
        let sample_offset = (thresholds.sample_point_us * 1e-6 * sr).round() as u64;
        let slot_samples = (thresholds.slot_min_us * 1e-6 * sr).round() as u64;
        if sample_offset < 2 {
            let min_rate = (2.0 / (thresholds.sample_point_us * 1e-6)).ceil() as u64;
            return Err(DecoderError::InvalidOption(
                "speed".into(),
                format!(
                    "sample rate {} Hz is too low for {speed}-speed 1-Wire (need >= {min_rate} Hz to resolve the {} us bit sample point)",
                    capture.sample_rate(),
                    thresholds.sample_point_us
                ),
            ));
        }
        Ok(Self {
            ch,
            speed,
            thresholds,
            sr,
            sample_offset,
            slot_samples,
        })
    }
}

/// The low pulses `(fall_sample, rise_sample)` of a line, one at a time, with one pulse of
/// look-ahead. A low level that has not ended by the end of the range is not a pulse.
struct LowPulses<'a> {
    cursor: EdgeCursor<'a>,
    low_start: Option<u64>,
    peeked: Option<(u64, u64)>,
}

impl<'a> LowPulses<'a> {
    fn new(capture: &'a CaptureStore, ch: usize, start: u64, end: u64) -> bus_badger_core::Result<Self> {
        let low_start = if capture.sample_at(ch, start)? == 0 {
            Some(start)
        } else {
            None
        };
        Ok(Self {
            cursor: EdgeCursor::new(capture, ch, start, end)?,
            low_start,
            peeked: None,
        })
    }

    fn scan(&mut self) -> bus_badger_core::Result<Option<(u64, u64)>> {
        while let Some(e) = self.cursor.next_edge()? {
            if e.level == 0 {
                if self.low_start.is_none() {
                    self.low_start = Some(e.sample);
                }
            } else if let Some(ls) = self.low_start.take() {
                if e.sample > ls {
                    return Ok(Some((ls, e.sample)));
                }
            }
        }
        Ok(None)
    }

    fn next_pulse(&mut self) -> bus_badger_core::Result<Option<(u64, u64)>> {
        match self.peeked.take() {
            Some(pulse) => Ok(Some(pulse)),
            None => self.scan(),
        }
    }

    fn peek(&mut self) -> bus_badger_core::Result<Option<(u64, u64)>> {
        if self.peeked.is_none() {
            self.peeked = self.scan()?;
        }
        Ok(self.peeked)
    }
}

fn stream_onewire(
    capture: &CaptureStore,
    cfg: &OneWireConfig,
    end: u64,
    pulses: &mut LowPulses<'_>,
    out: &mut Emitter<'_, '_>,
) -> Flow {
    let thresholds = &cfg.thresholds;
    let sr = cfg.sr;
    let mut bit_buf: u8 = 0;
    let mut bit_count: u8 = 0;
    let mut byte_start: u64 = 0;
    let mut expect_rom_cmd = false;
    // First sample after the current time slot. Low pulses that start before it are part
    // of that slot (edge chatter, or the slave taking over the bus), not new slots.
    let mut slot_end: u64 = 0;

    while let Some((p_start, p_end)) = pulses.next_pulse()? {
        out.checkpoint(p_start)?;
        let dur_us = ((p_end - p_start) as f64 / sr) * 1e6;

        if dur_us >= thresholds.reset_min_us {
            // Any partial byte before a reset is discarded.
            bit_buf = 0;
            bit_count = 0;
            slot_end = 0;

            // Check next pulse for a slave presence detect pulse.
            let mut presence = false;
            let mut presence_us: Option<f64> = None;
            let mut frame_end = p_end;

            if let Some((n_start, n_end)) = pulses.peek()? {
                let gap_us = ((n_start - p_end) as f64 / sr) * 1e6;
                let n_dur_us = ((n_end - n_start) as f64 / sr) * 1e6;
                if gap_us <= thresholds.presence_wait_max_us
                    && n_dur_us >= thresholds.presence_min_us
                    && n_dur_us <= thresholds.presence_max_us
                {
                    presence = true;
                    presence_us = Some((n_dur_us * 100.0).round() / 100.0);
                    frame_end = n_end;
                    pulses.next_pulse()?; // Consume presence pulse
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

            out.emit(
                DecodedFrame::new(p_start, frame_end, "reset", label)
                    .with_severity(severity)
                    .with_field("presence", json!(presence))
                    .with_field("reset_us", json!((dur_us * 100.0).round() / 100.0))
                    .with_field("presence_us", json!(presence_us))
                    .with_field("speed", json!(cfg.speed)),
            )?;
            continue;
        }

        // Still inside the previous time slot: not a new bit.
        if p_start < slot_end {
            continue;
        }

        // Reject sub-microsecond glitches below minimum valid slot width.
        if dur_us < thresholds.bit_min_us {
            continue;
        }

        // Data bit slot (LSB-first). The bit is the bus level at the master sample point.
        let sample_pos = p_start + cfg.sample_offset;
        if sample_pos >= end {
            break;
        }
        let bit = capture.sample_at(cfg.ch, sample_pos)?;
        slot_end = p_start + cfg.slot_samples;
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
            out.emit(frame)?;

            bit_buf = 0;
            bit_count = 0;
        }
    }
    Ok(())
}
