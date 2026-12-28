use super::{Expected, Traffic};
use crate::signal::Timeline;
use bus_badger_core::FrameSeverity;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    Reset { presence: bool },
    /// Must follow a reset with presence.
    RomCommand(u8),
    Byte(u8),
}

/// Bus timing in microseconds.
struct Timing {
    reset: f64,
    presence_wait: f64,
    presence: f64,
    reset_recovery: f64,
    low_one: f64,
    low_zero: f64,
    slot: f64,
}

// Maxim application note 126, recommended values.
const STANDARD: Timing = Timing {
    reset: 480.0,
    presence_wait: 30.0,
    presence: 120.0,
    reset_recovery: 330.0,
    low_one: 6.0,
    low_zero: 60.0,
    slot: 70.0,
};
const OVERDRIVE: Timing = Timing {
    reset: 70.0,
    presence_wait: 3.0,
    presence: 10.0,
    reset_recovery: 40.0,
    low_one: 1.0,
    low_zero: 7.5,
    slot: 10.0,
};

/// Line 0: DQ.
pub fn encode(overdrive: bool, ops: &[Op]) -> Traffic {
    let timing = if overdrive { &OVERDRIVE } else { &STANDARD };
    let mut t = Timeline::new(1);
    let mut expected = Vec::new();
    t.wait_us(timing.slot * 4.0);
    for &op in ops {
        let start = t.now();
        let mut low = |us: f64, then: f64| {
            t.set(0, false);
            t.wait_us(us);
            t.set(0, true);
            t.wait_us(then);
        };
        let value = match op {
            Op::Reset { presence } => {
                low(timing.reset, timing.presence_wait);
                if presence {
                    low(timing.presence, timing.reset_recovery);
                } else {
                    t.wait_us(timing.presence + timing.reset_recovery);
                }
                let severity = if presence { FrameSeverity::Info } else { FrameSeverity::Warning };
                expected.push(Expected::new("reset", start).severity(severity).field("presence", presence));
                continue;
            }
            Op::RomCommand(v) | Op::Byte(v) => v,
        };
        for i in 0..8 {
            let width = if value >> i & 1 == 1 { timing.low_one } else { timing.low_zero };
            low(width, timing.slot - width);
        }
        expected.push(match op {
            Op::RomCommand(_) => {
                Expected::new("rom_command", start).severity(FrameSeverity::Info).field("value", value)
            }
            _ => Expected::new("data", start).field("value", value),
        });
    }
    t.wait_us(timing.slot * 4.0);
    let us = crate::signal::cycles(1e-6);
    Traffic { timeline: t, expected, shortest: timing.low_one * us, start_slack: timing.slot * us }
}
