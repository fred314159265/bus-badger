use crate::clocked::{self, issue, Inspection, Timing};
use crate::registry::{
    ChannelDecl, DecodeRequest, DecoderError, DecoderMeta, OptionDecl, ProtocolDecoder, Result,
};
use crate::stream::{self, DecodeControl, DecodeSummary, Emitter, Flow, FrameSink};
use bus_badger_core::{CaptureStore, DecodedFrame, EdgeCursor, FrameSeverity};
use serde_json::json;

pub struct SpiDecoder;

impl ProtocolDecoder for SpiDecoder {
    fn frame_types(&self) -> &'static [&'static str] {
        &[
            "transfer",
            "transaction",
            "incomplete_word",
            "partial_capture",
            "unknown_option",
        ]
    }

    fn meta(&self) -> DecoderMeta {
        DecoderMeta {
            id: "spi".into(),
            name: "SPI".into(),
            description: "Serial Peripheral Interface decoder supporting CPOL/CPHA modes 0-3, optional CS/MOSI/MISO, and variable word sizes".into(),
            tier: "rust".into(),
            channels: vec![
                ChannelDecl {
                    id: "clk".into(),
                    name: "CLK".into(),
                    required: true,
                    description: "SPI serial clock".into(),
                },
                ChannelDecl {
                    id: "mosi".into(),
                    name: "MOSI".into(),
                    required: false,
                    description: "Controller Out / Peripheral In".into(),
                },
                ChannelDecl {
                    id: "miso".into(),
                    name: "MISO".into(),
                    required: false,
                    description: "Controller In / Peripheral Out".into(),
                },
                ChannelDecl {
                    id: "cs".into(),
                    name: "CS".into(),
                    required: false,
                    description: "Chip Select (optional)".into(),
                },
            ],
            options: clocked::options(vec![
                OptionDecl {
                    id: "cpol".into(),
                    name: "CPOL".into(),
                    description: "Clock polarity (0 = idle low, 1 = idle high)".into(),
                    default: json!(0),
                    choices: vec![json!(0), json!(1)],
                },
                OptionDecl {
                    id: "cpha".into(),
                    name: "CPHA".into(),
                    description: "Clock phase (0 = sample leading edge, 1 = sample trailing edge)".into(),
                    default: json!(0),
                    choices: vec![json!(0), json!(1)],
                },
                OptionDecl {
                    id: "word_size".into(),
                    name: "Word Size".into(),
                    description: "Bits per transfer word (4..=32)".into(),
                    default: json!(8),
                    choices: (4..=32).map(|width| json!(width)).collect(),
                },
                OptionDecl {
                    id: "bit_order".into(),
                    name: "Bit Order".into(),
                    description: "Bit shift order".into(),
                    default: json!("msb"),
                    choices: vec![json!("msb"), json!("lsb")],
                },
                OptionDecl {
                    id: "cs_active_low".into(),
                    name: "CS Active Low".into(),
                    description: "True when CS is asserted LOW".into(),
                    default: json!(true),
                    choices: vec![json!(true), json!(false)],
                },
            ]),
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
        let cfg = SpiConfig::parse(request)?;
        let mut inspection = Inspection::new(request, capture.sample_rate())?;
        stream::run(
            &self.meta(),
            capture,
            request,
            sink,
            control,
            |start, end, out| stream_spi(capture, &cfg, start, end, out, &mut inspection),
        )
    }
}

/// Validated SPI options.
struct SpiConfig {
    clk_ch: usize,
    mosi_ch: Option<usize>,
    miso_ch: Option<usize>,
    cs_ch: Option<usize>,
    word_size: u32,
    lsb_first: bool,
    cs_active_level: u8,
    /// Clock level after the sampling edge.
    sample_edge_level: u8,
    idle: u8,
}

