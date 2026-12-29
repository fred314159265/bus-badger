//! ARM Serial Wire Debug (SWD), as specified in the ARM Debug Interface Architecture
//! Specification ADIv5.0 to ADIv5.2 (IHI 0031).
//!
//! The host drives SWDIO so that the target can sample it on the rising edge of SWCLK; the
//! target changes SWDIO on a rising edge and the host takes the bit before the next one. The
//! decoder therefore samples what the host sends (line reset, select sequences, the request,
//! write data) on rising edges, and what the target sends (the ACK, read data) on the falling
//! edge in the middle of the bit.
//!
//! One transaction is: an 8-bit request (start, APnDP, RnW, A[2:3], parity, stop, park), a
//! turnaround, a 3-bit ACK, then for an OK response 32 data bits and a parity bit, with one
//! more turnaround wherever the line changes hands.
//!
//! Requests are found by matching the last eight host bits (start = 1, stop = 0, park = 1),
//! so idle clocks and anything unrecognised between transactions are skipped without losing
//! synchronisation. The price is that eight bits which merely look like a request are taken
//! for one, for example when the range starts in the middle of a transaction; the option
//! `strict_start` avoids that at the start.
//!
//! Three things the target is told change how the wire is read afterwards, and are followed
//! from the traffic: `SELECT` (which register DP address 0x4 is), `CTRL/STAT.ORUNDETECT`
//! (whether a WAIT or FAULT response still has a data phase) and `DLCR.TURNROUND` (the
//! length of the turnaround).

use crate::clocked::{issue, trace_options, TraceBudget};
use crate::registry::{
    ChannelDecl, DecodeRequest, DecoderError, DecoderMeta, OptionDecl, ProtocolDecoder, Result,
};
use crate::stream::{self, DecodeControl, DecodeSummary, Emitter, Flow, FrameSink};
use bus_badger_core::{CaptureStore, DecodedFrame, EdgeCursor, FrameSeverity};
use serde_json::json;

pub struct SwdDecoder;

/// A line reset is at least this many clocks with SWDIO high.
pub const SWD_LINE_RESET_MIN_CLOCKS: u64 = 50;
/// The JTAG-to-SWD select sequence. It is sent least significant bit first.
pub const SWD_JTAG_TO_SWD_SEQUENCE: u16 = 0xE79E;
/// The SWD-to-JTAG select sequence. It is sent least significant bit first.
pub const SWD_SWD_TO_JTAG_SEQUENCE: u16 = 0xE73C;

/// The parity bit of an SWD request: set when APnDP, RnW and the two address bits hold an odd
/// number of ones.
pub fn swd_request_parity(ap: bool, read: bool, address: u8) -> u8 {
    (u8::from(ap) + u8::from(read) + ((address >> 2) & 1) + ((address >> 3) & 1)) & 1
}

/// The parity bit of a 32-bit SWD data word: set when the word holds an odd number of ones.
pub fn swd_data_parity(value: u32) -> u8 {
    (value.count_ones() & 1) as u8
}

/// The name of the debug port register a request addresses.
///
/// `address` is 0x0, 0x4, 0x8 or 0xC and `dp_bank` is `SELECT.DPBANKSEL`, which chooses the
/// register at address 0x4. `None` when the combination is not a register of ADIv5.2.
pub fn swd_dp_register_name(read: bool, address: u8, dp_bank: u8) -> Option<&'static str> {
    match (read, address, dp_bank) {
        (true, 0x0, _) => Some("DPIDR"),
        (false, 0x0, _) => Some("ABORT"),
        (_, 0x4, 0) => Some("CTRL/STAT"),
        (_, 0x4, 1) => Some("DLCR"),
        (true, 0x4, 2) => Some("TARGETID"),
        (true, 0x4, 3) => Some("DLPIDR"),
        (true, 0x4, 4) => Some("EVENTSTAT"),
        (true, 0x8, _) => Some("RESEND"),
        (false, 0x8, _) => Some("SELECT"),
        (true, 0xC, _) => Some("RDBUFF"),
        (false, 0xC, _) => Some("TARGETSEL"),
        _ => None,
    }
}

/// Only interpret registers identified by the observed ADIv5 access.
/// AP address 0xfc is the ID register. Other AP offsets depend on AP type.
fn register_fields(register: Option<&str>, value: u32, read: bool) -> Option<serde_json::Value> {
    let bit = |n: u32| value & (1 << n) != 0;
    Some(match register? {
        "SELECT" => json!({"APSEL":value>>24,"APBANKSEL":value>>4&15,"DPBANKSEL":value&15}),
        "DLCR" => json!({"TURNROUND":((value>>8)&3)+1}),
        "DPIDR" => {
            json!({"REVISION":value>>28,"PARTNO":value>>20&255,"VERSION":value>>12&15,"DESIGNER":value>>1&0x7ff})
        }
        "ABORT" => {
            json!({"DAPABORT":bit(0),"STKCMPCLR":bit(1),"STKERRCLR":bit(2),"WDERRCLR":bit(3),"ORUNERRCLR":bit(4)})
        }
        "CTRL/STAT" if read => {
            json!({"ORUNDETECT":bit(0),"STICKYORUN":bit(1),"STICKYCMP":bit(4),"STICKYERR":bit(5),"WDATAERR":bit(7),"CDBGPWRUPACK":bit(29),"CSYSPWRUPACK":bit(31)})
        }
        "CTRL/STAT" => json!({"ORUNDETECT":bit(0),"CDBGPWRUPREQ":bit(28),"CSYSPWRUPREQ":bit(30)}),
        "IDR" => {
            json!({"REVISION":value>>28,"DESIGNER":value>>17&0x7ff,"CLASS":value>>13&15,"VARIANT":value>>4&15,"TYPE":value&15})
        }
        _ => return None,
    })
}

