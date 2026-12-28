use crate::bitclock::{BitClock, BitSampler, SampleRounding, SyncEdges};
use crate::registry::{
    ChannelDecl, DecodeRequest, DecoderError, DecoderMeta, OptionDecl, ProtocolDecoder, Result,
};
use crate::stream::{self, DecodeControl, DecodeSummary, Emitter, Flow, FrameSink};
use bus_badger_core::{CaptureStore, CoreError, DecodedFrame, EdgeWindow, FrameSeverity};
use serde_json::json;

mod trace;
use trace::{Detail, Trace, TRACE_LIMIT};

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

/// Single step of the ISO 11898-1 CAN FD 17-bit CRC (polynomial `0x3685B`), used for frames
/// with up to 16 data bytes. The register starts at [`CAN_FD_CRC17_INIT`].
pub fn can_fd_crc17_step(crc: u32, bit: u8) -> u32 {
    crc_step(crc, bit, 17, 0x1685B)
}

/// Single step of the ISO 11898-1 CAN FD 21-bit CRC (polynomial `0x302899`), used for frames
/// with more than 16 data bytes. The register starts at [`CAN_FD_CRC21_INIT`].
pub fn can_fd_crc21_step(crc: u32, bit: u8) -> u32 {
    crc_step(crc, bit, 21, 0x102899)
}

/// Initial value of the CRC-17 register: only the most significant bit set (ISO CAN FD).
pub const CAN_FD_CRC17_INIT: u32 = 1 << 16;
/// Initial value of the CRC-21 register: only the most significant bit set (ISO CAN FD).
pub const CAN_FD_CRC21_INIT: u32 = 1 << 20;

/// One step of an MSB-first CRC of `width` bits; `poly` is the generator without its top bit.
fn crc_step(crc: u32, bit: u8, width: u32, poly: u32) -> u32 {
    let feedback = ((crc >> (width - 1)) & 1) ^ u32::from(bit & 1);
    let shifted = (crc << 1) & ((1 << width) - 1);
    if feedback != 0 {
        shifted ^ poly
    } else {
        shifted
    }
}

/// Number of data bytes a DLC stands for in a CAN FD frame.
pub fn can_fd_dlc_to_len(dlc: u8) -> usize {
    const LENGTHS: [usize; 16] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 12, 16, 20, 24, 32, 48, 64];
    LENGTHS[usize::from(dlc & 0x0F)]
}

/// The 3-bit Gray code that carries the stuff bit count (modulo 8) in a CAN FD frame.
pub fn can_fd_stuff_count_gray(count: u8) -> u8 {
    let count = count & 7;
    count ^ (count >> 1)
}

fn gray_to_stuff_count(gray: u8) -> u8 {
    (0..8)
        .find(|count| can_fd_stuff_count_gray(*count) == gray & 7)
        .unwrap_or(0)
}

fn format_can_id(id: u32, extended: bool) -> String {
    if extended {
        format!("0x{id:08X}")
    } else {
        format!("0x{id:03X}")
    }
}

impl ProtocolDecoder for CanDecoder {
    fn frame_types(&self) -> &'static [&'static str] {
        &[
            "can_frame",
            "can_fd_frame",
            "can_fd",
            "crc_error",
            "form_error",
            "stuff_error",
            "error_frame",
            "overload_frame",
            "truncated_frame",
            "unknown_option",
        ]
    }

    fn meta(&self) -> DecoderMeta {
        DecoderMeta {
            id: "can".into(),
            name: "CAN / CAN FD".into(),
            description: "Controller Area Network: classic CAN (11-bit and 29-bit identifiers) with bit stuffing, CRC-15, ACK verification and error/overload frame detection, and ISO or legacy non-ISO CAN FD (FDF/BRS/ESI, bit-rate switch, up to 64 data bytes, stuff count, CRC-17/CRC-21 with fixed stuff bits).".into(),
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
                    id: "data_bitrate".into(),
                    name: "CAN FD Data Bitrate".into(),
                    description: "Bitrate of the data phase of CAN FD frames with bit-rate switch (BRS), in bits/second. Not used for classic CAN frames".into(),
                    default: json!(2_000_000),
                    choices: vec![
                        json!(500_000),
                        json!(1_000_000),
                        json!(2_000_000),
                        json!(4_000_000),
                        json!(5_000_000),
                        json!(8_000_000),
                    ],
                },
                OptionDecl {
                    id: "data_sample_point".into(),
                    name: "CAN FD Data Sample Point (%)".into(),
                    description: "Bit sampling point percentage in the CAN FD data phase (10..=95)".into(),
                    default: json!(75.0),
                    choices: vec![json!(62.5), json!(70.0), json!(75.0), json!(80.0), json!(87.5)],
                },
                OptionDecl {
                    id: "invert".into(),
                    name: "Invert Polarity".into(),
                    description: "Invert signal polarity (dominant=1, recessive=0)".into(),
                    default: json!(false),
                    choices: vec![json!(false), json!(true)],
                },
                OptionDecl {
                    id: "detail".into(),
                    name: "Wire detail".into(),
                    description: "First 512 frames per window. fields adds can_trace.fields with absolute half-open sample spans. bits also adds parallel samples, values, kinds (. normal, s stuff, f fixed, r recovered) and phases (N nominal, D data). Use full output.".into(),
                    default: json!("summary"),
                    choices: vec![json!("summary"), json!("fields"), json!("bits")],
                },
                OptionDecl {
                    id: "fd_variant".into(),
                    name: "CAN FD variant".into(),
                    description: "Use non_iso only for legacy Bosch CAN FD without a stuff count.".into(),
                    default: json!("iso"),
                    choices: vec![json!("iso"), json!("non_iso")],
                },
                OptionDecl {
                    id: "recovery".into(),
                    name: "Sampling recovery".into(),
                    description: "Adaptive retries invalid frames at the bit centre with glitch rejection. CRC-verified recoveries remain warnings.".into(),
                    default: json!("strict"),
                    choices: vec![json!("strict"), json!("adaptive")],
                },
            ],
        }
    }

    fn decode(&self, capture: &CaptureStore, request: &DecodeRequest) -> Result<Vec<DecodedFrame>> {
        stream::collect(self, capture, request)
    }

    fn decode_stream(
        &self,
        capture: &CaptureStore,
        request: &DecodeRequest,
        sink: &mut dyn FrameSink,
        control: DecodeControl<'_>,
    ) -> Result<DecodeSummary> {
        let cfg = CanConfig::parse(capture, request)?;
        stream::run(
            &self.meta(),
            capture,
            request,
            sink,
            control,
            |start, end, out| {
                let mut edges = EdgeWindow::new(capture, cfg.ch, start, end)?;
                let result = can_frames(capture, &cfg, start, end, &mut edges, out);
                out.note_edge_buffer(edges.peak_buffered_edges());
                result
            },
        )
    }
}

