use crate::registry::{
    ChannelDecl, DecodeRequest, DecoderError, DecoderMeta, OptionDecl, ProtocolDecoder, Result,
};
use crate::stream::{self, DecodeControl, DecodeSummary, Emitter, Flow, FrameSink};
use bus_badger_core::{CaptureStore, DecodedFrame, EdgeCursor, FrameSeverity};
use serde_json::json;

pub struct I2sDecoder;

/// The longest word (and, with `word_size` 0, the longest slot) that can be decoded.
const MAX_WORD_BITS: u64 = 64;

impl ProtocolDecoder for I2sDecoder {
    fn frame_types(&self) -> &'static [&'static str] {
        &[
            "left",
            "right",
            "incomplete_word",
            "word_length_mismatch",
            "slot_too_long",
            "unknown_option",
        ]
    }

    fn meta(&self) -> DecoderMeta {
        DecoderMeta {
            id: "i2s".into(),
            name: "I2S".into(),
            description: "Inter-IC Sound (digital audio): Philips standard, left-justified and right-justified framing, with configurable word size, bit order, word-select polarity and clock edge".into(),
            tier: "rust".into(),
            channels: vec![
                ChannelDecl {
                    id: "sck".into(),
                    name: "SCK".into(),
                    required: true,
                    description: "Bit clock (also called BCLK)".into(),
                },
                ChannelDecl {
                    id: "ws".into(),
                    name: "WS".into(),
                    required: true,
                    description: "Word select (also called LRCLK or FS)".into(),
                },
                ChannelDecl {
                    id: "sd".into(),
                    name: "SD".into(),
                    required: true,
                    description: "Serial data".into(),
                },
            ],
            options: vec![
                OptionDecl {
                    id: "format".into(),
                    name: "Format".into(),
                    description: "Framing: 'i2s' (Philips standard, data starts one clock after WS changes), 'left_justified' (data starts when WS changes) or 'right_justified' (data ends when WS changes)".into(),
                    default: json!("i2s"),
                    choices: vec![json!("i2s"), json!("left_justified"), json!("right_justified")],
                },
                OptionDecl {
                    id: "word_size".into(),
                    name: "Word Size".into(),
                    description: "Bits per audio word (1..=64), or 0 to take every bit between two WS changes as the word".into(),
                    default: json!(0),
                    choices: vec![json!(0), json!(8), json!(16), json!(20), json!(24), json!(32)],
                },
                OptionDecl {
                    id: "bit_order".into(),
                    name: "Bit Order".into(),
                    description: "Bit shift order within a word".into(),
                    default: json!("msb"),
                    choices: vec![json!("msb"), json!("lsb")],
                },
                OptionDecl {
                    id: "ws_left".into(),
                    name: "WS Level For Left".into(),
                    description: "Word-select level that marks the left channel ('low' in the Philips standard)".into(),
                    default: json!("low"),
                    choices: vec![json!("low"), json!("high")],
                },
                OptionDecl {
                    id: "sample_edge".into(),
                    name: "Sample Edge".into(),
                    description: "SCK edge on which WS and SD are sampled".into(),
                    default: json!("rising"),
                    choices: vec![json!("rising"), json!("falling")],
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
        let cfg = I2sConfig::parse(request)?;
        stream::run(&self.meta(), capture, request, sink, control, |start, end, out| {
            let mut sck = EdgeCursor::new(capture, cfg.sck_ch, start, end)?;
            let result = i2s_words(capture, &cfg, &mut sck, out);
            out.note_edge_buffer(sck.peak_buffered_edges());
            result
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Framing {
    /// Philips standard: WS changes one clock period before the first bit of a word, so the
    /// bit sampled on the edge that shows the change is the last bit of the previous slot.
    Philips,
    /// The bit sampled on the edge that shows the WS change is the first bit of the slot;
    /// the word is at the start of the slot.
    LeftJustified,
    /// Same slots as left-justified; the word is at the end of the slot.
    RightJustified,
}

/// Validated I2S options.
struct I2sConfig {
    sck_ch: usize,
    ws_ch: usize,
    sd_ch: usize,
    framing: Framing,
    /// Bits per word; 0 = the whole slot.
    word_size: u32,
    lsb_first: bool,
    /// WS level of the left channel.
    left_level: u8,
    /// SCK level after the sampling edge.
    sample_edge_level: u8,
}

impl I2sConfig {
    fn parse(request: &DecodeRequest) -> Result<Self> {
        let sck_ch = request.required_channel("sck")?;
        let ws_ch = request.required_channel("ws")?;
        let sd_ch = request.required_channel("sd")?;
        let framing = match request.option_str("format", "i2s")? {
            "i2s" => Framing::Philips,
            "left_justified" => Framing::LeftJustified,
            "right_justified" => Framing::RightJustified,
            other => {
                return Err(DecoderError::InvalidOption(
                    "format".into(),
                    format!("unsupported format '{other}' (use i2s, left_justified or right_justified)"),
                ))
            }
        };
        let word_size = request.option_u64("word_size", 0)?;
        if word_size > MAX_WORD_BITS {
            return Err(DecoderError::InvalidOption(
                "word_size".into(),
                format!("must be between 1 and {MAX_WORD_BITS}, or 0 for the whole slot"),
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
        let left_level = match request.option_str("ws_left", "low")? {
            "low" => 0,
            "high" => 1,
            other => {
                return Err(DecoderError::InvalidOption(
                    "ws_left".into(),
                    format!("unsupported ws_left '{other}' (use low or high)"),
                ))
            }
        };
        let sample_edge_level = match request.option_str("sample_edge", "rising")? {
            "rising" => 1,
            "falling" => 0,
            other => {
                return Err(DecoderError::InvalidOption(
                    "sample_edge".into(),
                    format!("unsupported sample_edge '{other}' (use rising or falling)"),
                ))
            }
        };
        Ok(Self {
            sck_ch,
            ws_ch,
            sd_ch,
            framing,
            word_size: word_size as u32,
            lsb_first,
            left_level,
            sample_edge_level,
        })
    }
}

/// The bits clocked for one channel between two WS changes.
///
/// Only the first and the last 64 bits are kept, so a WS line that never changes cannot make
/// the decoder hold an unbounded number of bits.
struct Slot {
    /// WS level of the slot.
    ws_level: u8,
    /// The data-change clock edge before the first bit (or the first sampling edge when the
    /// range starts later than that).
    start: u64,
    bits: u64,
    /// The first up-to-64 bits, first bit in the most significant position.
    head: u64,
    /// The last up-to-64 bits, last bit in the least significant position.
    tail: u64,
}

impl Slot {
    fn new(ws_level: u8, start: u64) -> Self {
        Self {
            ws_level,
            start,
            bits: 0,
            head: 0,
            tail: 0,
        }
    }

    fn push(&mut self, bit: u8) {
        if self.bits < MAX_WORD_BITS {
            self.head = (self.head << 1) | u64::from(bit);
        }
        self.tail = (self.tail << 1) | u64::from(bit);
        self.bits += 1;
    }

    /// The first `width` bits, in the order they were clocked (first bit most significant).
    /// Requires `width <= min(bits, 64)`.
    fn first_bits(&self, width: u32) -> u64 {
        let held = self.bits.min(MAX_WORD_BITS) as u32;
        low_bits(self.head >> (held - width), width)
    }

    /// The last `width` bits, in the order they were clocked.
    fn last_bits(&self, width: u32) -> u64 {
        low_bits(self.tail, width)
    }
}

fn low_bits(value: u64, width: u32) -> u64 {
    if width >= 64 {
        value
    } else {
        value & ((1u64 << width) - 1)
    }
}

fn reverse_bits(value: u64, width: u32) -> u64 {
    if width == 0 {
        0
    } else {
        value.reverse_bits() >> (64 - width)
    }
}

/// Two's-complement value of a `width`-bit word.
fn sign_extend(value: u64, width: u32) -> i64 {
    if width == 0 || width >= 64 {
        value as i64
    } else {
        let shift = 64 - width;
        ((value << shift) as i64) >> shift
    }
}

/// Turns finished slots into frames.
struct WordEmitter<'c> {
    cfg: &'c I2sConfig,
    /// Length of the previous slot, for the length check when `word_size` is 0.
    prev_slot_bits: Option<u64>,
}

impl WordEmitter<'_> {
    fn emit(&mut self, slot: &Slot, end: u64, out: &mut Emitter<'_, '_>) -> Flow {
        let cfg = self.cfg;
        let left = slot.ws_level == cfg.left_level;
        let (channel, tag, row) = if left { ("left", "L", 0) } else { ("right", "R", 1) };
        let end = end.max(slot.start + 1);
        let prev_slot_bits = self.prev_slot_bits.replace(slot.bits);

        let width = if cfg.word_size == 0 { slot.bits } else { u64::from(cfg.word_size) };
        if cfg.word_size == 0 && slot.bits > MAX_WORD_BITS {
            return out.emit(
                DecodedFrame::new(
                    slot.start,
                    end,
                    "slot_too_long",
                    format!(
                        "{tag}: {} bits between WS changes (more than {MAX_WORD_BITS}): no word decoded; set word_size",
                        slot.bits
                    ),
                )
                .with_row(row)
                .with_severity(FrameSeverity::Warning)
                .with_field("channel", json!(channel))
                .with_field("slot_bits", json!(slot.bits)),
            );
        }
        if slot.bits < width {
            let plural = if slot.bits == 1 { "" } else { "s" };
            return out.emit(
                DecodedFrame::new(
                    slot.start,
                    end,
                    "incomplete_word",
                    format!(
                        "{tag}: incomplete word: {} bit{plural} of {width} before WS changed",
                        slot.bits
                    ),
                )
                .with_row(row)
                .with_severity(FrameSeverity::Warning)
                .with_field("channel", json!(channel))
                .with_field("bits", json!(slot.bits))
                .with_field("word_size", json!(width))
                .with_field("slot_bits", json!(slot.bits)),
            );
        }

        let width = width as u32;
        let clocked = match cfg.framing {
            Framing::Philips | Framing::LeftJustified => slot.first_bits(width),
            Framing::RightJustified => slot.last_bits(width),
        };
        let value = if cfg.lsb_first { reverse_bits(clocked, width) } else { clocked };
        let hex_digits = (width as usize).div_ceil(4);
        out.emit(
            DecodedFrame::new(
                slot.start,
                end,
                channel,
                format!("{tag}: 0x{value:0hex_digits$X}"),
            )
            .with_row(row)
            .with_field("channel", json!(channel))
            .with_field("value", json!(value))
            .with_field("signed", json!(sign_extend(value, width)))
            .with_field("bits", json!(width))
            .with_field("slot_bits", json!(slot.bits)),
        )?;

        // With no configured word size the slot length *is* the word length, and it must
        // not change from one slot to the next.
        if cfg.word_size == 0 {
            if let Some(prev) = prev_slot_bits.filter(|prev| *prev != slot.bits) {
                out.emit(
                    DecodedFrame::new(
                        slot.start,
                        end,
                        "word_length_mismatch",
                        format!("{tag}: {}-bit word after a {prev}-bit word", slot.bits),
                    )
                    .with_row(row)
                    .with_severity(FrameSeverity::Warning)
                    .with_field("channel", json!(channel))
                    .with_field("bits", json!(slot.bits))
                    .with_field("previous_bits", json!(prev)),
                )?;
            }
        }
        Ok(())
    }
}

fn i2s_words(
    capture: &CaptureStore,
    cfg: &I2sConfig,
    sck: &mut EdgeCursor<'_>,
    out: &mut Emitter<'_, '_>,
) -> Flow {
    let mut words = WordEmitter {
        cfg,
        prev_slot_bits: None,
    };
    // WS level at the previous sampling edge.
    let mut prev_ws: Option<u8> = None;
    // The slot bits are being added to. `None` until the first WS change has been seen:
    // bits before it belong to a word whose start is not in the range.
    let mut slot: Option<Slot> = None;
    // Philips framing: a slot that has its last bit and ends on the next data-change edge.
    let mut closing: Option<Slot> = None;
    // Philips framing: the WS level of the slot that starts on the next data-change edge.
    let mut opening: Option<u8> = None;
    // The most recent data-change (non-sampling) clock edge.
    let mut last_change_edge: Option<u64> = None;

    while let Some(edge) = sck.next_edge()? {
        out.checkpoint(edge.sample)?;
        if edge.level != cfg.sample_edge_level {
            last_change_edge = Some(edge.sample);
            if let Some(done) = closing.take() {
                words.emit(&done, edge.sample, out)?;
            }
            if let Some(ws_level) = opening.take() {
                slot = Some(Slot::new(ws_level, edge.sample));
            }
            continue;
        }

        let ws = capture.sample_at(cfg.ws_ch, edge.sample)?;
        let sd = capture.sample_at(cfg.sd_ch, edge.sample)?;
        let ws_changed = prev_ws.is_some_and(|prev| prev != ws);
        prev_ws = Some(ws);

        match cfg.framing {
            Framing::Philips => {
                if let Some(current) = slot.as_mut() {
                    current.push(sd);
                }
                if ws_changed {
                    closing = slot.take();
                    opening = Some(ws);
                }
            }
            Framing::LeftJustified | Framing::RightJustified => {
                if ws_changed {
                    let boundary = last_change_edge.unwrap_or(edge.sample);
                    if let Some(done) = slot.take() {
                        words.emit(&done, boundary, out)?;
                    }
                    slot = Some(Slot::new(ws, boundary));
                }
                if let Some(current) = slot.as_mut() {
                    current.push(sd);
                }
            }
        }
    }
    // A slot that is still open when the range ends is not reported: its last bits are not
    // in the range, which is not a bus problem.
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slot_keeps_the_first_and_last_bits() {
        let mut slot = Slot::new(0, 0);
        for bit in [1, 0, 1, 1, 0, 0, 1, 0] {
            slot.push(bit);
        }
        assert_eq!(slot.first_bits(8), 0b1011_0010);
        assert_eq!(slot.first_bits(3), 0b101);
        assert_eq!(slot.last_bits(3), 0b010);
        assert_eq!(slot.last_bits(8), 0b1011_0010);

        // 70 bits: 1, then 68 zeros, then 1.
        let mut slot = Slot::new(0, 0);
        slot.push(1);
        for _ in 0..68 {
            slot.push(0);
        }
        slot.push(1);
        assert_eq!(slot.bits, 70);
        assert_eq!(slot.first_bits(64), 1u64 << 63);
        assert_eq!(slot.first_bits(1), 1);
        assert_eq!(slot.last_bits(64), 1);
        assert_eq!(slot.last_bits(2), 0b01);
    }

    #[test]
    fn bit_helpers() {
        assert_eq!(reverse_bits(0b1100_1010, 8), 0b0101_0011);
        assert_eq!(reverse_bits(1, 64), 1u64 << 63);
        assert_eq!(reverse_bits(0, 0), 0);
        assert_eq!(sign_extend(0xFFFF, 16), -1);
        assert_eq!(sign_extend(0x7FFF, 16), 32767);
        assert_eq!(sign_extend(0x8000, 16), -32768);
        assert_eq!(sign_extend(0xF678_0000, 32), -159_907_840);
        assert_eq!(sign_extend(u64::MAX, 64), -1);
        assert_eq!(low_bits(0xFFFF, 4), 0xF);
        assert_eq!(low_bits(u64::MAX, 64), u64::MAX);
    }
}
