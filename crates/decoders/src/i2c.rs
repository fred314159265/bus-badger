use crate::registry::{
    ChannelDecl, DecodeRequest, DecoderMeta, OptionDecl, ProtocolDecoder, Result,
};
use crate::stream::{self, DecodeControl, DecodeSummary, Emitter, Flow, FrameSink};
use bus_badger_core::{CaptureStore, DecodedFrame, Edge, EdgeCursor, FrameSeverity};
use serde_json::json;

pub struct I2cDecoder;

/// The first byte of a 10-bit address (`11110xx` + R/W) that was acknowledged, waiting for
/// the second address byte.
#[derive(Debug, Clone, Copy)]
struct TenBitFirstByte {
    high_bits: u16,
    start: u64,
    end: u64,
}

/// I2C protocol state machine, driven by the edges of SCL and SDA in sample order.
struct I2cMachine {
    /// End of the decoded range; frame ends are clamped to it.
    end: u64,
    scl: u8,
    sda: u8,
    in_transfer: bool,
    expect_address: bool,
    bit_count: u8,
    byte_val: u8,
    byte_start: u64,
    /// The bit sampled on the latest SCL rising edge. It only counts as a bit once SCL has
    /// gone low again: if SDA changes first, that clock pulse was the setup of a START or
    /// STOP condition and carried no data.
    pending_bit: Option<(u64, u8)>,
    ten_bit_first: Option<TenBitFirstByte>,
    /// The 10-bit address written earlier in this transfer (a read is addressed with only
    /// the first address byte after a repeated START).
    ten_bit_addr: Option<u16>,
}

impl I2cMachine {
    fn new(scl: u8, sda: u8, end: u64) -> Self {
        Self {
            end,
            scl,
            sda,
            in_transfer: false,
            expect_address: false,
            bit_count: 0,
            byte_val: 0,
            byte_start: 0,
            pending_bit: None,
            ten_bit_first: None,
            ten_bit_addr: None,
        }
    }

    /// Process the edges at one sample: the new level of each line that changed there.
    fn step(
        &mut self,
        sample: u64,
        scl_edge: Option<u8>,
        sda_edge: Option<u8>,
        out: &mut Vec<DecodedFrame>,
    ) {
        let scl_before = self.scl;
        let sda_before = self.sda;
        if let Some(level) = scl_edge {
            self.scl = level;
        }
        if let Some(level) = sda_edge {
            self.sda = level;
        }

        if scl_before == 1 && self.scl == 0 {
            self.commit_pending_bit(out);
        }
        if scl_before == 0 && self.scl == 1 {
            // Data is sampled on the SCL rising edge. If SDA changed in the same sample, it
            // changed while SCL was (still) low as far as the capture can tell, so the new
            // level is the data bit and this is not a START/STOP condition.
            self.commit_pending_bit(out);
            if self.in_transfer {
                self.pending_bit = Some((sample, self.sda));
            }
            return;
        }

        // START / STOP: SDA changes while SCL is, and stays, high.
        if scl_before == 1 && self.scl == 1 && sda_before != self.sda {
            if self.sda == 0 {
                self.start_condition(sample, out);
            } else if self.in_transfer {
                self.stop_condition(sample, out);
            }
        }
    }

    /// End of the decoded range: a bit sampled on the last SCL rising edge is kept.
    fn finish(&mut self, out: &mut Vec<DecodedFrame>) {
        self.commit_pending_bit(out);
    }

    fn start_condition(&mut self, sample: u64, out: &mut Vec<DecodedFrame>) {
        self.pending_bit = None;
        let (ftype, label) = if self.in_transfer {
            self.flush_unfinished(sample, "repeated START", "repeated_start", out);
            ("repeated_start", "Sr")
        } else {
            self.ten_bit_addr = None;
            ("start", "S")
        };
        out.push(DecodedFrame::new(sample, (sample + 1).min(self.end), ftype, label));
        self.in_transfer = true;
        self.expect_address = true;
        self.bit_count = 0;
        self.byte_val = 0;
    }

    fn stop_condition(&mut self, sample: u64, out: &mut Vec<DecodedFrame>) {
        self.pending_bit = None;
        self.flush_unfinished(sample, "STOP", "stop", out);
        out.push(DecodedFrame::new(sample, (sample + 1).min(self.end), "stop", "P"));
        self.in_transfer = false;
        self.expect_address = false;
        self.bit_count = 0;
        self.ten_bit_addr = None;
    }

