//! SWD decoder on synthetic signals: known answers for both parity bits, and the paths that
//! the real captures in the golden corpus do not cover (parity errors, invalid ACKs, reads
//! with an ignored data phase, turnaround lengths other than one, TARGETSEL, register banks,
//! `strict_start`, ranges that start or end inside something).
//!
//! The waveform builder below follows the wire protocol of ADIv5.2 section B4 and shares
//! nothing with the decoder: it knows which side drives the line during which half clock
//! cycle, and the decoder has to find the bits again.

use bus_badger_core::{CaptureStore, DecodedFrame, FrameSeverity};
use bus_badger_decoders::swd::{
    swd_data_parity, swd_dp_register_name, swd_request_parity, SWD_JTAG_TO_SWD_SEQUENCE,
    SWD_LINE_RESET_MIN_CLOCKS, SWD_SWD_TO_JTAG_SEQUENCE,
};
use bus_badger_decoders::{default_registry, DecodeRequest, DecoderError};
use serde_json::{json, Value};

/// Samples per half clock period.
const HALF: u64 = 3;
const CYCLE: u64 = 2 * HALF;
/// Samples before the first clock cycle (SWCLK low, SWDIO low).
const LEAD: u64 = 10;

const OK: [u8; 3] = [1, 0, 0];
const WAIT: [u8; 3] = [0, 1, 0];
const FAULT: [u8; 3] = [0, 0, 1];

/// Parity of a data word, computed bit by bit (the decoder counts ones).
fn data_parity(value: u32) -> u8 {
    (0..32).fold(0u8, |p, i| p ^ ((value >> i) & 1) as u8)
}

/// The eight request bits in the order they are sent.
fn request_bits(ap: bool, read: bool, addr: u8) -> [u8; 8] {
    let a2 = (addr >> 2) & 1;
    let a3 = (addr >> 3) & 1;
    let parity = u8::from(ap) ^ u8::from(read) ^ a2 ^ a3;
    [1, u8::from(ap), u8::from(read), a2, a3, parity, 0, 1]
}

/// SWDIO, one level per half clock cycle. Every clock cycle is a low half followed by a
/// high half, so the rising edge is in its middle.
///
/// * The host changes the line on a falling edge: a host bit fills one clock cycle.
/// * The target changes the line on a rising edge: a target bit fills the high half of one
///   cycle and the low half of the next.
/// * While nobody drives the line it is pulled high.
struct Wave {
    halves: Vec<u8>,
    /// Turnaround length in clock cycles.
    turnaround: usize,
}

impl Wave {
    fn new() -> Self {
        Self {
            halves: Vec::new(),
            turnaround: 1,
        }
    }

    /// The clock cycle the next host bit goes into.
    fn cycle(&self) -> u64 {
        assert!(self.halves.len().is_multiple_of(2), "the host starts on a falling edge");
        (self.halves.len() / 2) as u64
    }

    /// Host bits; returns the clock cycle of the first.
    fn host(&mut self, bits: &[u8]) -> u64 {
        let first = self.cycle();
        for bit in bits {
            self.halves.extend([*bit, *bit]);
        }
        first
    }

    fn idle(&mut self, cycles: usize) -> u64 {
        self.host(&vec![0; cycles])
    }

    fn ones(&mut self, cycles: usize) -> u64 {
        self.host(&vec![1; cycles])
    }

    /// A 16-bit sequence, least significant bit first.
    fn word16(&mut self, word: u16) -> u64 {
        let bits: Vec<u8> = (0..16).map(|i| ((word >> i) & 1) as u8).collect();
        self.host(&bits)
    }

    fn undriven(&mut self, halves: usize) {
        self.halves.extend(std::iter::repeat_n(1, halves));
    }

    fn target(&mut self, bits: &[u8]) {
        assert!(self.halves.len() % 2 == 1, "the target starts on a rising edge");
        for bit in bits {
            self.halves.extend([*bit, *bit]);
        }
    }

    fn request(&mut self, ap: bool, read: bool, addr: u8) -> u64 {
        self.host(&request_bits(ap, read, addr))
    }

    /// Turnaround, then the three ACK bits from the target.
    fn ack(&mut self, ack: [u8; 3]) {
        self.undriven(2 * self.turnaround - 1);
        self.target(&ack);
    }

    /// Nobody answers: the line stays high through the turnaround and the ACK.
    fn no_ack(&mut self) {
        self.undriven(2 * self.turnaround - 1 + 6);
    }

    /// The line goes back to the host: the rest of the target's last bit, then the turnaround.
    fn back_to_host(&mut self) {
        self.undriven(1 + 2 * self.turnaround);
    }

    fn read_data(&mut self, value: u32, parity: u8) {
        let mut bits: Vec<u8> = (0..32).map(|i| ((value >> i) & 1) as u8).collect();
        bits.push(parity);
        self.target(&bits);
        self.back_to_host();
    }

    fn write_data(&mut self, value: u32, parity: u8) {
        self.back_to_host();
        let mut bits: Vec<u8> = (0..32).map(|i| ((value >> i) & 1) as u8).collect();
        bits.push(parity);
        self.host(&bits);
    }

    /// A complete read acknowledged with OK; returns the clock cycle of its start bit.
    fn read(&mut self, ap: bool, addr: u8, value: u32) -> u64 {
        let first = self.request(ap, true, addr);
        self.ack(OK);
        self.read_data(value, data_parity(value));
        first
    }

    /// A complete write acknowledged with OK; returns the clock cycle of its start bit.
    fn write(&mut self, ap: bool, addr: u8, value: u32) -> u64 {
        let first = self.request(ap, false, addr);
        self.ack(OK);
        self.write_data(value, data_parity(value));
        first
    }

    /// A request answered with WAIT or FAULT and no data phase.
    fn refused(&mut self, ap: bool, read: bool, addr: u8, ack: [u8; 3]) -> u64 {
        let first = self.request(ap, read, addr);
        self.ack(ack);
        self.back_to_host();
        first
    }

    /// SWCLK on D0, SWDIO on D1.
    fn build(&self) -> CaptureStore {
        assert!(self.halves.len().is_multiple_of(2));
        let cycles = (self.halves.len() / 2) as u64;
        let total = LEAD + cycles * CYCLE + LEAD;
        let mut store = CaptureStore::with_default_channels(1_000_000, 2).unwrap();
        store.fill_range(0, 0, total, false).unwrap();
        store.fill_range(1, 0, total, false).unwrap();
        for (i, level) in self.halves.iter().enumerate() {
            let t0 = LEAD + i as u64 * HALF;
            if i % 2 == 1 {
                store.fill_range(0, t0, t0 + HALF, true).unwrap();
            }
            if *level == 1 {
                store.fill_range(1, t0, t0 + HALF, true).unwrap();
            }
        }
        store
    }
}

/// Sample of the rising edge of clock cycle `n` (where host bits are sampled).
fn rise(n: u64) -> u64 {
    LEAD + n * CYCLE + HALF
}

/// Sample of the falling edge at the start of clock cycle `n` (where target bits are sampled).
fn fall(n: u64) -> u64 {
    LEAD + n * CYCLE
}

fn request(options: &[(&str, Value)]) -> DecodeRequest {
    let mut request = DecodeRequest::new().with_channel("swclk", 0).with_channel("swdio", 1);
    for (id, value) in options {
        request = request.with_option(*id, value.clone());
    }
    request
}

fn decode(store: &CaptureStore, options: &[(&str, Value)]) -> Vec<DecodedFrame> {
    default_registry().decode("swd", store, &request(options)).unwrap()
}

fn of_type<'a>(frames: &'a [DecodedFrame], frame_type: &str) -> Vec<&'a DecodedFrame> {
    frames.iter().filter(|f| f.frame_type == frame_type).collect()
}

fn labels<'a>(frames: &[&'a DecodedFrame]) -> Vec<&'a str> {
    frames.iter().map(|f| f.label.as_str()).collect()
}