impl SpiConfig {
    fn parse(request: &DecodeRequest) -> Result<Self> {
        let clk_ch = request.required_channel("clk")?;
        let mosi_ch = request.optional_channel("mosi");
        let miso_ch = request.optional_channel("miso");
        let cs_ch = request.optional_channel("cs");

        if mosi_ch.is_none() && miso_ch.is_none() {
            return Err(DecoderError::MissingChannel(
                "at least one of 'mosi' or 'miso' must be provided".into(),
            ));
        }

        let cpol = request.option_u64("cpol", 0)?;
        let cpha = request.option_u64("cpha", 0)?;
        if cpol > 1 || cpha > 1 {
            return Err(DecoderError::InvalidOption(
                "cpol/cpha".into(),
                "must be 0 or 1".into(),
            ));
        }
        let word_size = request.option_u64("word_size", 8)?;
        if !(4..=32).contains(&word_size) {
            return Err(DecoderError::InvalidOption(
                "word_size".into(),
                "must be between 4 and 32".into(),
            ));
        }
        let lsb_first = match request.option_str("bit_order", "msb")? {
            "msb" => false,
            "lsb" => true,
            other => {
                return Err(DecoderError::InvalidOption(
                    "bit_order".into(),
                    format!("unsupported bit_order '{other}'"),
                ))
            }
        };
        let cs_active_low = request.option_bool("cs_active_low", true)?;

        Ok(Self {
            clk_ch,
            mosi_ch,
            miso_ch,
            cs_ch,
            word_size: word_size as u32,
            lsb_first,
            cs_active_level: u8::from(!cs_active_low),
            // Sampling edge:
            // Mode 0 (0,0) -> rising (1), Mode 1 (0,1) -> falling (0)
            // Mode 2 (1,0) -> falling (0), Mode 3 (1,1) -> rising (1)
            idle: cpol as u8,
            sample_edge_level: u8::from((cpol ^ cpha) == 0),
        })
    }
}

fn stream_spi(
    capture: &CaptureStore,
    cfg: &SpiConfig,
    start: u64,
    end: u64,
    out: &mut Emitter<'_, '_>,
    inspection: &mut Inspection,
) -> Flow {
    let mut clk = EdgeCursor::new(capture, cfg.clk_ch, start, end)?;
    let mut cs = match cfg.cs_ch {
        Some(ch) => Some(EdgeCursor::new(capture, ch, start, end)?),
        None => None,
    };
    let mut wires = SpiWires {
        clk: &mut clk,
        mosi: DataLine::new(capture, cfg.mosi_ch, start, end)?,
        miso: DataLine::new(capture, cfg.miso_ch, start, end)?,
        inspection,
    };
    let result = spi_windows(capture, cfg, (start, end), &mut wires, cs.as_mut(), out);
    out.note_edge_buffer(
        wires.clk.peak_buffered_edges()
            + cs.as_ref().map_or(0, EdgeCursor::peak_buffered_edges)
            + wires.mosi.peak()
            + wires.miso.peak(),
    );
    result
}

// Each data line advances monotonically. Looking up the nearest transition from
// scratch for each clock would repeatedly scan large constant regions.
struct DataLine<'a> {
    edges: Option<EdgeCursor<'a>>,
    previous: Option<u64>,
}
impl<'a> DataLine<'a> {
    fn new(cap: &'a CaptureStore, ch: Option<usize>, start: u64, end: u64) -> Result<Self> {
        Ok(Self {
            edges: ch
                .map(|c| EdgeCursor::new(cap, c, start, end).map(|e| e.with_batch_size(128)))
                .transpose()?,
            previous: None,
        })
    }
    fn peak(&self) -> usize {
        self.edges
            .as_ref()
            .map_or(0, EdgeCursor::peak_buffered_edges)
    }
    fn measure(
        &mut self,
        name: &'static str,
        sample: u64,
        window: (u64, u64),
        timing: &mut Timing,
    ) -> Flow {
        let Some(edges) = &mut self.edges else {
            return Ok(());
        };
        edges.skip_to(window.0);
        while let Some(e) = edges.peek()? {
            if e.sample > sample {
                break;
            }
            self.previous = Some(e.sample);
            edges.next_edge()?;
        }
        let setup = self.previous.filter(|&p| p >= window.0).map(|p| sample - p);
        let hold = edges
            .peek()?
            .filter(|e| e.sample < window.1)
            .map(|e| e.sample - sample);
        timing.data(name, sample, setup, hold);
        Ok(())
    }
}

struct SpiWires<'a, 'b> {
    clk: &'b mut EdgeCursor<'a>,
    mosi: DataLine<'a>,
    miso: DataLine<'a>,
    inspection: &'b mut Inspection,
}