impl ProtocolDecoder for SwdDecoder {
    fn frame_types(&self) -> &'static [&'static str] {
        &[
            "line_reset",
            "jtag_to_swd",
            "swd_to_jtag",
            "swd_to_dormant",
            "request",
            "ack",
            "data",
            "transaction",
            "unknown_option",
        ]
    }

    fn meta(&self) -> DecoderMeta {
        DecoderMeta {
            id: "swd".into(),
            name: "SWD".into(),
            description: "ARM Serial Wire Debug: line reset and JTAG/SWD select sequences, requests, ACK (OK/WAIT/FAULT), data with parity, and debug port register names".into(),
            tier: "rust".into(),
            channels: vec![
                ChannelDecl {
                    id: "swclk".into(),
                    name: "SWCLK".into(),
                    required: true,
                    description: "Serial wire clock".into(),
                },
                ChannelDecl {
                    id: "swdio".into(),
                    name: "SWDIO".into(),
                    required: true,
                    description: "Serial wire data (bidirectional)".into(),
                },
            ],
            options: trace_options(vec![
                OptionDecl {
                    id: "turnaround".into(),
                    name: "Turnaround".into(),
                    description: "Turnaround length in clock cycles at the start of the decoded range (1 unless the debugger changed DLCR.TURNROUND; a write to DLCR seen while decoding changes it)".into(),
                    default: json!(1),
                    choices: vec![json!(1), json!(2), json!(3), json!(4)],
                },
                OptionDecl {
                    id: "overrun_detection".into(),
                    name: "Overrun Detection".into(),
                    description: "Whether a WAIT or FAULT response is followed by a data phase: 'auto' follows writes to CTRL/STAT.ORUNDETECT seen while decoding (off until one is seen), 'on' and 'off' force it".into(),
                    default: json!("auto"),
                    choices: vec![json!("auto"), json!("on"), json!("off")],
                },
                OptionDecl {
                    id: "strict_start".into(),
                    name: "Strict Start".into(),
                    description: "Ignore everything before the first line reset".into(),
                    default: json!(false),
                    choices: vec![json!(false), json!(true)],
                },
                OptionDecl {
                    id:"no_reply_data".into(), name:"Data after no reply".into(),
                    description:"Enable for probes that clock 32 data bits and parity even after an all-high ACK. These bits are marked ignored.".into(),
                    default:json!(false),choices:vec![json!(false),json!(true)],
                },
                OptionDecl {
                    id:"target_sample".into(), name:"Target sample".into(),
                    description:"Sample ACK and read data on falling SWCLK or one sample before the following rise. A change between them is reported.".into(),
                    default:json!("falling"),choices:vec![json!("falling"),json!("before_rise")],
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
        let cfg = SwdConfig::parse(request)?;
        let trace = TraceBudget::new(request)?;
        stream::run(
            &self.meta(),
            capture,
            request,
            sink,
            control,
            |start, end, out| {
                let mut clk = EdgeCursor::new(capture, cfg.clk_ch, start, end)?;
                let result = swd_transactions(capture, &cfg, trace, &mut clk, out);
                out.note_edge_buffer(clk.peak_buffered_edges());
                result
            },
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OverrunMode {
    Auto,
    On,
    Off,
}

/// Validated SWD options.
struct SwdConfig {
    clk_ch: usize,
    dio_ch: usize,
    turnaround: u32,
    overrun: OverrunMode,
    strict_start: bool,
    late: bool,
    no_reply_data: bool,
}

impl SwdConfig {
    fn parse(request: &DecodeRequest) -> Result<Self> {
        let clk_ch = request.required_channel("swclk")?;
        let dio_ch = request.required_channel("swdio")?;
        let turnaround = request.option_u64("turnaround", 1)?;
        if !(1..=4).contains(&turnaround) {
            return Err(DecoderError::InvalidOption(
                "turnaround".into(),
                "must be between 1 and 4 clock cycles".into(),
            ));
        }
        let overrun = match request.option_str("overrun_detection", "auto")? {
            "auto" => OverrunMode::Auto,
            "on" => OverrunMode::On,
            "off" => OverrunMode::Off,
            other => {
                return Err(DecoderError::InvalidOption(
                    "overrun_detection".into(),
                    format!("unsupported overrun_detection '{other}' (use auto, on or off)"),
                ))
            }
        };
        Ok(Self {
            clk_ch,
            dio_ch,
            turnaround: turnaround as u32,
            overrun,
            no_reply_data: request.option_bool("no_reply_data", false)?,
            late: match request.option_str("target_sample", "falling")? {
                "falling" => false,
                "before_rise" => true,
                _ => {
                    return Err(DecoderError::InvalidOption(
                        "target_sample".into(),
                        "expected falling or before_rise".into(),
                    ))
                }
            },
            strict_start: request.option_bool("strict_start", false)?,
        })
    }
}

/// The last up-to-16 host bits and the clock edges they were sampled on.
struct BitWindow {
    /// The newest bit is bit 15, so once 16 bits are in, the oldest is bit 0 and the value
    /// reads as a 16-bit word sent least significant bit first.
    bits: u16,
    samples: [u64; 16],
    next: usize,
    len: usize,
}

impl BitWindow {
    fn new() -> Self {
        Self {
            bits: 0,
            samples: [0; 16],
            next: 0,
            len: 0,
        }
    }

    fn clear(&mut self) {
        self.bits = 0;
        self.len = 0;
    }

    fn push(&mut self, bit: u8, sample: u64) {
        self.bits = (self.bits >> 1) | (u16::from(bit) << 15);
        self.samples[self.next] = sample;
        self.next = (self.next + 1) % 16;
        self.len = (self.len + 1).min(16);
    }

    /// The sample of the bit `back` places before the newest (0 = the newest).
    fn sample(&self, back: usize) -> u64 {
        self.samples[(self.next + 15 - back) % 16]
    }

    /// The last 16 bits as a word sent least significant bit first.
    fn word16(&self) -> Option<u16> {
        (self.len >= 16).then_some(self.bits)
    }

    /// The last 8 bits as a byte sent least significant bit first.
    fn byte(&self) -> Option<u8> {
        (self.len >= 8).then_some((self.bits >> 8) as u8)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ack {
    Ok,
    Wait,
    Fault,
    /// All three bits high: nothing drove the line.
    NoReply,
    /// Any other combination.
    Invalid,
}

impl Ack {
    /// From the three ACK bits, the first received in bit 0.
    fn from_bits(bits: u8) -> Self {
        match bits {
            0b001 => Ack::Ok,
            0b010 => Ack::Wait,
            0b100 => Ack::Fault,
            0b111 => Ack::NoReply,
            _ => Ack::Invalid,
        }
    }

    fn id(self) -> &'static str {
        match self {
            Ack::Ok => "OK",
            Ack::Wait => "WAIT",
            Ack::Fault => "FAULT",
            Ack::NoReply => "NO_REPLY",
            Ack::Invalid => "INVALID",
        }
    }
}

/// What has been decoded of the transaction in progress.
struct Transaction {
    start: u64,
    ap: bool,
    read: bool,
    /// 0x0, 0x4, 0x8 or 0xC.
    address: u8,
    register: Option<&'static str>,
    /// For an access port request, when a write to SELECT has been seen: (APSEL, register
    /// address including SELECT.APBANKSEL).
    ap_select: Option<(u8, u8)>,
    request_parity_ok: bool,
    /// Text such as `R DP 0x4 CTRL/STAT`.
    title: String,
    ack: Option<Ack>,
    /// The data phase: value, whether its parity bit is right, and whether it is the
    /// ignored data phase after a WAIT or FAULT.
    data: Option<(u32, bool, bool)>,
}

impl Transaction {
    /// A write to TARGETSEL: no target drives the ACK, and the data phase follows anyway.
    fn is_targetsel(&self) -> bool {
        self.request_parity_ok && !self.ap && !self.read && self.address == 0xC
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// `strict_start`: nothing is decoded until a line reset.
    WaitingForReset,
    /// Between transactions: host bits are matched against requests and select sequences.
    Idle,
    Ack,
    Data,
    Parity,
}

#[derive(Clone, Copy)]
struct WireEdge {
    rising: bool,
    dio: u8,
    sample: u64,
    changed: bool,
    narrow: Option<u64>,
    target_changed: bool,
}

struct Swd<'c> {
    // While in a transaction defer a potential line reset. Commit only
    // once a low clock rules out reset. At most 49 cycles are stored.
    deferred: Vec<WireEdge>,
    // A phase is at most 32 clocks plus parity.
    narrow: std::collections::VecDeque<(u64, u8)>,
    clean_phases: u8,
    target_changed: Option<u64>,
    resend: Option<serde_json::Value>,
    last_high: u64,
    cfg: &'c SwdConfig,
    trace: TraceBudget,
    samples: [u64; 32],
    posted: Option<serde_json::Value>,
    // The most recent unresolved data transition on each sampling edge.
    coincident: [Option<u64>; 2],
    phase: Phase,
    /// Whether the current phase is sampled on rising clock edges (host bits) or falling
    /// ones (target bits).
    sample_rising: bool,
    /// Sampling edges still to pass over (turnaround).
    skip: u32,
    window: BitWindow,
    /// Consecutive rising edges with SWDIO high, and the first of them.
    high_run: u64,
    high_run_start: u64,

    // Debug port state that changes how the wire is read, followed from the traffic.
    turnaround: u32,
    overrun: bool,
    /// The last value written to SELECT.
    select: Option<u32>,

    tx: Option<Transaction>,
    /// Frames of the transaction in progress; delivered when it ends.
    pending: Vec<DecodedFrame>,
    /// Bits of the ACK or data phase, the first received in bit 0.
    acc: u64,
    acc_bits: u32,
    acc_start: u64,
    acc_end: u64,
}

impl<'c> Swd<'c> {
    fn new(cfg: &'c SwdConfig, trace: TraceBudget) -> Self {
        Self {
            cfg,
            deferred: Vec::new(),
            narrow: Default::default(),
            clean_phases: 3,
            target_changed: None,
            resend: None,
            last_high: 0,
            trace,
            posted: None,
            samples: [0; 32],
            coincident: [None; 2],
            phase: if cfg.strict_start {
                Phase::WaitingForReset
            } else {
                Phase::Idle
            },
            sample_rising: true,
            skip: 0,
            window: BitWindow::new(),
            high_run: 0,
            high_run_start: 0,
            turnaround: cfg.turnaround,
            overrun: cfg.overrun == OverrunMode::On,
            select: None,
            tx: None,
            pending: Vec::new(),
            acc: 0,
            acc_bits: 0,
            acc_start: 0,
            acc_end: 0,
        }
    }

    /// `SELECT.DPBANKSEL`; bank 0 until a write to SELECT has been seen.
    fn dp_bank(&self) -> u8 {
        self.select.map_or(0, |select| (select & 0xF) as u8)
    }

    fn enter(&mut self, phase: Phase, sample_rising: bool, skip: u32) {
        self.phase = phase;
        self.sample_rising = sample_rising;
        self.skip = skip;
        self.acc = 0;
        self.acc_bits = 0;
    }

    fn enter_idle(&mut self, skip: u32) {
        self.window.clear();
        self.enter(Phase::Idle, true, skip);
    }

    /// One clock edge.
    fn edge(&mut self, edge: WireEdge, out: &mut Emitter<'_, '_>) -> Flow {
        let WireEdge {
            rising,
            dio,
            sample,
            ..
        } = edge;
        // A line reset can come at any time, so SWDIO is watched on every rising edge.
        if rising {
            if dio == 1 {
                if self.high_run == 0 {
                    self.high_run_start = sample;
                }
                self.high_run += 1;
                self.last_high = sample;
            } else {
                self.resolve_high_run(sample, out)?;
            }
        }
        if self.high_run >= SWD_LINE_RESET_MIN_CLOCKS {
            return Ok(());
        }
        if self.high_run > 0 && (self.tx.is_some() || self.skip > 0) {
            self.deferred.push(edge);
            return Ok(());
        }
        self.commit_edge(edge, out)
    }

    fn resolve_high_run(&mut self, sample: u64, out: &mut Emitter<'_, '_>) -> Flow {
        let long_run = self.high_run >= SWD_LINE_RESET_MIN_CLOCKS;
        // An undriven read uses two turnarounds, ACK, data and parity. If
        // fewer than 50 highs remain, a reset interrupting the ACK would
        // look identical. Honour an explicit probe setting and flag the
        // ambiguity rather than silently dropping the entire read.
        let read_clocks = 2 * u64::from(self.turnaround) + 3 + 32 + 1;
        let ambiguous = long_run
            && self.cfg.no_reply_data
            && self.phase == Phase::Ack
            && self.acc_bits == 0
            && self.skip + 1 == self.turnaround
            && self.tx.as_ref().is_some_and(|tx| tx.read)
            && self.high_run < SWD_LINE_RESET_MIN_CLOCKS + read_clocks
            && self.deferred.iter().all(|edge| edge.dio == 1);
        if ambiguous {
            issue(
                &mut self.pending[0],
                "capture",
                "ambiguous_reset",
                self.high_run_start,
                "High run could also indicate a line reset. Showing the configured no-reply data phase",
            )["clocks"] = json!(self.high_run);
        }
        if !self.deferred.is_empty() {
            let mut edges = std::mem::take(&mut self.deferred);
            for edge in edges.drain(..) {
                // A high ACK, data suffix, parity or turnaround can run
                // straight into reset. Finish only the transfer already in
                // progress, reserving at least 50 rising edges for reset.
                // Even at four turnaround clocks the longest transfer tail
                // fits in the first 49 buffered cycles.
                if long_run && edge.rising {
                    if (!ambiguous && self.high_run == SWD_LINE_RESET_MIN_CLOCKS)
                        || (self.tx.is_none() && self.skip == 0)
                    {
                        self.high_run_start = edge.sample;
                        break;
                    }
                    self.high_run -= 1;
                }
                self.commit_edge(edge, out)?;
            }
            self.deferred = edges;
        }
        if long_run && !ambiguous {
            self.line_reset(sample, out)?;
        }
        self.high_run = 0;
        Ok(())
    }

    fn commit_edge(&mut self, edge: WireEdge, out: &mut Emitter<'_, '_>) -> Flow {
        let WireEdge {
            rising,
            dio,
            sample,
            changed,
            narrow,
            target_changed,
        } = edge;
        if target_changed {
            self.target_changed = Some(sample);
        }
        if changed {
            self.coincident[rising as usize] = Some(sample);
        }
        if let Some(start) = narrow {
            if self.narrow.len() == 66 {
                self.narrow.pop_front();
            }
            self.narrow.push_back((start, u8::from(!rising)));
        }
        if rising != self.sample_rising {
            return Ok(());
        }
        if self.skip > 0 {
            self.skip -= 1;
            return Ok(());
        }
        match self.phase {
            Phase::WaitingForReset => Ok(()),
            Phase::Idle => self.idle_bit(dio, sample, out),
            Phase::Ack | Phase::Data => {
                if self.acc_bits == 0 {
                    self.acc_start = sample;
                }
                self.samples[self.acc_bits as usize] = sample;
                self.acc |= u64::from(dio) << self.acc_bits;
                self.acc_bits += 1;
                self.acc_end = sample;
                match self.phase {
                    Phase::Ack if self.acc_bits == 3 => self.ack_done(sample, out),
                    Phase::Data if self.acc_bits == 32 => {
                        // The parity bit follows on the next edge of the same kind.
                        self.phase = Phase::Parity;
                        Ok(())
                    }
                    _ => Ok(()),
                }
            }
            Phase::Parity => self.data_done(dio, sample, out),
        }
    }

    fn interrupted(&mut self, code: &str, sample: u64) {
        if let Some(frame) = self.pending.last_mut() {
            let what = if code == "range_end" {
                "Range ends"
            } else {
                "Line reset"
            };
            let phase = match self.phase {
                _ if self.skip > 0 => "turnaround",
                Phase::Ack => "ACK",
                Phase::Parity => "parity",
                _ => "data",
            };
            issue(
                frame,
                "capture",
                code,
                sample,
                format!("{what} during {phase} after {} bits", self.acc_bits),
            );
            frame
                .fields
                .insert("partial_bits".into(), json!(self.acc_bits));
            frame.fields.insert("partial_value".into(), json!(self.acc));
            frame.fields.insert("partial_phase".into(), json!(phase));
        }
    }

    fn reset_context(&mut self) {
        self.select = None;
        self.resend = None;
        self.posted = None;
        self.turnaround = 1;
        self.overrun = self.cfg.overrun == OverrunMode::On;
    }

    fn line_reset(&mut self, sample: u64, out: &mut Emitter<'_, '_>) -> Flow {
        // A line reset in the middle of a transaction ends it.
        self.interrupted("line_reset", self.high_run_start);
        self.flush_pending(out)?;
        // ADIv5 B4.3.3 resets DLCR, not CTRL/STAT.ORUNDETECT.
        self.posted = None;
        self.resend = None;
        self.clean_phases = 3;
        self.turnaround = 1;
        out.emit(
            DecodedFrame::new(
                self.high_run_start,
                sample,
                "line_reset",
                format!("Line reset ({} clocks)", self.high_run),
            )
            .with_field("clocks", json!(self.high_run)),
        )?;
        self.enter_idle(0);
        Ok(())
    }

    fn idle_bit(&mut self, dio: u8, sample: u64, out: &mut Emitter<'_, '_>) -> Flow {
        self.window.push(dio, sample);

        if let Some(word) = self.window.word16() {
            let sequence = match word {
                SWD_JTAG_TO_SWD_SEQUENCE => Some(("jtag_to_swd", "JTAG-to-SWD")),
                SWD_SWD_TO_JTAG_SEQUENCE => Some(("swd_to_jtag", "SWD-to-JTAG")),
                0xe3bc => Some(("swd_to_dormant", "SWD-to-Dormant")),
                _ => None,
            };
            if let Some((frame_type, name)) = sequence {
                self.reset_context();
                out.emit(
                    DecodedFrame::new(
                        self.window.sample(15),
                        sample,
                        frame_type,
                        format!("{name} (0x{word:04X})"),
                    )
                    .with_field("value", json!(word)),
                )?;
                self.enter_idle(0);
                self.high_run = 0;
                // The selection alert is not a series of SWD transfers.
                // Resume at line reset following activation.
                if word == 0xe3bc {
                    self.phase = Phase::WaitingForReset;
                }
                return Ok(());
            }
        }

        let Some(byte) = self.window.byte() else {
            return Ok(());
        };
        // Start = 1, stop = 0, park = 1.
        if byte & 0b1100_0001 != 0b1000_0001 {
            return Ok(());
        }
        // Nothing is required of the bit before the start bit. Requiring an idle (low) bit
        // there would reject "line high for a while, two idle clocks, start bit" read eight
        // bits too early, but it would also lose real requests: a debugger that got no
        // reply clocks through the data phase with the line pulled high and sends its next
        // request straight after (the FTDI capture in the golden corpus does).
        let ap = byte & 0b10 != 0;
        let read = byte & 0b100 != 0;
        let address = ((byte >> 3) & 0b11) << 2;
        let parity = (byte >> 5) & 1;
        let parity_ok = parity == swd_request_parity(ap, read, address);
        let start = self.window.sample(7);

        let direction = if read { "R" } else { "W" };
        let register = if ap {
            None
        } else {
            swd_dp_register_name(read, address, self.dp_bank())
        };
        let ap_select = self
            .select
            .filter(|_| ap)
            .map(|select| ((select >> 24) as u8, (select & 0xF0) as u8 | address));
        let title = match (ap, ap_select, register) {
            (true, Some((apsel, full)), _) => format!("{direction} AP{apsel} 0x{full:02X}"),
            (true, None, _) => format!("{direction} AP 0x{address:X}"),
            (false, _, Some(name)) => format!("{direction} DP 0x{address:X} {name}"),
            (false, _, None) => format!("{direction} DP 0x{address:X}"),
        };

        let mut frame = DecodedFrame::new(
            start,
            sample,
            "request",
            if parity_ok {
                title.clone()
            } else {
                format!("{title} (PARITY ERR)")
            },
        )
        .with_field("port", json!(if ap { "AP" } else { "DP" }))
        .with_field("direction", json!(if read { "read" } else { "write" }))
        .with_field("address", json!(address))
        .with_field("register", json!(register))
        .with_field("byte", json!(byte))
        .with_field("parity", json!(parity))
        .with_field("parity_ok", json!(parity_ok));
        if let Some((apsel, full)) = ap_select {
            frame = frame
                .with_field("apsel", json!(apsel))
                .with_field("ap_address", json!(full));
        }
        if !parity_ok {
            issue(
                &mut frame,
                "integrity",
                "request_parity",
                self.window.sample(2),
                "Request parity mismatch",
            );
        }
        frame
            .fields
            .insert("turnaround_cycles".into(), json!(self.turnaround));
        frame
            .fields
            .insert("overrun_detection".into(), json!(self.overrun));
        self.samples[..8]
            .iter_mut()
            .enumerate()
            .for_each(|(i, v)| *v = self.window.sample(7 - i));
        self.inspect_phase(&mut frame, byte.into(), 8, true);
        self.pending.push(frame);
        self.tx = Some(Transaction {
            start,
            ap,
            read,
            address,
            register,
            ap_select,
            request_parity_ok: parity_ok,
            title,
            ack: None,
            data: None,
        });
        // The line changes hands: the first ACK bit is in the middle of the clock cycle
        // after the turnaround.
        self.high_run = 0; // Park belongs to the request.
        self.enter(Phase::Ack, false, self.turnaround);
        Ok(())
    }

    fn inspect_phase(&mut self, frame: &mut DecodedFrame, value: u32, count: usize, rising: bool) {
        if !rising {
            frame.fields.insert(
                "target_sample".into(),
                json!(if self.cfg.late {
                    "before_rise"
                } else {
                    "falling"
                }),
            );
            if let Some(sample) = self.target_changed.filter(|s| *s >= frame.start_sample) {
                issue(frame,"capture","target_changed",sample,"SWDIO differs between falling SWCLK and the sample before the next rise. Check target timing");
            }
        }
        if let Some(sample) = self.coincident[rising as usize].filter(|s| *s >= frame.start_sample)
        {
            issue(
                frame,
                "capture",
                "coincident_data",
                sample,
                "SWDIO changes at the sampling edge. Verify with a higher sample rate",
            );
        }
        // Keep every affected phase searchable. Repeat the explanatory
        // note only after a clean transaction or a new link reset.
        while self
            .narrow
            .front()
            .is_some_and(|p| p.0 < frame.start_sample)
        {
            self.narrow.pop_front();
        }
        if let Some(&(sample, _)) = self.narrow.front().filter(|p| p.0 <= frame.end_sample) {
            frame
                .fields
                .insert("narrow_clock_sample".into(), json!(sample));
            if self.clean_phases >= 3 {
                issue(
                    frame,
                    "capture",
                    "narrow_clock",
                    sample,
                    "One-sample SWCLK pulses. Verify timing with a higher sample rate",
                );
            }
            self.clean_phases = 0;
        } else {
            self.clean_phases = self.clean_phases.saturating_add(1);
        }
        let mut bits = Vec::new();
        if self.trace.tracing(frame.start_sample) {
            for (i, sample) in self.samples[..count].iter().enumerate() {
                let name = match count {
                    8 => [
                        "Start", "APnDP", "RnW", "A2", "A3", "Parity", "Stop", "Park",
                    ][i]
                        .to_string(),
                    3 => format!("ACK{i}"),
                    _ => format!("D{i}"),
                };
                bits.push(json!({"name":name,"sample":sample,"value":(value>>i)&1}));
            }
        }
        self.trace.attach_bits(frame, bits);
        if let Some(trace) = frame.fields.get_mut("clock_trace") {
            let pulses = self
                .narrow
                .iter()
                .take_while(|p| p.0 <= frame.end_sample)
                .map(|(sample, level)| json!({"sample":sample,"level":level}))
                .collect::<Vec<_>>();
            if !pulses.is_empty() {
                trace["pulses"] = pulses.into();
            }
        }
    }

    fn ack_done(&mut self, sample: u64, out: &mut Emitter<'_, '_>) -> Flow {
        let bits = self.acc as u8;
        let ack = Ack::from_bits(bits);
        let tx = self
            .tx
            .as_mut()
            .expect("the ACK phase belongs to a transaction");
        tx.ack = Some(ack);
        let targetsel = tx.is_targetsel();
        let read = tx.read;

        let (label, severity) = match ack {
            Ack::Ok => ("OK".to_string(), FrameSeverity::Normal),
            Ack::Wait => ("WAIT".to_string(), FrameSeverity::Warning),
            Ack::Fault => ("FAULT".to_string(), FrameSeverity::Error),
            Ack::NoReply if targetsel => (
                "ACK not driven (TARGETSEL)".to_string(),
                FrameSeverity::Normal,
            ),
            Ack::NoReply => ("No reply".to_string(), FrameSeverity::Warning),
            Ack::Invalid => (
                format!(
                    "Invalid ACK {}{}{}",
                    bits & 1,
                    (bits >> 1) & 1,
                    (bits >> 2) & 1
                ),
                FrameSeverity::Error,
            ),
        };
        let mut frame = DecodedFrame::new(self.acc_start, sample, "ack", label)
            .with_severity(severity)
            .with_field("ack", json!(ack.id()))
            .with_field("value", json!(bits));
        let diagnostic = match ack {
            Ack::Wait => Some((
                "bus",
                "wait",
                "Target requested a retry. No transfer completed",
            )),
            Ack::Fault => Some((
                "integrity",
                "fault",
                "Target returned FAULT. Check CTRL/STAT sticky flags",
            )),
            Ack::Invalid => Some((
                "integrity",
                "invalid_ack",
                "Invalid ACK encoding. Check turnaround and synchronization",
            )),
            Ack::NoReply if !targetsel => {
                Some(("bus", "no_reply", "All ACK bits high. No response observed"))
            }
            _ => None,
        };
        if let Some((kind, code, message)) = diagnostic {
            issue(&mut frame, kind, code, self.acc_start, message);
        }
        self.inspect_phase(&mut frame, bits.into(), 3, false);
        self.pending.push(frame);

        let data_follows = match ack {
            Ack::Ok => true,
            // With overrun detection the data phase is kept for every response.
            Ack::Wait | Ack::Fault => self.overrun,
            // Nothing acknowledges TARGETSEL; the host sends the data regardless.
            Ack::NoReply => targetsel || self.cfg.no_reply_data,
            Ack::Invalid => targetsel,
        };
        if data_follows {
            if read {
                // The target keeps the line: data follows the ACK directly.
                self.enter(Phase::Data, false, 0);
            } else {
                // The rest of the last ACK bit's cycle, then the turnaround.
                self.enter(Phase::Data, true, self.turnaround + 1);
            }
            return Ok(());
        }
        // The target (if there is one) holds the line for the rest of the last ACK bit's
        // cycle, and the turnaround follows: the host cannot have sent anything on those
        // clocks. After an ACK that makes no sense nothing is assumed, so that a request
        // that follows directly is not lost.
        let skip = match ack {
            Ack::Invalid => 0,
            _ => self.turnaround + 1,
        };
        self.finish_transaction(sample, skip, out)
    }

    fn data_done(&mut self, parity: u8, sample: u64, out: &mut Emitter<'_, '_>) -> Flow {
        let value = self.acc as u32;
        let parity_ok = parity == swd_data_parity(value);
        let tx = self
            .tx
            .as_mut()
            .expect("the data phase belongs to a transaction");
        // After WAIT or FAULT the data phase is only there to keep the framing: nothing
        // drives a read, and the target discards a write.
        let ignored = matches!(tx.ack, Some(Ack::Wait | Ack::Fault))
            || (tx.ack == Some(Ack::NoReply) && !tx.is_targetsel());
        tx.data = Some((value, parity_ok, ignored));
        let read = tx.read;
        let accepted =
            tx.request_parity_ok && tx.ack == Some(Ack::Ok) && parity_ok && !tx.ap && !read;
        let address = tx.address;

        let label = if ignored {
            format!("0x{value:08X} (ignored)")
        } else if parity_ok {
            format!("0x{value:08X}")
        } else {
            format!("0x{value:08X} (PARITY ERR)")
        };
        let mut frame = DecodedFrame::new(self.acc_start, self.acc_end, "data", label)
            .with_field("value", json!(value))
            .with_field("value_hex", json!(format!("0x{value:08X}")))
            .with_field("parity", json!(parity))
            .with_field("parity_ok", json!(parity_ok))
            .with_field("ignored", json!(ignored));
        if !ignored && !parity_ok {
            issue(
                &mut frame,
                "integrity",
                "data_parity",
                sample,
                "Data parity mismatch",
            );
        }
        frame.fields.insert("parity_sample".into(), json!(sample));
        self.inspect_phase(&mut frame, value, 32, !read);
        self.pending.push(frame);

        // Writes that change how the wire is read from here on.
        if accepted {
            let dp_bank = self.dp_bank();
            match (address, dp_bank) {
                (0x8, _) => self.select = Some(value),
                (0x4, 0) if self.cfg.overrun == OverrunMode::Auto => self.overrun = value & 1 != 0,
                (0x4, 1) => self.turnaround = ((value >> 8) & 0b11) + 1,
                _ => {}
            }
        }

        // After a read the line goes back to the host: the rest of the parity bit's cycle,
        // then the turnaround. Passing over exactly those clocks matters, because a stray
        // 1 from an undriven line, six idle clocks and the start bit of the next request
        // would otherwise read as a request themselves.
        let skip = if read { self.turnaround + 1 } else { 0 };
        self.finish_transaction(sample, skip, out)
    }

    /// Deliver the frames of the finished transaction together with its summary, and go
    /// back to looking for a request.
    fn finish_transaction(&mut self, end: u64, skip: u32, out: &mut Emitter<'_, '_>) -> Flow {
        let tx = self.tx.take().expect("a transaction is in progress");
        let ack = tx.ack.unwrap_or(Ack::Invalid);
        let targetsel = tx.is_targetsel();
        let data = tx.data;
        let transferred = data.filter(|(_, _, ignored)| !ignored);

        let posted_read = tx.read && (tx.ap || tx.register == Some("RDBUFF"));
        let mut label = match (ack, transferred) {
            (_, Some((value, _, _))) if posted_read => format!("{} · wire 0x{value:08X}", tx.title),
            (_, Some((value, _, _))) => format!("{} = 0x{value:08X}", tx.title),
            (Ack::Wait, None) => format!("{}: WAIT", tx.title),
            (Ack::Fault, None) => format!("{}: FAULT", tx.title),
            (Ack::NoReply, None) => format!("{}: no reply", tx.title),
            (_, None) => format!("{}: invalid ACK", tx.title),
        };
        let data_parity_bad = transferred.is_some_and(|(_, parity_ok, _)| !parity_ok);
        if !tx.request_parity_ok || data_parity_bad {
            label.push_str(" (PARITY ERR)");
        }
        let severity = if !tx.request_parity_ok || data_parity_bad {
            FrameSeverity::Error
        } else {
            match ack {
                Ack::Ok => FrameSeverity::Normal,
                Ack::NoReply if targetsel => FrameSeverity::Normal,
                Ack::Wait | Ack::NoReply => FrameSeverity::Warning,
                Ack::Fault | Ack::Invalid => FrameSeverity::Error,
            }
        };

        let mut frame = DecodedFrame::new(tx.start, end, "transaction", label)
            .with_row(1)
            .with_severity(severity)
            .with_field("port", json!(if tx.ap { "AP" } else { "DP" }))
            .with_field("direction", json!(if tx.read { "read" } else { "write" }))
            .with_field("address", json!(tx.address))
            .with_field("register", json!(tx.register))
            .with_field("ack", json!(ack.id()))
            .with_field("request_parity_ok", json!(tx.request_parity_ok));
        if let Some((apsel, full)) = tx.ap_select {
            frame = frame
                .with_field("apsel", json!(apsel))
                .with_field("ap_address", json!(full));
        }
        match data {
            Some((value, parity_ok, false)) => {
                frame = frame
                    .with_field("value", json!(value))
                    .with_field("value_hex", json!(format!("0x{value:08X}")))
                    .with_field("data_parity_ok", json!(parity_ok));
            }
            Some((value, _, true)) => {
                frame = frame.with_field("ignored_value", json!(value));
            }
            None => {}
        }
        // An AP read initiates a new access while returning the preceding
        // result. Only associate values with requests seen in this range.
        // A read parity failure affects the returned bits, not whether
        // the target accepted the request. RESEND repeats that same result.
        if (posted_read || tx.register == Some("RESEND")) && transferred.is_some() {
            let source = if !tx.request_parity_ok {
                None
            } else if posted_read {
                self.posted.take()
            } else {
                self.resend.clone()
            };
            self.resend = source.clone();
            let source = source.unwrap_or(json!("unknown"));
            if let Some(data) = self.pending.last_mut() {
                data.fields.insert("read_source".into(), source.clone());
            }
            frame.fields.insert("read_source".into(), source);
        }
        if !tx.request_parity_ok || !matches!(ack, Ack::Ok | Ack::Wait) {
            self.posted = None;
            self.resend = None;
        } else if ack == Ack::Ok {
            if posted_read {
                if tx.ap {
                    let mut origin = json!({"sample":tx.start,"address":tx.address});
                    if let Some((apsel, address)) = tx.ap_select {
                        origin["apsel"] = json!(apsel);
                        origin["ap_address"] = json!(address);
                    }
                    self.posted = Some(origin);
                }
            } else if !tx.read {
                self.posted = None;
            }
        }
        if let Some((value, true, false)) = data.filter(|_| tx.request_parity_ok && ack == Ack::Ok)
        {
            let idr = frame
                .fields
                .get("read_source")
                .is_some_and(|s| s["ap_address"] == 0xfc);
            let register = if idr { Some("IDR") } else { tx.register };
            if let Some(fields) = register_fields(register, value, tx.read) {
                frame.fields.insert("register_fields".into(), fields);
                if idr {
                    frame.fields.insert("result_register".into(), json!("IDR"));
                }
            }
        }
        if targetsel && !data_parity_bad && transferred.is_some() {
            self.reset_context();
        }
        let request = &self.pending[0];
        frame.fields.insert(
            "turnaround_cycles".into(),
            request.fields["turnaround_cycles"].clone(),
        );
        frame
            .fields
            .insert("ack_sample".into(), json!(self.pending[1].start_sample));
        let mut issues = Vec::new();
        for phase in &self.pending {
            if let Some(list) = phase.fields.get("issues").and_then(|v| v.as_array()) {
                issues.extend_from_slice(list);
                frame.severity = crate::clocked::strongest(frame.severity, phase.severity);
            }
        }
        if !issues.is_empty() {
            frame.fields.insert("issues".into(), json!(issues));
        }
        self.pending.push(frame);
        self.flush_pending(out)?;
        self.enter_idle(skip);
        Ok(())
    }

    /// Deliver whatever has been decoded of the transaction in progress.
    fn flush_pending(&mut self, out: &mut Emitter<'_, '_>) -> Flow {
        self.tx = None;
        // Frames are ordered by start sample, then row.
        self.pending
            .sort_by_key(|frame| (frame.start_sample, frame.row));
        for frame in self.pending.drain(..) {
            out.emit(frame)?;
        }
        Ok(())
    }
}

fn swd_transactions(
    capture: &CaptureStore,
    cfg: &SwdConfig,
    trace: TraceBudget,
    clk: &mut EdgeCursor<'_>,
    out: &mut Emitter<'_, '_>,
) -> Flow {
    let mut swd = Swd::new(cfg, trace);
    // A range that starts with SWCLK high starts inside a clock cycle whose rising edge is
    // not in it. The host only changes SWDIO while SWCLK is low, so the level at the start
    // of the range is the bit that edge carried, and it is counted as one. Without this a
    // capture that begins on the first clock of a 50-clock line reset would show 49.
    let start = clk.scan_position();
    let starts_on_edge = clk.peek()?.is_some_and(|edge| edge.sample == start);
    if !starts_on_edge && start < clk.end() && capture.sample_at(cfg.clk_ch, start)? == 1 {
        let dio = capture.sample_at(cfg.dio_ch, start)?;
        swd.edge(
            WireEdge {
                rising: true,
                dio,
                sample: start,
                changed: false,
                narrow: None,
                target_changed: false,
            },
            out,
        )?;
    }
    let mut last = None;
    while let Some(edge) = clk.next_edge()? {
        out.checkpoint(edge.sample)?;
        let rising = edge.level == 1;
        let mut sample = edge.sample;
        let mut dio = capture.sample_at(cfg.dio_ch, sample)?;
        let mut target_changed = false;
        if !rising {
            if let Some(next) = clk.peek()? {
                let late = next.sample - 1;
                let late_dio = capture.sample_at(cfg.dio_ch, late)?;
                target_changed = dio != late_dio;
                if cfg.late {
                    sample = late;
                    dio = late_dio;
                }
            }
        }
        let changed = sample > start && capture.sample_at(cfg.dio_ch, sample - 1)? != dio;
        swd.edge(
            WireEdge {
                rising,
                dio,
                sample,
                changed,
                target_changed,
                narrow: last.filter(|prev| *prev + 1 == edge.sample),
            },
            out,
        )?;
        last = Some(edge.sample);
    }
    swd.resolve_high_run(swd.last_high.saturating_add(1), out)?;
    swd.interrupted("range_end", clk.end().saturating_sub(1));
    swd.flush_pending(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_bit_window_reads_least_significant_bit_first() {
        let mut window = BitWindow::new();
        assert_eq!(window.byte(), None);
        // 0xA5 (read DPIDR), least significant bit first.
        for (i, bit) in [1u8, 0, 1, 0, 0, 1, 0, 1].into_iter().enumerate() {
            window.push(bit, 100 + i as u64);
        }
        assert_eq!(window.byte(), Some(0xA5));
        assert_eq!(window.word16(), None);
        assert_eq!(window.sample(0), 107);
        assert_eq!(window.sample(7), 100);

        for i in 0..16u64 {
            window.push(((SWD_JTAG_TO_SWD_SEQUENCE >> i) & 1) as u8, 200 + i);
        }
        assert_eq!(window.word16(), Some(SWD_JTAG_TO_SWD_SEQUENCE));
        assert_eq!(window.byte(), Some(0xE7));
        assert_eq!(window.sample(15), 200);
        assert_eq!(window.sample(0), 215);

        window.clear();
        assert_eq!(window.byte(), None);
    }

    #[test]
    fn ack_bits_are_named() {
        assert_eq!(Ack::from_bits(0b001), Ack::Ok);
        assert_eq!(Ack::from_bits(0b010), Ack::Wait);
        assert_eq!(Ack::from_bits(0b100), Ack::Fault);
        assert_eq!(Ack::from_bits(0b111), Ack::NoReply);
        for other in [0b000, 0b011, 0b101, 0b110] {
            assert_eq!(Ack::from_bits(other), Ack::Invalid);
        }
    }
}
