//! The signal used to check that every sample arrives, once, on the right channel.

use crate::signal::{Pattern, Rng, Timeline};

/// Random pulses on `lines` lines, different on each. No level lasts shorter than
/// `shortest` cycles or longer than about six times that, so a gap in the capture never
/// falls into a quiet stretch. The widths are not multiples of a common unit, so that edges
/// fall anywhere between two samples (see `align`).
pub fn random_pulses(lines: usize, shortest: f64, changes: usize, rng: &mut Rng) -> Pattern {
    let mut t = Timeline::new(0);
    // One queue of changes over all lines keeps the total within the Pico's memory.
    let mut next: Vec<f64> = (0..lines).map(|_| shortest * (1.0 + 2.0 * rng.unit())).collect();
    for _ in 0..changes {
        let line = (0..lines).min_by(|&a, &b| next[a].total_cmp(&next[b])).expect("at least one line");
        t.wait((next[line] - t.now()).max(0.0));
        t.set(line, !t.level(line));
        // Mostly short pulses, some long ones.
        let stretch = rng.unit();
        next[line] = t.now() + shortest * (1.0 + 5.0 * stretch * stretch);
    }
    // End as it began: all lines low, each after a full pulse.
    while let Some(line) = (0..lines).filter(|&l| t.level(l)).min_by(|&a, &b| next[a].total_cmp(&next[b])) {
        t.wait((next[line] - t.now()).max(0.0));
        t.set(line, false);
    }
    t.wait(shortest * 2.0);
    t.finish()
}
