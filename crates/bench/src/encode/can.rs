use super::{Expected, Traffic};
use crate::signal::{Timeline, CLOCK_HZ};
use bus_badger_core::FrameSeverity;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Fault {
    #[default]
    None,
    /// Nobody acknowledges the frame.
    NoAck,
    /// Last CRC bit inverted.
    Crc,
    /// The CRC delimiter is dominant.
    Form,
}

/// CAN FD specifics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fd {
    /// Switch to the data bit rate.
    pub brs: bool,
    pub esi: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Frame {
    pub id: u32,
    pub extended: bool,
    /// Remote frame (classic CAN): asks for `data.len()` bytes and carries none.
    pub remote: bool,
    pub fd: Option<Fd>,
    pub data: Vec<u8>,
    pub fault: Fault,
}

#[derive(Debug, Clone, Copy)]
pub struct Config {
    pub bitrate: f64,
    pub data_bitrate: f64,
    /// Where in a bit it is sampled: the rate changes at the sample point of the BRS bit and
    /// back at that of the CRC delimiter.
    pub sample_point: f64,
    pub data_sample_point: f64,
}

/// Data length code of an FD payload; `None` if there is no code for that length.
pub fn dlc(length: usize) -> Option<u8> {
    match length {
        0..=8 => Some(length as u8),
        _ => [12, 16, 20, 24, 32, 48, 64].iter().position(|&n| n == length).map(|i| i as u8 + 9),
    }
}

/// CRC of ISO 11898-1. `polynomial` without its leading one. The register starts at `start`.
fn crc(bits: &[bool], width: u32, polynomial: u32, start: u32) -> u32 {
    bits.iter().fold(start, |crc, &bit| {
        let feedback = (crc >> (width - 1) & 1 == 1) != bit;
        let shifted = crc << 1 & ((1 << width) - 1);
        if feedback { shifted ^ polynomial } else { shifted }
    })
}

/// A frame on the wire: every bit from SOF to the end of the inter-frame space.
pub struct WireBits {
    /// `true` = recessive (1).
    pub bits: Vec<bool>,
    /// First and last bit of the fast part: BRS and the CRC delimiter.
    pub fast: Option<(usize, usize)>,
    /// Index just after the CRC field (before the CRC delimiter).
    pub crc_end: usize,
}

pub fn wire_bits(frame: &Frame) -> WireBits {
    let mut bits = Vec::new();
    let push = |bits: &mut Vec<bool>, value: u32, width: u32| {
        bits.extend((0..width).rev().map(|i| value >> i & 1 == 1));
    };
    bits.push(false); // SOF
    if frame.extended {
        push(&mut bits, frame.id >> 18, 11);
        push(&mut bits, 0b11, 2); // SRR, IDE
        push(&mut bits, frame.id & 0x3_FFFF, 18);
    } else {
        push(&mut bits, frame.id, 11);
    }
    let mut brs_bit = None;
    if let Some(fd) = frame.fd {
        bits.push(false); // RRS
        if !frame.extended {
            bits.push(false); // IDE
        }
        push(&mut bits, 0b10, 2); // FDF, reserved
        brs_bit = Some(bits.len());
        bits.push(fd.brs);
        bits.push(fd.esi);
    } else {
        bits.push(frame.remote);
        push(&mut bits, 0, 2); // IDE and r0, or r1 and r0
    }
    push(&mut bits, u32::from(dlc(frame.data.len()).expect("a valid payload length")), 4);
    if !frame.remote {
        frame.data.iter().for_each(|&b| push(&mut bits, u32::from(b), 8));
    }

    // Classic CAN: the CRC covers the bits before stuffing, and is stuffed itself.
    if frame.fd.is_none() {
        let sum = crc(&bits, 15, 0x4599, 0) ^ u32::from(frame.fault == Fault::Crc);
        push(&mut bits, sum, 15);
    }

    // A bit of the other level after five equal ones.
    let mut wire: Vec<bool> = Vec::new();
    let mut stuffed = 0u32;
    let mut brs = None;
    let mut run = 0;
    for (i, &bit) in bits.iter().enumerate() {
        if run == 5 {
            let opposite = !wire[wire.len() - 1];
            wire.push(opposite);
            stuffed += 1;
            run = 1;
        }
        run = if wire.last() == Some(&bit) { run + 1 } else { 1 };
        if brs_bit == Some(i) {
            brs = Some(wire.len());
        }
        wire.push(bit);
    }
    if frame.fd.is_none() && run == 5 {
        let opposite = !wire[wire.len() - 1];
        wire.push(opposite);
    }

    // CAN FD: the CRC covers the stuffed bits and the stuff count, and has fixed stuff bits.
    if frame.fd.is_some() {
        let count = stuffed % 8;
        let gray = count ^ count >> 1;
        let mut field = Vec::new();
        push(&mut field, gray, 3);
        field.push(gray.count_ones() % 2 == 1);
        let mut covered = wire.clone();
        covered.extend(&field);
        let (width, polynomial) = if frame.data.len() <= 16 { (17, 0x1_685B) } else { (21, 0x10_2899) };
        let sum = crc(&covered, width, polynomial, 1 << (width - 1)) ^ u32::from(frame.fault == Fault::Crc);
        push(&mut field, sum, width);
        for (i, bit) in field.into_iter().enumerate() {
            if i % 4 == 0 {
                let opposite = !wire[wire.len() - 1];
                wire.push(opposite);
            }
            wire.push(bit);
        }
    }

    let crc_end = wire.len();
    wire.push(frame.fault != Fault::Form); // CRC delimiter
    wire.push(frame.fault == Fault::NoAck); // ACK slot
    wire.extend([true; 1 + 7 + 3]); // ACK delimiter, end of frame, inter-frame space
    let fast = brs.filter(|_| frame.fd.is_some_and(|fd| fd.brs)).map(|brs| (brs, crc_end));
    WireBits { bits: wire, fast, crc_end }
}