/// Validated CAN options.
#[derive(Clone, Copy)]
struct CanConfig {
    detail: Detail,
    non_iso: bool,
    adaptive: bool,
    ch: usize,
    /// Bit time in samples.
    bit_samples: f64,
    /// Sample point as a fraction of the bit time.
    sample_point_frac: f64,
    /// CAN FD data phase: configured bitrate, bit time in samples, sample point fraction.
    data_bitrate: u64,
    data_bit_samples: f64,
    data_sample_point_frac: f64,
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
        let data_bitrate = request.option_u64("data_bitrate", 2_000_000)?;
        if data_bitrate == 0 {
            return Err(DecoderError::InvalidOption(
                "data_bitrate".into(),
                "must be > 0".into(),
            ));
        }
        let data_sample_point = request.option_f64("data_sample_point", 75.0)?;
        if !(10.0..=95.0).contains(&data_sample_point) {
            return Err(DecoderError::InvalidOption(
                "data_sample_point".into(),
                "must be between 10.0 and 95.0".into(),
            ));
        }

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
        let choice = |key: &str, choices: &[&str]| -> Result<usize> {
            let selected = request.option_str(key, choices[0])?;
            choices.iter().position(|v| *v == selected).ok_or_else(|| {
                DecoderError::InvalidOption(key.into(), format!("choose {}", choices.join(" or ")))
            })
        };
        Ok(Self {
            detail: [Detail::Summary, Detail::Fields, Detail::Bits]
                [choice("detail", &["summary", "fields", "bits"])?],
            non_iso: choice("fd_variant", &["iso", "non_iso"])? == 1,
            adaptive: choice("recovery", &["strict", "adaptive"])? == 1,
            ch,
            bit_samples,
            sample_point_frac: sample_point / 100.0,
            // A data bitrate the sample rate cannot resolve is not an error here: it only
            // matters if the capture contains a CAN FD frame that switches bit rate, and
            // that frame is then reported as not decodable (see `FdUnsupported`).
            data_bitrate,
            data_bit_samples: capture.sample_rate() as f64 / data_bitrate as f64,
            data_sample_point_frac: data_sample_point / 100.0,
            invert,
        })
    }
}

/// Why reading a frame stopped before its end.
enum BitStop {
    EndOfCapture,
    /// Six equal consecutive bits; `level` is the (logical) level of the run.
    StuffError {
        pos: u64,
        level: u8,
    },
    /// A CAN FD frame (FDF recessive) that cannot be decoded; see [`FdUnsupported`].
    FdFrame {
        id: u32,
        extended: bool,
        reason: FdUnsupported,
    },
    Core(CoreError),
}

impl From<CoreError> for BitStop {
    fn from(err: CoreError) -> Self {
        BitStop::Core(err)
    }
}

/// Why a frame with a recessive FDF bit is reported as `can_fd` (not decoded).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FdUnsupported {
    /// The bit after FDF is recessive: not CAN FD but a later frame format (CAN XL).
    ReservedBitRecessive,
    /// The frame switches to the data bitrate, and the capture has fewer than two samples
    /// per data-phase bit.
    DataBitrateTooHigh,
}

