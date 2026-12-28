use super::{Expected, Traffic};
use crate::signal::{Timeline, CLOCK_HZ};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    /// WS changes one clock before the first bit of the word.
    Philips,
    LeftJustified,
    RightJustified,
}

#[derive(Debug, Clone, Copy)]
pub struct Config {
    pub bit_clock_hz: f64,
    pub format: Format,
    pub word_size: u32,
    /// Clocks per channel; at least `word_size`.
    pub slot_bits: u32,
    /// Level of WS for the left channel: low for Philips, usually high for the other two.
    pub left_high: bool,
}

/// Lines 0..2: SCK, WS, SD. Data changes on the falling edge
/// of SCK and is valid on the rising one.
pub fn encode(cfg: &Config, frames: &[(u32, u32)]) -> Traffic {
    const SCK: usize = 0;
    const WS: usize = 1;
    const SD: usize = 2;
    let half = CLOCK_HZ / cfg.bit_clock_hz / 2.0;
    let padding = cfg.slot_bits - cfg.word_size;

    // One entry per clock: is it the right channel, and the data bit.
    let mut bits: Vec<(bool, bool)> = Vec::new();
    // Clocks of a right channel nobody decodes: the receiver first needs a change of WS.
    let lead = 6;
    bits.extend((0..lead).map(|_| (true, false)));
    for &(left, right) in frames {
        for (right_channel, word) in [(false, left), (true, right)] {
            let word = (0..cfg.word_size).rev().map(|i| word >> i & 1 == 1);
            let pad = (0..padding).map(|_| false);
            let slot: Vec<bool> = if cfg.format == Format::RightJustified {
                pad.chain(word).collect()
            } else {
                word.chain(pad).collect()
            };
            bits.extend(slot.into_iter().map(|b| (right_channel, b)));
        }
    }
    // The change back to left ends the last word.
    bits.extend((0..4).map(|_| (false, false)));
    if cfg.format == Format::Philips {
        // Data one clock later than WS.
        for i in (1..bits.len()).rev() {
            bits[i].1 = bits[i - 1].1;
        }
        bits[0].1 = false;
    }

    let mut t = Timeline::new(if cfg.left_high { 0 } else { 1 << WS });
    t.wait(20.0 * half);
    let first = t.now();
    for (right, sd) in bits {
        t.set(SCK, false);
        t.set(WS, right != cfg.left_high);
        t.set(SD, sd);
        t.wait(half);
        t.set(SCK, true);
        t.wait(half);
    }
    t.set(SCK, false);
    t.wait(20.0 * half);
    t.set(WS, !cfg.left_high);
    t.wait(4.0 * half);

    let mut expected = Vec::new();
    let mut clock = lead + u32::from(cfg.format == Format::Philips);
    for &(left, right) in frames {
        for (frame_type, word) in [("left", left), ("right", right)] {
            let start = first + f64::from(clock) * 2.0 * half;
            expected.push(Expected::new(frame_type, start).field("value", word).field("bits", cfg.word_size));
            clock += cfg.slot_bits;
        }
    }
    // Where a word starts within its slot is a matter of definition.
    Traffic { timeline: t, expected, shortest: half, start_slack: 2.0 * half * f64::from(padding + 2) }
}