fn types(frames: &[DecodedFrame]) -> Vec<&str> {
    frames.iter().map(|f| f.frame_type.as_str()).collect()
}

// ---------------------------------------------------------------------------------------------
// Known answers
// ---------------------------------------------------------------------------------------------

#[test]
fn request_parity_known_answers() {
    // (APnDP, RnW, address, parity): the parity bit makes the number of ones among APnDP,
    // RnW, A2 and A3 even. Written out by hand.
    let table: [(bool, bool, u8, u8); 16] = [
        (false, false, 0x0, 0),
        (false, false, 0x4, 1),
        (false, false, 0x8, 1),
        (false, false, 0xC, 0),
        (false, true, 0x0, 1),
        (false, true, 0x4, 0),
        (false, true, 0x8, 0),
        (false, true, 0xC, 1),
        (true, false, 0x0, 1),
        (true, false, 0x4, 0),
        (true, false, 0x8, 0),
        (true, false, 0xC, 1),
        (true, true, 0x0, 0),
        (true, true, 0x4, 1),
        (true, true, 0x8, 1),
        (true, true, 0xC, 0),
    ];
    for (ap, read, addr, parity) in table {
        assert_eq!(swd_request_parity(ap, read, addr), parity, "ap={ap} read={read} addr={addr:#x}");
        assert_eq!(request_bits(ap, read, addr)[5], parity, "the test's own generator");
    }
}

#[test]
fn request_bytes_every_debugger_uses_are_decoded() {
    // The request bytes as debug probe firmware writes them (least significant bit first on
    // the wire), with the register each one addresses.
    let known: [(u8, &str); 10] = [
        (0xA5, "R DP 0x0 DPIDR"),
        (0x81, "W DP 0x0 ABORT"),
        (0x8D, "R DP 0x4 CTRL/STAT"),
        (0xA9, "W DP 0x4 CTRL/STAT"),
        (0x95, "R DP 0x8 RESEND"),
        (0xB1, "W DP 0x8 SELECT"),
        (0xBD, "R DP 0xC RDBUFF"),
        (0x99, "W DP 0xC TARGETSEL"),
        (0x87, "R AP 0x0"),
        (0xA3, "W AP 0x0"),
    ];
    for (byte, label) in known {
        let mut wave = Wave::new();
        wave.idle(2);
        let bits: Vec<u8> = (0..8).map(|i| (byte >> i) & 1).collect();
        let first = wave.host(&bits);
        wave.ack(WAIT);
        wave.back_to_host();
        wave.idle(2);
        let frames = decode(&wave.build(), &[]);
        let requests = of_type(&frames, "request");
        assert_eq!(labels(&requests), [label], "{byte:#04X}");
        let request = requests[0];
        assert_eq!(request.fields["byte"], json!(byte));
        assert_eq!(request.fields["parity_ok"], json!(true), "{byte:#04X}");
        assert_eq!(request.severity, FrameSeverity::Normal);
        assert_eq!((request.start_sample, request.end_sample), (rise(first), rise(first + 7)));
    }
}

#[test]
fn data_parity_known_answers() {
    // Written out by hand: 1 when the word has an odd number of ones.
    let table: [(u32, u8); 10] = [
        (0x0000_0000, 0),
        (0x0000_0001, 1),
        (0x8000_0000, 1),
        (0xFFFF_FFFF, 0),
        (0x7FFF_FFFF, 1),
        (0x0BB1_1477, 1), // 3 + 4 + 2 + 6 = 15 ones (the nRF51822 DPIDR of the real captures)
        (0x2BA0_1477, 0), // 4 + 2 + 2 + 6 = 14 ones (a Cortex-M3/M4 DPIDR)
        (0xABBA_BEEB, 0), // 5 + 5 + 6 + 6 = 22 ones
        (0x1234_5678, 1), // 1 + 1 + 1 + 1 + 2 + 2 + 3 + 1 ... = 13 ones
        (0x5000_0001, 1),
    ];
    for (value, parity) in table {
        assert_eq!(swd_data_parity(value), parity, "{value:#010X}");
        assert_eq!(data_parity(value), parity, "the test's own generator, {value:#010X}");
    }
    // And against the bit-by-bit computation over a spread of words.
    let mut word = 0x1234_5678u32;
    for _ in 0..2000 {
        word = word.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        assert_eq!(swd_data_parity(word), data_parity(word), "{word:#010X}");
    }
}

#[test]
fn the_parity_bit_on_the_wire_is_checked_for_reads_and_writes() {
    for (value, parity) in [(0x0BB1_1477u32, 1u8), (0x2BA0_1477, 0), (0xFFFF_FFFF, 0)] {
        for read in [true, false] {
            for wrong in [false, true] {
                let sent = parity ^ u8::from(wrong);
                let mut wave = Wave::new();
                wave.idle(2);
                wave.request(false, read, 0x4);
                wave.ack(OK);
                if read {
                    wave.read_data(value, sent);
                } else {
                    wave.write_data(value, sent);
                }
                wave.idle(2);
                let frames = decode(&wave.build(), &[]);
                let what = format!("{value:#010X} read={read} wrong={wrong}");

                let data = of_type(&frames, "data");
                assert_eq!(data.len(), 1, "{what}");
                assert_eq!(data[0].fields["value"], json!(value), "{what}");
                assert_eq!(data[0].fields["parity"], json!(sent), "{what}");
                assert_eq!(data[0].fields["parity_ok"], json!(!wrong), "{what}");
                assert_eq!(data[0].fields["ignored"], json!(false), "{what}");
                let transaction = of_type(&frames, "transaction")[0];
                assert_eq!(transaction.fields["data_parity_ok"], json!(!wrong), "{what}");
                assert_eq!(transaction.fields["value"], json!(value), "{what}");
                if wrong {
                    assert_eq!(data[0].severity, FrameSeverity::Error, "{what}");
                    assert_eq!(data[0].label, format!("0x{value:08X} (PARITY ERR)"));
                    assert_eq!(transaction.severity, FrameSeverity::Error, "{what}");
                    assert!(transaction.label.ends_with("(PARITY ERR)"), "{}", transaction.label);
                } else {
                    assert_eq!(data[0].severity, FrameSeverity::Normal, "{what}");
                    assert_eq!(data[0].label, format!("0x{value:08X}"));
                    assert_eq!(transaction.severity, FrameSeverity::Normal, "{what}");
                }
            }
        }
    }
}

#[test]
fn dp_register_names_follow_adiv5_2() {
    // (read, address, DPBANKSEL) -> name, from ADIv5.2 table B2-1.
    assert_eq!(swd_dp_register_name(true, 0x0, 0), Some("DPIDR"));
    assert_eq!(swd_dp_register_name(true, 0x0, 3), Some("DPIDR"));
    assert_eq!(swd_dp_register_name(false, 0x0, 0), Some("ABORT"));
    assert_eq!(swd_dp_register_name(true, 0x4, 0), Some("CTRL/STAT"));
    assert_eq!(swd_dp_register_name(false, 0x4, 0), Some("CTRL/STAT"));
    assert_eq!(swd_dp_register_name(true, 0x4, 1), Some("DLCR"));
    assert_eq!(swd_dp_register_name(false, 0x4, 1), Some("DLCR"));
    assert_eq!(swd_dp_register_name(true, 0x4, 2), Some("TARGETID"));
    assert_eq!(swd_dp_register_name(true, 0x4, 3), Some("DLPIDR"));
    assert_eq!(swd_dp_register_name(true, 0x4, 4), Some("EVENTSTAT"));
    assert_eq!(swd_dp_register_name(false, 0x4, 2), None, "read-only");
    assert_eq!(swd_dp_register_name(true, 0x4, 5), None);
    assert_eq!(swd_dp_register_name(true, 0x8, 0), Some("RESEND"));
    assert_eq!(swd_dp_register_name(false, 0x8, 7), Some("SELECT"));
    assert_eq!(swd_dp_register_name(true, 0xC, 0), Some("RDBUFF"));
    assert_eq!(swd_dp_register_name(false, 0xC, 0), Some("TARGETSEL"));
}