    /// Report what a START or STOP condition cut short: the first half of a 10-bit address,
    /// and a byte that did not get all of its eight data bits and its ACK bit.
    fn flush_unfinished(
        &mut self,
        sample: u64,
        before: &str,
        before_id: &str,
        out: &mut Vec<DecodedFrame>,
    ) {
        if let Some(first) = self.ten_bit_first.take() {
            // No second address byte followed: report the byte as it was on the bus.
            let byte = 0xF0 | ((first.high_bits as u8) << 1);
            out.push(address_frame(first.start, first.end, byte, true));
        }
        if self.bit_count > 0 {
            let bits = self.bit_count;
            let label = if bits == 8 {
                format!("Incomplete byte: 0x{:02X} without ACK/NACK bit before {before}", self.byte_val)
            } else {
                let plural = if bits == 1 { "" } else { "s" };
                format!("Incomplete byte: {bits} bit{plural} before {before}")
            };
            out.push(
                DecodedFrame::new(
                    self.byte_start,
                    sample.max(self.byte_start + 1).min(self.end.max(self.byte_start + 1)),
                    "incomplete_byte",
                    label,
                )
                .with_severity(FrameSeverity::Warning)
                .with_field("bits", json!(bits))
                .with_field("value", json!(self.byte_val))
                .with_field("before", json!(before_id)),
            );
        }
    }

    fn commit_pending_bit(&mut self, out: &mut Vec<DecodedFrame>) {
        let Some((sample, sda)) = self.pending_bit.take() else {
            return;
        };
        if self.bit_count < 8 {
            if self.bit_count == 0 {
                self.byte_start = sample;
                self.byte_val = 0;
            }
            self.byte_val = (self.byte_val << 1) | (sda & 1);
            self.bit_count += 1;
            return;
        }

        // 9th clock: ACK (SDA=0) / NACK (SDA=1)
        let ack = sda == 0;
        let frame_end = (sample + 1).min(self.end);
        let byte = self.byte_val;
        self.bit_count = 0;
        self.byte_val = 0;

        if !self.expect_address {
            let ack_str = if ack { "ACK" } else { "NACK" };
            out.push(
                DecodedFrame::new(self.byte_start, frame_end, "data", format!("0x{byte:02X} {ack_str}"))
                    .with_field("value", json!(byte))
                    .with_field("hex", json!(format!("0x{byte:02X}")))
                    .with_field("ack", json!(ack)),
            );
            return;
        }

        if let Some(first) = self.ten_bit_first.take() {
            // Second byte of a 10-bit address: the low eight address bits.
            let addr = (first.high_bits << 8) | u16::from(byte);
            self.ten_bit_addr = Some(addr);
            out.push(ten_bit_address_frame(first.start, frame_end, addr, false, ack));
            self.expect_address = false;
            return;
        }

        // 11110xx + R/W is reserved for 10-bit addressing (it is not a valid 7-bit address).
        let is_ten_bit_prefix = byte & 0xF8 == 0xF0;
        let is_read = byte & 1 != 0;
        let high_bits = u16::from((byte >> 1) & 0x3);
        if is_ten_bit_prefix && !is_read && ack {
            // The second address byte follows; report the address when it is complete.
            self.ten_bit_first = Some(TenBitFirstByte {
                high_bits,
                start: self.byte_start,
                end: frame_end,
            });
            return;
        }
        self.expect_address = false;
        match self.ten_bit_addr {
            Some(addr) if is_ten_bit_prefix && is_read && addr >> 8 == high_bits => {
                out.push(ten_bit_address_frame(self.byte_start, frame_end, addr, true, ack));
            }
            _ => out.push(address_frame(self.byte_start, frame_end, byte, ack)),
        }
    }
}

fn address_frame(start: u64, end: u64, byte: u8, ack: bool) -> DecodedFrame {
    let addr = byte >> 1;
    let is_read = (byte & 1) != 0;
    let rw = if is_read { "read" } else { "write" };
    let rw_short = if is_read { "R" } else { "W" };
    let ack_str = if ack { "ACK" } else { "NACK" };
    let severity = if ack {
        FrameSeverity::Normal
    } else {
        FrameSeverity::Warning
    };
    DecodedFrame::new(start, end, "address", format!("0x{addr:02X} {rw_short} {ack_str}"))
        .with_severity(severity)
        .with_field("address", json!(addr))
        .with_field("hex", json!(format!("0x{addr:02X}")))
        .with_field("rw", json!(rw))
        .with_field("ack", json!(ack))
}