fn spi_windows(
    capture: &CaptureStore,
    cfg: &SpiConfig,
    (start, end): (u64, u64),
    wires: &mut SpiWires<'_, '_>,
    cs: Option<&mut EdgeCursor<'_>>,
    out: &mut Emitter<'_, '_>,
) -> Flow {
    let (Some(cs_ch), Some(cs)) = (cfg.cs_ch, cs) else {
        return spi_window(capture, cfg, 0, (start, end), false, false, wires, out);
    };
    // An assertion exactly on the left edge is observed, not a clipped transaction.
    let active_before = capture.sample_at(cs_ch, start.saturating_sub(1))? == cfg.cs_active_level;
    let mut active = active_before.then_some((start, true));
    let mut tx_idx = 0;
    while let Some(edge) = cs.next_edge()? {
        if edge.level == cfg.cs_active_level {
            active = Some((edge.sample, false));
        } else if let Some((s0, clipped)) = active.take() {
            if s0 < edge.sample {
                spi_window(
                    capture,
                    cfg,
                    tx_idx,
                    (s0, edge.sample),
                    true,
                    clipped,
                    wires,
                    out,
                )?;
                tx_idx += 1;
            }
        }
        out.checkpoint(edge.sample)?;
    }
    if let Some((s0, clipped)) = active {
        spi_window(capture, cfg, tx_idx, (s0, end), false, clipped, wires, out)?;
    }
    Ok(())
}