// ---------------------------------------------------------------------------------------------
// Transactions
// ---------------------------------------------------------------------------------------------

#[test]
fn connect_sequence_read_and_write_with_positions() {
    let mut wave = Wave::new();
    wave.idle(2);
    let reset1 = wave.ones(50);
    let select = wave.word16(SWD_JTAG_TO_SWD_SEQUENCE);
    let reset2 = wave.ones(60);
    wave.idle(2);
    let read = wave.read(false, 0x0, 0x2BA0_1477);
    let write = wave.write(false, 0x4, 0x5000_0000);
    wave.idle(3);
    let frames = decode(&wave.build(), &[]);

    let seen: Vec<(&str, u64, u64, u8, &str)> = frames
        .iter()
        .map(|f| (f.frame_type.as_str(), f.start_sample, f.end_sample, f.row, f.label.as_str()))
        .collect();
    assert_eq!(
        seen,
        [
            // From the first clock with SWDIO high to the first clock with SWDIO low.
            ("line_reset", rise(reset1), rise(select), 0, "Line reset (50 clocks)"),
            ("jtag_to_swd", rise(select), rise(select + 15), 0, "JTAG-to-SWD (0xE79E)"),
            // The three 1 bits that end the select sequence are not part of the reset.
            ("line_reset", rise(reset2), rise(reset2 + 60), 0, "Line reset (60 clocks)"),
            // Read: request on rising edges; then one turnaround cycle; ACK, data and parity
            // on falling edges.
            ("request", rise(read), rise(read + 7), 0, "R DP 0x0 DPIDR"),
            ("transaction", rise(read), fall(read + 44), 1, "R DP 0x0 DPIDR = 0x2BA01477"),
            ("ack", fall(read + 9), fall(read + 11), 0, "OK"),
            ("data", fall(read + 12), fall(read + 43), 0, "0x2BA01477"),
            // Write: after the ACK the line turns around again, and the data is back on
            // rising edges. The next request may follow the parity bit directly.
            ("request", rise(write), rise(write + 7), 0, "W DP 0x4 CTRL/STAT"),
            ("transaction", rise(write), rise(write + 45), 1, "W DP 0x4 CTRL/STAT = 0x50000000"),
            ("ack", fall(write + 9), fall(write + 11), 0, "OK"),
            ("data", rise(write + 13), rise(write + 44), 0, "0x50000000"),
        ]
    );
    assert_eq!(write, read + 46, "a read takes 46 clock cycles with a one-cycle turnaround");
    assert!(frames.iter().all(|f| f.severity == FrameSeverity::Normal));

    assert_eq!(frames[0].fields["clocks"], json!(50));
    assert_eq!(frames[1].fields["value"], json!(0xE79E));

    let request = &frames[3];
    assert_eq!(request.fields["port"], json!("DP"));
    assert_eq!(request.fields["direction"], json!("read"));
    assert_eq!(request.fields["address"], json!(0));
    assert_eq!(request.fields["register"], json!("DPIDR"));
    assert_eq!(request.fields["byte"], json!(0xA5));
    assert_eq!(request.fields["parity"], json!(1));
    assert_eq!(request.fields["parity_ok"], json!(true));

    let transaction = &frames[4];
    assert_eq!(transaction.fields["port"], json!("DP"));
    assert_eq!(transaction.fields["direction"], json!("read"));
    assert_eq!(transaction.fields["address"], json!(0));
    assert_eq!(transaction.fields["register"], json!("DPIDR"));
    assert_eq!(transaction.fields["ack"], json!("OK"));
    assert_eq!(transaction.fields["value"], json!(0x2BA0_1477u32));
    assert_eq!(transaction.fields["value_hex"], json!("0x2BA01477"));
    assert_eq!(transaction.fields["request_parity_ok"], json!(true));
    assert_eq!(transaction.fields["data_parity_ok"], json!(true));

    assert_eq!(frames[5].fields["ack"], json!("OK"));
    assert_eq!(frames[5].fields["value"], json!(0b001));
    assert_eq!(frames[6].fields["value_hex"], json!("0x2BA01477"));
    assert_eq!(frames[8].fields["direction"], json!("write"));
}

#[test]
fn a_line_reset_needs_fifty_clocks() {
    assert_eq!(SWD_LINE_RESET_MIN_CLOCKS, 50);
    for (clocks, expected) in [(49usize, 0usize), (50, 1), (51, 1), (200, 1)] {
        let mut wave = Wave::new();
        wave.idle(4);
        wave.ones(clocks);
        wave.idle(12);
        let frames = decode(&wave.build(), &[]);
        let resets = of_type(&frames, "line_reset");
        assert_eq!(resets.len(), expected, "{clocks} clocks");
        if expected == 1 {
            assert_eq!(resets[0].fields["clocks"], json!(clocks));
            assert_eq!((resets[0].start_sample, resets[0].end_sample), (rise(4), rise(4 + clocks as u64)));
        }
        assert_eq!(frames.len(), expected, "nothing else: {frames:?}");
    }
}

#[test]
fn swd_to_jtag_sequence_is_recognised() {
    let mut wave = Wave::new();
    wave.idle(2);
    wave.ones(50);
    let select = wave.word16(SWD_SWD_TO_JTAG_SEQUENCE);
    let reset2 = wave.ones(55);
    wave.idle(4);
    let frames = decode(&wave.build(), &[]);
    assert_eq!(types(&frames), ["line_reset", "swd_to_jtag", "line_reset"]);
    assert_eq!(frames[1].label, "SWD-to-JTAG (0xE73C)");
    assert_eq!(frames[1].fields["value"], json!(0xE73C));
    assert_eq!((frames[1].start_sample, frames[1].end_sample), (rise(select), rise(select + 15)));
    assert_eq!(frames[2].start_sample, rise(reset2));
    assert_eq!(frames[2].fields["clocks"], json!(55));
}

