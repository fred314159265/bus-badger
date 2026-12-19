use crate::registry::{
    ChannelDecl, DecodeRequest, DecoderError, DecoderMeta, OptionDecl, ProtocolDecoder, Result,
};
use bus_badger_core::{CaptureStore, DecodedFrame, Edge, FrameSeverity};
use serde_json::json;

pub struct CanDecoder;

/// Single step of the ISO 11898-1 CAN 2.0 15-bit CRC (polynomial `0x4599`).
pub fn can_crc15_step(mut crc: u16, bit: u8) -> u16 {
    let nxt = (bit & 1) ^ (((crc >> 14) & 1) as u8);
    crc = (crc << 1) & 0x7FFF;
    if nxt != 0 {
        crc ^= 0x4599;
    }
    crc
}

fn next_edge_after(edges: &[Edge], sample: u64) -> Option<Edge> {
    let idx = edges.partition_point(|e| e.sample <= sample);
    edges.get(idx).copied()
}

fn first_edge_in_range(edges: &[Edge], lo: u64, hi: u64) -> Option<Edge> {
    let idx = edges.partition_point(|e| e.sample < lo);
    edges.get(idx).copied().filter(|e| e.sample < hi)
}

struct CanBitReader<'a> {
    capture: &'a CaptureStore,
    edges: &'a [Edge],
    ch: usize,
    end: u64,
    bit_samples: f64,
    sample_point_frac: f64,
    invert: bool,
    bit_start: f64,
    last_wire_bit: u8,
    run_bit: u8,
    run_len: u8,
    stuff_bits: u32,
    crc: u16,
    crc_enabled: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BitReadError {
    EndOfCapture,
    StuffError(u64),
}

impl<'a> CanBitReader<'a> {
    #[allow(clippy::too_many_arguments)]
    fn new(
        capture: &'a CaptureStore,
        edges: &'a [Edge],
        ch: usize,
        sof_sample: u64,
        end: u64,
        bit_samples: f64,
        sample_point_frac: f64,
        invert: bool,
    ) -> Self {
        // SOF is a dominant (0) bit at sof_sample.
        let mut r = Self {
            capture,
            edges,
            ch,
            end,
            bit_samples,
            sample_point_frac,
            invert,
            bit_start: sof_sample as f64,
            last_wire_bit: 0,
            run_bit: 0,
            run_len: 1,
            stuff_bits: 0,
            crc: 0,
            crc_enabled: true,
        };
        r.crc = can_crc15_step(r.crc, 0);
        r
    }

    fn wire_bit_at(&self, sample: u64) -> Option<u8> {
        if sample >= self.end {
            return None;
        }
        let raw = self.capture.sample_at(self.ch, sample).ok()?;
        Some(if self.invert { raw ^ 1 } else { raw })
    }

    /// Advance to the next raw bit cell on the wire, applying soft edge resynchronization
    /// when a transition occurs near the expected bit boundary.
    fn next_raw_bit(&mut self) -> std::result::Result<(u8, u64), BitReadError> {
        let prev_center = (self.bit_start + self.bit_samples * self.sample_point_frac).round() as u64;
        let expected_boundary = self.bit_start + self.bit_samples;

        let win_lo = (expected_boundary - self.bit_samples * 0.4).max(prev_center as f64 + 1.0) as u64;
        let win_hi = (expected_boundary + self.bit_samples * 0.4).min(self.end as f64) as u64;
        if win_lo < win_hi {
            if let Some(edge) = first_edge_in_range(self.edges, win_lo, win_hi) {
                let logical_level = if self.invert { edge.level ^ 1 } else { edge.level };
                if logical_level != self.last_wire_bit {
                    self.bit_start = edge.sample as f64;
                } else {
                    self.bit_start = expected_boundary;
                }
            } else {
                self.bit_start = expected_boundary;
            }
        } else {
            self.bit_start = expected_boundary;
        }

        let sample_pos = (self.bit_start + self.bit_samples * self.sample_point_frac).round() as u64;
        let bit = self.wire_bit_at(sample_pos).ok_or(BitReadError::EndOfCapture)?;
        self.last_wire_bit = bit;
        Ok((bit, sample_pos))
    }

