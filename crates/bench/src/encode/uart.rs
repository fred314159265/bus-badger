use super::{Expected, Traffic};
use crate::signal::{Timeline, CLOCK_HZ};
use bus_badger_core::FrameSeverity;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Parity {
    None,
    Even,
    Odd,
}

#[derive(Debug, Clone, Copy)]
pub struct Config {
    pub baud: f64,
    pub data_bits: u32,
    pub parity: Parity,
    pub stop_bits: u32,
    pub msb_first: bool,
    pub invert: bool,
}

impl Config {
    pub fn new(baud: f64) -> Self {
        Self { baud, data_bits: 8, parity: Parity::None, stop_bits: 1, msb_first: false, invert: false }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Item {
    Data(u16),
    /// Correct but for the parity bit.
    BadParity(u16),
    /// The (first) stop bit is missing. The value must not be 0: that would be a break.
    BadStop(u16),
    /// Line held low for this many bits (more than a whole frame).
    Break(u32),
    /// Idle for this many tenths of a bit.
    Gap(u32),
}

/// Line 0: TX.
pub fn encode(cfg: &Config, items: &[Item]) -> Traffic {
    let bit = CLOCK_HZ / cfg.baud;
    let mut t = Timeline::new(u16::from(!cfg.invert));
    let mut expected = Vec::new();
    t.wait(12.0 * bit);
    for &item in items {
        let start = t.now();
        let mut send = |level: bool, bits: f64| {
            t.set(0, level != cfg.invert);
            t.wait(bits * bit);
        };
        let (value, bad_parity, bad_stop) = match item {
            Item::Data(v) => (v, false, false),
            Item::BadParity(v) => (v, true, false),
            Item::BadStop(v) => (v, false, true),
            Item::Break(bits) => {
                send(false, f64::from(bits));
                send(true, 2.0);
                expected.push(Expected::new("break", start).severity(FrameSeverity::Warning));
                continue;
            }
            Item::Gap(tenths) => {
                send(true, f64::from(tenths) / 10.0);
                continue;
            }
        };
        send(false, 1.0);
        let mut ones = 0;
        for i in 0..cfg.data_bits {
            let i = if cfg.msb_first { cfg.data_bits - 1 - i } else { i };
            let level = value >> i & 1 == 1;
            ones += u32::from(level);
            send(level, 1.0);
        }
        match cfg.parity {
            Parity::None => assert!(!bad_parity, "no parity bit to get wrong"),
            Parity::Even => send((ones % 2 == 1) != bad_parity, 1.0),
            Parity::Odd => send((ones % 2 == 0) != bad_parity, 1.0),
        }
        send(!bad_stop, 1.0);
        send(true, f64::from(cfg.stop_bits - 1));
        if bad_stop {
            // Idle, so that the receiver finds the next start bit.
            send(true, 2.0);
        }
        let frame_type = match (bad_stop, bad_parity) {
            (true, _) => "framing_error",
            (_, true) => "parity_error",
            _ => "data",
        };
        let severity = if bad_stop || bad_parity { FrameSeverity::Error } else { FrameSeverity::Normal };
        expected.push(Expected::new(frame_type, start).severity(severity).field("value", value));
    }
    t.set(0, !cfg.invert);
    t.wait(12.0 * bit);
    Traffic { timeline: t, expected, shortest: bit, start_slack: bit }
}