/// Line 0: CAN RX as at a transceiver's output (recessive = high).
pub fn encode(cfg: &Config, frames: &[Frame]) -> Traffic {
    let bit = CLOCK_HZ / cfg.bitrate;
    let fast_bit = CLOCK_HZ / cfg.data_bitrate;
    let mut t = Timeline::new(1);
    let mut expected = Vec::new();
    let mut shortest = bit;
    t.wait(15.0 * bit);
    for frame in frames {
        let start = t.now();
        let wire = wire_bits(frame);
        for (i, &level) in wire.bits.iter().enumerate() {
            t.set(0, level);
            t.wait(match wire.fast {
                Some((brs, _)) if i == brs => {
                    shortest = shortest.min(fast_bit);
                    cfg.sample_point * bit + (1.0 - cfg.data_sample_point) * fast_bit
                }
                Some((_, delimiter)) if i == delimiter => {
                    cfg.data_sample_point * fast_bit + (1.0 - cfg.sample_point) * bit
                }
                Some((brs, delimiter)) if i > brs && i < delimiter => fast_bit,
                _ => bit,
            });
        }
        t.wait(8.0 * bit);

        let (frame_type, severity) = match (frame.fault, frame.fd) {
            (Fault::Crc, _) => ("crc_error", FrameSeverity::Error),
            (Fault::Form, _) => ("form_error", FrameSeverity::Error),
            (fault, fd) => (
                if fd.is_some() { "can_fd_frame" } else { "can_frame" },
                if fault == Fault::NoAck { FrameSeverity::Warning } else { FrameSeverity::Normal },
            ),
        };
        let data = if frame.remote { Vec::new() } else { frame.data.clone() };
        let mut e = Expected::new(frame_type, start)
            .severity(severity)
            .field("id", frame.id)
            .field("extended", frame.extended)
            .field("rtr", frame.remote)
            .field("dlc", dlc(frame.data.len()))
            .field("data", data)
            .field("crc_ok", frame.fault != Fault::Crc)
            .field("ack", frame.fault != Fault::NoAck);
        if let Some(fd) = frame.fd {
            e = e.field("brs", fd.brs).field("esi", fd.esi);
        }
        expected.push(e);
    }
    t.wait(15.0 * bit);
    Traffic { timeline: t, expected, shortest, start_slack: bit }
}