    /// Read one destuffed logical bit (enforcing CAN 2.0 5-bit stuffing rule).
    fn next_destuffed_bit(&mut self) -> std::result::Result<(u8, u64), BitReadError> {
        if self.run_len == 5 {
            let (stuff, pos) = self.next_raw_bit()?;
            if stuff == self.run_bit {
                return Err(BitReadError::StuffError(pos));
            }
            self.stuff_bits += 1;
            self.run_bit = stuff;
            self.run_len = 1;
        }

        let (bit, pos) = self.next_raw_bit()?;
        if bit == self.run_bit {
            self.run_len += 1;
        } else {
            self.run_bit = bit;
            self.run_len = 1;
        }

        if self.crc_enabled {
            self.crc = can_crc15_step(self.crc, bit);
        }
        Ok((bit, pos))
    }

    /// If the previous destuffed bit completed a 5-bit run (e.g., at the end of the 15-bit CRC
    /// right before the fixed-form CRC delimiter), consume and validate the trailing stuff bit.
    fn consume_pending_stuff_bit(&mut self) -> std::result::Result<(), BitReadError> {
        if self.run_len == 5 {
            let (stuff, pos) = self.next_raw_bit()?;
            if stuff == self.run_bit {
                return Err(BitReadError::StuffError(pos));
            }
            self.stuff_bits += 1;
            self.run_bit = stuff;
            self.run_len = 1;
        }
        Ok(())
    }

    fn read_destuffed_bits(&mut self, count: usize) -> std::result::Result<(u32, u64), BitReadError> {
        let mut val = 0u32;
        let mut last_pos = self.bit_start as u64;
        for _ in 0..count {
            let (b, pos) = self.next_destuffed_bit()?;
            val = (val << 1) | (b as u32);
            last_pos = pos;
        }
        Ok((val, last_pos))
    }
}

impl ProtocolDecoder for CanDecoder {
    fn meta(&self) -> DecoderMeta {
        DecoderMeta {
            id: "can".into(),
            name: "CAN 2.0A/B".into(),
            description: "Controller Area Network (CAN 2.0A 11-bit & CAN 2.0B 29-bit) with bit-stuffing, ISO 11898-1 CRC-15, and ACK verification".into(),
            tier: "rust".into(),
            channels: vec![ChannelDecl {
                id: "rx".into(),
                name: "CAN RX".into(),
                required: true,
                description: "CAN bus receive logic signal (recessive=1, dominant=0)".into(),
            }],
            options: vec![
                OptionDecl {
                    id: "bitrate".into(),
                    name: "Bitrate".into(),
                    description: "Nominal CAN bitrate in bits/second".into(),
                    default: json!(500_000),
                    choices: vec![
                        json!(125_000),
                        json!(250_000),
                        json!(500_000),
                        json!(1_000_000),
                    ],
                },
                OptionDecl {
                    id: "sample_point".into(),
                    name: "Sample Point (%)".into(),
                    description: "Bit sampling point percentage (10..=95)".into(),
                    default: json!(75.0),
                    choices: vec![json!(62.5), json!(75.0), json!(80.0), json!(87.5)],
                },
                OptionDecl {
                    id: "invert".into(),
                    name: "Invert Polarity".into(),
                    description: "Invert signal polarity (dominant=1, recessive=0)".into(),
                    default: json!(false),
                    choices: vec![json!(false), json!(true)],
                },
            ],
        }
    }

