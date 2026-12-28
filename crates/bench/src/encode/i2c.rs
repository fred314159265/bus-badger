use super::{Expected, Traffic};
use crate::signal::{Timeline, CLOCK_HZ};
use bus_badger_core::FrameSeverity;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    /// START, or repeated START inside a transfer.
    Start,
    Address { address: u8, read: bool, ack: bool },
    /// Both bytes of a 10-bit write address.
    Address10 { address: u16, ack: bool },
    Data { value: u8, ack: bool },
    /// Only the first bits of a byte; a STOP or START must follow.
    Partial { value: u8, bits: u32 },
    Stop,
    /// Idle bus for this many clock periods.
    Idle(u32),
}

const SCL: usize = 0;
const SDA: usize = 1;

/// Lines 0 and 1: SCL and SDA.
pub fn encode(clock_hz: f64, ops: &[Op]) -> Traffic {
    let period = CLOCK_HZ / clock_hz;
    // Low for 56 % of the period: fast mode asks for 1.3 us of the 2.5 us, and only 0.6 us high.
    // Data changes in the middle of the low time.
    let low = period * 0.28;
    let high = period * 0.44;
    let mut t = Timeline::new(0b11);
    let mut expected = Vec::new();
    let mut in_transfer = false;
    t.wait(8.0 * period);

    // Clock one bit; SCL is low before and after.
    let bit = |t: &mut Timeline, level: bool| {
        t.wait(low);
        t.set(SDA, level);
        t.wait(low);
        t.set(SCL, true);
        t.wait(high);
        t.set(SCL, false);
    };
    let byte = |t: &mut Timeline, value: u8, ack: bool| {
        let start = t.now() + 2.0 * low;
        for i in (0..8).rev() {
            bit(t, value >> i & 1 == 1);
        }
        bit(t, !ack);
        start
    };
    let nack = |ack: bool| if ack { FrameSeverity::Normal } else { FrameSeverity::Warning };

    for &op in ops {
        match op {
            Op::Start => {
                if in_transfer {
                    t.wait(low);
                    t.set(SDA, true);
                    t.wait(low);
                    t.set(SCL, true);
                    t.wait(high);
                }
                let kind = if in_transfer { "repeated_start" } else { "start" };
                expected.push(Expected::new(kind, t.now()));
                t.set(SDA, false);
                t.wait(high);
                t.set(SCL, false);
                in_transfer = true;
            }
            Op::Address { address, read, ack } => {
                let start = byte(&mut t, address << 1 | u8::from(read), ack);
                expected.push(
                    Expected::new("address", start)
                        .severity(nack(ack))
                        .field("address", address)
                        .field("rw", if read { "read" } else { "write" })
                        .field("ack", ack),
                );
            }
            Op::Address10 { address, ack } => {
                let start = byte(&mut t, 0b1111_0000 | ((address >> 8) as u8) << 1, true);
                byte(&mut t, address as u8, ack);
                expected.push(
                    Expected::new("address", start)
                        .severity(nack(ack))
                        .field("address", address)
                        .field("rw", "write")
                        .field("ten_bit", true)
                        .field("ack", ack),
                );
            }
            Op::Data { value, ack } => {
                let start = byte(&mut t, value, ack);
                expected.push(Expected::new("data", start).field("value", value).field("ack", ack));
            }
            Op::Partial { value, bits } => {
                let start = t.now() + 2.0 * low;
                for i in 0..bits {
                    bit(&mut t, value >> (7 - i) & 1 == 1);
                }
                expected.push(
                    Expected::new("incomplete_byte", start).severity(FrameSeverity::Warning).field("bits", bits),
                );
            }
            Op::Stop => {
                t.wait(low);
                t.set(SDA, false);
                t.wait(low);
                t.set(SCL, true);
                t.wait(high);
                expected.push(Expected::new("stop", t.now()));
                t.set(SDA, true);
                t.wait(period);
                in_transfer = false;
            }
            Op::Idle(periods) => t.wait(f64::from(periods) * period),
        }
    }
    assert!(!in_transfer, "traffic must end with a STOP");
    t.wait(8.0 * period);
    Traffic { timeline: t, expected, shortest: low, start_slack: period }
}