fn ten_bit_address_frame(start: u64, end: u64, addr: u16, is_read: bool, ack: bool) -> DecodedFrame {
    let rw = if is_read { "read" } else { "write" };
    let rw_short = if is_read { "R" } else { "W" };
    let ack_str = if ack { "ACK" } else { "NACK" };
    let severity = if ack {
        FrameSeverity::Normal
    } else {
        FrameSeverity::Warning
    };
    DecodedFrame::new(start, end, "address", format!("0x{addr:03X} {rw_short} {ack_str}"))
        .with_severity(severity)
        .with_field("address", json!(addr))
        .with_field("hex", json!(format!("0x{addr:03X}")))
        .with_field("rw", json!(rw))
        .with_field("ack", json!(ack))
        .with_field("ten_bit", json!(true))
}

/// Remove pulses shorter than `min_samples` from a line's edge list.
///
/// A pulse is a pair of consecutive edges; when they are closer together than `min_samples`
/// both are dropped, so the line appears to have stayed at its level.
fn remove_short_pulses(edges: Vec<Edge>, min_samples: u64) -> Vec<Edge> {
    if min_samples <= 1 {
        return edges;
    }
    let mut out = Vec::with_capacity(edges.len());
    let mut held: Option<Edge> = None;
    for edge in edges {
        match held {
            Some(prev) if edge.sample - prev.sample < min_samples => held = None,
            Some(prev) => {
                out.push(prev);
                held = Some(edge);
            }
            None => held = Some(edge),
        }
    }
    out.extend(held);
    out
}