/// Decode the words clocked within one window `[w_start, w_end)`.
///
/// Keep the CS summary ahead of its words, splitting long assertions into
/// bounded parts with the same transaction index. No-CS words stream immediately.
#[allow(clippy::too_many_arguments)]
fn spi_window(
    capture: &CaptureStore,
    cfg: &SpiConfig,
    tx_idx: usize,
    (w_start, w_end): (u64, u64),
    cs_deasserted: bool,
    began_before_range: bool,
    wires: &mut SpiWires<'_, '_>,
    out: &mut Emitter<'_, '_>,
) -> Flow {
    let word_size = cfg.word_size;
    let hex_digits = (word_size as usize).div_ceil(4);
    let has_cs = cfg.cs_ch.is_some();

    let mut batch: Vec<DecodedFrame> = Vec::new();
    let mut part_start = w_start;
    let mut phase_hits = 0;
    let mut phase_total = 0;
    let mut bit_count = 0u32;
    let mut word_start = 0u64;
    let mut mosi_val = 0u32;
    let mut miso_val = 0u32;
    let mut tx_mosi_bytes = Vec::new();
    let mut tx_miso_bytes = Vec::new();
    // Bits of the word in progress, in the order they were clocked.
    let mut mosi_bits = String::new();
    let mut miso_bits = String::new();

    let clk = &mut wires.clk;
    let mut timing = Timing::default();
    let mut previous_edge = None;
    let mut first_edge = None;
    clk.skip_to(w_start);
    while let Some(edge) = clk.peek()? {
        if edge.sample >= w_end {
            break;
        }
        clk.next_edge()?;
        out.checkpoint(edge.sample)?;
        first_edge.get_or_insert(edge.sample);
        let before = previous_edge.replace(edge.sample).map(|s| edge.sample - s);
        if edge.level != cfg.sample_edge_level {
            continue;
        }
        if bit_count == 0 {
            if batch.len() == 1024 {
                let part = SpiPart {
                    start: part_start,
                    end: edge.sample,
                    tx_idx,
                    more: true,
                };
                let mut tx = part.summary(&mut tx_mosi_bytes, &mut tx_miso_bytes);
                if part_start == w_start {
                    describe_assertion(
                        &mut tx,
                        cfg,
                        capture,
                        first_edge.unwrap(),
                        began_before_range,
                    )?;
                } else {
                    tx.fields.insert("continuation".into(), json!(true));
                    if began_before_range {
                        mark_unknown_alignment(&mut tx, w_start);
                    }
                }
                phase_hint(&mut tx, cfg, phase_hits, phase_total);
                phase_hits = 0;
                phase_total = 0;
                emit_batch(&mut batch, tx, out)?;
                part_start = edge.sample;
            }
            word_start = edge.sample;
            mosi_val = 0;
            miso_val = 0;
            mosi_bits.clear();
            miso_bits.clear();
        }

        // A controller can pause at the idle polarity between words. Do
        // not turn this gap into a slow clock or an extended low within a word.
        let leading = cfg.sample_edge_level != cfg.idle;
        let before = before.filter(|_| !leading || bit_count != 0);
        let after = clk
            .peek()?
            .filter(|next| next.sample < w_end && (leading || bit_count + 1 < word_size))
            .map(|next| next.sample - edge.sample);
        timing.pulse("CLK", edge.sample, edge.level, before, after);
        wires
            .mosi
            .measure("MOSI", edge.sample, (w_start, w_end), &mut timing)?;
        wires
            .miso
            .measure("MISO", edge.sample, (w_start, w_end), &mut timing)?;
        if wires.mosi.previous == Some(edge.sample) || wires.miso.previous == Some(edge.sample) {
            phase_hits += 1;
        }
        phase_total += 1;
        let shift = if cfg.lsb_first {
            bit_count
        } else {
            word_size - 1 - bit_count
        };

        if let Some(m) = cfg.mosi_ch {
            let bit = capture.sample_at(m, edge.sample)?;
            mosi_val |= u32::from(bit) << shift;
            mosi_bits.push(if bit != 0 { '1' } else { '0' });
        }
        if let Some(m) = cfg.miso_ch {
            let bit = capture.sample_at(m, edge.sample)?;
            miso_val |= u32::from(bit) << shift;
            miso_bits.push(if bit != 0 { '1' } else { '0' });
        }

        if wires.inspection.tracing(word_start) {
            let mut b = json!({"sample":edge.sample,"name":format!("D{shift}")});
            if cfg.mosi_ch.is_some() {
                b["mosi"] = json!((mosi_val >> shift) & 1);
            }
            if cfg.miso_ch.is_some() {
                b["miso"] = json!((miso_val >> shift) & 1);
            }
            timing.bits.push(b);
        }
        bit_count += 1;
        if bit_count == word_size {
            let word_end = (edge.sample + 1).min(w_end);
            let label = match (cfg.mosi_ch.is_some(), cfg.miso_ch.is_some()) {
                (true, true) => format!(
                    "MOSI:0x{mosi_val:0width$X} MISO:0x{miso_val:0width$X}",
                    width = hex_digits
                ),
                (true, false) => format!("MOSI:0x{mosi_val:0width$X}", width = hex_digits),
                _ => format!("MISO:0x{miso_val:0width$X}", width = hex_digits),
            };

            let mut f = DecodedFrame::new(word_start, word_end, "transfer", label)
                .with_row(0)
                .with_field("transaction", json!(tx_idx));
            f = f.with_field("word_size", word_size);
            wires.inspection.attach(&mut f, std::mem::take(&mut timing));
            if began_before_range {
                mark_unknown_alignment(&mut f, w_start);
            }
            if cfg.mosi_ch.is_some() {
                f = f.with_field("mosi", json!(mosi_val));
                if has_cs {
                    tx_mosi_bytes.push(mosi_val);
                }
            }
            if cfg.miso_ch.is_some() {
                f = f.with_field("miso", json!(miso_val));
                if has_cs {
                    tx_miso_bytes.push(miso_val);
                }
            }
            if has_cs {
                batch.push(f);
            } else {
                out.emit(f)?;
            }
            bit_count = 0;
        }
    }

    // A sampling edge at the exact release sample is outside [start, end).
    // If it could complete the word, the capture cannot prove a short transfer.
    let boundary = clk.peek()?.filter(|e| e.sample == w_end);
    let unresolved_last_bit =
        bit_count + 1 == word_size && boundary.is_some_and(|e| e.level == cfg.sample_edge_level);
    // Separate a release in the middle of a word from a clipped capture.
    if cs_deasserted && bit_count > 0 {
        let plural = if bit_count == 1 { "" } else { "s" };
        // When CS was already asserted at the start of the range, the first clock
        // edges seen were probably not the start of a word: every word of this
        // transaction may be misaligned, and the leftover bits are the symptom.
        let hint = if began_before_range {
            " (CS was already asserted at the start: word alignment unknown)"
        } else {
            ""
        };
        let mut warning = DecodedFrame::new(
            word_start,
            w_end.max(word_start + 1),
            "incomplete_word",
            format!("Incomplete word: {bit_count} bit{plural} of {word_size} at CS deassert{hint}"),
        )
        .with_row(0)
        .with_severity(FrameSeverity::Warning)
        .with_field("transaction", json!(tx_idx))
        .with_field("bits", json!(bit_count))
        .with_field("word_size", json!(word_size))
        .with_field("began_before_range", json!(began_before_range));
        if cfg.mosi_ch.is_some() {
            warning = warning.with_field("mosi_bits", json!(mosi_bits));
        }
        if cfg.miso_ch.is_some() {
            warning = warning.with_field("miso_bits", json!(miso_bits));
        }
        if began_before_range {
            warning.severity = FrameSeverity::Info;
            mark_unknown_alignment(&mut warning, w_start);
        } else if unresolved_last_bit {
            warning.severity = FrameSeverity::Info;
            issue(
                &mut warning,
                "capture",
                "unresolved_last_bit",
                w_end,
                "Final sampling edge coincides with CS release. Word completion is uncertain",
            );
        } else {
            issue(
                &mut warning,
                "bus",
                "partial_word",
                w_end,
                "CS released before the configured word was complete",
            );
        }
        wires.inspection.attach(&mut warning, timing);
        batch.push(warning);
    } else if bit_count > 0 {
        // Timing remains attached even when the entire word is clipped.
        let mut part = DecodedFrame::new(
            word_start,
            w_end,
            "partial_capture",
            format!("{bit_count} bits at range end"),
        )
        .with_field("bits", bit_count)
        .with_field("word_size", word_size)
        .with_field("transaction", tx_idx);
        if cfg.mosi_ch.is_some() {
            part = part.with_field("mosi_bits", mosi_bits.as_str());
        }
        if cfg.miso_ch.is_some() {
            part = part.with_field("miso_bits", miso_bits.as_str());
        }
        if began_before_range {
            part.fields.insert("began_before_range".into(), json!(true));
            mark_unknown_alignment(&mut part, w_start);
        }
        issue(
            &mut part,
            "capture",
            "range_end",
            w_end - 1,
            "Range ends before word is complete",
        );
        wires.inspection.attach(&mut part, timing);
        if has_cs {
            batch.push(part);
        } else {
            out.emit(part)?;
        }
    }

    if let Some(first) = first_edge.filter(|_| has_cs) {
        let part = SpiPart {
            start: part_start,
            end: w_end,
            tx_idx,
            more: false,
        };
        let mut tx_frame = part.summary(&mut tx_mosi_bytes, &mut tx_miso_bytes);
        if part_start == w_start {
            describe_assertion(&mut tx_frame, cfg, capture, first, began_before_range)?;
        } else {
            tx_frame.fields.insert("continuation".into(), json!(true));
            if began_before_range {
                mark_unknown_alignment(&mut tx_frame, w_start);
            }
        }
        phase_hint(&mut tx_frame, cfg, phase_hits, phase_total);
        let last = boundary.map_or_else(|| previous_edge.unwrap(), |e| e.sample);
        if cs_deasserted {
            if boundary.is_none() && capture.sample_at(cfg.clk_ch, w_end - 1)? != cfg.idle {
                issue(
                    &mut tx_frame,
                    "configuration",
                    "clock_not_idle",
                    w_end,
                    "Clock did not return to CPOL before CS release. Check clock edges and mode",
                );
            }
            tx_frame = tx_frame.with_field("cs_hold_samples", w_end - last);
            if boundary.is_some_and(|e| e.level == cfg.sample_edge_level) {
                issue(
                    &mut tx_frame,
                    "capture",
                    "coincident_cs",
                    w_end,
                    "CS release and clock transition share a sample. Boundary edge excluded",
                );
            }
        } else {
            issue(
                &mut tx_frame,
                "capture",
                "range_end",
                w_end - 1,
                "Range ends with CS asserted",
            );
            if bit_count > 0 {
                tx_frame = tx_frame.with_field("partial_bits", bit_count);
                if cfg.mosi_ch.is_some() {
                    tx_frame = tx_frame.with_field("mosi_bits", mosi_bits);
                }
                if cfg.miso_ch.is_some() {
                    tx_frame = tx_frame.with_field("miso_bits", miso_bits);
                }
            }
        }
        emit_batch(&mut batch, tx_frame, out)?;
    } else if has_cs && cs_deasserted && !began_before_range {
        let mut empty = DecodedFrame::new(
            w_start,
            w_end,
            "transaction",
            format!("CS#{tx_idx} (no clocks)"),
        )
        .with_field("transaction", tx_idx)
        .with_row(1);
        issue(
            &mut empty,
            "observation",
            "empty_cs",
            w_start,
            "CS asserted and released with no clock edges",
        );
        out.emit(empty)?;
    }
    Ok(())
}