#[test]
fn wait_fault_no_reply_and_invalid_acks() {
    let mut wave = Wave::new();
    wave.idle(2);
    let waited = wave.refused(true, true, 0xC, WAIT);
    let retried = wave.read(true, 0xC, 0x1111_2222);
    let faulted = wave.refused(true, false, 0x4, FAULT);
    wave.idle(1);
    // Nobody answers, and the host goes on after the turnaround.
    let silent = wave.request(false, true, 0x0);
    wave.no_ack();
    wave.back_to_host();
    wave.idle(2);
    // An ACK with two bits set.
    let garbled = wave.refused(false, true, 0x4, [1, 1, 0]);
    wave.idle(2);
    // An ACK with no bit set.
    let dead = wave.refused(false, true, 0x4, [0, 0, 0]);
    wave.idle(2);
    let after = wave.write(false, 0x0, 0x0000_001E);
    wave.idle(2);
    let frames = decode(&wave.build(), &[]);

    let transactions = of_type(&frames, "transaction");
    let seen: Vec<(u64, u64, &str, FrameSeverity)> = transactions
        .iter()
        .map(|f| (f.start_sample, f.end_sample, f.label.as_str(), f.severity))
        .collect();
    assert_eq!(
        seen,
        [
            // Without a data phase the transaction ends with the last ACK bit.
            (rise(waited), fall(waited + 11), "R AP 0xC: WAIT", FrameSeverity::Warning),
            (rise(retried), fall(retried + 44), "R AP 0xC · wire 0x11112222", FrameSeverity::Normal),
            (rise(faulted), fall(faulted + 11), "W AP 0x4: FAULT", FrameSeverity::Error),
            (rise(silent), fall(silent + 11), "R DP 0x0 DPIDR: no reply", FrameSeverity::Warning),
            (rise(garbled), fall(garbled + 11), "R DP 0x4 CTRL/STAT: invalid ACK", FrameSeverity::Error),
            (rise(dead), fall(dead + 11), "R DP 0x4 CTRL/STAT: invalid ACK", FrameSeverity::Error),
            (rise(after), rise(after + 45), "W DP 0x0 ABORT = 0x0000001E", FrameSeverity::Normal),
        ]
    );
    assert_eq!(retried, waited + 13, "the retry follows the turnaround directly");
    let acks: Vec<&str> = transactions.iter().map(|f| f.fields["ack"].as_str().unwrap()).collect();
    assert_eq!(acks, ["WAIT", "OK", "FAULT", "NO_REPLY", "INVALID", "INVALID", "OK"]);
    for transaction in &transactions {
        let has_value = transaction.fields.contains_key("value");
        assert_eq!(has_value, transaction.fields["ack"] == "OK", "{transaction:?}");
        assert!(!transaction.fields.contains_key("ignored_value"));
    }

    let acks = of_type(&frames, "ack");
    let seen: Vec<(&str, u64, FrameSeverity)> = acks
        .iter()
        .map(|f| (f.label.as_str(), f.fields["value"].as_u64().unwrap(), f.severity))
        .collect();
    assert_eq!(
        seen,
        [
            ("WAIT", 0b010, FrameSeverity::Warning),
            ("OK", 0b001, FrameSeverity::Normal),
            ("FAULT", 0b100, FrameSeverity::Error),
            ("No reply", 0b111, FrameSeverity::Warning),
            ("Invalid ACK 110", 0b011, FrameSeverity::Error),
            ("Invalid ACK 000", 0b000, FrameSeverity::Error),
            ("OK", 0b001, FrameSeverity::Normal),
        ]
    );
    assert_eq!(of_type(&frames, "data").len(), 2, "only the two OK transactions have data");
    assert_eq!(of_type(&frames, "request").len(), 7);
}

#[test]
fn a_request_with_a_wrong_parity_bit_is_flagged() {
    let mut wave = Wave::new();
    wave.idle(2);
    let mut bits = request_bits(false, true, 0x4);
    bits[5] ^= 1;
    let first = wave.host(&bits);
    // The target does not answer a request it cannot trust.
    wave.no_ack();
    wave.back_to_host();
    wave.idle(2);
    let good = wave.read(false, 0x4, 0xF000_0040);
    wave.idle(2);
    let frames = decode(&wave.build(), &[]);

    let requests = of_type(&frames, "request");
    assert_eq!(labels(&requests), ["R DP 0x4 CTRL/STAT (PARITY ERR)", "R DP 0x4 CTRL/STAT"]);
    assert_eq!(requests[0].severity, FrameSeverity::Error);
    assert_eq!(requests[0].fields["parity_ok"], json!(false));
    assert_eq!(requests[0].fields["parity"], json!(1));
    assert_eq!(requests[0].start_sample, rise(first));
    assert_eq!(requests[1].severity, FrameSeverity::Normal);

    let transactions = of_type(&frames, "transaction");
    assert_eq!(
        labels(&transactions),
        ["R DP 0x4 CTRL/STAT: no reply (PARITY ERR)", "R DP 0x4 CTRL/STAT = 0xF0000040"]
    );
    assert_eq!(transactions[0].severity, FrameSeverity::Error);
    assert_eq!(transactions[0].fields["request_parity_ok"], json!(false));
    assert_eq!(transactions[1].start_sample, rise(good));
}

#[test]
fn the_turnaround_after_a_read_is_not_taken_for_a_start_bit() {
    // After a read nobody drives the line for the turnaround, so it reads high there. That
    // 1, six idle clocks and the start bit of the next request have the shape of a request
    // (1 ...... 0 1); the next request must still be found where it is.
    let mut wave = Wave::new();
    wave.idle(2);
    wave.read(false, 0x0, 0x2BA0_1477);
    wave.idle(6);
    let second = wave.read(true, 0xC, 0x0000_0001);
    wave.idle(2);
    let frames = decode(&wave.build(), &[]);
    let transactions = of_type(&frames, "transaction");
    assert_eq!(labels(&transactions), ["R DP 0x0 DPIDR = 0x2BA01477", "R AP 0xC · wire 0x00000001"]);
    assert_eq!(transactions[1].start_sample, rise(second));
}

// ---------------------------------------------------------------------------------------------
// Debug port state followed from the traffic
// ---------------------------------------------------------------------------------------------

#[test]
fn select_chooses_the_dp_register_and_names_the_access_port_register() {
    let mut wave = Wave::new();
    wave.idle(2);
    wave.read(false, 0x4, 0xF000_0040);
    wave.read(true, 0xC, 1);
    for bank in 1..=5u32 {
        // APSEL 1, APBANKSEL 0xF, DPBANKSEL `bank`.
        wave.write(false, 0x8, 0x0100_00F0 | bank);
        wave.read(false, 0x4, bank);
        wave.read(true, 0xC, bank);
    }
    wave.idle(2);
    let frames = decode(&wave.build(), &[]);

    let requests = of_type(&frames, "request");
    assert_eq!(
        labels(&requests),
        [
            // Before any write to SELECT: bank 0 is assumed, and the access port is unknown.
            "R DP 0x4 CTRL/STAT",
            "R AP 0xC",
            "W DP 0x8 SELECT",
            "R DP 0x4 DLCR",
            "R AP1 0xFC",
            "W DP 0x8 SELECT",
            "R DP 0x4 TARGETID",
            "R AP1 0xFC",
            "W DP 0x8 SELECT",
            "R DP 0x4 DLPIDR",
            "R AP1 0xFC",
            "W DP 0x8 SELECT",
            "R DP 0x4 EVENTSTAT",
            "R AP1 0xFC",
            "W DP 0x8 SELECT",
            // Bank 5 has no register at 0x4.
            "R DP 0x4",
            "R AP1 0xFC",
        ]
    );
    assert!(!requests[1].fields.contains_key("apsel"));
    assert_eq!(requests[1].fields["register"], Value::Null);
    assert_eq!(requests[4].fields["apsel"], json!(1));
    assert_eq!(requests[4].fields["ap_address"], json!(0xFC));
    assert_eq!(requests[4].fields["address"], json!(0xC));
    assert_eq!(requests[15].fields["register"], Value::Null);

    let transactions = of_type(&frames, "transaction");
    assert_eq!(transactions[4].label, "R AP1 0xFC · wire 0x00000001");
    assert_eq!(transactions[4].fields["apsel"], json!(1));
    assert_eq!(transactions[4].fields["ap_address"], json!(0xFC));
    assert_eq!(transactions[3].fields["register"], json!("DLCR"));
}

