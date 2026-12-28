//! What a Pico plays: a list of steps, each holding GP0..GP15 at given levels for an exact
//! number of system clock cycles.
//!
//! Protocol encoders write to a [`Timeline`] (independent level changes on numbered lines);
//! [`Timeline::finish`] turns it into the [`Pattern`] that is uploaded. Everything that is
//! checked later is derived from the `Pattern`, i.e. from what is really played, not from
//! what the encoder asked for.

/// System clock of a Pico 2 running MicroPython, and so the time unit of a [`Pattern`]
/// (one cycle = 6.667 ns).
pub const CLOCK_HZ: f64 = 150_000_000.0;

/// Shortest step the PIO program can play (it needs three instructions per step).
pub const MIN_STEP: u64 = 3;
/// Longest step one 32-bit word can hold: a 16-bit counter on top of [`MIN_STEP`].
pub const MAX_STEP: u64 = MIN_STEP + 0xFFFF;
/// The last step is at least this long, so that the DMA has restarted the pattern before
/// the PIO runs out of words.
pub const MIN_LAST_STEP: u64 = 256;

/// Cycles in `seconds`.
pub fn cycles(seconds: f64) -> f64 {
    seconds * CLOCK_HZ
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Step {
    pub mask: u16,
    pub cycles: u64,
}

/// One level change of one line, `at` cycles after the start of the pattern.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Toggle {
    pub at: u64,
    pub level: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pattern {
    steps: Vec<Step>,
    length: u64,
}

impl Pattern {
    pub fn steps(&self) -> &[Step] {
        &self.steps
    }

    /// Cycles until the pattern repeats.
    pub fn length(&self) -> u64 {
        self.length
    }

    pub fn seconds(&self) -> f64 {
        self.length as f64 / CLOCK_HZ
    }

    /// Levels at the start of the pattern, which the Pico also holds before it starts.
    pub fn first_mask(&self) -> u16 {
        self.steps[0].mask
    }

    /// The level changes of GP`line` while the pattern repeats. A change at 0 is the one from
    /// the end of one repetition to the start of the next.
    pub fn toggles(&self, line: usize) -> Vec<Toggle> {
        let bit = |mask: u16| mask >> line & 1 == 1;
        let mut level = bit(self.steps[self.steps.len() - 1].mask);
        let mut at = 0;
        let mut out = Vec::new();
        for step in &self.steps {
            if bit(step.mask) != level {
                level = !level;
                out.push(Toggle { at, level });
            }
            at += step.cycles;
        }
        out
    }

    /// The words the PIO program consumes: levels in the low half, `cycles - 3` in the high.
    pub fn words(&self) -> Vec<u32> {
        let mut words = Vec::with_capacity(self.steps.len());
        for step in &self.steps {
            let mut left = step.cycles;
            while left > 0 {
                // Never leave a remainder that is too short to be played.
                let take = if left <= MAX_STEP { left } else { MAX_STEP.min(left - MIN_STEP) };
                words.push(u32::from(step.mask) | (((take - MIN_STEP) as u32) << 16));
                left -= take;
            }
        }
        words
    }

    /// The pattern with `line` high all the time.
    pub fn hold_high(mut self, line: usize) -> Pattern {
        self.steps.iter_mut().for_each(|s| s.mask |= 1 << line);
        self
    }

    /// The pattern with line `i` moved to GP`to[i]`. Lines not listed are dropped; pins not
    /// listed stay low.
    pub fn remap(&self, to: &[usize]) -> Pattern {
        let mut steps: Vec<Step> = Vec::with_capacity(self.steps.len());
        for step in &self.steps {
            let mask = to
                .iter()
                .enumerate()
                .fold(0u16, |mask, (line, &pin)| mask | ((step.mask >> line & 1) << pin));
            match steps.last_mut() {
                Some(last) if last.mask == mask => last.cycles += step.cycles,
                _ => steps.push(Step { mask, cycles: step.cycles }),
            }
        }
        Pattern { steps, length: self.length }
    }
}

/// Level changes on up to 16 lines, written in time order by moving a cursor forward.
#[derive(Debug, Clone)]
pub struct Timeline {
    initial: u16,
    levels: u16,
    now: f64,
    changes: Vec<(f64, usize, bool)>,
}

impl Timeline {
    /// `initial`: level of each line (bit `n` = line `n`) before anything happens.
    pub fn new(initial: u16) -> Self {
        Self { initial, levels: initial, now: 0.0, changes: Vec::new() }
    }

    /// Position of the cursor in cycles.
    pub fn now(&self) -> f64 {
        self.now
    }

    pub fn level(&self, line: usize) -> bool {
        self.levels >> line & 1 == 1
    }

    /// Change `line` at the cursor.
    pub fn set(&mut self, line: usize, level: bool) {
        if self.level(line) != level {
            self.levels ^= 1 << line;
            self.changes.push((self.now, line, level));
        }
    }

    /// Move the cursor. Fractions of a cycle add up; they are only rounded per level change.
    pub fn wait(&mut self, cycles: f64) {
        assert!(cycles >= 0.0, "time only moves forward");
        self.now += cycles;
    }

    pub fn wait_us(&mut self, us: f64) {
        self.wait(cycles(us * 1e-6));
    }

    /// Play `other` at the same time as this timeline, its line `i` being line `i + offset`.
    pub fn overlay(&mut self, other: &Timeline, offset: usize) {
        self.initial |= other.initial << offset;
        self.levels |= other.levels << offset;
        self.now = self.now.max(other.now);
        self.changes
            .extend(other.changes.iter().map(|&(at, line, level)| (at, line + offset, level)));
    }

    /// Changes that are closer together than the PIO can play are moved apart (by at most a
    /// few cycles).
    pub fn finish(mut self) -> Pattern {
        self.changes.sort_by(|a, b| a.0.total_cmp(&b.0));
        let mut steps = vec![Step { mask: self.initial, cycles: 0 }];
        let mut step_start = 0u64;
        for (at, line, level) in self.changes {
            let mut at = (at.round() as u64).max(step_start);
            if at != step_start {
                at = at.max(step_start + MIN_STEP);
            }
            let last = steps.len() - 1;
            let mask = if level { steps[last].mask | 1 << line } else { steps[last].mask & !(1 << line) };
            if at == step_start {
                steps[last].mask = mask;
            } else {
                steps[last].cycles = at - step_start;
                steps.push(Step { mask, cycles: 0 });
                step_start = at;
            }
        }
        let end = (self.now.round() as u64).max(step_start + MIN_LAST_STEP);
        let last = steps.len() - 1;
        steps[last].cycles = end - step_start;
        Pattern { steps, length: end }
    }
}

/// Small deterministic random generator (SplitMix64), so that a seed reproduces a test on
/// every platform and release.
#[derive(Debug, Clone)]
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Self(seed)
    }

    /// A generator for one named test: adding or removing other tests does not change it.
    pub fn for_test(seed: u64, name: &str) -> Self {
        let hash = name
            .bytes()
            .fold(0xCBF2_9CE4_8422_2325u64, |h, b| (h ^ u64::from(b)).wrapping_mul(0x100_0000_01B3));
        Self(seed ^ hash)
    }

    pub fn bits(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// A number in `lo..=hi`.
    pub fn range(&mut self, lo: u64, hi: u64) -> u64 {
        lo + self.bits() % (hi - lo + 1)
    }

    pub fn byte(&mut self) -> u8 {
        self.bits() as u8
    }

    pub fn bytes(&mut self, n: usize) -> Vec<u8> {
        (0..n).map(|_| self.byte()).collect()
    }

    /// Uniform in `0.0..1.0`.
    pub fn unit(&mut self) -> f64 {
        (self.bits() >> 11) as f64 / (1u64 << 53) as f64
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changes_become_steps_and_words_with_exact_durations() {
        let mut t = Timeline::new(0b10);
        t.wait(10.4);
        t.set(0, true);
        t.wait(10.4); // 20.8 -> 21: fractions add up instead of being rounded each time
        t.set(1, false);
        t.wait(200_000.0);
        t.set(0, false);
        t.wait(300.0);
        let p = t.finish();
        assert_eq!(
            p.steps(),
            [
                Step { mask: 0b10, cycles: 10 },
                Step { mask: 0b11, cycles: 11 },
                Step { mask: 0b01, cycles: 200_000 },
                Step { mask: 0b00, cycles: 300 },
            ]
        );
        assert_eq!(p.length(), 200_321);

        // The words say the same, with the long step split into playable pieces.
        let words = p.words();
        let mut played: Vec<(u16, u64)> = Vec::new();
        for w in words {
            let (mask, cycles) = (w as u16, u64::from(w >> 16) + MIN_STEP);
            match played.last_mut() {
                Some(last) if last.0 == mask => last.1 += cycles,
                _ => played.push((mask, cycles)),
            }
        }
        assert_eq!(played, [(0b10, 10), (0b11, 11), (0b01, 200_000), (0b00, 300)]);
    }

    #[test]
    fn a_long_step_never_leaves_an_unplayable_remainder() {
        for extra in 0..8 {
            let mut t = Timeline::new(0);
            t.wait((MAX_STEP * 2 + extra) as f64);
            let total: u64 = t.finish().words().iter().map(|w| u64::from(w >> 16) + MIN_STEP).sum();
            assert_eq!(total, MAX_STEP * 2 + extra);
        }
    }

    #[test]
    fn changes_too_close_together_are_moved_apart_and_none_is_lost() {
        let mut t = Timeline::new(0);
        t.wait(100.0);
        t.set(0, true);
        t.wait(1.0);
        t.set(1, true);
        t.wait(1.0);
        t.set(0, false);
        let p = t.finish();
        assert!(p.steps().iter().all(|s| s.cycles >= MIN_STEP));
        assert_eq!(p.toggles(0), [Toggle { at: 100, level: true }, Toggle { at: 103, level: false }]);
        // Line 1 ends high but starts low, so repeating the pattern changes it at 0.
        assert_eq!(p.toggles(1), [Toggle { at: 0, level: false }, Toggle { at: 103, level: true }]);
    }

    #[test]
    fn remap_moves_lines_to_pins() {
        let mut t = Timeline::new(0b01);
        t.wait(50.0);
        t.set(1, true);
        t.wait(50.0);
        t.set(0, false);
        t.wait(50.0);
        t.set(1, false);
        let p = t.finish();
        let moved = p.remap(&[7, 2]);
        assert_eq!(moved.toggles(7), p.toggles(0));
        assert_eq!(moved.toggles(2), p.toggles(1));
        assert_eq!(moved.length(), p.length());
        assert_eq!(moved.first_mask(), 1 << 7);
    }
}
