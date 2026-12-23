use crate::registry::{
    ChannelDecl, DecodeRequest, DecoderError, DecoderMeta, OptionDecl, ProtocolDecoder, Result,
};
use bus_badger_core::{CaptureStore, DecodedFrame, FrameSeverity};
use serde_json::json;

pub struct SpiDecoder;

impl ProtocolDecoder for SpiDecoder {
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
            options: vec![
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
                    choices: vec![json!(8), json!(16), json!(24), json!(32)],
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
            ],
        }
    }

    fn decode(&self, capture: &CaptureStore, request: &DecodeRequest) -> Result<Vec<DecodedFrame>> {
        let frames = self.decode_frames(capture, request)?;
        Ok(crate::registry::with_unknown_option_warnings(
            &self.meta(),
            capture,
            request,
            frames,
        ))
    }
}

impl SpiDecoder {
    fn decode_frames(&self, capture: &CaptureStore, request: &DecodeRequest) -> Result<Vec<DecodedFrame>> {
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
        let word_size = request.option_u64("word_size", 8)? as u32;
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
        let cs_active_level = u8::from(!cs_active_low);

        // Sampling edge:
        // Mode 0 (0,0) -> rising (1), Mode 1 (0,1) -> falling (0)
        // Mode 2 (1,0) -> falling (0), Mode 3 (1,1) -> rising (1)
        let sample_edge_level = u8::from((cpol ^ cpha) == 0);

        let start = request.start_sample.unwrap_or(0);
        let end = request
            .end_sample
            .unwrap_or(capture.sample_count())
            .min(capture.sample_count());
        if start >= end {
            return Ok(Vec::new());
        }

        // Build active CS intervals (or whole window if CS is omitted). The flag says whether
        // the interval was ended by CS being deasserted (as opposed to the end of the range).
        let cs_active_at_start = match cs_ch {
            Some(cs) => capture.sample_at(cs, start)? == cs_active_level,
            None => false,
        };
        let windows: Vec<(u64, u64, bool)> = if let Some(cs) = cs_ch {
            let mut active_windows = Vec::new();
            let mut active_start = if cs_active_at_start { Some(start) } else { None };
            for edge in capture.edges_in_range(cs, start, end, None)? {
                if edge.level == cs_active_level {
                    if active_start.is_none() {
                        active_start = Some(edge.sample);
                    }
                } else if let Some(s0) = active_start.take() {
                    active_windows.push((s0, edge.sample, true));
                }
            }
            if let Some(s0) = active_start {
                active_windows.push((s0, end, false));
            }
            active_windows
        } else {
            vec![(start, end, false)]
        };

        let mut frames = Vec::new();
        let hex_digits = (word_size as usize).div_ceil(4);

        for (tx_idx, (w_start, w_end, cs_deasserted)) in windows.into_iter().enumerate() {
            let clk_edges = capture.edges_in_range(clk_ch, w_start, w_end, None)?;
            let mut bit_count = 0u32;
            let mut word_start = 0u64;
            let mut mosi_val = 0u32;
            let mut miso_val = 0u32;
            let mut tx_mosi_bytes = Vec::new();
            let mut tx_miso_bytes = Vec::new();
            // Bits of the word in progress, in the order they were clocked.
            let mut mosi_bits = String::new();
            let mut miso_bits = String::new();

            for edge in clk_edges {
                if edge.level != sample_edge_level {
                    continue;
                }
                if bit_count == 0 {
                    word_start = edge.sample;
                    mosi_val = 0;
                    miso_val = 0;
                    mosi_bits.clear();
                    miso_bits.clear();
                }

                let shift = if lsb_first {
                    bit_count
                } else {
                    word_size - 1 - bit_count
                };

                if let Some(m) = mosi_ch {
                    let bit = capture.sample_at(m, edge.sample)?;
                    mosi_val |= u32::from(bit) << shift;
                    mosi_bits.push(if bit != 0 { '1' } else { '0' });
                }
                if let Some(m) = miso_ch {
                    let bit = capture.sample_at(m, edge.sample)?;
                    miso_val |= u32::from(bit) << shift;
                    miso_bits.push(if bit != 0 { '1' } else { '0' });
                }

                bit_count += 1;
                if bit_count == word_size {
                    let word_end = (edge.sample + 1).min(w_end);
                    let label = match (mosi_ch.is_some(), miso_ch.is_some()) {
                        (true, true) => format!(
                            "MOSI:0x{mosi_val:0width$X} MISO:0x{miso_val:0width$X}",
                            width = hex_digits
                        ),
                        (true, false) => format!("MOSI:0x{mosi_val:0width$X}", width = hex_digits),
                        (false, true) => format!("MISO:0x{miso_val:0width$X}", width = hex_digits),
                        _ => unreachable!(),
                    };

                    let mut f = DecodedFrame::new(word_start, word_end, "transfer", label)
                        .with_row(0)
                        .with_field("transaction", json!(tx_idx));
                    if mosi_ch.is_some() {
                        f = f.with_field("mosi", json!(mosi_val));
                        tx_mosi_bytes.push(mosi_val);
                    }
                    if miso_ch.is_some() {
                        f = f.with_field("miso", json!(miso_val));
                        tx_miso_bytes.push(miso_val);
                    }
                    frames.push(f);
                    bit_count = 0;
                }
            }

            // CS was deasserted in the middle of a word: the bits clocked so far belong to no
            // word. Say so instead of dropping them. (Bits left over because the capture or
            // the decode range ended are not a bus problem and are not reported.)
            if cs_deasserted && bit_count > 0 {
                let plural = if bit_count == 1 { "" } else { "s" };
                // When CS was already asserted at the start of the range, the first clock
                // edges seen were probably not the start of a word: every word of this
                // transaction may be misaligned, and the leftover bits are the symptom.
                let began_before_range = tx_idx == 0 && cs_active_at_start;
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
                if mosi_ch.is_some() {
                    warning = warning.with_field("mosi_bits", json!(mosi_bits));
                }
                if miso_ch.is_some() {
                    warning = warning.with_field("miso_bits", json!(miso_bits));
                }
                frames.push(warning);
            }

            if cs_ch.is_some() && (!tx_mosi_bytes.is_empty() || !tx_miso_bytes.is_empty()) {
                let mut tx_frame = DecodedFrame::new(
                    w_start,
                    w_end,
                    "transaction",
                    format!(
                        "CS#{} ({} words)",
                        tx_idx,
                        tx_mosi_bytes.len().max(tx_miso_bytes.len())
                    ),
                )
                .with_row(1)
                .with_field("transaction", json!(tx_idx));
                if mosi_ch.is_some() {
                    tx_frame = tx_frame.with_field("mosi_words", json!(tx_mosi_bytes));
                }
                if miso_ch.is_some() {
                    tx_frame = tx_frame.with_field("miso_words", json!(tx_miso_bytes));
                }
                frames.push(tx_frame);
            }
        }

        frames.sort_by_key(|f| (f.start_sample, f.row));
        Ok(frames)
    }
}