/// Reads the bits of one CAN frame: bit timing with resynchronisation, destuffing and the
/// running CRCs.
struct BitReader<'a, 'w> {
    sampler: BitSampler<'a>,
    edges: &'w mut EdgeWindow<'a>,
    clock: BitClock,
    trace: Trace,
    retry: bool,
    ack_sample: u64,
    /// Raw line level of a dominant bit.
    dominant_raw: u8,
    run_bit: u8,
    run_len: u8,
    stuff_bits: u32,
    crc: u16,
    crc_enabled: bool,
    /// The CAN FD CRCs, which unlike CRC-15 also cover the stuff bits. Both are kept from
    /// SOF on, because which one applies is only known once the DLC has been read.
    fd_crc17: u32,
    fd_crc21: u32,
}

impl<'a, 'w> BitReader<'a, 'w> {
    fn new(
        capture: &'a CaptureStore,
        edges: &'w mut EdgeWindow<'a>,
        cfg: &CanConfig,
        sof_sample: u64,
        end: u64,
        retry: bool,
    ) -> Self {
        // The sample point lies in the sample that contains `bit_start + f * T` (floor):
        // rounding to nearest lands in the *next* bit cell at two samples per bit (250 kbit/s
        // captured at 500 kHz with a 75 % sample point: 1.5 rounds to 2).
        let mut clock = BitClock::new(cfg.bit_samples, cfg.sample_point_frac, SampleRounding::Floor);
        clock.start_at(sof_sample);
        let sampler = BitSampler::new(capture, cfg.ch, cfg.invert, end);
        let mut trace = Trace::new(cfg.detail);
        trace.push(
            sof_sample,
            if retry {
                sof_sample + (cfg.bit_samples * 0.5).floor() as u64
            } else {
                clock.sample_index()
            },
            0,
        );
        Self {
            trace,
            retry,
            ack_sample: 0,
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
            fd_crc17: if cfg.non_iso {
                0
            } else {
                can_fd_crc17_step(CAN_FD_CRC17_INIT, 0)
            },
            fd_crc21: if cfg.non_iso {
                0
            } else {
                can_fd_crc21_step(CAN_FD_CRC21_INIT, 0)
            },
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
        let filter = self.retry && self.clock.bit_samples() >= 8.0;
        if filter {
            // A single-sample excursion can create a spurious sync edge in either
            // direction. Reject both ends and keep looking for the real boundary.
            let previous = self.clock.sample_index();
            self.clock.advance();
            let expected = self.clock.cell_start();
            let slack = self.clock.bit_samples() * 0.4;
            let mut lo = ((expected - slack).floor() as u64).max(previous + 1);
            let hi = ((expected + slack).floor() as u64 + 1).min(self.sampler.end());
            while let Some(edge) = self.edges.first_in(lo, hi, Some(self.dominant_raw))? {
                let pos = edge.sample;
                if !self.edges.last_before(pos)?.is_some_and(|e| e.sample + 1 == pos)
                    && !self.edges.first_after(pos)?.is_some_and(|e| e.sample == pos + 1)
                {
                    self.clock.start_at(pos);
                    break;
                }
                lo = pos + 1;
            }
        } else {
            self.clock.advance_with_resync(
                self.edges,
                SyncEdges::ToLevel(self.dominant_raw),
                0.4,
                self.sampler.end(),
            )?;
        }
        // The configured sample point still defines the rate switch instant.
        let sample_pos = if filter {
            (self.clock.cell_start() + 0.5 * self.clock.bit_samples()).floor() as u64
        } else {
            self.clock.sample_index()
        };
        let mut bit = self.sampler.level_at(sample_pos)?.ok_or(BitStop::EndOfCapture)?;
        if filter
            && self.sampler.level_at(sample_pos - 1)? == Some(bit ^ 1)
            && self.sampler.level_at(sample_pos + 1)? == Some(bit ^ 1)
        {
            bit ^= 1;
        }
        self.trace
            .push(self.clock.cell_start().floor() as u64, sample_pos, bit);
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
        self.trace.kind('s');
        if stuff != self.run_bit {
            self.stuff_bits += 1;
            self.fd_crc_feed(stuff);
            self.run_bit = stuff;
            self.run_len = 1;
            return Ok(None);
        }
        if let Some(next_cell_start) = self.missed_stuff_pulse(prev_sample_point, pos)? {
            self.stuff_bits += 1;
            self.fd_crc_feed(self.run_bit ^ 1);
            self.trace.recovered_stuff(next_cell_start);
            self.clock.start_at(next_cell_start);
            // The stuff bit broke the run; the sample just taken starts a new one.
            self.run_len = 0;
            return Ok(Some((stuff, pos)));
        }
        self.trace.fault("Expected opposite stuff bit");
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
            self.fd_crc_feed(bit);
        }
        Ok((bit, pos))
    }