#[test]
fn overrun_detection_is_followed_from_ctrl_stat() {
    let mut wave = Wave::new();
    wave.idle(2);
    // ORUNDETECT on: from here on WAIT and FAULT are followed by a data phase.
    wave.write(false, 0x4, 0x5000_0001);
    // A read that has to wait: nobody drives the 33 clocks of the data phase.
    let waited_read = wave.request(true, true, 0xC);
    wave.ack(WAIT);
    wave.undriven(66);
    wave.back_to_host();
    // A write that faults: the host still sends the word.
    let faulted_write = wave.request(true, false, 0x4);
    wave.ack(FAULT);
    wave.write_data(0x1234_5678, data_parity(0x1234_5678));
    // ORUNDETECT off again.
    let off = wave.write(false, 0x4, 0x5000_0000);
    let waited_plain = wave.refused(true, true, 0xC, WAIT);
    let last = wave.read(true, 0xC, 0xCAFE_F00D);
    wave.idle(2);
    let store = wave.build();
    let frames = decode(&store, &[]);

    let transactions = of_type(&frames, "transaction");
    let seen: Vec<(u64, u64, &str, FrameSeverity)> = transactions
        .iter()
        .map(|f| (f.start_sample, f.end_sample, f.label.as_str(), f.severity))
        .collect();
    assert_eq!(
        seen,
        [
            (rise(2), rise(47), "W DP 0x4 CTRL/STAT = 0x50000001", FrameSeverity::Normal),
            // With the data phase a refused transaction is as long as an accepted one.
            (rise(waited_read), fall(waited_read + 44), "R AP 0xC: WAIT", FrameSeverity::Warning),
            (rise(faulted_write), rise(faulted_write + 45), "W AP 0x4: FAULT", FrameSeverity::Error),
            (rise(off), rise(off + 45), "W DP 0x4 CTRL/STAT = 0x50000000", FrameSeverity::Normal),
            (rise(waited_plain), fall(waited_plain + 11), "R AP 0xC: WAIT", FrameSeverity::Warning),
            (rise(last), fall(last + 44), "R AP 0xC · wire 0xCAFEF00D", FrameSeverity::Normal),
        ]
    );
    assert_eq!(transactions[1].fields["ignored_value"], json!(0xFFFF_FFFFu32));
    assert_eq!(transactions[2].fields["ignored_value"], json!(0x1234_5678u32));
    for refused in [transactions[1], transactions[2], transactions[4]] {
        assert!(!refused.fields.contains_key("value"), "nothing was transferred: {refused:?}");
        assert!(!refused.fields.contains_key("data_parity_ok"));
    }
    assert!(!transactions[4].fields.contains_key("ignored_value"));

    let data = of_type(&frames, "data");
    let seen: Vec<(u64, u64, &str, bool)> = data
        .iter()
        .map(|f| (f.start_sample, f.end_sample, f.label.as_str(), f.fields["ignored"].as_bool().unwrap()))
        .collect();
    assert_eq!(
        seen,
        [
            (rise(2 + 13), rise(2 + 44), "0x50000001", false),
            (fall(waited_read + 12), fall(waited_read + 43), "0xFFFFFFFF (ignored)", true),
            (rise(faulted_write + 13), rise(faulted_write + 44), "0x12345678 (ignored)", true),
            (rise(off + 13), rise(off + 44), "0x50000000", false),
            (fall(last + 12), fall(last + 43), "0xCAFEF00D", false),
        ]
    );
    // An undriven line reads as all ones with a parity bit of 1, which is "wrong"; that is
    // recorded, but an ignored data phase is never an error.
    assert_eq!(data[1].fields["parity_ok"], json!(false));
    assert_eq!(data[2].fields["parity_ok"], json!(true));
    assert!(data.iter().all(|f| f.severity == FrameSeverity::Normal));

    // `off` never expects the data phase: the same capture loses the two refused
    // transactions' framing, but a capture without data phases decodes.
    let mut plain = Wave::new();
    plain.idle(2);
    plain.write(false, 0x4, 0x5000_0001);
    plain.refused(true, true, 0xC, WAIT);
    plain.read(true, 0xC, 7);
    plain.idle(2);
    let frames = decode(&plain.build(), &[("overrun_detection", json!("off"))]);
    assert_eq!(
        labels(&of_type(&frames, "transaction")),
        ["W DP 0x4 CTRL/STAT = 0x50000001", "R AP 0xC: WAIT", "R AP 0xC · wire 0x00000007"]
    );

    // `on` expects it without having seen the write to CTRL/STAT.
    let mut forced = Wave::new();
    forced.idle(2);
    forced.request(true, false, 0x4);
    forced.ack(WAIT);
    forced.write_data(0xDEAD_BEEF, data_parity(0xDEAD_BEEF));
    forced.read(true, 0xC, 7);
    forced.idle(2);
    let frames = decode(&forced.build(), &[("overrun_detection", json!("on"))]);
    let transactions = of_type(&frames, "transaction");
    assert_eq!(labels(&transactions), ["W AP 0x4: WAIT", "R AP 0xC · wire 0x00000007"]);
    assert_eq!(transactions[0].fields["ignored_value"], json!(0xDEAD_BEEFu32));
}

#[test]
fn a_write_the_target_rejects_changes_nothing() {
    // A write to CTRL/STAT with a wrong parity bit is discarded by the target, so overrun
    // detection stays off and the WAIT that follows has no data phase.
    let mut wave = Wave::new();
    wave.idle(2);
    wave.request(false, false, 0x4);
    wave.ack(OK);
    wave.write_data(0x5000_0001, data_parity(0x5000_0001) ^ 1);
    wave.refused(true, true, 0xC, WAIT);
    let last = wave.read(true, 0xC, 9);
    wave.idle(2);
    let frames = decode(&wave.build(), &[]);
    let transactions = of_type(&frames, "transaction");
    assert_eq!(
        labels(&transactions),
        ["W DP 0x4 CTRL/STAT = 0x50000001 (PARITY ERR)", "R AP 0xC: WAIT", "R AP 0xC · wire 0x00000009"]
    );
    assert_eq!(transactions[2].start_sample, rise(last));

    // The same for SELECT: the bank does not change.
    let mut wave = Wave::new();
    wave.idle(2);
    wave.request(false, false, 0x8);
    wave.ack(OK);
    wave.write_data(1, data_parity(1) ^ 1);
    wave.read(false, 0x4, 0);
    wave.idle(2);
    let frames = decode(&wave.build(), &[]);
    assert_eq!(
        labels(&of_type(&frames, "request")),
        ["W DP 0x8 SELECT", "R DP 0x4 CTRL/STAT"]
    );
}

#[test]
fn turnaround_length_from_the_option_and_from_dlcr() {
    // Every turnaround length, set by option.
    for turnaround in 1..=4usize {
        let mut wave = Wave::new();
        wave.turnaround = turnaround;
        wave.idle(2);
        let read = wave.read(false, 0x0, 0x2BA0_1477);
        let write = wave.write(true, 0x4, 0x2000_0000);
        let refused = wave.refused(true, true, 0xC, WAIT);
        let last = wave.read(true, 0xC, 0x0BAD_CAFE);
        wave.idle(2);
        let frames = decode(&wave.build(), &[("turnaround", json!(turnaround))]);
        let n = turnaround as u64;

        let transactions = of_type(&frames, "transaction");
        let seen: Vec<(u64, u64, &str)> = transactions
            .iter()
            .map(|f| (f.start_sample, f.end_sample, f.label.as_str()))
            .collect();
        assert_eq!(
            seen,
            [
                (rise(read), fall(read + 43 + n), "R DP 0x0 DPIDR = 0x2BA01477"),
                (rise(write), rise(write + 43 + 2 * n), "W AP 0x4 = 0x20000000"),
                (rise(refused), fall(refused + 10 + n), "R AP 0xC: WAIT"),
                (rise(last), fall(last + 43 + n), "R AP 0xC · wire 0x0BADCAFE"),
            ],
            "turnaround {turnaround}"
        );
        let acks = of_type(&frames, "ack");
        assert_eq!(acks[0].start_sample, fall(read + 8 + n), "turnaround {turnaround}");
        let data = of_type(&frames, "data");
        assert_eq!(data[0].start_sample, fall(read + 11 + n), "turnaround {turnaround}");
        assert_eq!(data[1].start_sample, rise(write + 11 + 2 * n), "turnaround {turnaround}");
        assert_eq!(frames.len(), 4 * 4 - 1, "turnaround {turnaround}: {:?}", types(&frames));
    }

    // A write to DLCR.TURNROUND changes it in the middle of the capture.
    let mut wave = Wave::new();
    wave.idle(2);
    wave.write(false, 0x8, 0x0000_0001); // SELECT: DPBANKSEL 1, so 0x4 is DLCR
    wave.write(false, 0x4, 0x0000_0200); // DLCR.TURNROUND = 2: three clock cycles
    wave.turnaround = 3;
    let first_long = wave.read(false, 0x4, 0x0000_0200);
    wave.write(false, 0x4, 0x0000_0000); // back to one cycle
    wave.turnaround = 1;
    let short_again = wave.read(false, 0x0, 0x2BA0_1477);
    wave.idle(2);
    let frames = decode(&wave.build(), &[]);
    let transactions = of_type(&frames, "transaction");
    assert_eq!(
        labels(&transactions),
        [
            "W DP 0x8 SELECT = 0x00000001",
            "W DP 0x4 DLCR = 0x00000200",
            "R DP 0x4 DLCR = 0x00000200",
            "W DP 0x4 DLCR = 0x00000000",
            "R DP 0x0 DPIDR = 0x2BA01477",
        ]
    );
    assert_eq!(
        (transactions[2].start_sample, transactions[2].end_sample),
        (rise(first_long), fall(first_long + 46))
    );
    assert_eq!(
        (transactions[4].start_sample, transactions[4].end_sample),
        (rise(short_again), fall(short_again + 44))
    );
}