struct SpiPart {
    start: u64,
    end: u64,
    tx_idx: usize,
    more: bool,
}

impl SpiPart {
    fn summary(&self, mosi: &mut Vec<u32>, miso: &mut Vec<u32>) -> DecodedFrame {
        let count = mosi.len().max(miso.len());
        let suffix = if self.more { " …" } else { "" };
        let mut tx = DecodedFrame::new(
            self.start,
            self.end,
            "transaction",
            format!("CS#{} ({count} words){suffix}", self.tx_idx),
        )
        .with_row(1)
        .with_field("transaction", self.tx_idx);
        if !mosi.is_empty() {
            tx = tx.with_field("mosi_words", std::mem::take(mosi));
        }
        if !miso.is_empty() {
            tx = tx.with_field("miso_words", std::mem::take(miso));
        }
        if self.more {
            tx = tx.with_field("more", true);
        }
        tx
    }
}

fn mark_unknown_alignment(frame: &mut DecodedFrame, range_start: u64) {
    frame.fields.insert("alignment_unknown".into(), json!(true));
    issue(
        frame,
        "capture",
        "alignment_unknown",
        range_start,
        "Range starts with CS active. Word alignment unknown",
    );
}

fn describe_assertion(
    tx_frame: &mut DecodedFrame,
    cfg: &SpiConfig,
    capture: &CaptureStore,
    first: u64,
    began_before_range: bool,
) -> Flow {
    let w_start = tx_frame.start_sample;
    if began_before_range {
        mark_unknown_alignment(tx_frame, w_start);
    } else {
        tx_frame
            .fields
            .insert("cs_setup_samples".into(), json!(first - w_start));
        if first == w_start {
            issue(
                tx_frame,
                "capture",
                "coincident_cs",
                w_start,
                "CS assertion and clock transition share a sample",
            );
        } else if capture.sample_at(cfg.clk_ch, w_start)? != cfg.idle {
            issue(
                tx_frame,
                "configuration",
                "clock_polarity",
                w_start,
                "Clock at CS assertion differs from CPOL. Check SPI mode",
            );
        }
    }

    Ok(())
}