impl ProtocolDecoder for I2cDecoder {
    fn meta(&self) -> DecoderMeta {
        DecoderMeta {
            id: "i2c".into(),
            name: "I2C".into(),
            description: "Inter-Integrated Circuit decoder detecting START, REPEATED START, 7-bit and 10-bit address + R/W, data bytes, ACK/NACK, STOP, and bytes cut short by a START or STOP".into(),
            tier: "rust".into(),
            channels: vec![
                ChannelDecl {
                    id: "scl".into(),
                    name: "SCL".into(),
                    required: true,
                    description: "I2C Serial Clock".into(),
                },
                ChannelDecl {
                    id: "sda".into(),
                    name: "SDA".into(),
                    required: true,
                    description: "I2C Serial Data".into(),
                },
            ],
            options: vec![OptionDecl {
                id: "glitch_filter_ns".into(),
                name: "Glitch filter (ns)".into(),
                description: "Ignore pulses on SCL and SDA that are shorter than this many nanoseconds (0 = off). The I2C specification asks receivers to suppress spikes of up to 50 ns.".into(),
                default: json!(0),
                choices: vec![],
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
        let scl_ch = request.required_channel("scl")?;
        let sda_ch = request.required_channel("sda")?;
        let glitch_filter_ns = request.option_u64("glitch_filter_ns", 0)?;
        // A pulse must last at least this many samples to be seen (1 = every pulse).
        let min_pulse_samples = ((glitch_filter_ns as u128 * capture.sample_rate() as u128)
            .div_ceil(1_000_000_000))
        .min(u64::MAX as u128) as u64;

        stream::run(&self.meta(), capture, request, sink, control, |start, end, out| {
            let mut scl = FilteredEdges::new(
                EdgeCursor::new(capture, scl_ch, start, end)?,
                min_pulse_samples,
            );
            let mut sda = FilteredEdges::new(
                EdgeCursor::new(capture, sda_ch, start, end)?,
                min_pulse_samples,
            );
            // Line levels just before the first sample of the range.
            let before = start.saturating_sub(1);
            let mut machine = I2cMachine::new(
                capture.sample_at(scl_ch, before)?,
                capture.sample_at(sda_ch, before)?,
                end,
            );
            let result = stream_i2c(&mut machine, &mut scl, &mut sda, out);
            out.note_edge_buffer(scl.peak_buffered_edges() + sda.peak_buffered_edges());
            result
        })
    }
}

impl I2cDecoder {
    fn decode_frames(&self, capture: &CaptureStore, request: &DecodeRequest) -> Result<Vec<DecodedFrame>> {
        let scl_ch = request.required_channel("scl")?;
        let sda_ch = request.required_channel("sda")?;
        let glitch_filter_ns = request.option_u64("glitch_filter_ns", 0)?;

        let start = request.start_sample.unwrap_or(0);
        let end = request
            .end_sample
            .unwrap_or(capture.sample_count())
            .min(capture.sample_count());
        if start >= end {
            return Ok(Vec::new());
        }

        // A pulse must last at least this many samples to be seen (1 = every pulse).
        let min_pulse_samples = ((glitch_filter_ns as u128 * capture.sample_rate() as u128)
            .div_ceil(1_000_000_000))
        .min(u64::MAX as u128) as u64;

        let scl_edges = remove_short_pulses(
            capture.edges_in_range(scl_ch, start, end, None)?,
            min_pulse_samples,
        );
        let sda_edges = remove_short_pulses(
            capture.edges_in_range(sda_ch, start, end, None)?,
            min_pulse_samples,
        );

        // Line levels just before the first sample of the range.
        let before = start.saturating_sub(1);
        let mut machine = I2cMachine::new(
            capture.sample_at(scl_ch, before)?,
            capture.sample_at(sda_ch, before)?,
            end,
        );

        let mut frames = Vec::new();
        let mut scl_iter = scl_edges.into_iter().peekable();
        let mut sda_iter = sda_edges.into_iter().peekable();
        loop {
            let sample = match (scl_iter.peek(), sda_iter.peek()) {
                (Some(a), Some(b)) => a.sample.min(b.sample),
                (Some(a), None) => a.sample,
                (None, Some(b)) => b.sample,
                (None, None) => break,
            };
            let scl_edge = scl_iter.next_if(|e| e.sample == sample).map(|e| e.level);
            let sda_edge = sda_iter.next_if(|e| e.sample == sample).map(|e| e.level);
            machine.step(sample, scl_edge, sda_edge, &mut frames);
        }
        machine.finish(&mut frames);

        Ok(frames)
    }
}

/// An edge stream with pulses shorter than `min_samples` removed.
///
/// A pulse is a pair of consecutive edges; when they are closer together than `min_samples`
/// both are dropped, so the line appears to have stayed at its level. One edge is held back
/// until the next one shows whether the two form such a pulse.
struct FilteredEdges<'a> {
    cursor: EdgeCursor<'a>,
    min_samples: u64,
    held: Option<Edge>,
    ready: Option<Edge>,
}

impl<'a> FilteredEdges<'a> {
    fn new(cursor: EdgeCursor<'a>, min_samples: u64) -> Self {
        Self {
            cursor,
            min_samples,
            held: None,
            ready: None,
        }
    }

    fn fill(&mut self) -> bus_badger_core::Result<()> {
        while self.ready.is_none() {
            let Some(edge) = self.cursor.next_edge()? else {
                self.ready = self.held.take();
                break;
            };
            if self.min_samples <= 1 {
                self.ready = Some(edge);
                break;
            }
            match self.held {
                Some(prev) if edge.sample - prev.sample < self.min_samples => self.held = None,
                Some(prev) => {
                    self.ready = Some(prev);
                    self.held = Some(edge);
                }
                None => self.held = Some(edge),
            }
        }
        Ok(())
    }

    fn peek(&mut self) -> bus_badger_core::Result<Option<Edge>> {
        self.fill()?;
        Ok(self.ready)
    }

    fn next_if_at(&mut self, sample: u64) -> bus_badger_core::Result<Option<Edge>> {
        self.fill()?;
        Ok(match self.ready {
            Some(edge) if edge.sample == sample => self.ready.take(),
            _ => None,
        })
    }

    fn peak_buffered_edges(&self) -> usize {
        self.cursor.peak_buffered_edges() + 2
    }
}

/// Feed the merged SCL/SDA edge streams to the state machine, delivering frames as they
/// are produced.
fn stream_i2c(
    machine: &mut I2cMachine,
    scl: &mut FilteredEdges<'_>,
    sda: &mut FilteredEdges<'_>,
    out: &mut Emitter<'_, '_>,
) -> Flow {
    let mut frames = Vec::new();
    loop {
        let sample = match (scl.peek()?, sda.peek()?) {
            (Some(a), Some(b)) => a.sample.min(b.sample),
            (Some(a), None) => a.sample,
            (None, Some(b)) => b.sample,
            (None, None) => break,
        };
        out.checkpoint(sample)?;
        let scl_edge = scl.next_if_at(sample)?.map(|e| e.level);
        let sda_edge = sda.next_if_at(sample)?.map(|e| e.level);
        machine.step(sample, scl_edge, sda_edge, &mut frames);
        for frame in frames.drain(..) {
            out.emit(frame)?;
        }
    }
    machine.finish(&mut frames);
    for frame in frames.drain(..) {
        out.emit(frame)?;
    }
    Ok(())
}