#[test]
fn targetsel_has_a_data_phase_although_nothing_acknowledges_it() {
    let mut wave = Wave::new();
    wave.idle(2);
    wave.ones(50);
    wave.idle(2);
    let first = wave.request(false, false, 0xC);
    wave.no_ack();
    wave.write_data(0x0100_2927, data_parity(0x0100_2927));
    let id = wave.read(false, 0x0, 0x0BC1_2477);
    wave.idle(2);
    let frames = decode(&wave.build(), &[]);

    assert_eq!(
        types(&frames),
        ["line_reset", "request", "transaction", "ack", "data", "request", "transaction", "ack", "data"]
    );
    assert_eq!(frames[1].label, "W DP 0xC TARGETSEL");
    assert_eq!(frames[1].fields["byte"], json!(0x99));
    assert_eq!(frames[2].label, "W DP 0xC TARGETSEL = 0x01002927");
    assert_eq!((frames[2].start_sample, frames[2].end_sample), (rise(first), rise(first + 45)));
    assert_eq!(frames[2].fields["ack"], json!("NO_REPLY"));
    assert_eq!(frames[2].fields["value"], json!(0x0100_2927));
    assert_eq!(frames[2].fields["data_parity_ok"], json!(true));
    assert_eq!(frames[3].label, "ACK not driven (TARGETSEL)");
    assert_eq!(frames[4].label, "0x01002927");
    assert_eq!((frames[4].start_sample, frames[4].end_sample), (rise(first + 13), rise(first + 44)));
    assert!(frames.iter().all(|f| f.severity == FrameSeverity::Normal), "{frames:?}");
    assert_eq!(frames[6].label, "R DP 0x0 DPIDR = 0x0BC12477");
    assert_eq!(frames[6].start_sample, rise(id));
}

// ---------------------------------------------------------------------------------------------
// Ranges and options
// ---------------------------------------------------------------------------------------------

#[test]
fn strict_start_waits_for_a_line_reset() {
    let mut wave = Wave::new();
    wave.idle(2);
    wave.read(false, 0x0, 0x2BA0_1477);
    wave.idle(2);
    let reset = wave.ones(50);
    wave.idle(2);
    let after = wave.read(false, 0x4, 0xF000_0040);
    wave.idle(2);
    let store = wave.build();

    let lenient = decode(&store, &[]);
    assert_eq!(
        types(&lenient),
        ["request", "transaction", "ack", "data", "line_reset", "request", "transaction", "ack", "data"]
    );

    for strict in [json!(true), json!("yes")] {
        let frames = decode(&store, &[("strict_start", strict)]);
        assert_eq!(types(&frames), ["line_reset", "request", "transaction", "ack", "data"]);
        assert_eq!(frames[0].start_sample, rise(reset));
        assert_eq!(frames[2].start_sample, rise(after));
    }
}

#[test]
fn a_range_that_starts_inside_a_clock_cycle_counts_that_cycle() {
    let mut wave = Wave::new();
    wave.idle(2);
    let reset = wave.ones(50);
    wave.idle(2);
    let read = wave.read(false, 0x0, 0x2BA0_1477);
    wave.idle(2);
    let store = wave.build();

    // The range starts while SWCLK is high in the first clock of the line reset: its rising
    // edge is not in the range, and the reset is still 50 clocks long.
    let start = rise(reset) + 1;
    let frames = default_registry()
        .decode("swd", &store, &request(&[]).with_range(Some(start), None))
        .unwrap();
    assert_eq!(types(&frames), ["line_reset", "request", "transaction", "ack", "data"]);
    assert_eq!(frames[0].fields["clocks"], json!(50));
    assert_eq!((frames[0].start_sample, frames[0].end_sample), (start, rise(reset + 50)));
    assert_eq!(frames[2].start_sample, rise(read));

    // A range that starts exactly on the rising edge sees the edge itself, once.
    let frames = default_registry()
        .decode("swd", &store, &request(&[]).with_range(Some(rise(reset)), None))
        .unwrap();
    assert_eq!(frames[0].fields["clocks"], json!(50));
    assert_eq!(frames[0].start_sample, rise(reset));

    // One clock later only 49 are left, which is not a line reset.
    let frames = default_registry()
        .decode("swd", &store, &request(&[]).with_range(Some(rise(reset + 1)), None))
        .unwrap();
    assert!(of_type(&frames, "line_reset").is_empty());
}

#[test]
fn a_range_that_ends_inside_a_transaction_reports_the_part_it_has() {
    let mut wave = Wave::new();
    wave.idle(2);
    let read = wave.read(false, 0x0, 0x2BA0_1477);
    wave.idle(2);
    let store = wave.build();
    let upto = |end: u64| {
        default_registry()
            .decode("swd", &store, &request(&[]).with_range(None, Some(end)))
            .unwrap()
    };

    // Inside the request: nothing yet.
    assert!(upto(rise(read + 5)).is_empty());
    // After the request, inside the ACK.
    let frames = upto(fall(read + 10) + 1);
    assert_eq!(types(&frames), ["request"]);
    // After the ACK, inside the data: no data frame and no transaction summary.
    let frames = upto(fall(read + 30));
    assert_eq!(types(&frames), ["request", "ack"]);
    assert_eq!(frames[1].label, "OK");
    // The whole transaction.
    let frames = upto(fall(read + 44) + 1);
    assert_eq!(types(&frames), ["request", "transaction", "ack", "data"]);
}

#[test]
fn options_and_channels_are_validated_and_declared() {
    let store = Wave::new().build();
    let registry = default_registry();

    for (id, value) in [
        ("turnaround", json!(0)),
        ("turnaround", json!(5)),
        ("turnaround", json!("two")),
        ("overrun_detection", json!("maybe")),
        ("overrun_detection", json!(1)),
        ("strict_start", json!("perhaps")),
    ] {
        let err = registry.decode("swd", &store, &request(&[(id, value.clone())])).unwrap_err();
        assert!(
            matches!(&err, DecoderError::InvalidOption(option, _) if option == id),
            "{id}={value}: {err:?}"
        );
    }

    let err = registry
        .decode("swd", &store, &DecodeRequest::new().with_channel("swclk", 0))
        .unwrap_err();
    assert!(matches!(err, DecoderError::MissingChannel(ref id) if id == "swdio"), "{err:?}");

    let meta = registry.list().into_iter().find(|m| m.id == "swd").expect("swd is registered");
    let channels: Vec<(&str, bool)> = meta.channels.iter().map(|c| (c.id.as_str(), c.required)).collect();
    assert_eq!(channels, [("swclk", true), ("swdio", true)]);
    let options: Vec<(&str, &Value, &[Value])> = meta
        .options
        .iter()
        .map(|o| (o.id.as_str(), &o.default, o.choices.as_slice()))
        .collect();
    assert_eq!(
        options,
        [
            ("turnaround", &json!(1), [json!(1), json!(2), json!(3), json!(4)].as_slice()),
            ("overrun_detection", &json!("auto"), [json!("auto"), json!("on"), json!("off")].as_slice()),
            ("strict_start", &json!(false), [json!(false), json!(true)].as_slice()),
            ("no_reply_data", &json!(false), [json!(false), json!(true)].as_slice()),
            ("target_sample", &json!("falling"), [json!("falling"), json!("before_rise")].as_slice()),
            ("detail", &json!("summary"), [json!("summary"), json!("bits")].as_slice()),
            ("trace_start_sample", &json!(0), [].as_slice()),
        ]
    );

    // A misspelt option is reported, not silently ignored.
    let frames = registry.decode("swd", &store, &request(&[("turn_around", json!(2))])).unwrap();
    assert_eq!(types(&frames), ["unknown_option"]);
}

