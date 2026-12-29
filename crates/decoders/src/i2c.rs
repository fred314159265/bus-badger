use crate::clocked::{self, issue, Inspection, Timing};
mod transaction;
use crate::registry::{
    ChannelDecl, DecodeRequest, DecoderMeta, OptionDecl, ProtocolDecoder, Result,
};
use crate::stream::{self, DecodeControl, DecodeSummary, Emitter, Flow, FrameSink};
use bus_badger_core::{CaptureStore, DecodedFrame, Edge, EdgeCursor, FrameSeverity};
use serde_json::json;
use transaction::Transactions;

pub struct I2cDecoder;

/// The first byte of a 10-bit address (`11110xx` + R/W) that was acknowledged, waiting for
/// the second address byte.
#[derive(Debug, Clone, Copy)]
struct TenBitFirstByte {
    high_bits: u16,
    start: u64,
    end: u64,
}

struct PendingBit {
    sample: u64,
    sda: u8,
    setup: Option<u64>,
    low: Option<u64>,
    fall: Option<u64>,
    hold: Option<u64>,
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
    pending_bit: Option<PendingBit>,
    ten_bit_first: Option<TenBitFirstByte>,
    /// The 10-bit address written earlier in this transfer (a read is addressed with only
    /// the first address byte after a repeated START).
    ten_bit_addr: Option<u16>,
    read: bool,
    nacked: bool,
    timing: Timing,
    inspection: Inspection,
    fall: Option<u64>,
    change: Option<u64>,

    // Keep both halves separate until we know whether a 10-bit address completes.
    prefix_timing: Option<Timing>,
}

impl I2cMachine {
    fn new(scl: u8, sda: u8, end: u64, inspection: Inspection) -> Self {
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
            read: false,
            nacked: false,
            timing: Timing::default(),
            inspection,
            fall: None,
            change: None,

            prefix_timing: None,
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
            // Keep the bit until the next rise so its own hold interval
            // (including the ACK immediately before STOP) belongs to this byte.
            if let Some(bit) = &mut self.pending_bit {
                bit.fall = Some(sample);
            }
            self.fall = Some(sample);
            self.change = None;
        }
        if sda_edge.is_some() && (self.scl == 0 || scl_before == 0) {
            self.change = Some(sample);
            if let Some(bit) = &mut self.pending_bit {
                if let Some(fall) = bit.fall {
                    bit.hold.get_or_insert(sample - fall);
                }
            }
        }
        if scl_before == 0 && self.scl == 1 {
            // Data is sampled on the SCL rising edge. If SDA changed in the same sample, it
            // changed while SCL was (still) low as far as the capture can tell, so the new
            // level is the data bit and this is not a START/STOP condition.
            if self.in_transfer {
                self.commit_pending_bit(out);
                self.pending_bit = Some(PendingBit {
                    sample,
                    sda: self.sda,
                    setup: self.change.map(|s| sample - s),
                    low: self.fall.map(|s| sample - s),
                    fall: None,
                    hold: None,
                });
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
        self.flush_unfinished(self.end, "range end", "range_end", out);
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
        out.push(DecodedFrame::new(
            sample,
            (sample + 1).min(self.end),
            ftype,
            label,
        ));
        self.in_transfer = true;
        self.nacked = false;
        self.expect_address = true;
        self.bit_count = 0;
        self.byte_val = 0;
    }

    fn stop_condition(&mut self, sample: u64, out: &mut Vec<DecodedFrame>) {
        self.pending_bit = None;
        self.flush_unfinished(sample, "STOP", "stop", out);
        out.push(DecodedFrame::new(
            sample,
            (sample + 1).min(self.end),
            "stop",
            "P",
        ));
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
            let mut f = address_frame(first.start, first.end, byte, true);
            let kind = if before_id == "range_end" {
                "capture"
            } else {
                "bus"
            };
            issue(
                &mut f,
                kind,
                "missing_address_byte",
                first.start,
                "Missing second byte of 10-bit address",
            );
            self.inspection
                .attach(&mut f, self.prefix_timing.take().unwrap());
            out.push(f);
        }
        if self.bit_count > 0 {
            let bits = self.bit_count;
            let label = if bits == 8 {
                format!(
                    "Incomplete byte: 0x{:02X} without ACK/NACK bit before {before}",
                    self.byte_val
                )
            } else {
                let plural = if bits == 1 { "" } else { "s" };
                format!("Incomplete byte: {bits} bit{plural} before {before}")
            };
            out.push(
                DecodedFrame::new(
                    self.byte_start,
                    sample
                        .max(self.byte_start + 1)
                        .min(self.end.max(self.byte_start + 1)),
                    "incomplete_byte",
                    label,
                )
                .with_severity(FrameSeverity::Warning)
                .with_field("bits", json!(bits))
                .with_field("value", json!(self.byte_val))
                .with_field("before", json!(before_id)),
            );
            let f = out.last_mut().unwrap();
            if before_id == "range_end" {
                f.severity = FrameSeverity::Info;
                issue(
                    f,
                    "capture",
                    "range_end",
                    sample - 1,
                    "Range ends inside a byte. Last high clock may be START/STOP setup",
                );
            } else {
                issue(
                    f,
                    "bus",
                    "partial_byte",
                    sample,
                    "Bus condition interrupted a byte",
                );
            }
            self.inspection.attach(f, std::mem::take(&mut self.timing));
        }
    }