    fn decode(&self, capture: &CaptureStore, request: &DecodeRequest) -> Result<Vec<DecodedFrame>> {
        let ch = request.required_channel("rx")?;
        let bitrate = request.option_u64("bitrate", 500_000)?;
        if bitrate == 0 {
            return Err(DecoderError::InvalidOption(
                "bitrate".into(),
                "must be > 0".into(),
            ));
        }
        let sample_point = request.option_f64("sample_point", 75.0)?;
        if !(10.0..=95.0).contains(&sample_point) {
            return Err(DecoderError::InvalidOption(
                "sample_point".into(),
                "must be between 10.0 and 95.0".into(),
            ));
        }
        let invert = request.option_bool("invert", false)?;

        let bit_samples = capture.sample_rate() as f64 / bitrate as f64;
        if bit_samples < 2.0 {
            return Err(DecoderError::InvalidOption(
                "bitrate".into(),
                format!(
                    "sample rate {} Hz is too low for CAN bitrate {} bps (need >= 2x)",
                    capture.sample_rate(),
                    bitrate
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
        let sample_point_frac = sample_point / 100.0;
        let dom_raw_level = u8::from(invert); // Normal: dominant=0; inverted: dominant=1

        let edges = capture.edges_in_range(ch, start, end, None)?;
        let mut frames = Vec::new();
        let mut cursor = start;

        // If starting mid-dominant pulse, wait for bus to return recessive first.
        if capture.sample_at(ch, cursor)? == dom_raw_level {
            if let Some(edge) = next_edge_after(&edges, cursor) {
                cursor = edge.sample;
            } else {
                return Ok(frames);
            }
        }

        while cursor < end {
            // Find next recessive -> dominant transition (SOF candidate).
            let sof_edge = loop {
                match next_edge_after(&edges, cursor) {
                    Some(e) if e.sample < end => {
                        if e.level == dom_raw_level {
                            break Some(e.sample);
                        }
                        cursor = e.sample;
                    }
                    _ => break None,
                }
            };
            let Some(sof) = sof_edge else {
                break;
            };

            // Verify SOF is still dominant at the sample point (reject narrow glitches).
            let sof_sample_pt = (sof as f64 + bit_samples * sample_point_frac).round() as u64;
            if sof_sample_pt >= end {
                break;
            }
            if capture.sample_at(ch, sof_sample_pt)? != dom_raw_level {
                cursor = sof + 1;
                continue;
            }

            let mut reader = CanBitReader::new(
                capture,
                &edges,
                ch,
                sof,
                end,
                bit_samples,
                sample_point_frac,
                invert,
            );

            let parse_res: std::result::Result<DecodedFrame, BitReadError> = (|| {
                let (id_base, _) = reader.read_destuffed_bits(11)?;
                let (rtr_or_srr, _) = reader.next_destuffed_bit()?;
                let (ide, _) = reader.next_destuffed_bit()?;

                let (id, extended, rtr) = if ide == 0 {
                    // Standard CAN 2.0A: r0 follows IDE
                    let (_r0, _) = reader.next_destuffed_bit()?;
                    (id_base, false, rtr_or_srr == 1)
                } else {
                    // Extended CAN 2.0B: 18-bit ID extension + RTR + r1 + r0
                    let (id_ext, _) = reader.read_destuffed_bits(18)?;
                    let (rtr_bit, _) = reader.next_destuffed_bit()?;
                    let (_r1, _) = reader.next_destuffed_bit()?;
                    let (_r0, _) = reader.next_destuffed_bit()?;
                    ((id_base << 18) | id_ext, true, rtr_bit == 1)
                };

                let (dlc_u32, _) = reader.read_destuffed_bits(4)?;
                let dlc = dlc_u32 as u8;
                let data_len = if rtr { 0 } else { (dlc.min(8)) as usize };
                let mut data = Vec::with_capacity(data_len);
                for _ in 0..data_len {
                    let (b, _) = reader.read_destuffed_bits(8)?;
                    data.push(b as u8);
                }

                // Freeze computed CRC before reading the 15-bit CRC field (which is still bit-stuffed).
                let crc_expected = reader.crc;
                reader.crc_enabled = false;
                let (crc_rx_u32, _) = reader.read_destuffed_bits(15)?;
                // ISO 11898-1: if the CRC ends on a 5-bit run, a trailing stuff bit precedes CRC delimiter.
                reader.consume_pending_stuff_bit()?;
                let crc_rx = crc_rx_u32 as u16;
                let crc_ok = crc_rx == crc_expected;

                // Fixed-form delimiter/ACK/EOF fields are NOT bit-stuffed.
                let (crc_delim, _) = reader.next_raw_bit()?;
                let (ack_slot, _) = reader.next_raw_bit()?;
                let (ack_delim, _) = reader.next_raw_bit()?;
                let mut eof_ok = true;
                let mut last_pos = reader.bit_start as u64;
                for _ in 0..7 {
                    let (eb, pos) = reader.next_raw_bit()?;
                    if eb != 1 {
                        eof_ok = false;
                    }
                    last_pos = pos;
                }

                let ack = ack_slot == 0;
                let form_ok = crc_delim == 1 && ack_delim == 1 && eof_ok;
                let frame_end = ((last_pos as f64) + bit_samples * (1.0 - sample_point_frac))
                    .round()
                    .min(end as f64) as u64;

                let id_hex = if extended {
                    format!("0x{id:08X}")
                } else {
                    format!("0x{id:03X}")
                };
                let data_hex: Vec<String> = data.iter().map(|b| format!("{b:02X}")).collect();
                let data_str = data_hex.join(" ");

                let (frame_type, severity, suffix) = if !crc_ok {
                    ("crc_error", FrameSeverity::Error, " (CRC ERR)")
                } else if !form_ok {
                    ("form_error", FrameSeverity::Error, " (FORM ERR)")
                } else if !ack {
                    ("can_frame", FrameSeverity::Warning, " (NACK)")
                } else {
                    ("can_frame", FrameSeverity::Normal, "")
                };

                let ext_tag = if extended { "X" } else { "" };
                let label = if rtr {
                    format!("{id_hex}{ext_tag} RTR [{dlc}]{suffix}")
                } else if data_str.is_empty() {
                    format!("{id_hex}{ext_tag} [{dlc}]{suffix}")
                } else {
                    format!("{id_hex}{ext_tag} [{dlc}] {data_str}{suffix}")
                };

                Ok(
                    DecodedFrame::new(sof, frame_end.max(sof + 1), frame_type, label)
                        .with_severity(severity)
                        .with_field("id", json!(id))
                        .with_field("id_hex", json!(id_hex))
                        .with_field("extended", json!(extended))
                        .with_field("rtr", json!(rtr))
                        .with_field("dlc", json!(dlc))
                        .with_field("data", json!(data))
                        .with_field("data_hex", json!(data_str))
                        .with_field("crc", json!(crc_rx))
                        .with_field("crc_expected", json!(crc_expected))
                        .with_field("crc_ok", json!(crc_ok))
                        .with_field("ack", json!(ack))
                        .with_field("form_ok", json!(form_ok))
                        .with_field("stuff_bits", json!(reader.stuff_bits)),
                )
            })();

            match parse_res {
                Ok(frame) => {
                    cursor = frame.end_sample;
                    frames.push(frame);
                }
                Err(BitReadError::StuffError(err_pos)) => {
                    let err_end = (err_pos as f64 + bit_samples).round().min(end as f64) as u64;
                    frames.push(
                        DecodedFrame::new(sof, err_end.max(sof + 1), "stuff_error", "CAN STUFF ERR")
                            .with_severity(FrameSeverity::Error)
                            .with_field("error_sample", json!(err_pos))
                            .with_field("stuff_bits_before_error", json!(reader.stuff_bits)),
                    );
                    // Resynchronize after the error flag by advancing until bus stays recessive
                    // for at least 7 bit periods.
                    cursor = err_end;
                    let idle_needed = (bit_samples * 7.0).round() as u64;
                    while cursor < end {
                        if capture.sample_at(ch, cursor)? == dom_raw_level {
                            if let Some(e) = next_edge_after(&edges, cursor) {
                                cursor = e.sample;
                            } else {
                                cursor = end;
                                break;
                            }
                        } else {
                            match next_edge_after(&edges, cursor) {
                                Some(e) if e.sample < cursor.saturating_add(idle_needed) => {
                                    cursor = e.sample;
                                }
                                _ => {
                                    cursor = cursor.saturating_add(idle_needed).min(end);
                                    break;
                                }
                            }
                        }
                    }
                }
                Err(BitReadError::EndOfCapture) => {
                    break;
                }
            }
        }

        Ok(frames)
    }
}
