//! A simulated bench: "captures" a pattern the way an analyzer with its own clock would,
//! optionally with something wrong. It lets every test run without hardware, and shows that
//! the bench notices the faults it exists to find.

use crate::signal::{Pattern, Rng, CLOCK_HZ};
use anyhow::Result;
use bus_badger_core::{CaptureStore, ChannelInfo};

/// Something that goes wrong on a real bench.
#[derive(Debug, Clone, PartialEq)]
pub enum Fault {
    /// `count` samples are missing from sample `at` on.
    Lose { at: u64, count: u64 },
    /// The `count` samples before `at` are recorded twice.
    Repeat { at: u64, count: u64 },
    Swap(usize, usize),
    Stuck { channel: usize, high: bool },
    /// Two wires touch: both show the AND of the two signals.
    Short(usize, usize),
    /// Channel inverted.
    Invert(usize),
    /// The channel is recorded this many samples late.
    Late { channel: usize, samples: u64 },
    /// One wrong sample.
    Spike { channel: usize, at: u64 },
}

#[derive(Debug, Clone)]
pub struct Bench {
    /// Error of the analyzer's clock against the Pico's.
    pub ppm: f64,
    /// Random displacement of every edge, plus or minus.
    pub jitter_ns: f64,
    /// Constant delay of channel `n`: `n * skew_ns`.
    pub skew_ns: f64,
    /// How much later falling edges are seen than rising ones.
    pub fall_ns: f64,
    pub faults: Vec<Fault>,
    pub rng: Rng,
}

impl Bench {
    /// Two real crystals, short wires, nothing wrong.
    pub fn realistic(seed: u64) -> Self {
        let mut rng = Rng::new(seed);
        Self {
            ppm: rng.unit() * 80.0 - 40.0,
            jitter_ns: 0.5,
            skew_ns: 0.2,
            fall_ns: 1.0,
            faults: Vec::new(),
            rng,
        }
    }

    /// Record `samples` samples of GP`pins[i]` as channel `i`. `offset` is the pattern time
    /// (in cycles) of the first sample: any value for a repeating pattern; for one that is
    /// played `repeats` times, a negative value is a capture that starts before it.
    pub fn capture(
        &mut self,
        pattern: &Pattern,
        pins: &[usize],
        rate: u64,
        samples: u64,
        offset: f64,
        repeats: Option<u64>,
    ) -> Result<CaptureStore> {
        let words = self.record(pattern, pins, rate, samples, offset, repeats);
        let channels = (0..pins.len()).map(|i| ChannelInfo::new(i, format!("D{i}"))).collect();
        let mut store = CaptureStore::new(rate, channels)?;
        store.try_push_interleaved_samples(&words)?;
        Ok(store)
    }

    /// The samples of [`Bench::capture`], with GP`pins[i]` as bit `i`.
    pub fn record(
        &mut self,
        pattern: &Pattern,
        pins: &[usize],
        rate: u64,
        samples: u64,
        offset: f64,
        repeats: Option<u64>,
    ) -> Vec<u64> {
        let lost: u64 = self
            .faults
            .iter()
            .map(|f| if let Fault::Lose { count, .. } = f { *count } else { 0 })
            .sum();
        let total = samples + lost;
        let per_cycle = rate as f64 * (1.0 + self.ppm * 1e-6) / CLOCK_HZ;
        let length = pattern.length() as f64;
        let ns = rate as f64 * 1e-9;

        let mut words = vec![0u64; total as usize];
        for (channel, &pin) in pins.iter().enumerate() {
            let toggles = pattern.toggles(pin);
            let mut level = pattern.first_mask() >> pin & 1 == 1;
            if toggles.is_empty() {
                if level {
                    words.iter_mut().for_each(|w| *w |= 1 << channel);
                }
                continue;
            }
            let mut from = 0u64;
            let first_round = if repeats.is_some() { 0 } else { (offset / length).floor() as i64 - 1 };
            if repeats.is_none() {
                level = !toggles[0].level;
            }
            let last_round = repeats.map_or(i64::MAX, |r| r as i64);
            'rounds: for round in first_round..last_round {
                for t in &toggles {
                    let delay = channel as f64 * self.skew_ns
                        + if t.level { 0.0 } else { self.fall_ns }
                        + (self.rng.unit() * 2.0 - 1.0) * self.jitter_ns;
                    let at = (round as f64 * length + t.at as f64 - offset) * per_cycle + delay * ns;
                    let to = (at.ceil().max(0.0) as u64).clamp(from, total);
                    if level {
                        words[from as usize..to as usize].iter_mut().for_each(|w| *w |= 1 << channel);
                    }
                    level = t.level;
                    from = to;
                    if to >= total {
                        break 'rounds;
                    }
                }
            }
            if level {
                words[from as usize..].iter_mut().for_each(|w| *w |= 1 << channel);
            }
        }

        for fault in &self.faults {
            let bit = |w: u64, c: usize| w >> c & 1;
            match *fault {
                Fault::Lose { at, count } => {
                    let at = (at as usize).min(words.len());
                    let end = (at + count as usize).min(words.len());
                    words.drain(at..end);
                }
                Fault::Repeat { at, count } => {
                    let at = (at as usize).min(words.len());
                    let again = words[at.saturating_sub(count as usize)..at].to_vec();
                    words.splice(at..at, again);
                }
                Fault::Swap(a, b) => words.iter_mut().for_each(|w| {
                    let differ = bit(*w, a) ^ bit(*w, b);
                    *w ^= differ << a | differ << b;
                }),
                Fault::Stuck { channel, high } => {
                    words.iter_mut().for_each(|w| *w = *w & !(1 << channel) | u64::from(high) << channel)
                }
                Fault::Short(a, b) => words.iter_mut().for_each(|w| {
                    let both = bit(*w, a) & bit(*w, b);
                    *w = *w & !(1 << a | 1 << b) | both << a | both << b;
                }),
                Fault::Invert(channel) => words.iter_mut().for_each(|w| *w ^= 1 << channel),
                Fault::Late { channel, samples } => {
                    for i in (samples as usize..words.len()).rev() {
                        let before = bit(words[i - samples as usize], channel);
                        words[i] = words[i] & !(1 << channel) | before << channel;
                    }
                }
                Fault::Spike { channel, at } => {
                    if let Some(w) = words.get_mut(at as usize) {
                        *w ^= 1 << channel;
                    }
                }
            }
        }
        words.truncate(samples as usize);
        words
    }
}