    fn commit_pending_bit(&mut self, out: &mut Vec<DecodedFrame>) {
        let Some(PendingBit {
            sample,
            sda,
            setup,
            low,
            fall,
            hold,
        }) = self.pending_bit.take()
        else {
            return;
        };
        self.timing.data("SDA", sample, setup, None);
        if let Some(edge) = fall {
            self.timing.data("SDA", edge, None, hold);
        }
        self.timing.i2c_pulse(sample, fall.map(|s| s - sample), low);
        let start = if self.bit_count == 0 {
            sample
        } else {
            self.byte_start
        };
        if self.inspection.tracing(start) {
            let name = match self.bit_count {
                8 => {
                    if sda == 0 {
                        "ACK".to_string()
                    } else {
                        "NACK".to_string()
                    }
                }
                7 if self.expect_address && self.ten_bit_first.is_none() => "R/W".to_string(),
                n => format!("D{}", 7 - n),
            };
            self.timing
                .bits
                .push(json!({"sample":sample,"name":name,"sda":sda}));
        }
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
                DecodedFrame::new(
                    self.byte_start,
                    frame_end,
                    "data",
                    format!("0x{byte:02X} {ack_str}"),
                )
                .with_field("value", json!(byte))
                .with_field("hex", json!(format!("0x{byte:02X}")))
                .with_field("ack", json!(ack)),
            );
            let f = out.last_mut().unwrap();
            f.fields
                .insert("rw".into(), json!(if self.read { "read" } else { "write" }));
            if self.nacked {
                issue(
                    f,
                    "bus",
                    "data_after_nack",
                    self.byte_start,
                    "Data continued after NACK without repeated START",
                );
            }
            if !ack && !self.read {
                issue(
                    f,
                    "bus",
                    "write_nack",
                    sample,
                    "Target did not acknowledge write data",
                );
            }
            self.nacked |= !ack;
            self.inspection.attach(f, std::mem::take(&mut self.timing));
            return;
        }

        if let Some(first) = self.ten_bit_first.take() {
            // Second byte of a 10-bit address: the low eight address bits.
            let addr = (first.high_bits << 8) | u16::from(byte);
            self.ten_bit_addr = ack.then_some(addr);
            self.read = false;
            let mut prefix = self.prefix_timing.take().unwrap();
            prefix.append(std::mem::take(&mut self.timing));
            self.timing = prefix;
            out.push(ten_bit_address_frame(
                first.start,
                frame_end,
                addr,
                false,
                ack,
            ));
            out.last_mut()
                .unwrap()
                .fields
                .insert("first_byte_ack".into(), json!(true));
            self.finish_address(out.last_mut().unwrap(), sample, ack);
            return;
        }

        // 11110xx + R/W is reserved for 10-bit addressing (it is not a valid 7-bit address).
        let is_ten_bit_prefix = byte & 0xF8 == 0xF0;
        let is_read = byte & 1 != 0;
        let high_bits = u16::from((byte >> 1) & 0x3);
        if is_ten_bit_prefix && !is_read && ack {
            // The second address byte follows; report the address when it is complete.
            self.ten_bit_addr = None;
            self.prefix_timing = Some(std::mem::take(&mut self.timing));
            self.ten_bit_first = Some(TenBitFirstByte {
                high_bits,
                start: self.byte_start,
                end: frame_end,
            });
            return;
        }
        self.read = is_read;
        match self.ten_bit_addr.take() {
            Some(addr) if is_ten_bit_prefix && is_read && addr >> 8 == high_bits => {
                self.ten_bit_addr = ack.then_some(addr);
                out.push(ten_bit_address_frame(
                    self.byte_start,
                    frame_end,
                    addr,
                    true,
                    ack,
                ));
            }
            _ => {
                let mut f = address_frame(self.byte_start, frame_end, byte, ack);
                if is_ten_bit_prefix && is_read && ack {
                    issue(
                        &mut f,
                        "bus",
                        "unmatched_read_prefix",
                        self.byte_start,
                        "10-bit read prefix without matching acknowledged write address",
                    );
                }
                out.push(f);
            }
        }
        self.finish_address(out.last_mut().unwrap(), sample, ack);
    }

    fn finish_address(&mut self, f: &mut DecodedFrame, sample: u64, ack: bool) {
        self.expect_address = false;
        self.nacked = !ack;
        let special = match f.fields.get("raw").and_then(|v| v.as_u64()) {
            Some(1) => Some("START byte"),
            Some(8..=15) => Some("Hs master code"),
            _ => None,
        };
        if let Some(name) = special {
            f.fields.insert("special".into(), json!(name));
            f.severity = FrameSeverity::Normal;
            if ack {
                issue(
                    f,
                    "bus",
                    "unexpected_ack",
                    sample,
                    format!("{name} must not be acknowledged"),
                );
            }
        } else if !ack {
            issue(
                f,
                "bus",
                "address_nack",
                sample,
                "Address was not acknowledged",
            );
        }
        self.inspection.attach(f, std::mem::take(&mut self.timing));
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
    DecodedFrame::new(
        start,
        end,
        "address",
        format!("0x{addr:02X} {rw_short} {ack_str}"),
    )
    .with_severity(severity)
    .with_field("raw", byte)
    .with_field("address", json!(addr))
    .with_field("hex", json!(format!("0x{addr:02X}")))
    .with_field("rw", json!(rw))
    .with_field("ack", json!(ack))
}