    /// Feed one wire bit (data or stuff bit) to the CAN FD CRCs.
    fn fd_crc_feed(&mut self, bit: u8) {
        self.fd_crc17 = can_fd_crc17_step(self.fd_crc17, bit);
        self.fd_crc21 = can_fd_crc21_step(self.fd_crc21, bit);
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
    fn read_frame(&mut self, sof: u64, cfg: &CanConfig) -> std::result::Result<(DecodedFrame, u64), BitStop> {
        let end = self.sampler.end();
        self.trace.name("ID");
        let (id_base, _) = self.read_destuffed_bits(11)?;
        self.trace.name("RTR");
        let (rtr_or_srr, _) = self.next_destuffed_bit()?;
        self.trace.name("IDE");
        let (ide, _) = self.next_destuffed_bit()?;

        let (id, extended, rtr) = if ide == 0 {
            // Standard frame: the bit after IDE is r0 in CAN 2.0 and FDF in CAN FD,
            // where it is transmitted recessive.
            self.trace.name("FDF");
            let (fdf, _) = self.next_destuffed_bit()?;
            if fdf == 1 {
                self.trace.rename("RTR", "RRS");
                return self.read_fd_frame(sof, cfg, id_base, false);
            }
            self.trace.rename("FDF", "r0");
            (id_base, false, rtr_or_srr == 1)
        } else {
            self.trace.rename("RTR", "SRR");
            // Extended frame: 18-bit ID extension, RTR, then r1 (FDF in CAN FD), r0.
            self.trace.name("ID_EXT");
            let (id_ext, _) = self.read_destuffed_bits(18)?;
            let id = (id_base << 18) | id_ext;
            self.trace.name("RTR");
            let (rtr_bit, _) = self.next_destuffed_bit()?;
            self.trace.name("FDF");
            let (fdf, _) = self.next_destuffed_bit()?;
            if fdf == 1 {
                self.trace.rename("RTR", "RRS");
                return self.read_fd_frame(sof, cfg, id, true);
            }
            self.trace.rename("FDF", "r1");
            self.trace.name("r0");
            let (_r0, _) = self.next_destuffed_bit()?;
            (id, true, rtr_bit == 1)
        };

        self.trace.name("DLC");
        let (dlc_u32, _) = self.read_destuffed_bits(4)?;
        let dlc = dlc_u32 as u8;
        let data_len = if rtr { 0 } else { (dlc.min(8)) as usize };
        let mut data = Vec::with_capacity(data_len);
        for index in 0..data_len {
            self.trace.byte(index);
            let (b, _) = self.read_destuffed_bits(8)?;
            data.push(b as u8);
        }

        // Freeze computed CRC before reading the 15-bit CRC field (which is still bit-stuffed).
        let crc_expected = self.crc;
        self.crc_enabled = false;
        self.trace.name("CRC");
        let (crc_rx_u32, _) = self.read_destuffed_bits(15)?;
        let crc_rx = crc_rx_u32 as u16;
        let crc_ok = crc_rx == crc_expected;

        // Fixed-form delimiter/ACK/EOF fields are NOT bit-stuffed (but a stuff bit
        // may still be pending from the end of the CRC sequence).
        self.trace.name("CRC delimiter");
        let (crc_delim, _) = self.next_fixed_form_bit()?;
        if crc_delim != 1 {
            self.trace.fault("Dominant CRC delimiter");
        }
        self.trace.name("ACK");
        let (ack_slot, pos) = self.next_fixed_form_bit()?;
        self.ack_sample = pos;
        self.trace.name("ACK delimiter");
        let (ack_delim, _) = self.next_fixed_form_bit()?;
        if ack_delim != 1 {
            self.trace.fault("Dominant ACK delimiter");
        }
        self.trace.name("EOF");
        let mut eof_ok = true;
        let mut last_pos = self.clock.cell_start() as u64;
        for _ in 0..7 {
            let (eb, pos) = self.next_fixed_form_bit()?;
            if eb != 1 {
                self.trace.fault("Dominant EOF bit");
                eof_ok = false;
            }
            last_pos = pos;
        }

        let ack = ack_slot == 0;
        let form_ok = crc_delim == 1 && ack_delim == 1 && eof_ok;
        let frame_end = ((last_pos as f64)
            + cfg.bit_samples * (1.0 - if self.retry { 0.5 } else { cfg.sample_point_frac }))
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

    /// Read one bit of the CAN FD CRC field, where dynamic stuffing does not apply.
    fn next_crc_field_bit(&mut self) -> std::result::Result<u8, BitStop> {
        let (bit, _) = self.next_raw_bit()?;
        self.run_bit = bit;
        Ok(bit)
    }

    /// Read a fixed stuff bit of the CAN FD CRC field. Returns whether it is, as required,
    /// the inverse of the bit before it.
    fn take_fixed_stuff_bit(&mut self) -> std::result::Result<bool, BitStop> {
        let previous = self.run_bit;
        let ok = self.next_crc_field_bit()? != previous;
        self.trace.kind('f');
        if !ok {
            self.trace.fault("Wrong fixed stuff bit");
        }
        Ok(ok)
    }

    /// Read the rest of a CAN FD frame, from the bit after FDF. On success: the frame and
    /// the sample point of its last EOF bit.
    ///
    /// Layout after FDF (ISO 11898-1:2015): res, BRS, ESI, DLC, data (0..=64 bytes), then
    /// the CRC field, which has a fixed stuff bit before its first bit and after every
    /// fourth bit and consists of the stuff count (3 bits, Gray coded), its parity bit and
    /// CRC-17 (up to 16 data bytes) or CRC-21. The bit rate switches at the sample point of
    /// the BRS bit and back at the sample point of the CRC delimiter.
    fn read_fd_frame(
        &mut self,
        sof: u64,
        cfg: &CanConfig,
        id: u32,
        extended: bool,
    ) -> std::result::Result<(DecodedFrame, u64), BitStop> {
        let end = self.sampler.end();
        self.trace.name("res");
        let (res, _) = self.next_destuffed_bit()?;
        if res == 1 {
            return Err(BitStop::FdFrame {
                id,
                extended,
                reason: FdUnsupported::ReservedBitRecessive,
            });
        }
        self.trace.name("BRS");
        let (brs, _) = self.next_destuffed_bit()?;
        let brs = brs == 1;
        if brs {
            if cfg.data_bit_samples < 2.0 {
                return Err(BitStop::FdFrame {
                    id,
                    extended,
                    reason: FdUnsupported::DataBitrateTooHigh,
                });
            }
            self.clock
                .switch_timing_at_sample_point(cfg.data_bit_samples, cfg.data_sample_point_frac);
        }
        self.trace.fast = brs;
        self.trace.name("ESI");
        let (esi, _) = self.next_destuffed_bit()?;
        let esi = esi == 1;

        self.trace.name("DLC");
        let (dlc_u32, _) = self.read_destuffed_bits(4)?;
        let dlc = dlc_u32 as u8;
        let data_len = can_fd_dlc_to_len(dlc);
        let mut data = Vec::with_capacity(data_len);
        for index in 0..data_len {
            self.trace.byte(index);
            let (b, _) = self.read_destuffed_bits(8)?;
            data.push(b as u8);
        }

        // CRC field. If the data field ends on a five-bit run, no dynamic stuff bit follows:
        // the first fixed stuff bit takes its place.
        self.crc_enabled = false;
        let mut fixed_stuff_ok = true;
        let mut stuff_count = 0;
        let stuff_count_expected = (self.stuff_bits % 8) as u8;
        let mut stuff_count_parity_ok = true;
        if !cfg.non_iso {
            self.trace.name("SBC");
            fixed_stuff_ok = self.take_fixed_stuff_bit()?;
            let mut gray = 0u8;
            let mut ones = 0u8;
            for _ in 0..3 {
                let bit = self.next_crc_field_bit()?;
                self.fd_crc_feed(bit);
                gray = (gray << 1) | bit;
                ones += bit;
            }
            self.trace.name("Parity");
            let parity = self.next_crc_field_bit()?;
            self.fd_crc_feed(parity);
            // Even parity over the three count bits and the parity bit.
            stuff_count_parity_ok = (ones + parity).is_multiple_of(2);
            stuff_count = gray_to_stuff_count(gray);
        }
        let stuff_count_ok = cfg.non_iso || stuff_count == stuff_count_expected;

        let (crc_bits, crc_expected) = if data_len <= 16 {
            (17u32, self.fd_crc17)
        } else {
            (21u32, self.fd_crc21)
        };
        self.trace.name("CRC");
        let mut crc_rx = 0u32;
        for i in 0..crc_bits {
            if i % 4 == 0 {
                fixed_stuff_ok &= self.take_fixed_stuff_bit()?;
            }
            crc_rx = (crc_rx << 1) | u32::from(self.next_crc_field_bit()?);
        }
        let crc_ok = crc_rx == crc_expected;

        // CRC delimiter: sampled in the data phase; the nominal bit rate resumes at its
        // sample point.
        self.run_len = 0;
        self.trace.name("CRC delimiter");
        let (crc_delim, _) = self.next_raw_bit()?;
        if brs {
            self.clock
                .switch_timing_at_sample_point(cfg.bit_samples, cfg.sample_point_frac);
        }
        if crc_delim != 1 {
            self.trace.fault("Dominant CRC delimiter");
        }
        self.trace.name("ACK");
        self.trace.fast = false;
        let (mut ack_slot, pos) = self.next_raw_bit()?;
        self.ack_sample = pos;
        self.trace.name("ACK delimiter");
        let (mut ack_delim, _) = self.next_raw_bit()?;
        // A late ACK edge can stretch the recessive CRC delimiter by one bit.
        // A transmitter missing its ACK may start a six-bit active error flag
        // here. Only a short dominant run followed by a delimiter is a late ACK.
        let delayed = crc_delim == 1
            && ack_slot == 1
            && ack_delim == 0
            && (self.sampler.level_at(self.clock.sample_index_of(1.0))? == Some(1)
                || self.sampler.level_at(self.clock.sample_index_of(2.0))? == Some(1));
        if delayed {
            self.trace.delay_ack();
            ack_slot = 0;
            ack_delim = self.next_raw_bit()?.0;
        }
        // CAN FD receivers accept an ACK that is two bits long (acknowledging nodes are
        // not exactly in phase after the data phase): a dominant bit after a dominant ACK
        // slot is still ACK, and the delimiter follows it.
        let long_ack = ack_slot == 0 && ack_delim == 0;
        if long_ack {
            self.trace.rename("ACK delimiter", "ACK");
            ack_delim = self.next_raw_bit()?.0;
        }
        if ack_delim != 1 {
            self.trace.fault("Dominant ACK delimiter");
        }
        self.trace.name("EOF");
        let mut eof_ok = true;
        let mut last_pos = self.clock.cell_start() as u64;
        for _ in 0..7 {
            let (eb, pos) = self.next_raw_bit()?;
            if eb != 1 {
                self.trace.fault("Dominant EOF bit");
                eof_ok = false;
            }
            last_pos = pos;
        }

        let ack = ack_slot == 0;
        let form_ok = crc_delim == 1 && ack_delim == 1 && eof_ok && fixed_stuff_ok;
        let frame_end = ((last_pos as f64)
            + cfg.bit_samples * (1.0 - if self.retry { 0.5 } else { cfg.sample_point_frac }))
        .round()
        .min(end as f64) as u64;

        let id_hex = format_can_id(id, extended);
        let data_hex: Vec<String> = data.iter().map(|b| format!("{b:02X}")).collect();
        let data_str = data_hex.join(" ");

        // A wrong stuff count (or its parity) is a CRC error in ISO 11898-1.
        let (frame_type, severity, suffix) = if !crc_ok {
            ("crc_error", FrameSeverity::Error, " (CRC ERR)")
        } else if !stuff_count_ok || !stuff_count_parity_ok {
            ("crc_error", FrameSeverity::Error, " (STUFF COUNT ERR)")
        } else if !form_ok {
            ("form_error", FrameSeverity::Error, " (FORM ERR)")
        } else if !ack {
            ("can_fd_frame", FrameSeverity::Warning, " (NACK)")
        } else {
            ("can_fd_frame", FrameSeverity::Normal, "")
        };

        let ext_tag = if extended { "X" } else { "" };
        let brs_tag = if brs { " BRS" } else { "" };
        let esi_tag = if esi { " ESI" } else { "" };
        let label = if data_str.is_empty() {
            format!("{id_hex}{ext_tag} FD{brs_tag}{esi_tag} [{data_len}]{suffix}")
        } else {
            format!("{id_hex}{ext_tag} FD{brs_tag}{esi_tag} [{data_len}] {data_str}{suffix}")
        };

        let mut frame = DecodedFrame::new(sof, frame_end.max(sof + 1), frame_type, label)
            .with_severity(severity)
            .with_field("id", json!(id))
            .with_field("id_hex", json!(id_hex))
            .with_field("extended", json!(extended))
            .with_field("rtr", json!(false))
            .with_field("fd", json!(true))
            .with_field("brs", json!(brs))
            .with_field("esi", json!(esi))
            .with_field("dlc", json!(dlc))
            .with_field("length", json!(data_len))
            .with_field("data", json!(data))
            .with_field("data_hex", json!(data_str))
            .with_field("crc", json!(crc_rx))
            .with_field("crc_expected", json!(crc_expected))
            .with_field("crc_ok", json!(crc_ok))
            .with_field("crc_bits", json!(crc_bits))
            .with_field("fixed_stuff_ok", json!(fixed_stuff_ok))
            .with_field("ack", json!(ack))
            .with_field("long_ack", json!(long_ack))
            .with_field("form_ok", json!(form_ok))
            .with_field("stuff_bits", json!(self.stuff_bits));
        if delayed {
            frame = frame.with_field("long_crc_delimiter", json!(true));
        }
        if cfg.non_iso {
            frame = frame.with_field("fd_variant", json!("non_iso"));
        } else {
            frame = frame
                .with_field("stuff_count", json!(stuff_count))
                .with_field("stuff_count_expected", json!(stuff_count_expected))
                .with_field("stuff_count_ok", json!(stuff_count_ok))
                .with_field("stuff_count_parity_ok", json!(stuff_count_parity_ok));
        }
        Ok((frame, last_pos))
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

fn interrupted_frame(sof: u64, idle: u64, resume: u64, trace: Trace) -> DecodedFrame {
    let frame = DecodedFrame::new(sof, resume, "form_error", "CAN frame interrupted by idle")
        .with_severity(FrameSeverity::Error)
        .with_field("reason", json!("unexpected_idle"));
    trace.finish(frame, idle, &[("Idle", resume)])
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
    let mut remaining = TRACE_LIMIT;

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
        let sof_glitch = capture.sample_at(ch, sof_sample_pt)? != dom_raw_level;
        if sof_glitch
            && !(cfg.adaptive
                && bit_samples >= 8.0
                && sof_sample_pt > sof
                && sof_sample_pt + 1 < end
                && capture.sample_at(ch, sof_sample_pt - 1)? == dom_raw_level
                && capture.sample_at(ch, sof_sample_pt + 1)? == dom_raw_level
                && capture.sample_at(ch, sof + (bit_samples * 0.5).floor() as u64)? == dom_raw_level)
        {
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

        let mut settings = *cfg;
        if remaining == 0 && settings.detail != Detail::Summary {
            settings.detail = Detail::Omitted;
        }
        if sof_glitch && !in_sync {
            cursor = sof + 1;
            continue;
        }
        let mut reader = BitReader::new(capture, edges, &settings, sof, end, false);
        let mut parse_res = reader.read_frame(sof, cfg);
        let stuff_bits_read = reader.stuff_bits;
        let ack_sample = reader.ack_sample;
        let last_cell_end = reader.clock.boundary_index_of(1.0).min(end);
        let mut trace = reader.trace;

        // Re-read from the very same SOF while the edge window is still intact.
        // Never change protocol variant. An ACK is outside CRC coverage, so
        // reconsider a NACK only for an isolated one-sample excursion.
        if cfg.adaptive && in_sync && cfg.bit_samples >= 8.0 {
            let original = match &parse_res {
                _ if sof_glitch => Some("sof_glitch".into()),
                Err(BitStop::FdFrame {
                    reason: FdUnsupported::ReservedBitRecessive,
                    ..
                }) => Some("reserved_bit_recessive".into()),
                Ok((frame, _))
                    if frame.severity == FrameSeverity::Warning
                        && frame.fields.get("ack") == Some(&json!(false)) =>
                {
                    let pos = ack_sample;
                    (pos > sof
                        && capture.sample_at(ch, pos - 1)? == dom_raw_level
                        && capture.sample_at(ch, pos)? != dom_raw_level
                        && capture.sample_at(ch, pos + 1)? == dom_raw_level)
                        .then(|| "ack_glitch".into())
                }
                Ok((frame, _)) if frame.severity == FrameSeverity::Error => Some(frame.frame_type.clone()),
                Err(BitStop::StuffError { .. }) => Some("stuff_error".into()),
                Err(BitStop::EndOfCapture) => Some("incomplete".into()),
                _ => None,
            };
            if let Some(original) = original {
                let mut retry = BitReader::new(capture, edges, &settings, sof, end, true);
                match retry.read_frame(sof, cfg) {
                    Ok((mut frame, last))
                        if frame.frame_type == "can_frame" || frame.frame_type == "can_fd_frame" =>
                    {
                        frame.severity = FrameSeverity::Warning;
                        frame.label.push_str(" (RECOVERED)");
                        frame = frame
                            .with_field("recovered", json!(true))
                            .with_field("original_error", json!(original))
                            .with_field(
                                "recovery_method",
                                json!(
                                    "centre sampling and single-sample glitch rejection at >=8 samples/bit"
                                ),
                            );
                        parse_res = Ok((frame, last));
                        trace = retry.trace;
                    }
                    Err(BitStop::Core(err)) => return Err(err.into()),
                    _ if sof_glitch => {
                        cursor = sof + 1;
                        continue;
                    }
                    _ => {}
                }
            }
        }
        let parse_res = match parse_res {
            Err(BitStop::Core(err)) => return Err(err.into()),
            other => other,
        };

        // Outside of sync only a fully valid frame is believed. Anything else (an error,
        // or something that merely looks like the start of a CAN FD frame) most likely
        // means this was not a frame start: wait for the bus to go idle and start over
        // from a real SOF, without reporting anything.
        let believable = in_sync
            || matches!(&parse_res, Ok((frame, _)) if matches!(frame.frame_type.as_str(), "can_frame" | "can_fd_frame"))
            || matches!(&parse_res, Err(BitStop::EndOfCapture));
        if !believable {
            let (resume, _) = skip_to_idle(capture, edges, ch, sof + 1, end, dom_raw_level, idle_needed)?;
            cursor = resume.saturating_sub(1);
            prev_frame_end = None;
            synced = true;
            continue;
        }

        remaining = remaining.saturating_sub(1);
        match parse_res {
            Ok((frame, last_eof_sample_point)) => {
                // Resume from the last EOF sample point rather than the (rounded) frame
                // end, so that an overload flag that begins exactly where the frame ends
                // is not skipped.
                if frame.severity == FrameSeverity::Error {
                    // A corrupted DLC may have moved the tentative EOF into the next
                    // frame. Find idle from the actual SOF, not from that estimate.
                    let (resume, idle) =
                        skip_to_idle(capture, edges, ch, sof + 1, end, dom_raw_level, idle_needed)?;
                    cursor = resume.saturating_sub(1);
                    prev_frame_end = None;
                    if resume < frame.end_sample
                        && edges
                            .first_after(cursor)?
                            .is_some_and(|e| e.sample < frame.end_sample)
                    {
                        out.emit(interrupted_frame(sof, idle, resume, trace))?;
                        synced = true;
                        continue;
                    }
                } else {
                    cursor = last_eof_sample_point;
                    prev_frame_end = Some(frame.end_sample);
                }
                synced = true;
                out.emit(trace.attach(frame))?;
            }
            Err(BitStop::FdFrame { id, extended, reason }) => {
                // A CAN FD (or later) frame that cannot be decoded. Say so, then skip to
                // the end of the frame.
                let (resume, idle_start) =
                    skip_to_idle(capture, edges, ch, sof + 1, end, dom_raw_level, idle_needed)?;
                // The bus goes recessive for good after the ACK slot; ACK delimiter and
                // EOF (8 bit times) still belong to the frame.
                let frame_end = ((idle_start as f64 + bit_samples * 8.0).round() as u64)
                    .min(end)
                    .max(sof + 1);
                let id_hex = format_can_id(id, extended);
                let (reason_id, label) = match reason {
                    FdUnsupported::ReservedBitRecessive => (
                        "reserved_bit_recessive",
                        format!(
                            "Frame {id_hex} — the bit after FDF is recessive (CAN XL or a later format): not supported by this decoder"
                        ),
                    ),
                    FdUnsupported::DataBitrateTooHigh => (
                        "data_bitrate_too_high",
                        format!(
                            "CAN FD frame {id_hex} — not decoded: it switches to the data bitrate ({} bit/s), which needs a sample rate of at least {} Hz",
                            cfg.data_bitrate,
                            cfg.data_bitrate.saturating_mul(2)
                        ),
                    ),
                };
                cursor = resume.max(frame_end.min(end));
                prev_frame_end = None;
                synced = true;
                out.emit(
                    trace.finish(
                        DecodedFrame::new(sof, frame_end, "can_fd", label)
                            .with_severity(FrameSeverity::Warning)
                            .with_field("id", json!(id))
                            .with_field("id_hex", json!(id_hex))
                            .with_field("extended", json!(extended))
                            .with_field("fd", json!(true))
                            .with_field("supported", json!(false))
                            .with_field("reason", json!(reason_id)),
                        last_cell_end.min(frame_end),
                        &[("Undecoded", frame_end)],
                    ),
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
                        && prev_frame_end.is_some_and(|prev| sof < prev + (bit_samples * 2.5).round() as u64);
                    let (frame_type, label, severity) = if is_overload {
                        ("overload_frame", "CAN OVERLOAD FRAME", FrameSeverity::Warning)
                    } else {
                        ("error_frame", "CAN ERROR FRAME", FrameSeverity::Error)
                    };
                    cursor = frame_end.saturating_sub(1);
                    prev_frame_end = None;
                    out.emit(
                        trace.finish(
                            DecodedFrame::new(sof, frame_end, frame_type, label)
                                .with_severity(severity)
                                .with_field("error_sample", json!(err_pos))
                                .with_field("flag_start_sample", json!(flag_start))
                                .with_field("flag_bits", json!(flag_bits))
                                .with_field("stuff_bits_before_error", json!(stuff_bits_read)),
                            flag_start,
                            &if is_overload {
                                [("Overload flag", flag_end), ("Overload delimiter", frame_end)]
                            } else {
                                [("Error flag", flag_end), ("Error delimiter", frame_end)]
                            },
                        ),
                    )?;
                } else {
                    let err_end = (err_pos as f64 + bit_samples).round().min(end as f64) as u64;
                    // Resynchronize by advancing until the bus stays recessive for at
                    // least 7 bit periods.
                    let (resume, _) =
                        skip_to_idle(capture, edges, ch, sof + 1, end, dom_raw_level, idle_needed)?;
                    cursor = resume.saturating_sub(1);
                    prev_frame_end = None;
                    out.emit(
                        trace.attach(
                            DecodedFrame::new(sof, err_end.max(sof + 1), "stuff_error", "CAN STUFF ERR")
                                .with_severity(FrameSeverity::Error)
                                .with_field("error_sample", json!(err_pos))
                                .with_field("stuff_bits_before_error", json!(stuff_bits_read)),
                        ),
                    )?;
                }
            }
            Err(BitStop::EndOfCapture) => {
                let (resume, idle) =
                    skip_to_idle(capture, edges, ch, sof + 1, end, dom_raw_level, idle_needed)?;
                if resume < end && edges.first_after(resume - 1)?.is_some() {
                    if in_sync {
                        out.emit(interrupted_frame(sof, idle, resume, trace))?;
                    }
                    cursor = resume - 1;
                    synced = true;
                    prev_frame_end = None;
                    continue;
                }
                if in_sync && cfg.detail != Detail::Summary {
                    let reason = if end < capture.sample_count() {
                        "window_end"
                    } else {
                        "capture_end"
                    };
                    let partial = DecodedFrame::new(sof, end, "truncated_frame", "CAN incomplete frame")
                        .with_severity(FrameSeverity::Warning)
                        .with_field("reason", json!(reason));
                    out.emit(trace.attach(partial))?;
                }
                break;
            }
            Err(BitStop::Core(err)) => return Err(err.into()),
        }
    }

    Ok(())
}