#[test]
fn inspection_posted_reads_survive_wait_then_drain_once() {
    let mut wave = Wave::new();
    wave.write(false, 8, 0x020000f0);
    let first = wave.read(true, 12, 0xdeadbeef);
    wave.refused(true, true, 0, WAIT);
    let second = wave.read(true, 0, 0x12345678);
    wave.read(false, 12, 0xabcdef);
    wave.read(false, 12, 0);
    let frames = decode(&wave.build(), &[("detail", json!("bits"))]);
    let tx = of_type(&frames, "transaction");
    assert_eq!(tx[1].fields["read_source"], "unknown");
    assert_eq!(tx[2].fields["issues"][0]["code"], "wait");
    assert_eq!(tx[3].fields["read_source"]["sample"], rise(first));
    assert_eq!(tx[3].fields["read_source"]["apsel"], 2);
    assert_eq!(tx[3].fields["read_source"]["ap_address"], 252);
    assert_eq!(tx[4].fields["read_source"]["sample"], rise(second));
    assert_eq!(tx[5].fields["read_source"], "unknown");
    assert_eq!(tx[3].fields["turnaround_cycles"], 1);
    assert_eq!(
        of_type(&frames, "request")[1].fields["clock_trace"]["bits"][5]["sample"],
        rise(first + 5)
    );
    assert_eq!(
        of_type(&frames, "ack")[1].fields["clock_trace"]["bits"][0]["sample"],
        fall(first + 9)
    );
    assert_eq!(
        of_type(&frames, "data")[1].fields["parity_sample"],
        fall(first + 44)
    );
}

#[test]
fn inspection_bad_request_never_changes_select_and_terminal_reset_is_visible() {
    let mut wave = Wave::new();
    let mut bits = request_bits(false, false, 8);
    bits[5] ^= 1;
    let first = wave.host(&bits);
    wave.ack(OK);
    wave.write_data(1, 1);
    wave.read(false, 4, 0);
    wave.idle(2);
    wave.ones(50);
    let frames = decode(&wave.build(), &[]);
    let tx = of_type(&frames, "transaction");
    assert_eq!(tx[1].fields["register"], "CTRL/STAT");
    assert_eq!(tx[0].fields["issues"][0]["sample"], rise(first + 5));
    assert_eq!(of_type(&frames, "line_reset")[0].fields["clocks"], 50);
}

#[test]
fn line_reset_can_interrupt_an_ack_or_data_and_resynchronise() {
    for data in [false, true] {
        let mut w = Wave::new();
        w.request(false, !data, 4);
        if data {
            w.ack(OK);
            w.back_to_host();
            w.host(&[0, 1, 0, 1, 0, 1, 0, 1, 0, 0]);
        }
        w.ones(50);
        w.idle(2);
        let start = w.read(false, 0, 0x2ba01477);
        let f = decode(&w.build(), &[]);
        let tx = of_type(&f, "transaction");
        assert_eq!(tx.len(), 1);
        assert_eq!(tx[0].start_sample, rise(start));
        assert_eq!(tx[0].fields["register"], "DPIDR");
        assert_eq!(tx[0].fields["value"], 0x2ba01477);
        assert_eq!(of_type(&f, "line_reset").len(), 1);
        assert!(f.iter().any(|a| a.fields.contains_key("partial_bits")));
    }
}

#[test]
fn corrupt_targetsel_does_not_claim_the_next_request_or_reset_select() {
    let mut w = Wave::new();
    w.write(false, 8, 0x020000f0);
    let mut bits = request_bits(false, false, 12);
    bits[5] ^= 1;
    w.host(&bits);
    w.no_ack();
    w.back_to_host();
    w.read(true, 12, 42);
    let frames = decode(&w.build(), &[]);
    let tx = of_type(&frames, "transaction");
    assert_eq!(tx[1].fields["ack"], "NO_REPLY");
    assert!(!tx[1].fields.contains_key("value"));
    assert_eq!(tx[2].fields["apsel"], 2);
}

#[test]
fn link_reset_restores_turnaround_but_keeps_overrun_detection() {
    let mut w = Wave::new();
    w.write(false, 4, 1);
    w.write(false, 8, 1);
    w.write(false, 4, 0x200);
    w.idle(1);
    w.ones(50);
    w.idle(2);
    w.read(false, 0, 0x2ba01477);
    w.request(true, false, 4);
    w.ack(FAULT);
    w.write_data(0xa5, 0);
    w.read(false, 0, 0x2ba01477);
    let f = decode(&w.build(), &[]);
    let tx = of_type(&f, "transaction");
    assert_eq!(tx[3].fields["turnaround_cycles"], 1);
    assert_eq!(tx[4].fields["ignored_value"], 0xa5);
    assert_eq!(tx[5].fields["value"], 0x2ba01477);
}

#[test]
fn resend_recovers_a_bad_response_without_consuming_the_next_read() {
    let mut w = Wave::new();
    let first = w.read(true, 12, 0);
    let second = w.request(true, true, 4);
    w.ack(OK);
    w.read_data(0x1234, data_parity(0x1234) ^ 1);
    w.read(false, 8, 0x1234);
    w.read(false, 12, 0x5678);
    w.read(true, 0, 0);
    w.write(false, 8, 0);
    w.read(false, 12, 123);
    let f = decode(&w.build(), &[]);
    let tx = of_type(&f, "transaction");
    assert_eq!(tx[1].fields["read_source"]["sample"], rise(first));
    assert_eq!(tx[2].fields["read_source"]["sample"], rise(first));
    assert_eq!(tx[3].fields["read_source"]["sample"], rise(second));
    assert_eq!(tx[6].fields["read_source"], "unknown");
}

#[test]
fn late_target_sample_is_explicit_and_keeps_wire_coordinates() {
    let mut w = Wave::new();
    let first = w.read(false, 0, 0x2ba01477);
    let mut store = w.build();
    let ack = fall(first + 9);
    store.fill_range(1, ack, ack + 1, false).unwrap();
    let normal = decode(&store, &[]);
    assert_eq!(of_type(&normal, "ack")[0].fields["ack"], "INVALID");
    let late = decode(
        &store,
        &[
            ("target_sample", json!("before_rise")),
            ("detail", json!("bits")),
        ],
    );
    assert_eq!(of_type(&late, "transaction")[0].fields["value"], 0x2ba01477);
    let ack_phase = of_type(&late, "ack")[0];
    assert_eq!(
        ack_phase.fields["clock_trace"]["bits"][0]["sample"],
        ack + HALF - 1
    );
    assert_eq!(ack_phase.fields["issues"][0]["code"], "target_changed");
}