fn ten_bit_address_frame(
    start: u64,
    end: u64,
    addr: u16,
    is_read: bool,
    ack: bool,
) -> DecodedFrame {
    let rw = if is_read { "read" } else { "write" };
    let rw_short = if is_read { "R" } else { "W" };
    let ack_str = if ack { "ACK" } else { "NACK" };
    let severity = if ack {
        FrameSeverity::Normal
    } else {
        FrameSeverity::Warning
    };
    DecodedFrame::new(
        start,
        end,
        "address",
        format!("0x{addr:03X} {rw_short} {ack_str}"),
    )
    .with_severity(severity)
    .with_field("address", json!(addr))
    .with_field("hex", json!(format!("0x{addr:03X}")))
    .with_field("rw", json!(rw))
    .with_field("ack", json!(ack))
    .with_field("ten_bit", json!(true))
}

impl ProtocolDecoder for I2cDecoder {
    fn frame_types(&self) -> &'static [&'static str] {
        &[
            "start",
            "repeated_start",
            "address",
            "data",
            "stop",
            "incomplete_byte",
            "transaction",
            "bus_event",
            "unknown_option",
        ]
    }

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
            options: clocked::options(vec![OptionDecl {
                id:"transactions".into(),name:"Transaction summaries".into(),
                description:"Add a row grouping each START through STOP including repeated STARTs. Long transfers split into bounded parts.".into(),
                default:json!(false),choices:vec![json!(false),json!(true)],
            },OptionDecl {
                id:"pec".into(),name:"SMBus PEC".into(),
                description:"Check the last byte before STOP as SMBus PEC on 7-bit transfers with at least one preceding data byte.".into(),
                default:json!(false),choices:vec![json!(false),json!(true)],
            },OptionDecl {
                id: "glitch_filter_ns".into(),
                name: "Glitch filter (ns)".into(),
                description: "Ignore pulses on SCL and SDA that are shorter than this many nanoseconds (0 = off). The I2C specification asks receivers to suppress spikes of up to 50 ns.".into(),
                default: json!(0),
                choices: vec![],
            }]),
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
        let scl_ch = request.required_channel("scl")?;
        let sda_ch = request.required_channel("sda")?;
        let glitch_filter_ns = request.option_u64("glitch_filter_ns", 0)?;
        let inspection = Inspection::new(request, capture.sample_rate())?;
        let mut transactions = Transactions::new(
            request.option_bool("transactions", false)?,
            request.option_bool("pec", false)?,
        );
        if glitch_filter_ns > 0 && capture.sample_rate() == 0 {
            return Err(crate::DecoderError::InvalidOption(
                "glitch_filter_ns".into(),
                "requires a known sample rate".into(),
            ));
        }
        // A pulse must last at least this many samples to be seen (1 = every pulse).
        let min_pulse_samples = ((glitch_filter_ns as u128 * capture.sample_rate() as u128)
            .div_ceil(1_000_000_000))
        .min(u64::MAX as u128) as u64;

        stream::run(
            &self.meta(),
            capture,
            request,
            sink,
            control,
            |start, end, out| {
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
                    inspection,
                );
                let result = stream_i2c(
                    &mut machine,
                    &mut scl,
                    &mut sda,
                    &mut transactions,
                    start,
                    out,
                );
                out.note_edge_buffer(scl.peak_buffered_edges() + sda.peak_buffered_edges());
                result
            },
        )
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
    suppressed: Option<u64>,
}

