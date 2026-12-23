use crate::registry::{
    ChannelDecl, DecodeRequest, DecoderError, DecoderMeta, OptionDecl, ProtocolDecoder, Result,
};
use crate::bitclock::{BitClock, BitSampler, SampleRounding, SyncEdges};
use crate::stream::{self, DecodeControl, DecodeSummary, Emitter, Flow, FrameSink};
use bus_badger_core::{CaptureStore, CoreError, DecodedFrame, Edge, EdgeWindow, FrameSeverity};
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

fn last_edge_before(edges: &[Edge], sample: u64) -> Option<Edge> {
    let idx = edges.partition_point(|e| e.sample < sample);
    idx.checked_sub(1).map(|i| edges[i])
}

fn first_edge_to_level_in_range(edges: &[Edge], lo: u64, hi: u64, level: u8) -> Option<Edge> {
    let idx = edges.partition_point(|e| e.sample < lo);
    edges[idx..]
        .iter()
        .take_while(|e| e.sample < hi)
        .find(|e| e.level == level)
        .copied()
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
    run_bit: u8,
    run_len: u8,
    stuff_bits: u32,
    crc: u16,
    crc_enabled: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BitReadError {
    EndOfCapture,
    /// Six equal consecutive bits; `level` is the (logical) level of the run.
    StuffError { pos: u64, level: u8 },
    /// The FDF bit is recessive: this is a CAN FD frame.
    FdFrame { id: u32, extended: bool },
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

    fn logical(&self, raw_level: u8) -> u8 {
        if self.invert {
            raw_level ^ 1
        } else {
            raw_level
        }
    }

    /// Sample index that contains the sample point of the bit cell starting at `bit_start`.
    ///
    /// Sample `i` covers the time span `[i, i + 1)`, so the sample point `bit_start + f * T`
    /// lies in sample `floor(..)`. Rounding to nearest instead lands in the *next* bit cell
    /// when there are only two samples per bit (e.g. 250 kbit/s captured at 500 kHz with a
    /// 75 % sample point: `1.5` rounds to `2`).
    fn sample_point(&self, bit_start: f64) -> u64 {
        (bit_start + self.bit_samples * self.sample_point_frac).floor() as u64
    }

    /// Advance to the next raw bit cell on the wire, applying edge resynchronization when a
    /// transition occurs near the expected bit boundary.
    fn next_raw_bit(&mut self) -> std::result::Result<(u8, u64), BitReadError> {
        let prev_center = self.sample_point(self.bit_start);
        let expected_boundary = self.bit_start + self.bit_samples;

        // Accept an edge up to 40 % of a bit time away from where the boundary is expected,
        // but never less than one sample (otherwise no resynchronization is possible at all
        // at 2-3 samples per bit), and never at or before the previous sample point.
        let slack = (self.bit_samples * 0.4).max(1.0);
        let win_lo = ((expected_boundary - slack).floor().max(0.0) as u64).max(prev_center + 1);
        let win_hi = ((expected_boundary + slack).floor() as u64 + 1).min(self.end);
        // Like a CAN controller, synchronize on recessive -> dominant edges only. Those are
        // actively driven and sharp; the dominant -> recessive edge is a passive RC rise that
        // arrives late on a real bus, and following it drags the sample point past short
        // recessive bits.
        let dominant_raw = u8::from(self.invert);
        self.bit_start = if win_lo < win_hi {
            first_edge_to_level_in_range(self.edges, win_lo, win_hi, dominant_raw)
                .map(|edge| edge.sample as f64)
                .unwrap_or(expected_boundary)
        } else {
            expected_boundary
        };

        let sample_pos = self.sample_point(self.bit_start);
        let bit = self.wire_bit_at(sample_pos).ok_or(BitReadError::EndOfCapture)?;
        Ok((bit, sample_pos))
    }

    /// A stuff bit was due, but the sample point read the run level again. Before calling
    /// that a stuff error, look for the stuff bit as a pulse of the opposite level that lies
    /// entirely between the previous sample point and this one.
    ///
    /// This happens in undersampled captures: at two samples per bit a recessive stuff bit
    /// between two dominant runs can be captured as a single sample that the sample point
    /// (the other sample of the cell) never sees. The bus was fine; only the capture is
    /// marginal. A pulse shorter than 40 % of a bit time is treated as a glitch, not a bit.
    ///
    /// Returns the sample at which the pulse ended, i.e. where the next bit cell starts.
    fn missed_stuff_pulse(&self, prev_sample_point: u64, pos: u64) -> Option<u64> {
        let want = self.run_bit ^ 1;
        let idx = self.edges.partition_point(|e| e.sample <= prev_sample_point);
        let rise = self.edges.get(idx)?;
        let fall = self.edges.get(idx + 1)?;
        if self.logical(rise.level) != want || fall.sample > pos {
            return None;
        }
        let width = (fall.sample - rise.sample) as f64;
        (width >= self.bit_samples * 0.4).then_some(fall.sample)
    }

    /// Consume the stuff bit that must follow five equal bits.
    ///
    /// Returns `Some((bit, pos))` when the stuff bit was recovered from a short pulse (see
    /// `missed_stuff_pulse`); the returned sample is then already the bit *after* the stuff
    /// bit and must not be read again.
    fn take_stuff_bit(&mut self) -> std::result::Result<Option<(u8, u64)>, BitReadError> {
        let prev_sample_point = self.sample_point(self.bit_start);
        let (stuff, pos) = self.next_raw_bit()?;
        if stuff != self.run_bit {
            self.stuff_bits += 1;
            self.run_bit = stuff;
            self.run_len = 1;
            return Ok(None);
        }
        if let Some(next_cell_start) = self.missed_stuff_pulse(prev_sample_point, pos) {
            self.stuff_bits += 1;
            self.bit_start = next_cell_start as f64;
            // The stuff bit broke the run; the sample just taken starts a new one.
            self.run_len = 0;
            return Ok(Some((stuff, pos)));
        }
        Err(BitReadError::StuffError {
            pos,
            level: self.run_bit,
        })
    }

    /// Read one destuffed logical bit (enforcing CAN 2.0 5-bit stuffing rule).
    fn next_destuffed_bit(&mut self) -> std::result::Result<(u8, u64), BitReadError> {
        let already_read = if self.run_len == 5 {
            self.take_stuff_bit()?
        } else {
            None
        };
        let (bit, pos) = match already_read {
            Some(sampled) => sampled,
            None => self.next_raw_bit()?,
        };
        if bit == self.run_bit && self.run_len > 0 {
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

    /// Read a bit of the fixed-form trailer (CRC delimiter, ACK, EOF), which is not stuffed.
    ///
    /// The first of them may be preceded by one last stuff bit: if the CRC sequence ends on a
    /// five-bit run, ISO 11898-1 puts a stuff bit before the CRC delimiter.
    fn next_fixed_form_bit(&mut self) -> std::result::Result<(u8, u64), BitReadError> {
        if self.run_len == 5 {
            if let Some(sampled) = self.take_stuff_bit()? {
                self.run_len = 0;
                return Ok(sampled);
            }
        }
        // From here on stuffing no longer applies.
        self.run_len = 0;
        self.next_raw_bit()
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

/// Advance from `from` until the bus has been recessive for `idle_needed` samples.
///
/// Returns `(resume, idle_start)`: where the search for the next SOF may resume, and the
/// sample at which the bus last became recessive (the start of that idle stretch).
fn skip_to_bus_idle(
    capture: &CaptureStore,
    edges: &[Edge],
    ch: usize,
    from: u64,
    end: u64,
    dom_raw_level: u8,
    idle_needed: u64,
) -> Result<(u64, u64)> {
    let mut cursor = from.min(end);
    while cursor < end {
        if capture.sample_at(ch, cursor)? == dom_raw_level {
            match next_edge_after(edges, cursor) {
                Some(e) => cursor = e.sample,
                None => return Ok((end, end)),
            }
        } else {
            match next_edge_after(edges, cursor) {
                Some(e) if e.sample < cursor.saturating_add(idle_needed) => cursor = e.sample,
                _ => return Ok((cursor.saturating_add(idle_needed).min(end), cursor)),
            }
        }
    }
    Ok((end, end))
}

fn format_can_id(id: u32, extended: bool) -> String {
    if extended {
        format!("0x{id:08X}")
    } else {
        format!("0x{id:03X}")
    }
}

impl ProtocolDecoder for CanDecoder {
    fn meta(&self) -> DecoderMeta {
        DecoderMeta {
            id: "can".into(),
            name: "CAN 2.0A/B".into(),
            description: "Controller Area Network (CAN 2.0A 11-bit & CAN 2.0B 29-bit) with bit-stuffing, ISO 11898-1 CRC-15, ACK verification, and error/overload frame detection. CAN FD frames are recognised and reported as unsupported.".into(),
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
        let cfg = CanConfig::parse(capture, request)?;
        stream::run(&self.meta(), capture, request, sink, control, |start, end, out| {
            let mut edges = EdgeWindow::new(capture, cfg.ch, start, end)?;
            let result = can_frames(capture, &cfg, start, end, &mut edges, out);
            out.note_edge_buffer(edges.peak_buffered_edges());
            result
        })
    }
}

impl CanDecoder {
    fn decode_frames(&self, capture: &CaptureStore, request: &DecodeRequest) -> Result<Vec<DecodedFrame>> {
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

        // Seven recessive bit times cannot occur inside a frame (stuffing limits a run to
        // five, plus the CRC delimiter), so after that long the next dominant edge is a SOF.
        let idle_needed = (bit_samples * 7.0).round() as u64;
        // Until the bus has been seen idle once, we may be looking at the tail of a frame
        // whose start is not in the capture (or decode window). See `in_sync` below.
        let mut synced = false;
        // End of the last complete frame, for telling overload frames from error frames.
        let mut prev_frame_end: Option<u64> = None;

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
            let sof_sample_pt = (sof as f64 + bit_samples * sample_point_frac).floor() as u64;
            if sof_sample_pt >= end {
                break;
            }
            if capture.sample_at(ch, sof_sample_pt)? != dom_raw_level {
                cursor = sof + 1;
                continue;
            }

            // Is this edge known to be a SOF? Yes once we are synchronized, or when the bus
            // was recessive for at least seven bit times before it. Otherwise the capture
            // (or decode window) may have started in the middle of a frame and this is just
            // some dominant bit inside it: decode it tentatively, keep the result only if it
            // turns out to be a fully valid frame, and report nothing if it does not.
            let recessive_since = last_edge_before(&edges, sof).map_or(start, |e| e.sample);
            let in_sync = synced || sof - recessive_since >= idle_needed;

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

            // On success: the frame and the sample point of its last EOF bit.
            let parse_res: std::result::Result<(DecodedFrame, u64), BitReadError> = (|| {
                let (id_base, _) = reader.read_destuffed_bits(11)?;
                let (rtr_or_srr, _) = reader.next_destuffed_bit()?;
                let (ide, _) = reader.next_destuffed_bit()?;

                let (id, extended, rtr) = if ide == 0 {
                    // Standard frame: the bit after IDE is r0 in CAN 2.0 and FDF in CAN FD,
                    // where it is transmitted recessive.
                    let (fdf, _) = reader.next_destuffed_bit()?;
                    if fdf == 1 {
                        return Err(BitReadError::FdFrame {
                            id: id_base,
                            extended: false,
                        });
                    }
                    (id_base, false, rtr_or_srr == 1)
                } else {
                    // Extended frame: 18-bit ID extension, RTR, then r1 (FDF in CAN FD), r0.
                    let (id_ext, _) = reader.read_destuffed_bits(18)?;
                    let id = (id_base << 18) | id_ext;
                    let (rtr_bit, _) = reader.next_destuffed_bit()?;
                    let (fdf, _) = reader.next_destuffed_bit()?;
                    if fdf == 1 {
                        return Err(BitReadError::FdFrame { id, extended: true });
                    }
                    let (_r0, _) = reader.next_destuffed_bit()?;
                    (id, true, rtr_bit == 1)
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
                let crc_rx = crc_rx_u32 as u16;
                let crc_ok = crc_rx == crc_expected;

                // Fixed-form delimiter/ACK/EOF fields are NOT bit-stuffed (but a stuff bit
                // may still be pending from the end of the CRC sequence).
                let (crc_delim, _) = reader.next_fixed_form_bit()?;
                let (ack_slot, _) = reader.next_fixed_form_bit()?;
                let (ack_delim, _) = reader.next_fixed_form_bit()?;
                let mut eof_ok = true;
                let mut last_pos = reader.bit_start as u64;
                for _ in 0..7 {
                    let (eb, pos) = reader.next_fixed_form_bit()?;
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

                let id_hex = format_can_id(id, extended);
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

                Ok((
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
                    last_pos,
                ))
            })();

            // Outside of sync only a fully valid frame is believed. Anything else (an error,
            // or something that merely looks like the start of a CAN FD frame) most likely
            // means this was not a frame start: wait for the bus to go idle and start over
            // from a real SOF, without reporting anything.
            let believable = in_sync
                || matches!(&parse_res, Ok((frame, _)) if frame.frame_type == "can_frame")
                || matches!(&parse_res, Err(BitReadError::EndOfCapture));
            if !believable {
                let (resume, _) =
                    skip_to_bus_idle(capture, &edges, ch, sof + 1, end, dom_raw_level, idle_needed)?;
                cursor = resume;
                prev_frame_end = None;
                synced = true;
                continue;
            }

            match parse_res {
                Ok((frame, last_eof_sample_point)) => {
                    // Resume from the last EOF sample point rather than the (rounded) frame
                    // end, so that an overload flag that begins exactly where the frame ends
                    // is not skipped.
                    cursor = last_eof_sample_point;
                    prev_frame_end = Some(frame.end_sample);
                    synced = true;
                    frames.push(frame);
                }
                Err(BitReadError::FdFrame { id, extended }) => {
                    // CAN FD: the rest of the frame uses a different layout, CRC and possibly
                    // a different bit rate. Say so, then skip to the end of the frame.
                    let (resume, idle_start) = skip_to_bus_idle(
                        capture,
                        &edges,
                        ch,
                        sof + 1,
                        end,
                        dom_raw_level,
                        idle_needed,
                    )?;
                    // The bus goes recessive for good after the ACK slot; ACK delimiter and
                    // EOF (8 bit times) still belong to the frame.
                    let frame_end = ((idle_start as f64 + bit_samples * 8.0).round() as u64)
                        .min(end)
                        .max(sof + 1);
                    let id_hex = format_can_id(id, extended);
                    frames.push(
                        DecodedFrame::new(
                            sof,
                            frame_end,
                            "can_fd",
                            format!("CAN FD frame {id_hex} — not supported by this decoder"),
                        )
                        .with_severity(FrameSeverity::Warning)
                        .with_field("id", json!(id))
                        .with_field("id_hex", json!(id_hex))
                        .with_field("extended", json!(extended))
                        .with_field("fd", json!(true))
                        .with_field("supported", json!(false)),
                    );
                    cursor = resume.max(frame_end.min(end));
                    prev_frame_end = None;
                    synced = true;
                }
                Err(BitReadError::StuffError { pos: err_pos, level }) => {
                    // Six equal bits. If they are dominant and followed by a delimiter of
                    // recessive bits, this is an error flag (or, right after a frame, an
                    // overload flag) rather than a plain stuffing violation.
                    let mut flag: Option<(u64, u64, u64)> = None; // (start, end, bits)
                    if level == 0 {
                        let run_start = last_edge_before(&edges, err_pos + 1)
                            .filter(|e| e.level == dom_raw_level)
                            .map_or(sof, |e| e.sample);
                        if let Some(run_end) = next_edge_after(&edges, err_pos).map(|e| e.sample) {
                            let next_dominant =
                                next_edge_after(&edges, run_end).map_or(end, |e| e.sample);
                            let delimiter_bits = (next_dominant - run_end) as f64 / bit_samples;
                            let flag_bits =
                                ((run_end - run_start) as f64 / bit_samples).round() as u64;
                            if flag_bits >= 6 && delimiter_bits >= 7.5 {
                                flag = Some((run_start, run_end, flag_bits));
                            }
                        }
                    }

                    if let Some((flag_start, flag_end, flag_bits)) = flag {
                        // Error/overload delimiter: 8 recessive bits.
                        let frame_end = ((flag_end as f64 + bit_samples * 8.0).round() as u64)
                            .min(end)
                            .max(sof + 1);
                        // An overload flag starts in the first two bits of the intermission
                        // that follows a frame; a dominant third bit would be a SOF.
                        let is_overload = flag_start == sof
                            && prev_frame_end.is_some_and(|prev| {
                                sof < prev + (bit_samples * 2.5).round() as u64
                            });
                        let (frame_type, label, severity) = if is_overload {
                            ("overload_frame", "CAN OVERLOAD FRAME", FrameSeverity::Warning)
                        } else {
                            ("error_frame", "CAN ERROR FRAME", FrameSeverity::Error)
                        };
                        frames.push(
                            DecodedFrame::new(sof, frame_end, frame_type, label)
                                .with_severity(severity)
                                .with_field("error_sample", json!(err_pos))
                                .with_field("flag_start_sample", json!(flag_start))
                                .with_field("flag_bits", json!(flag_bits))
                                .with_field("stuff_bits_before_error", json!(reader.stuff_bits)),
                        );
                        cursor = frame_end.saturating_sub(1);
                    } else {
                        let err_end = (err_pos as f64 + bit_samples).round().min(end as f64) as u64;
                        frames.push(
                            DecodedFrame::new(sof, err_end.max(sof + 1), "stuff_error", "CAN STUFF ERR")
                                .with_severity(FrameSeverity::Error)
                                .with_field("error_sample", json!(err_pos))
                                .with_field("stuff_bits_before_error", json!(reader.stuff_bits)),
                        );
                        // Resynchronize by advancing until the bus stays recessive for at
                        // least 7 bit periods.
                        let (resume, _) = skip_to_bus_idle(
                            capture,
                            &edges,
                            ch,
                            err_end,
                            end,
                            dom_raw_level,
                            idle_needed,
                        )?;
                        cursor = resume;
                    }
                    prev_frame_end = None;
                    synced = true;
                }
                Err(BitReadError::EndOfCapture) => {
                    break;
                }
            }
        }

        Ok(frames)
    }
}

/// Validated CAN options.
struct CanConfig {
    ch: usize,
    /// Bit time in samples.
    bit_samples: f64,
    /// Sample point as a fraction of the bit time.
    sample_point_frac: f64,
    invert: bool,
}

impl CanConfig {
    fn parse(capture: &CaptureStore, request: &DecodeRequest) -> Result<Self> {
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
        Ok(Self {
            ch,
            bit_samples,
            sample_point_frac: sample_point / 100.0,
            invert,
        })
    }
}

/// Why reading a frame stopped before its end.
enum BitStop {
    EndOfCapture,
    /// Six equal consecutive bits; `level` is the (logical) level of the run.
    StuffError { pos: u64, level: u8 },
    /// The FDF bit is recessive: this is a CAN FD frame.
    FdFrame { id: u32, extended: bool },
    Core(CoreError),
}

impl From<CoreError> for BitStop {
    fn from(err: CoreError) -> Self {
        BitStop::Core(err)
    }
}

/// Reads the bits of one CAN frame: bit timing with resynchronisation, destuffing and the
/// running CRC.
struct BitReader<'a, 'w> {
    sampler: BitSampler<'a>,
    edges: &'w mut EdgeWindow<'a>,
    clock: BitClock,
    /// Raw line level of a dominant bit.
    dominant_raw: u8,
    run_bit: u8,
    run_len: u8,
    stuff_bits: u32,
    crc: u16,
    crc_enabled: bool,
}

impl<'a, 'w> BitReader<'a, 'w> {
    fn new(
        capture: &'a CaptureStore,
        edges: &'w mut EdgeWindow<'a>,
        cfg: &CanConfig,
        sof_sample: u64,
        end: u64,
    ) -> Self {
        // The sample point lies in the sample that contains `bit_start + f * T` (floor):
        // rounding to nearest lands in the *next* bit cell at two samples per bit (250 kbit/s
        // captured at 500 kHz with a 75 % sample point: 1.5 rounds to 2).
        let mut clock = BitClock::new(cfg.bit_samples, cfg.sample_point_frac, SampleRounding::Floor);
        clock.start_at(sof_sample);
        let sampler = BitSampler::new(capture, cfg.ch, cfg.invert, end);
        Self {
            dominant_raw: sampler.raw_level(0),
            sampler,
            edges,
            clock,
            // SOF is a dominant (0) bit at sof_sample.
            run_bit: 0,
            run_len: 1,
            stuff_bits: 0,
            crc: can_crc15_step(0, 0),
            crc_enabled: true,
        }
    }

    /// Advance to the next raw bit cell on the wire and sample it.
    ///
    /// Like a CAN controller, the clock synchronises on recessive -> dominant edges only.
    /// Those are actively driven and sharp; the dominant -> recessive edge is a passive RC
    /// rise that arrives late on a real bus, and following it drags the sample point past
    /// short recessive bits. An edge up to 40 % of a bit time from the expected boundary is
    /// accepted.
    fn next_raw_bit(&mut self) -> std::result::Result<(u8, u64), BitStop> {
        self.clock.advance_with_resync(
            self.edges,
            SyncEdges::ToLevel(self.dominant_raw),
            0.4,
            self.sampler.end(),
        )?;
        let sample_pos = self.clock.sample_index();
        let bit = self.sampler.level_at(sample_pos)?.ok_or(BitStop::EndOfCapture)?;
        Ok((bit, sample_pos))
    }

    /// A stuff bit was due, but the sample point read the run level again. Before calling
    /// that a stuff error, look for the stuff bit as a pulse of the opposite level that lies
    /// entirely between the previous sample point and this one.
    ///
    /// This happens in undersampled captures: at two samples per bit a recessive stuff bit
    /// between two dominant runs can be captured as a single sample that the sample point
    /// (the other sample of the cell) never sees. The bus was fine; only the capture is
    /// marginal. A pulse shorter than 40 % of a bit time is treated as a glitch, not a bit.
    ///
    /// Returns the sample at which the pulse ended, i.e. where the next bit cell starts.
    fn missed_stuff_pulse(
        &mut self,
        prev_sample_point: u64,
        pos: u64,
    ) -> std::result::Result<Option<u64>, CoreError> {
        let want = self.run_bit ^ 1;
        let Some(rise) = self.edges.first_after(prev_sample_point)? else {
            return Ok(None);
        };
        let Some(fall) = self.edges.first_after(rise.sample)? else {
            return Ok(None);
        };
        // `raw_level` is its own inverse: raw -> logical is the same mapping.
        if self.sampler.raw_level(rise.level) != want || fall.sample > pos {
            return Ok(None);
        }
        let width = (fall.sample - rise.sample) as f64;
        Ok((width >= self.clock.bit_samples() * 0.4).then_some(fall.sample))
    }

    /// Consume the stuff bit that must follow five equal bits.
    ///
    /// Returns `Some((bit, pos))` when the stuff bit was recovered from a short pulse (see
    /// `missed_stuff_pulse`); the returned sample is then already the bit *after* the stuff
    /// bit and must not be read again.
    fn take_stuff_bit(&mut self) -> std::result::Result<Option<(u8, u64)>, BitStop> {
        let prev_sample_point = self.clock.sample_index();
        let (stuff, pos) = self.next_raw_bit()?;
        if stuff != self.run_bit {
            self.stuff_bits += 1;
            self.run_bit = stuff;
            self.run_len = 1;
            return Ok(None);
        }
        if let Some(next_cell_start) = self.missed_stuff_pulse(prev_sample_point, pos)? {
            self.stuff_bits += 1;
            self.clock.start_at(next_cell_start);
            // The stuff bit broke the run; the sample just taken starts a new one.
            self.run_len = 0;
            return Ok(Some((stuff, pos)));
        }
        Err(BitStop::StuffError {
            pos,
            level: self.run_bit,
        })
    }

    /// Read one destuffed logical bit (enforcing CAN 2.0 5-bit stuffing rule).
    fn next_destuffed_bit(&mut self) -> std::result::Result<(u8, u64), BitStop> {
        let already_read = if self.run_len == 5 {
            self.take_stuff_bit()?
        } else {
            None
        };
        let (bit, pos) = match already_read {
            Some(sampled) => sampled,
            None => self.next_raw_bit()?,
        };
        if bit == self.run_bit && self.run_len > 0 {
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

    /// Read a bit of the fixed-form trailer (CRC delimiter, ACK, EOF), which is not stuffed.
    ///
    /// The first of them may be preceded by one last stuff bit: if the CRC sequence ends on a
    /// five-bit run, ISO 11898-1 puts a stuff bit before the CRC delimiter.
    fn next_fixed_form_bit(&mut self) -> std::result::Result<(u8, u64), BitStop> {
        if self.run_len == 5 {
            if let Some(sampled) = self.take_stuff_bit()? {
                self.run_len = 0;
                return Ok(sampled);
            }
        }
        // From here on stuffing no longer applies.
        self.run_len = 0;
        self.next_raw_bit()
    }

    fn read_destuffed_bits(&mut self, count: usize) -> std::result::Result<(u32, u64), BitStop> {
        let mut val = 0u32;
        let mut last_pos = self.clock.cell_start() as u64;
        for _ in 0..count {
            let (b, pos) = self.next_destuffed_bit()?;
            val = (val << 1) | (b as u32);
            last_pos = pos;
        }
        Ok((val, last_pos))
    }

    /// Read a whole CAN 2.0 frame that starts with the SOF at `sof`. On success: the frame
    /// and the sample point of its last EOF bit.
    fn read_frame(
        &mut self,
        sof: u64,
        cfg: &CanConfig,
    ) -> std::result::Result<(DecodedFrame, u64), BitStop> {
        let end = self.sampler.end();
        let (id_base, _) = self.read_destuffed_bits(11)?;
        let (rtr_or_srr, _) = self.next_destuffed_bit()?;
        let (ide, _) = self.next_destuffed_bit()?;

        let (id, extended, rtr) = if ide == 0 {
            // Standard frame: the bit after IDE is r0 in CAN 2.0 and FDF in CAN FD,
            // where it is transmitted recessive.
            let (fdf, _) = self.next_destuffed_bit()?;
            if fdf == 1 {
                return Err(BitStop::FdFrame {
                    id: id_base,
                    extended: false,
                });
            }
            (id_base, false, rtr_or_srr == 1)
        } else {
            // Extended frame: 18-bit ID extension, RTR, then r1 (FDF in CAN FD), r0.
            let (id_ext, _) = self.read_destuffed_bits(18)?;
            let id = (id_base << 18) | id_ext;
            let (rtr_bit, _) = self.next_destuffed_bit()?;
            let (fdf, _) = self.next_destuffed_bit()?;
            if fdf == 1 {
                return Err(BitStop::FdFrame { id, extended: true });
            }
            let (_r0, _) = self.next_destuffed_bit()?;
            (id, true, rtr_bit == 1)
        };

        let (dlc_u32, _) = self.read_destuffed_bits(4)?;
        let dlc = dlc_u32 as u8;
        let data_len = if rtr { 0 } else { (dlc.min(8)) as usize };
        let mut data = Vec::with_capacity(data_len);
        for _ in 0..data_len {
            let (b, _) = self.read_destuffed_bits(8)?;
            data.push(b as u8);
        }

        // Freeze computed CRC before reading the 15-bit CRC field (which is still bit-stuffed).
        let crc_expected = self.crc;
        self.crc_enabled = false;
        let (crc_rx_u32, _) = self.read_destuffed_bits(15)?;
        let crc_rx = crc_rx_u32 as u16;
        let crc_ok = crc_rx == crc_expected;

        // Fixed-form delimiter/ACK/EOF fields are NOT bit-stuffed (but a stuff bit
        // may still be pending from the end of the CRC sequence).
        let (crc_delim, _) = self.next_fixed_form_bit()?;
        let (ack_slot, _) = self.next_fixed_form_bit()?;
        let (ack_delim, _) = self.next_fixed_form_bit()?;
        let mut eof_ok = true;
        let mut last_pos = self.clock.cell_start() as u64;
        for _ in 0..7 {
            let (eb, pos) = self.next_fixed_form_bit()?;
            if eb != 1 {
                eof_ok = false;
            }
            last_pos = pos;
        }

        let ack = ack_slot == 0;
        let form_ok = crc_delim == 1 && ack_delim == 1 && eof_ok;
        let frame_end = ((last_pos as f64) + cfg.bit_samples * (1.0 - cfg.sample_point_frac))
            .round()
            .min(end as f64) as u64;

        let id_hex = format_can_id(id, extended);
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

        Ok((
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
                .with_field("stuff_bits", json!(self.stuff_bits)),
            last_pos,
        ))
    }
}

/// Advance from `from` until the bus has been recessive for `idle_needed` samples.
///
/// Returns `(resume, idle_start)`: where the search for the next SOF may resume, and the
/// sample at which the bus last became recessive (the start of that idle stretch).
fn skip_to_idle(
    capture: &CaptureStore,
    edges: &mut EdgeWindow<'_>,
    ch: usize,
    from: u64,
    end: u64,
    dom_raw_level: u8,
    idle_needed: u64,
) -> std::result::Result<(u64, u64), CoreError> {
    let mut cursor = from.min(end);
    while cursor < end {
        edges.release_before(cursor);
        if capture.sample_at(ch, cursor)? == dom_raw_level {
            match edges.first_after(cursor)? {
                Some(e) => cursor = e.sample,
                None => return Ok((end, end)),
            }
        } else {
            match edges.first_after(cursor)? {
                Some(e) if e.sample < cursor.saturating_add(idle_needed) => cursor = e.sample,
                _ => return Ok((cursor.saturating_add(idle_needed).min(end), cursor)),
            }
        }
    }
    Ok((end, end))
}

fn can_frames<'a>(
    capture: &'a CaptureStore,
    cfg: &CanConfig,
    start: u64,
    end: u64,
    edges: &mut EdgeWindow<'a>,
    out: &mut Emitter<'_, '_>,
) -> Flow {
    let ch = cfg.ch;
    let bit_samples = cfg.bit_samples;
    let dom_raw_level = u8::from(cfg.invert); // Normal: dominant=0; inverted: dominant=1
    let mut cursor = start;

    // Seven recessive bit times cannot occur inside a frame (stuffing limits a run to
    // five, plus the CRC delimiter), so after that long the next dominant edge is a SOF.
    let idle_needed = (bit_samples * 7.0).round() as u64;
    // Until the bus has been seen idle once, we may be looking at the tail of a frame
    // whose start is not in the capture (or decode window). See `in_sync` below.
    let mut synced = false;
    // End of the last complete frame, for telling overload frames from error frames.
    let mut prev_frame_end: Option<u64> = None;

    // If starting mid-dominant pulse, wait for bus to return recessive first.
    if capture.sample_at(ch, cursor)? == dom_raw_level {
        match edges.first_after(cursor)? {
            Some(edge) => cursor = edge.sample,
            None => return Ok(()),
        }
    }

    while cursor < end {
        out.checkpoint(cursor)?;
        // Nothing before the cursor is looked at again (except the last edge before the
        // next SOF, which the window remembers).
        edges.release_before(cursor);

        // Find next recessive -> dominant transition (SOF candidate).
        let sof_edge = loop {
            match edges.first_after(cursor)? {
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
        let sof_sample_pt = (sof as f64 + bit_samples * cfg.sample_point_frac).floor() as u64;
        if sof_sample_pt >= end {
            break;
        }
        if capture.sample_at(ch, sof_sample_pt)? != dom_raw_level {
            cursor = sof + 1;
            continue;
        }

        // Is this edge known to be a SOF? Yes once we are synchronized, or when the bus
        // was recessive for at least seven bit times before it. Otherwise the capture
        // (or decode window) may have started in the middle of a frame and this is just
        // some dominant bit inside it: decode it tentatively, keep the result only if it
        // turns out to be a fully valid frame, and report nothing if it does not.
        let recessive_since = edges.last_before(sof)?.map_or(start, |e| e.sample);
        let in_sync = synced || sof - recessive_since >= idle_needed;

        let mut reader = BitReader::new(capture, edges, cfg, sof, end);
        let parse_res = reader.read_frame(sof, cfg);
        let stuff_bits_read = reader.stuff_bits;
        let parse_res = match parse_res {
            Err(BitStop::Core(err)) => return Err(err.into()),
            other => other,
        };

        // Outside of sync only a fully valid frame is believed. Anything else (an error,
        // or something that merely looks like the start of a CAN FD frame) most likely
        // means this was not a frame start: wait for the bus to go idle and start over
        // from a real SOF, without reporting anything.
        let believable = in_sync
            || matches!(&parse_res, Ok((frame, _)) if frame.frame_type == "can_frame")
            || matches!(&parse_res, Err(BitStop::EndOfCapture));
        if !believable {
            let (resume, _) =
                skip_to_idle(capture, edges, ch, sof + 1, end, dom_raw_level, idle_needed)?;
            cursor = resume;
            prev_frame_end = None;
            synced = true;
            continue;
        }

        match parse_res {
            Ok((frame, last_eof_sample_point)) => {
                // Resume from the last EOF sample point rather than the (rounded) frame
                // end, so that an overload flag that begins exactly where the frame ends
                // is not skipped.
                cursor = last_eof_sample_point;
                prev_frame_end = Some(frame.end_sample);
                synced = true;
                out.emit(frame)?;
            }
            Err(BitStop::FdFrame { id, extended }) => {
                // CAN FD: the rest of the frame uses a different layout, CRC and possibly
                // a different bit rate. Say so, then skip to the end of the frame.
                let (resume, idle_start) =
                    skip_to_idle(capture, edges, ch, sof + 1, end, dom_raw_level, idle_needed)?;
                // The bus goes recessive for good after the ACK slot; ACK delimiter and
                // EOF (8 bit times) still belong to the frame.
                let frame_end = ((idle_start as f64 + bit_samples * 8.0).round() as u64)
                    .min(end)
                    .max(sof + 1);
                let id_hex = format_can_id(id, extended);
                cursor = resume.max(frame_end.min(end));
                prev_frame_end = None;
                synced = true;
                out.emit(
                    DecodedFrame::new(
                        sof,
                        frame_end,
                        "can_fd",
                        format!("CAN FD frame {id_hex} — not supported by this decoder"),
                    )
                    .with_severity(FrameSeverity::Warning)
                    .with_field("id", json!(id))
                    .with_field("id_hex", json!(id_hex))
                    .with_field("extended", json!(extended))
                    .with_field("fd", json!(true))
                    .with_field("supported", json!(false)),
                )?;
            }
            Err(BitStop::StuffError { pos: err_pos, level }) => {
                // Six equal bits. If they are dominant and followed by a delimiter of
                // recessive bits, this is an error flag (or, right after a frame, an
                // overload flag) rather than a plain stuffing violation.
                let mut flag: Option<(u64, u64, u64)> = None; // (start, end, bits)
                if level == 0 {
                    let run_start = edges
                        .last_before(err_pos + 1)?
                        .filter(|e| e.level == dom_raw_level)
                        .map_or(sof, |e| e.sample);
                    if let Some(run_end) = edges.first_after(err_pos)?.map(|e| e.sample) {
                        let next_dominant = edges.first_after(run_end)?.map_or(end, |e| e.sample);
                        let delimiter_bits = (next_dominant - run_end) as f64 / bit_samples;
                        let flag_bits = ((run_end - run_start) as f64 / bit_samples).round() as u64;
                        if flag_bits >= 6 && delimiter_bits >= 7.5 {
                            flag = Some((run_start, run_end, flag_bits));
                        }
                    }
                }

                // The frame start was genuine: from here on the decoder is synchronised.
                synced = true;
                if let Some((flag_start, flag_end, flag_bits)) = flag {
                    // Error/overload delimiter: 8 recessive bits.
                    let frame_end = ((flag_end as f64 + bit_samples * 8.0).round() as u64)
                        .min(end)
                        .max(sof + 1);
                    // An overload flag starts in the first two bits of the intermission
                    // that follows a frame; a dominant third bit would be a SOF.
                    let is_overload = flag_start == sof
                        && prev_frame_end
                            .is_some_and(|prev| sof < prev + (bit_samples * 2.5).round() as u64);
                    let (frame_type, label, severity) = if is_overload {
                        ("overload_frame", "CAN OVERLOAD FRAME", FrameSeverity::Warning)
                    } else {
                        ("error_frame", "CAN ERROR FRAME", FrameSeverity::Error)
                    };
                    cursor = frame_end.saturating_sub(1);
                    prev_frame_end = None;
                    out.emit(
                        DecodedFrame::new(sof, frame_end, frame_type, label)
                            .with_severity(severity)
                            .with_field("error_sample", json!(err_pos))
                            .with_field("flag_start_sample", json!(flag_start))
                            .with_field("flag_bits", json!(flag_bits))
                            .with_field("stuff_bits_before_error", json!(stuff_bits_read)),
                    )?;
                } else {
                    let err_end = (err_pos as f64 + bit_samples).round().min(end as f64) as u64;
                    // Resynchronize by advancing until the bus stays recessive for at
                    // least 7 bit periods.
                    let (resume, _) =
                        skip_to_idle(capture, edges, ch, err_end, end, dom_raw_level, idle_needed)?;
                    cursor = resume;
                    prev_frame_end = None;
                    out.emit(
                        DecodedFrame::new(sof, err_end.max(sof + 1), "stuff_error", "CAN STUFF ERR")
                            .with_severity(FrameSeverity::Error)
                            .with_field("error_sample", json!(err_pos))
                            .with_field("stuff_bits_before_error", json!(stuff_bits_read)),
                    )?;
                }
            }
            Err(BitStop::EndOfCapture) => break,
            Err(BitStop::Core(err)) => return Err(err.into()),
        }
    }

    Ok(())
}