// Repeated transitions at the selected sampling edge are evidence for
// checking phase. Keep the user's CPOL and decoded data unchanged.
fn phase_hint(tx: &mut DecodedFrame, cfg: &SpiConfig, hits: u64, total: u64) {
    if hits >= 4 && hits >= total.div_ceil(4) {
        let mode = cfg.idle * 2 + u8::from(cfg.sample_edge_level != cfg.idle);
        tx.fields.insert("mode_hint".into(), json!(mode));
        let sample = tx.start_sample;
        issue(tx,"capture","check_phase",sample,format!("Data changed at {hits} of {total} sampling edges. Check resolution and compare SPI mode {mode}"));
    }
}

fn emit_batch(
    batch: &mut Vec<DecodedFrame>,
    mut tx: DecodedFrame,
    out: &mut Emitter<'_, '_>,
) -> Flow {
    for child in batch.iter() {
        tx.severity = clocked::strongest(tx.severity, child.severity);
    }
    batch.push(tx);
    // Frames are ordered by start sample, then row. Transactions do not overlap, so
    // ordering each one on its own gives the same sequence as ordering everything.
    batch.sort_by_key(|f| (f.start_sample, f.row));
    for frame in batch.drain(..) {
        out.emit(frame)?;
    }
    Ok(())
}
