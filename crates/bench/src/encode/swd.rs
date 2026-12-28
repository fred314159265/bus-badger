use super::{Expected, Traffic};
use crate::signal::{Timeline, CLOCK_HZ};
use bus_badger_core::FrameSeverity;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ack {
    Ok,
    Wait,
    Fault,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    /// More than 50 clocks with SWDIO high.
    LineReset,
    JtagToSwd,
    /// `address`: 0x0, 0x4, 0x8 or 0xC.
    Transfer { ap: bool, read: bool, address: u8, ack: Ack, value: u32, bad_parity: bool },
    /// Clocks with SWDIO low.
    Idle(u32),
}

/// Lines 0 and 1: SWCLK and SWDIO, as in the ARM Debug Interface v5 specification. The host
/// changes SWDIO while the clock is low; the target changes it after the rising edge.
pub fn encode(clock_hz: f64, ops: &[Op]) -> Traffic {
    const CLK: usize = 0;
    const DIO: usize = 1;
    let half = CLOCK_HZ / clock_hz / 2.0;
    let mut t = Timeline::new(0);
    let mut expected = Vec::new();
    t.wait(20.0 * half);

    // The clock is low between bits. Both return when the bit is on the line.
    let host = |t: &mut Timeline, bit: bool| {
        t.set(DIO, bit);
        t.wait(half);
        t.set(CLK, true);
        t.wait(half);
        t.set(CLK, false);
        t.now() - 2.0 * half
    };
    let target = |t: &mut Timeline, next: Option<bool>| {
        // The host samples the current bit on this rising edge; the target then puts the next
        // one on the line.
        t.wait(half);
        t.set(CLK, true);
        if let Some(next) = next {
            t.wait(half / 4.0);
            t.set(DIO, next);
            t.wait(half * 3.0 / 4.0);
        } else {
            t.wait(half);
        }
        t.set(CLK, false);
        t.now() - half
    };

    for &op in ops {
        match op {
            Op::Idle(clocks) => (0..clocks).for_each(|_| {
                host(&mut t, false);
            }),
            Op::LineReset => {
                let start = t.now();
                (0..56).for_each(|_| {
                    host(&mut t, true);
                });
                expected.push(Expected::new("line_reset", start).field("clocks", 56));
            }
            Op::JtagToSwd => {
                let start = t.now();
                (0..16).for_each(|i| {
                    host(&mut t, 0xE79Eu16 >> i & 1 == 1);
                });
                expected.push(Expected::new("jtag_to_swd", start));
            }
            Op::Transfer { ap, read, address, ack, value, bad_parity } => {
                let (a2, a3) = (address >> 2 & 1 == 1, address >> 3 & 1 == 1);
                let parity = ap ^ read ^ a2 ^ a3;
                let start = t.now();
                for bit in [true, ap, read, a2, a3, parity, false, true] {
                    host(&mut t, bit);
                }
                let mut reply = match ack {
                    Ack::Ok => vec![true, false, false],
                    Ack::Wait => vec![false, true, false],
                    Ack::Fault => vec![false, false, true],
                };
                let mut data: Vec<bool> = (0..32).map(|i| value >> i & 1 == 1).collect();
                data.push((value.count_ones() % 2 == 1) != bad_parity);
                let transferred = ack == Ack::Ok;
                if transferred && read {
                    reply.append(&mut data);
                }
                // Turnaround: one clock in which nobody has to drive the line. The target's
                // first bit appears after its rising edge.
                target(&mut t, Some(reply[0]));
                let ack_start = t.now();
                for i in 0..reply.len() {
                    // The last bit stays until the turnaround back to the host.
                    target(&mut t, reply.get(i + 1).copied());
                }
                target(&mut t, None);
                let data_start = if read { ack_start + 6.0 * half } else { t.now() };
                if transferred && !read {
                    for bit in data {
                        host(&mut t, bit);
                    }
                }

                let port = if ap { "AP" } else { "DP" };
                let direction = if read { "read" } else { "write" };
                let (ack_name, ack_severity) = match ack {
                    Ack::Ok => ("OK", FrameSeverity::Normal),
                    Ack::Wait => ("WAIT", FrameSeverity::Warning),
                    Ack::Fault => ("FAULT", FrameSeverity::Error),
                };
                let severity = if transferred && bad_parity { FrameSeverity::Error } else { ack_severity };
                let mut transaction = Expected::new("transaction", start)
                    .severity(severity)
                    .field("port", port)
                    .field("direction", direction)
                    .field("address", address)
                    .field("ack", ack_name);
                if transferred {
                    transaction = transaction.field("value", value).field("data_parity_ok", !bad_parity);
                }
                expected.push(transaction);
                // The decoder also reports the parts.
                expected.push(Expected::new("request", start).field("address", address).field("parity_ok", true));
                expected.push(Expected::new("ack", ack_start).severity(ack_severity).field("ack", ack_name));
                if transferred {
                    let severity = if bad_parity { FrameSeverity::Error } else { FrameSeverity::Normal };
                    expected.push(
                        Expected::new("data", data_start)
                            .severity(severity)
                            .field("value", value)
                            .field("parity_ok", !bad_parity),
                    );
                }
            }
        }
    }
    t.set(DIO, false);
    t.wait(20.0 * half);
    Traffic { timeline: t, expected, shortest: half, start_slack: 4.0 * half }
}
