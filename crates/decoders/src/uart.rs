use crate::bitclock::{BitClock, BitSampler, SampleRounding};
use crate::registry::{
    ChannelDecl, DecodeRequest, DecoderError, DecoderMeta, OptionDecl, ProtocolDecoder, Result,
};
use crate::stream::{self, DecodeControl, DecodeSummary, Emitter, Flow, FrameSink};
use bus_badger_core::{CaptureStore, DecodedFrame, EdgeCursor, FrameSeverity};
use serde_json::json;
use std::collections::VecDeque;

mod timing;

pub struct UartDecoder;

impl ProtocolDecoder for UartDecoder {
    fn frame_types(&self) -> &'static [&'static str] {
        &[
            "data",
            "framing_error",
            "parity_error",
            "break",
            "truncated_frame",
            "unknown_option",
        ]
    }

    fn meta(&self) -> DecoderMeta {
        DecoderMeta {
            id: "uart".into(),
            name: "UART / Async Serial".into(),
            description: "Asynchronous serial decoder (configurable baud, data bits, parity, stop bits, polarity) reporting parity errors, framing errors and break conditions".into(),
            tier: "rust".into(),
            channels: vec![ChannelDecl {
                id: "rx".into(),
                name: "RX / Data".into(),
                required: true,
                description: "Serial data line".into(),
            },
            ChannelDecl {
                id: "tx".into(),
                name: "TX".into(),
                required: false,
                description: "Optional second direction, decoded on its own row".into(),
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
                    choices: vec![json!("none"), json!("even"), json!("odd"), json!("mark"), json!("space"), json!("ignore")],
                },
                OptionDecl {
                    id: "stop_bits".into(),
                    name: "Stop Bits".into(),
                    description: "Stop duration in bit times".into(),
                    default: json!(1),
                    choices: vec![json!(0.5), json!(1), json!(1.5), json!(2)],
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
                    name: "Invert RX".into(),
                    description: "Invert signal (idle low, start high)".into(),
                    default: json!(false),
                    choices: vec![json!(false), json!(true)],
                },
                OptionDecl {
                    id: "auto_baud".into(),
                    name: "Auto baud".into(),
                    description: "Estimate shared baud from pulse widths and framing. Verify manually if baud_ambiguous is true.".into(),
                    default: json!(false),
                    choices: vec![json!(false), json!(true)],
                },
                OptionDecl {
                    id: "invert_tx".into(),
                    name: "Invert TX".into(),
                    description: "TX idle low, start high".into(),
                    default: json!(false),
                    choices: vec![json!(false), json!(true)],
                },
                OptionDecl {
                    id: "sample_point".into(),
                    name: "Sample point (%)".into(),
                    description: "Position within each bit, 10 to 90 percent".into(),
                    default: json!(50),
                    choices: vec![],
                },
                OptionDecl {
                    id: "detail".into(),
                    name: "Detail".into(),
                    description: "bits adds uart_trace sample points and timing for the first 512 frames per window, and reports incomplete words.".into(),
                    default: json!("summary"),
                    choices: vec![json!("summary"), json!("bits")],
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
        let cfg = UartConfig::parse(capture, request)?;
        stream::run(
            &self.meta(),
            capture,
            request,
            sink,
            control,
            |start, end, out| stream_uart(capture, &cfg, start, end, out),
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Parity {
    None,
    Even,
    Odd,
    Mark,
    Space,
    Ignore,
}

/// Validated UART options.
#[derive(Clone, Copy)]
struct UartConfig {
    ch: usize,
    data_bits: u32,
    parity: Parity,
    stop_bits: f64,
    tx: Option<usize>,
    invert_tx: bool,
    point: f64,
    detail: bool,
    baud: u64,
    estimate: Option<timing::Estimate>,
    msb_first: bool,
    invert: bool,
    /// Bit time in samples.
    bit_samples: f64,
}

impl UartConfig {
    fn parse(capture: &CaptureStore, request: &DecodeRequest) -> Result<Self> {
        let ch = request.required_channel("rx")?;
        let tx = request.optional_channel("tx");
        if tx == Some(ch) {
            return Err(DecoderError::InvalidOption(
                "tx".into(),
                "RX and TX must be different channels".into(),
            ));
        }
        let invert_tx = request.option_bool("invert_tx", false)?;
        let point = request.option_u64("sample_point", 50)?;
        if !(10..=90).contains(&point) {
            return Err(DecoderError::InvalidOption(
                "sample_point".into(),
                "must be 10 to 90 percent".into(),
            ));
        }
        let detail = match request.option_str("detail", "summary")? {
            "summary" => false,
            "bits" => true,
            _ => {
                return Err(DecoderError::InvalidOption(
                    "detail".into(),
                    "expected summary or bits".into(),
                ))
            }
        };
        let auto = request.option_bool("auto_baud", false)?;
        let baud = if auto {
            115_200
        } else {
            request.option_u64("baud", 115_200)?
        };
        if baud == 0 {
            return Err(DecoderError::InvalidOption(
                "baud".into(),
                "must be > 0".into(),
            ));
        }
        let data_bits = request.option_u64("data_bits", 8)?;
        if !(5..=9).contains(&data_bits) {
            return Err(DecoderError::InvalidOption(
                "data_bits".into(),
                "must be between 5 and 9".into(),
            ));
        }
        let parity = match request.option_str("parity", "none")? {
            "none" => Parity::None,
            "even" => Parity::Even,
            "odd" => Parity::Odd,
            "mark" => Parity::Mark,
            "space" => Parity::Space,
            "ignore" => Parity::Ignore,
            other => {
                return Err(DecoderError::InvalidOption(
                    "parity".into(),
                    format!("unsupported parity '{other}'"),
                ))
            }
        };
        let stop_bits = request.option_f64("stop_bits", 1.)?;
        if !matches!(stop_bits, 0.5 | 1.0 | 1.5 | 2.0) {
            return Err(DecoderError::InvalidOption(
                "stop_bits".into(),
                "must be 0.5, 1, 1.5 or 2".into(),
            ));
        }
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

        let bit_samples = capture.sample_rate() as f64 / baud as f64;
        if !auto && bit_samples < 2.0 {
            return Err(DecoderError::InvalidOption(
                "baud".into(),
                format!(
                    "sample rate {} Hz is too low for {} baud (need >= 2 samples per bit)",
                    capture.sample_rate(),
                    baud
                ),
            ));
        }
        let mut cfg = Self {
            ch,
            data_bits: data_bits as u32,
            tx,
            invert_tx,
            point: point as f64 / 100.,
            detail,
            baud,
            estimate: None,
            parity,
            stop_bits,
            msb_first,
            invert,
            bit_samples,
        };
        if auto {
            let estimate = timing::estimate(capture, request, &cfg)?;
            cfg.baud = estimate.baud;
            cfg.bit_samples = capture.sample_rate() as f64 / cfg.baud as f64;
            cfg.estimate = Some(estimate);
        }
        Ok(cfg)
    }
}

fn uart_ascii(value: u16) -> Option<String> {
    if value > 0x7F {
        return None;
    }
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
}

const TRACE_LIMIT: usize = 512;

struct Line<'a> {
    edges: EdgeCursor<'a>,
    sampler: BitSampler<'a>,
    last_end: Option<u64>,
    rejected: usize,
}
impl<'a> Line<'a> {
    fn new(store: &'a CaptureStore, ch: usize, start: u64, end: u64, invert: bool) -> Result<Self> {
        Ok(Self {
            edges: EdgeCursor::new(store, ch, start, end)?,
            sampler: BitSampler::new(store, ch, invert, end),
            last_end: None,
            rejected: 0,
        })
    }
}

/// Merge *start edges* rather than collecting two potentially huge frame lists.
/// Each line advances independently, including during an extended BREAK.
fn stream_uart(
    capture: &CaptureStore,
    cfg: &UartConfig,
    start: u64,
    end: u64,
    out: &mut Emitter<'_, '_>,
) -> Flow {
    let mut lines = vec![Line::new(capture, cfg.ch, start, end, cfg.invert)?];
    if let Some(tx) = cfg.tx {
        lines.push(Line::new(capture, tx, start, end, cfg.invert_tx)?);
    }
    // Delay emission only through the remainder of a sampled stop bit.
    // A BREAK already has an exact end and must never stall the opposite line.
    let mut pending: VecDeque<DecodedFrame> = VecDeque::with_capacity(3);
    let mut previous = None;
    let mut count = 0;
    let result = (|| {
        loop {
            let mut next = None;
            for (row, line) in lines.iter_mut().enumerate() {
                if let Some(edge) = line.edges.peek()? {
                    next = Some(next.map_or((edge.sample, row), |p: (u64, usize)| {
                        p.min((edge.sample, row))
                    }));
                }
            }
            let now = next.map_or(end, |(at, _)| at);
            while pending
                .front()
                .is_some_and(|f| f.end_sample <= now || f.frame_type == "break")
            {
                let mut frame = pending.pop_front().unwrap();
                if frame.fields.contains_key("uart_trace") && frame.frame_type != "truncated_frame"
                {
                    timing::annotate(
                        capture,
                        lines[frame.row as usize].edges.channel(),
                        cfg.bit_samples,
                        &mut frame,
                    )?;
                }
                out.emit(frame)?;
            }
            let Some((at, row)) = next else { break };
            out.checkpoint(at)?;
            let line = &mut lines[row];
            let edge = line.edges.next_edge()?.unwrap();
            if edge.level != line.sampler.raw_level(0) {
                continue;
            }
            let trace = cfg.detail && count < TRACE_LIMIT;
            let Some(mut frame) = read_word(line, cfg, at, trace)? else {
                continue;
            };
            frame.row = row as u8;
            // A sampled start sets the preceding stop boundary even when the
            // new word is cut short. Apply the same boundary in both modes.
            if let Some(prev) = pending
                .iter_mut()
                .rev()
                .find(|f| f.row == frame.row && f.end_sample > at)
            {
                prev.end_sample = at;
                if let Some(trace) = prev.fields.get_mut("uart_trace") {
                    if let Some(last) = trace["bits"]
                        .as_array_mut()
                        .and_then(|bits| bits.last_mut())
                    {
                        last["end_sample"] = json!(at);
                    }
                }
            }
            if !cfg.detail && frame.frame_type == "truncated_frame" {
                continue;
            }
            if cfg.tx.is_some() || cfg.detail {
                frame = frame.with_field("direction", if row == 0 { "RX" } else { "TX" });
                if cfg.tx.is_some() {
                    frame.label = format!("{} {}", if row == 0 { "RX" } else { "TX" }, frame.label);
                }
            }
            if cfg.detail || cfg.estimate.is_some() {
                frame = frame.with_field("baud", cfg.baud);
            }
            if let Some(estimate) = cfg.estimate {
                frame = frame.with_field("baud_confidence", estimate.confidence);
                if estimate.ambiguous {
                    frame = frame.with_field("baud_ambiguous", true);
                }
            }
            if cfg.detail {
                if let Some(last) = line.last_end {
                    frame = frame.with_field("gap_samples", at.saturating_sub(last));
                }
                if let Some((other, last)) = previous {
                    if other != row && last <= at {
                        frame = frame.with_field("turnaround_samples", at - last);
                    }
                }
                if line.rejected > 0 {
                    frame = frame.with_field("rejected_starts", line.rejected);
                }
                if frame.frame_type != "break" && !trace {
                    frame = frame.with_field("uart_trace_omitted", true);
                }
            }
            line.rejected = 0;
            line.last_end = Some(frame.end_sample);
            previous = Some((row, frame.end_sample));
            count += 1;
            pending.push_back(frame);
        }
        Ok(())
    })();
    out.note_edge_buffer(
        lines
            .iter()
            .map(|line| line.edges.peak_buffered_edges())
            .sum(),
    );
    result
}

struct Word<'a> {
    sampler: &'a BitSampler<'a>,
    clock: BitClock,
    trace: Option<Vec<serde_json::Value>>,
    last_sample: u64,
}
impl Word<'_> {
    // Clamp rounding to the actual bit interval, especially for half stops.
    fn cell(
        &mut self,
        offset: f64,
        width: f64,
        name: &str,
        expected: Option<u8>,
    ) -> Result<Option<u8>> {
        let start = self.clock.boundary_index_of(offset);
        let end = self.clock.boundary_index_of(offset + width);
        let point = offset - (1. - width) * self.clock.sample_point();
        let sample = self.clock.sample_index_of(point).clamp(start, end - 1);
        let Some(level) = self.sampler.level_at(sample)? else {
            return Ok(None);
        };
        self.last_sample = sample;
        if let Some(bits) = &mut self.trace {
            let mut bit = json!({"name":name,"value":level,"sample":sample,"start_sample":start,"end_sample":end.min(self.sampler.end())});
            if let Some(v) = expected {
                bit["expected"] = json!(v);
                if level != v {
                    bit["issue"] = json!(if name == "Parity" {
                        "Parity mismatch"
                    } else {
                        "Invalid stop bit"
                    });
                }
            }
            bits.push(bit);
        }
        Ok(Some(level))
    }
    fn attach(self, mut frame: DecodedFrame) -> DecodedFrame {
        if let Some(mut bits) = self.trace {
            if let Some(last) = bits.last_mut() {
                last["end_sample"] =
                    json!(frame.end_sample.min(last["end_sample"].as_u64().unwrap()));
            }
            frame = frame.with_field("uart_trace", json!({"bits":bits}));
        }
        frame
    }
}

fn read_word(
    line: &mut Line<'_>,
    cfg: &UartConfig,
    start: u64,
    trace: bool,
) -> Result<Option<DecodedFrame>> {
    let end = line.sampler.end();
    let mut clock = BitClock::new(cfg.bit_samples, cfg.point, SampleRounding::Nearest);
    clock.start_at(start);
    let mut word = Word {
        sampler: &line.sampler,
        clock,
        trace: trace.then(Vec::new),
        last_sample: start,
    };
    // A window ending inside the previous stop has no samples beyond
    // that stop to distinguish a following word from a late glitch.
    if line.last_end == Some(end) {
        line.edges.skip_to(end);
        return Ok(None);
    }
    match word.cell(0., 1., "Start", Some(0))? {
        Some(0) => {}
        Some(_) => {
            line.rejected += 1;
            return Ok(None);
        }
        None => {
            line.edges.skip_to(end);
            // Never clip a previous word on an unsampled start.
            if line.last_end.is_some_and(|last| start < last) {
                return Ok(None);
            }
            return Ok(cfg.detail.then(|| {
                DecodedFrame::new(start, end, "truncated_frame", "Incomplete UART start")
                    .with_severity(FrameSeverity::Warning)
                    .with_field("missing", "Start")
            }));
        }
    }
    let parity = cfg.parity != Parity::None;
    let stop = 1. + cfg.data_bits as f64 + u8::from(parity) as f64;
    let duration = stop + cfg.stop_bits;
    let release = line.edges.peek()?.map_or(end, |e| e.sample);
    let held = release - start;
    if held as f64 >= duration * cfg.bit_samples {
        return Ok(Some(
            DecodedFrame::new(start, release, "break", "BREAK")
                .with_severity(FrameSeverity::Warning)
                .with_field("duration_samples", held)
                .with_field(
                    "duration_bits",
                    (held as f64 / cfg.bit_samples * 10.).round() / 10.,
                ),
        ));
    }

    // Stop at the first missing sample. Never zero-fill a partial byte.
    macro_rules! read {
        ($offset:expr,$width:expr,$name:expr,$expected:expr) => {
            match word.cell($offset, $width, $name, $expected)? {
                Some(v) => v,
                None => {
                    line.edges.skip_to(end);
                    return Ok(Some(
                        word.attach(
                            DecodedFrame::new(
                                start,
                                end,
                                "truncated_frame",
                                "Incomplete UART word",
                            )
                            .with_severity(FrameSeverity::Warning)
                            .with_field("missing", $name),
                        ),
                    ));
                }
            }
        };
    }
    let mut value = 0u16;
    for i in 0..cfg.data_bits {
        let shift = if cfg.msb_first {
            cfg.data_bits - 1 - i
        } else {
            i
        };
        let name = ["D0", "D1", "D2", "D3", "D4", "D5", "D6", "D7", "D8"][shift as usize];
        value |= u16::from(read!(1. + i as f64, 1., name, None)) << shift;
    }
    let odd = (value.count_ones() % 2) as u8;
    let expected = match cfg.parity {
        Parity::Odd => Some(odd ^ 1),
        Parity::Even => Some(odd),
        Parity::Mark => Some(1),
        Parity::Space => Some(0),
        _ => None,
    };
    let received = if parity {
        Some(read!(stop - 1., 1., "Parity", expected))
    } else {
        None
    };
    let parity_ok = expected.is_none() || expected == received;
    let mut framing_ok = true;
    for i in 0..cfg.stop_bits.ceil() as u8 {
        let width = (cfg.stop_bits - i as f64).min(1.);
        let name = if width < 1. {
            "Stop ½"
        } else if i == 0 {
            "Stop"
        } else {
            "Stop 2"
        };
        framing_ok &= read!(stop + i as f64, width, name, Some(1)) == 1;
    }
    let finish = word.clock.boundary_index_of(duration).min(end);
    line.edges.skip_to(if framing_ok {
        word.last_sample + 1
    } else {
        finish
    });

    let ascii = uart_ascii(value);
    let hex = format!("0x{value:02X}");
    let label = ascii
        .as_ref()
        .map_or_else(|| hex.clone(), |a| format!("'{a}' ({hex})"));
    let (kind, severity) = if !framing_ok {
        ("framing_error", FrameSeverity::Error)
    } else if !parity_ok {
        ("parity_error", FrameSeverity::Error)
    } else {
        ("data", FrameSeverity::Normal)
    };
    let mut frame = DecodedFrame::new(start, finish, kind, label)
        .with_severity(severity)
        .with_field("value", value)
        .with_field("hex", hex)
        .with_field("framing_ok", framing_ok)
        .with_field("parity_ok", parity_ok);
    if let Some(a) = ascii {
        frame = frame.with_field("ascii", a);
    }
    if cfg.detail {
        if let Some(p) = expected {
            frame = frame.with_field("parity_expected", p);
        }
        if let Some(p) = received {
            frame = frame.with_field("parity_received", p);
        }
    }
    Ok(Some(word.attach(frame)))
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
                store
                    .fill_range(0, *cursor, *cursor + bit_len, high)
                    .unwrap();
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

        assert!(
            !frames.is_empty(),
            "expected at least one (mis)decoded frame"
        );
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
