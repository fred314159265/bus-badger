use super::{Expected, Traffic};
use crate::signal::{Timeline, CLOCK_HZ};
use bus_badger_core::FrameSeverity;

#[derive(Debug, Clone, Copy)]
pub struct Config {
    pub clock_hz: f64,
    pub cpol: bool,
    pub cpha: bool,
    pub word_size: u32,
    pub lsb_first: bool,
    pub cs_active_low: bool,
}

impl Config {
    pub fn new(clock_hz: f64, mode: u8) -> Self {
        Self {
            clock_hz,
            cpol: mode & 2 != 0,
            cpha: mode & 1 != 0,
            word_size: 8,
            lsb_first: false,
            cs_active_low: true,
        }
    }
}

/// Words `(MOSI, MISO)` sent while CS is active, then `extra_bits` more bits, which make an
/// incomplete word.
#[derive(Debug, Clone, Default)]
pub struct Transaction {
    pub words: Vec<(u32, u32)>,
    pub extra_bits: u32,
}

/// Lines 0..3: CLK, MOSI, MISO, CS.
pub fn encode(cfg: &Config, transactions: &[Transaction]) -> Traffic {
    const CLK: usize = 0;
    const MOSI: usize = 1;
    const MISO: usize = 2;
    const CS: usize = 3;
    let half = CLOCK_HZ / cfg.clock_hz / 2.0;
    let mut t = Timeline::new(u16::from(cfg.cpol) | u16::from(cfg.cs_active_low) << CS);
    let mut expected = Vec::new();
    t.wait(20.0 * half);
    for transaction in transactions {
        let select = t.now();
        t.set(CS, !cfg.cs_active_low);
        t.wait(2.0 * half);
        let mut bit = |mosi: bool, miso: bool| {
            // CPHA 0: data is valid before the leading edge. CPHA 1: it changes on it, and is
            // valid on the trailing edge.
            if cfg.cpha {
                t.set(CLK, !cfg.cpol);
            }
            t.set(MOSI, mosi);
            t.set(MISO, miso);
            t.wait(half);
            t.set(CLK, if cfg.cpha { cfg.cpol } else { !cfg.cpol });
            t.wait(half);
            if !cfg.cpha {
                t.set(CLK, cfg.cpol);
            }
            t.now() - 2.0 * half
        };
        let order = |i: u32| if cfg.lsb_first { i } else { cfg.word_size - 1 - i };
        let mut transfers = Vec::new();
        for &(mosi, miso) in &transaction.words {
            let mut start = f64::MAX;
            for i in (0..cfg.word_size).map(order) {
                start = start.min(bit(mosi >> i & 1 == 1, miso >> i & 1 == 1));
            }
            transfers.push(Expected::new("transfer", start).field("mosi", mosi).field("miso", miso));
        }
        if transaction.extra_bits > 0 {
            let mut start = f64::MAX;
            for i in 0..transaction.extra_bits {
                start = start.min(bit(i % 2 == 0, i % 2 == 1));
            }
            transfers.push(
                Expected::new("incomplete_word", start)
                    .severity(FrameSeverity::Warning)
                    .field("bits", transaction.extra_bits),
            );
        }
        t.wait(2.0 * half);
        t.set(CS, cfg.cs_active_low);
        t.wait(6.0 * half);
        if !transaction.words.is_empty() {
            let list = |f: fn(&(u32, u32)) -> u32| transaction.words.iter().map(f).collect::<Vec<_>>();
            expected.push(
                Expected::new("transaction", select)
                    .field("mosi_words", list(|w| w.0))
                    .field("miso_words", list(|w| w.1)),
            );
        }
        expected.append(&mut transfers);
    }
    t.set(MOSI, false);
    t.set(MISO, false);
    t.wait(20.0 * half);
    Traffic { timeline: t, expected, shortest: half, start_slack: 4.0 * half }
}