impl<'a> FilteredEdges<'a> {
    fn new(cursor: EdgeCursor<'a>, min_samples: u64) -> Self {
        Self {
            cursor,
            min_samples,
            held: None,
            ready: None,
            suppressed: None,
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
                Some(prev) if edge.sample - prev.sample < self.min_samples => {
                    self.held = None;
                    self.ready = Some(prev);
                    self.suppressed = Some(edge.sample - prev.sample);
                }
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

    fn next_if_at(
        &mut self,
        sample: u64,
        report: &mut FilterReport,
    ) -> bus_badger_core::Result<Option<Edge>> {
        self.fill()?;
        Ok(match self.ready {
            Some(edge) if edge.sample == sample => {
                let ready = self.ready.take();
                if let Some(width) = self.suppressed.take() {
                    report.record(sample, width);
                    None
                } else {
                    ready
                }
            }
            _ => None,
        })
    }

    fn peak_buffered_edges(&self) -> usize {
        self.cursor.peak_buffered_edges() + 2
    }
}

struct PulseGroup {
    sample: u64,
    width: u64,
    count: u64,
}

#[derive(Default)]
struct FilterReport {
    // At most the two bytes of a 10-bit address and the next setup interval.
    groups: std::collections::VecDeque<PulseGroup>,
    after_ack: bool,
}

impl FilterReport {
    fn record(&mut self, sample: u64, width: u64) {
        if let Some(last) = self.groups.back_mut().filter(|_| !self.after_ack) {
            last.count += 1;
        } else {
            self.groups.push_back(PulseGroup {
                sample,
                width,
                count: 1,
            });
            self.after_ack = false;
        }
    }

    fn attach(&mut self, line: &str, frame: &mut DecodedFrame) {
        let Some(first) = self.groups.front().filter(|g| g.sample < frame.end_sample) else {
            return;
        };
        let (sample, width) = (first.sample, first.width);
        let mut count = 0;
        while self
            .groups
            .front()
            .is_some_and(|g| g.sample < frame.end_sample)
        {
            count += self.groups.pop_front().unwrap().count;
        }
        issue(
            frame,
            "filter",
            "filtered_pulse",
            sample,
            format!("{line}: {count} pulse(s) suppressed. First width {width} samples"),
        );
        frame
            .fields
            .insert(format!("filtered_{}", line.to_lowercase()), json!(count));
    }
}

/// Feed the merged SCL/SDA edge streams to the state machine, delivering frames as they
/// are produced.
fn stream_i2c(
    machine: &mut I2cMachine,
    scl: &mut FilteredEdges<'_>,
    sda: &mut FilteredEdges<'_>,
    tx: &mut Transactions,
    start: u64,
    out: &mut Emitter<'_, '_>,
) -> Flow {
    let mut frames = Vec::new();
    let mut reports = [FilterReport::default(), FilterReport::default()];
    let mut low_since = [start; 2];
    let mut last_clock = start;
    let mut unframed = 0u64;
    let mut first_unframed = start;
    loop {
        let sample = match (scl.peek()?, sda.peek()?) {
            (Some(a), Some(b)) => a.sample.min(b.sample),
            (Some(a), None) => a.sample,
            (None, Some(b)) => b.sample,
            (None, None) => break,
        };
        out.checkpoint(sample)?;
        let scl_edge = scl.next_if_at(sample, &mut reports[0])?.map(|e| e.level);
        let sda_edge = sda.next_if_at(sample, &mut reports[1])?.map(|e| e.level);
        if scl_edge.is_some() {
            last_clock = sample;
        }
        if !machine.in_transfer {
            if scl_edge == Some(1) {
                if unframed == 0 {
                    first_unframed = sample;
                }
                unframed += 1;
            }
            for (report, line) in reports.iter_mut().zip(["SCL", "SDA"]) {
                if let Some(first) = report.groups.front() {
                    let mut f = DecodedFrame::new(
                        first.sample,
                        first.sample + first.width,
                        "bus_event",
                        format!("Filtered {line} pulse"),
                    );
                    report.attach(line, &mut f);
                    out.emit(f)?;
                }
            }
        }
        if scl_edge == Some(0) {
            low_since[0] = sample;
        }
        if sda_edge == Some(0) {
            low_since[1] = sample;
        }
        machine.step(sample, scl_edge, sda_edge, &mut frames);
        // The ACK is sampled now but committed at the next rise for hold
        // timing. Separate subsequent pulses before either byte is emitted.
        if scl_edge == Some(1) && machine.bit_count == 8 {
            for report in &mut reports {
                report.after_ack = true;
            }
        }
        for mut frame in frames.drain(..) {
            if frame.frame_type == "start" && unframed > 0 {
                issue(&mut frame,"capture","unframed_clocks",first_unframed,format!("{unframed} clock rises without START. Possible clipped transfer or recovery clocks"));
                frame
                    .fields
                    .insert("unframed_clocks".into(), json!(unframed));
                unframed = 0;
            }
            reports[0].attach("SCL", &mut frame);
            reports[1].attach("SDA", &mut frame);
            tx.push(frame, out)?;
        }
    }
    machine.finish(&mut frames);
    let mut needs_stop_notice = machine.in_transfer;
    if let Some(last) = frames.last_mut() {
        needs_stop_notice = false;
        if last.frame_type != "incomplete_byte" {
            issue(
                last,
                "capture",
                "missing_stop",
                machine.end - 1,
                "Range ends before STOP",
            );
        }
    }
    for mut frame in frames.drain(..) {
        reports[0].attach("SCL", &mut frame);
        reports[1].attach("SDA", &mut frame);
        tx.push(frame, out)?;
    }
    tx.finish(machine.end, out)?;
    let end = machine.end;
    let mut tail = DecodedFrame::new(end - 1, end, "bus_event", "Bus at range end");
    if needs_stop_notice {
        issue(
            &mut tail,
            "capture",
            "missing_stop",
            end - 1,
            "Range ends before STOP",
        );
    }
    if unframed > 0 {
        tail.fields
            .insert("unframed_clocks".into(), json!(unframed));
        issue(&mut tail,"capture","unframed_clocks",first_unframed,format!("{unframed} clock rises without START. Possible clipped transfer or recovery clocks"));
    }
    reports[0].attach("SCL", &mut tail);
    reports[1].attach("SDA", &mut tail);
    for (idx, (line, level)) in [("SCL", machine.scl), ("SDA", machine.sda)]
        .into_iter()
        .enumerate()
    {
        let n = end - low_since[idx];
        let entire_range = n == end - start && last_clock == start;
        if level == 0 && entire_range && !machine.inspection.low_exceeded(n) {
            issue(
                &mut tail,
                "capture",
                "low_at_end",
                start,
                format!(
                    "{line} low throughout the selected range. Check bus idle level and wiring"
                ),
            );
            tail.fields
                .insert(format!("{}_low_samples", line.to_lowercase()), json!(n));
        } else if level == 0
            && machine.inspection.low_exceeded(n)
            && (idx == 0 || machine.inspection.low_exceeded(end - last_clock))
        {
            issue(
                &mut tail,
                "timing",
                "low_at_end",
                low_since[idx],
                format!("{line} still low at range end for at least {n} samples"),
            );
            tail.fields
                .insert(format!("{}_low_samples", line.to_lowercase()), json!(n));
        }
    }
    if !tail.fields.is_empty() {
        out.emit(tail)?;
    }
    Ok(())
}