#[test]
fn dormant_entry_suppresses_request_patterns_until_link_reset() {
    let mut w = Wave::new();
    w.ones(50);
    w.word16(0xe3bc);
    w.ones(8);
    for bits in [0x6209f392u32, 0x86852d95, 0xe3ddafe9, 0x19bc0ea2] {
        w.host(&(0..32).map(|n| (bits >> n) as u8 & 1).collect::<Vec<_>>());
    }
    w.idle(4);
    w.host(&[0, 1, 0, 1, 1, 0, 0, 0]);
    w.ones(50);
    w.idle(2);
    w.read(false, 0, 0x0bc12477);
    let frames = decode(&w.build(), &[]);
    assert_eq!(of_type(&frames, "swd_to_dormant").len(), 1);
    assert_eq!(of_type(&frames, "transaction").len(), 1);
    assert_eq!(
        of_type(&frames, "transaction")[0].fields["value"],
        0x0bc12477
    );
}

#[test]
fn bit_pages_keep_posted_read_context_beyond_the_first_512_phases() {
    let mut w = Wave::new();
    let mut first = 0;
    for i in 0..171 {
        first = w.read(true, 12, i);
    }
    let drain = w.read(false, 12, 555);
    let store = w.build();
    let original = decode(&store, &[("detail", json!("bits"))]);
    assert_eq!(
        original
            .iter()
            .filter(|f| f.fields.contains_key("clock_trace"))
            .count(),
        512
    );
    let moved = decode(
        &store,
        &[
            ("detail", json!("bits")),
            ("trace_start_sample", json!(rise(drain))),
        ],
    );
    let data = of_type(&moved, "data")[171];
    assert_eq!(data.fields["read_source"]["sample"], rise(first));
    assert_eq!(
        data.fields["clock_trace"]["bits"][0]["sample"],
        fall(drain + 12)
    );
}

#[test]
fn register_interpretation_requires_trusted_data_and_uses_the_posted_source() {
    let mut w = Wave::new();
    w.write(false, 8, 0x010000f0);
    w.read(true, 12, 0);
    w.read(true, 4, 0x24770011);
    w.read(false, 4, 0x23);
    w.request(false, true, 4);
    w.ack(OK);
    w.read_data(0x23, data_parity(0x23) ^ 1);
    let f = decode(&w.build(), &[]);
    let tx = of_type(&f, "transaction");
    assert_eq!(tx[0].fields["register_fields"]["APSEL"], 1);
    assert!(!tx[1].fields.contains_key("register_fields"));
    assert_eq!(tx[2].fields["register_fields"]["CLASS"], 8);
    assert_eq!(tx[3].fields["register_fields"]["STICKYERR"], true);
    assert!(!tx[4].fields.contains_key("register_fields"));
}

#[test]
fn pipelined_probe_can_clock_write_data_despite_no_reply() {
    let mut w = Wave::new();
    w.request(false, false, 0);
    w.no_ack();
    // The queued payload itself contains a request-shaped byte.
    w.write_data(0xa500, 0);
    w.idle(2);
    w.read(false, 0, 0x2ba01477);
    let f = decode(&w.build(), &[("no_reply_data", json!(true))]);
    let tx = of_type(&f, "transaction");
    assert_eq!(tx.len(), 2);
    assert_eq!(tx[0].fields["ignored_value"], 0xa500);
    assert_eq!(tx[0].fields["issues"][0]["code"], "no_reply");
    assert_eq!(tx[1].fields["value"], 0x2ba01477);
}

#[test]
fn dense_sampling_note_is_not_repeated_on_every_phase() {
    let mut wave = Wave::new();
    for _ in 0..5 {
        wave.read(false, 0, 0x2ba01477);
    }
    // One sample per half-cycle. Keep the positions on every phase.
    let mut store = CaptureStore::with_default_channels(1_000_000, 2).unwrap();
    let samples = wave.halves.iter().enumerate()
        .map(|(i, bit)| bit << 1 | (i as u8 & 1)).collect::<Vec<_>>();
    store.push_interleaved_bytes(&samples, 1);
    let frames = decode(&store, &[]);
    let phases: Vec<_> = frames.iter().filter(|f| f.row == 0).collect();
    assert_eq!(phases.len(), 15);
    assert!(phases.iter().all(|f| f.fields.contains_key("narrow_clock_sample")));
    assert_eq!(phases.iter().filter(|f| f.fields.get("issues").is_some_and(|v|
        v.as_array().unwrap().iter().any(|i| i["code"] == "narrow_clock"))).count(), 1);
}

#[test]
fn reset_after_no_reply_keeps_the_ack_and_optional_ignored_data() {
    for (turnaround, ignored, clocks) in [(1, false, 50), (1, true, 50), (4, true, 80)] {
        let mut w = Wave::new();
        w.turnaround = turnaround;
        w.request(false, true, 0);
        w.no_ack();
        if ignored {
            w.read_data(u32::MAX, 1);
        } else {
            w.back_to_host();
        }
        let reset = w.ones(clocks);
        w.idle(2);
        w.turnaround = 1;
        w.read(false, 0, 0x2ba01477);
        let f = decode(
            &w.build(),
            &[
                ("turnaround", json!(turnaround)),
                ("no_reply_data", json!(ignored)),
                ("detail", json!("bits")),
            ],
        );
        let tx = of_type(&f, "transaction");
        assert_eq!(tx.len(), 2, "turnaround={turnaround}, data={ignored}");
        assert_eq!(tx[0].fields["ack"], "NO_REPLY");
        assert_eq!(tx[0].fields.contains_key("ignored_value"), ignored);
        assert_eq!(tx[1].fields["value"], 0x2ba01477);
        let resets = of_type(&f, "line_reset");
        assert_eq!(resets.len(), 1);
        assert_eq!(resets[0].start_sample, rise(reset));
        assert_eq!(resets[0].fields["clocks"], clocks);
        assert!(f.iter().all(|a| !a.fields.contains_key("partial_phase")));
    }
}

#[test]
fn reset_after_control_write_preserves_overrun_and_read_parity_at_eof() {
    let mut w = Wave::new();
    w.write(false, 4, 0x50000001);
    let reset1 = w.ones(50);
    w.idle(2);
    w.request(true, false, 4);
    w.ack(FAULT);
    w.write_data(0xa5, 0);
    let read = w.read(false, 0, 0x0bb11477);
    let reset2 = w.ones(50);
    let f = decode(&w.build(), &[]);
    let tx = of_type(&f, "transaction");
    assert_eq!(tx.len(), 3);
    assert_eq!(tx[0].fields["value"], 0x50000001);
    assert_eq!(tx[1].fields["ignored_value"], 0xa5);
    assert_eq!(tx[2].fields["value"], 0x0bb11477);
    assert_eq!(tx[2].end_sample, fall(read + 44));
    let resets = of_type(&f, "line_reset");
    assert_eq!(
        resets.iter().map(|f| f.start_sample).collect::<Vec<_>>(),
        [rise(reset1), rise(reset2)]
    );
}

#[test]
fn forced_no_reply_data_exposes_ambiguous_high_run_without_inventing_a_second_transfer() {
    // All high for exactly 50 clocks. This can also be a reset interrupting
    // the ACK. With a pipelined probe the configured read uses 38..44 clocks.
    for turnaround in [1, 4] {
        let mut w = Wave::new();
        w.turnaround = turnaround;
        w.request(false, true, 0);
        w.no_ack();
        w.read_data(u32::MAX, 1);
        w.ones(50 - (36 + 2 * turnaround));
        w.idle(2);
        w.read(false, 0, 0x2ba01477);
        let f = decode(
            &w.build(),
            &[
                ("turnaround", json!(turnaround)),
                ("no_reply_data", json!(true)),
            ],
        );
        let tx = of_type(&f, "transaction");
        assert_eq!(tx.len(), 2);
        assert_eq!(tx[0].fields["ack"], "NO_REPLY");
        assert_eq!(tx[0].fields["ignored_value"], u32::MAX);
        assert!(tx[0].fields["issues"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["code"] == "ambiguous_reset" && i["clocks"] == 50));
        assert_eq!(tx[1].fields["value"], 0x2ba01477);
        assert!(of_type(&f, "line_reset").is_empty());
    }
}
