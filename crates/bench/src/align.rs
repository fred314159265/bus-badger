//! Lines a capture up with the pattern that was played, and checks that they are the same
//! signal: every edge there, no edge too many, no samples lost or repeated.
//!
//! The Pico and the analyzer have separate crystals, and the capture starts at a random point
//! of the repeating pattern. So the relation between the two is a straight line,
//! `sample = origin + ratio * cycle`, with both numbers unknown (`ratio` within some ppm of
//! nominal). An ideal capture shows an edge at the first sample after it happened, so
//! `sample index - line` stays within a band **one sample wide**. If samples are lost or
//! repeated, the edges after that point sit on a shifted line, and no single line keeps all of
//! them within the band. That is the test: find the line with the narrowest band, and check
//! the width. It needs no common clock.
//!
//! What it cannot see: with two free-running clocks, one sample more or less can be explained
//! by the clocks as long as the edges do not use the whole band, and so can a loss of exactly
//! one repetition of the pattern. `tests/fault_detection.rs` measures what is found in
//! practice; the test patterns are made to use the band, and are longer than any transfer.

use crate::signal::{Pattern, Toggle, CLOCK_HZ};
use bus_badger_core::{CaptureStore, Edge};
use serde::Serialize;
use std::fmt;

/// How far reality may be from an ideal capture.
#[derive(Debug, Clone, Copy)]
pub struct Tolerance {
    /// Largest believable difference between the two crystals.
    pub ppm: f64,
    /// Largest difference in delay between edges of one line and direction, plus jitter.
    pub edge_ns: f64,
}

impl Default for Tolerance {
    fn default() -> Self {
        // Crystals are typically within 30 ppm each.
        Self { ppm: 200.0, edge_ns: 5.0 }
    }
}

impl Tolerance {
    /// Allowance on top of the one sample of an ideal capture, in samples.
    fn extra(&self, sample_rate: f64) -> f64 {
        0.05 + self.edge_ns * 1e-9 * sample_rate
    }
}

/// Which capture channel shows which Pico pin.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Probe {
    /// GP number on the Pico, i.e. bit of the pattern mask.
    pub pin: usize,
    /// Index in the `CaptureStore`.
    pub store: usize,
    /// Label on the analyzer (`D<n>`).
    pub device: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Problem {
    /// The channel never changes although its pin does.
    Stuck { device: usize, level: u8, expected_edges: u64 },
    /// The channel changes, or is at the wrong level, although its pin is constant.
    NotQuiet { device: usize, level: u8, edges: u64 },
    /// The capture matches no part of the pattern.
    NoMatch { device: usize, edges: u64, expected_edges: u64 },
    /// More than one part of the pattern fits: the test pattern is not good enough.
    Ambiguous { device: usize },
    /// From `sample` on the signal is `samples` later than before (negative: samples are
    /// missing from the capture).
    Shift { device: usize, sample: u64, samples: i64 },
    MissingEdge { device: usize, sample: u64, rising: bool },
    ExtraEdge { device: usize, sample: u64, rising: bool },
    /// The edges do not fit a straight line closely enough: a few samples lost or repeated,
    /// or an unstable clock.
    Uneven { device: usize, from: u64, to: u64, band: f64, allowed: f64 },
    /// The sample rate is off by more than the crystals can explain.
    WrongRate { ppm: f64, allowed: f64 },
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let dir = |rising: &bool| if *rising { "rising" } else { "falling" };
        match self {
            Self::Stuck { device, level, expected_edges } => write!(
                f,
                "D{device} never changes (always {level}); about {expected_edges} edges were sent. Loose wire, wrong threshold, or a dead channel"
            ),
            Self::NotQuiet { device, level, edges } => write!(
                f,
                "D{device} should be constant but starts at {level} and has {edges} edges. Floating or crossed wire, or crosstalk"
            ),
            Self::NoMatch { device, edges, expected_edges } => write!(
                f,
                "D{device} shows a different signal from the one sent ({edges} edges, about {expected_edges} expected)"
            ),
            Self::Ambiguous { device } => write!(f, "D{device}: the capture fits the pattern in more than one place"),
            Self::Shift { device, sample, samples } => write!(
                f,
                "about {} samples {} near sample {sample} (seen on D{device})",
                samples.abs(),
                if *samples < 0 { "are missing" } else { "too many" }
            ),
            Self::MissingEdge { device, sample, rising } => {
                write!(f, "D{device}: {} edge missing near sample {sample}", dir(rising))
            }
            Self::ExtraEdge { device, sample, rising } => {
                write!(f, "D{device}: unexpected {} edge at sample {sample}", dir(rising))
            }
            Self::Uneven { device, from, to, band, allowed } => write!(
                f,
                "D{device}: edges between samples {from} and {to} spread over {band:.2} samples ({allowed:.2} allowed). A few samples lost or repeated, or an unstable clock"
            ),
            Self::WrongRate { ppm, allowed } => {
                write!(f, "sample rate is off by {ppm:.0} ppm ({allowed:.0} allowed)")
            }
        }
    }
}

/// An edge of the capture and the level change of the pattern it shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Match {
    sample: u64,
    cycle: u64,
    rising: bool,
}

/// A capture lined up with its pattern.
#[derive(Debug, Clone)]
pub struct Fit {
    /// Matched edges on the reference line, in order.
    anchors: Vec<Match>,
    ratio: f64,
    /// Difference of the two clocks (positive: the analyzer samples faster than it says).
    /// `None` if the capture is too short to tell.
    pub ppm: Option<f64>,
    /// Widest band of edge positions found, in samples (1.0 or less is ideal). 0 if no channel
    /// has enough edges to measure it.
    pub band: f64,
    pub edges: u64,
    /// Channel, its average delay relative to the reference channel in nanoseconds, and the
    /// number of edges that is the average of.
    pub skew_ns: Vec<(usize, f64, usize)>,
}

impl Fit {
    /// Where pattern time `cycle` (counted on across repetitions) is in the capture. Can be
    /// outside of it.
    pub fn sample(&self, cycle: f64) -> f64 {
        let i = self.anchors.partition_point(|a| (a.cycle as f64) < cycle);
        match (i.checked_sub(1).map(|i| self.anchors[i]), self.anchors.get(i)) {
            (Some(a), Some(&b)) if b.cycle > a.cycle => {
                a.sample as f64 + (cycle - a.cycle as f64) * (b.sample - a.sample) as f64 / (b.cycle - a.cycle) as f64
            }
            (Some(a), _) => a.sample as f64 + (cycle - a.cycle as f64) * self.ratio,
            (None, Some(&b)) => b.sample as f64 - (b.cycle as f64 - cycle) * self.ratio,
            (None, None) => 0.0,
        }
    }

    /// Pattern time at sample 0.
    pub fn first_cycle(&self) -> f64 {
        self.anchors.first().map_or(0.0, |a| a.cycle as f64 - a.sample as f64 / self.ratio)
    }

    pub fn samples_per_cycle(&self) -> f64 {
        self.ratio
    }
}

#[derive(Debug, Clone, Default)]
pub struct Alignment {
    pub fit: Option<Fit>,
    pub problems: Vec<Problem>,
}

/// The edges of one line over all repetitions, numbered from the first repetition on.
struct Expected {
    toggles: Vec<Toggle>,
    length: u64,
    repeats: Option<u64>,
}

impl Expected {
    fn new(pattern: &Pattern, pin: usize, repeats: Option<u64>) -> Self {
        let mut toggles = pattern.toggles(pin);
        if repeats.is_some() {
            // The levels before the first repetition are those it starts with.
            assert!(
                toggles.first().is_none_or(|t| t.at != 0),
                "a pattern that is played a fixed number of times must end as it starts"
            );
        }
        toggles.shrink_to_fit();
        Self { toggles, length: pattern.length(), repeats }
    }

    fn get(&self, n: usize) -> Option<Toggle> {
        let m = self.toggles.len();
        let round = (n / m) as u64;
        if self.repeats.is_some_and(|r| round >= r) {
            return None;
        }
        let t = self.toggles[n % m];
        Some(Toggle { at: t.at + round * self.length, level: t.level })
    }

    /// Edges per sample, for "about this many expected".
    fn count_in(&self, samples: u64, nominal: f64) -> u64 {
        let rounds = samples as f64 / nominal / self.length as f64;
        let rounds = self.repeats.map_or(rounds, |r| rounds.min(r as f64));
        (rounds * self.toggles.len() as f64).round() as u64
    }
}

/// How many edges are compared before a position in the pattern counts as a candidate.
const PROBE_EDGES: usize = 48;
const MAX_REPORTED: usize = 12;

struct Aligner<'a> {
    nominal: f64,
    extra: f64,
    tol: &'a Tolerance,
}

/// Result of following the pattern along one channel.
struct Track {
    matched: Vec<Match>,
    /// Index of the first capture edge that did not fit, and the pattern edge expected there.
    failed: Option<(usize, Option<Toggle>, f64)>,
}

impl Aligner<'_> {
    /// Follow the pattern from capture edge `first` = pattern edge `start`.
    fn track(&self, edges: &[Edge], first: usize, expected: &Expected, start: usize, limit: usize) -> Track {
        let mut matched: Vec<Match> = Vec::new();
        for (k, edge) in edges[first..].iter().take(limit).enumerate() {
            let want = expected.get(start + k);
            let Some(toggle) = want else {
                return Track { matched, failed: Some((first + k, None, f64::NAN)) };
            };
            if let (Some(&begin), Some(&last)) = (matched.first(), matched.last()) {
                // The longer the stretch that already fits, the better the rate is known.
                let known = (last.cycle - begin.cycle) as f64;
                let gap = (toggle.at - last.cycle) as f64;
                let rate_error = (self.tol.ppm * 1e-6 * gap * self.nominal)
                    .min(if known > 0.0 { 2.0 * (1.0 + self.extra) * gap / known } else { f64::MAX });
                let ratio = if known > 0.0 && 1.0 / (known * self.nominal) < self.tol.ppm * 1e-6 {
                    (last.sample - begin.sample) as f64 / known
                } else {
                    self.nominal
                };
                let predicted = last.sample as f64 + gap * ratio;
                if (edge.sample as f64 - predicted).abs() > 1.0 + self.extra + rate_error
                    || (edge.level == 1) != toggle.level
                {
                    return Track { matched, failed: Some((first + k, want, predicted)) };
                }
            } else if (edge.level == 1) != toggle.level {
                return Track { matched, failed: Some((first + k, want, edge.sample as f64)) };
            }
            matched.push(Match { sample: edge.sample, cycle: toggle.at, rising: toggle.level });
        }
        Track { matched, failed: None }
    }

    /// Pair up the edges of a line with those of the pattern, given where the capture is.
    /// Everything left over on either side is a problem.
    fn compare(
        &self,
        fit: &Fit,
        probe: &Probe,
        edges: &[Edge],
        expected: &Expected,
        samples: u64,
        problems: &mut Vec<Problem>,
    ) -> Vec<Match> {
        let slack = 2.0 + 2.0 * self.extra;
        let device = probe.device;
        let rounds = (fit.first_cycle() / expected.length as f64).floor().max(0.0) as usize;
        let mut n = rounds * expected.toggles.len();
        let mut i = 0;
        let mut matched = Vec::new();
        loop {
            let want = expected.get(n).map(|t| (t, fit.sample(t.at as f64))).filter(|w| w.1 < samples as f64 + slack);
            match (want, edges.get(i)) {
                (None, None) => return matched,
                (Some((t, at)), Some(e)) if (e.sample as f64 - at).abs() <= slack && (e.level == 1) == t.level => {
                    matched.push(Match { sample: e.sample, cycle: t.at, rising: t.level });
                    i += 1;
                    n += 1;
                }
                (Some((t, at)), e) if e.is_none_or(|e| at <= e.sample as f64) => {
                    // Edges on the very border of the capture can be just outside.
                    if at > slack && at < samples as f64 - slack {
                        problems.push(Problem::MissingEdge { device, sample: at as u64, rising: t.level });
                    }
                    n += 1;
                }
                (_, Some(e)) => {
                    problems.push(Problem::ExtraEdge { device, sample: e.sample, rising: e.level == 1 });
                    i += 1;
                }
                (Some(_), None) => unreachable!("handled by the guard above"),
            }
        }
    }

    /// Positions in the pattern where the edges from `first` on fit, best first, with the
    /// number of edges that fit.
    fn locate(&self, edges: &[Edge], first: usize, expected: &Expected, at_start: bool) -> Vec<(usize, usize)> {
        let available = (edges.len() - first).min(PROBE_EDGES);
        let mut found: Vec<(usize, usize)> = (0..expected.toggles.len())
            .filter(|&start| {
                let track = self.track(edges, first, expected, start, available);
                if track.failed.is_some() {
                    return false;
                }
                // At the start of the capture the edge before must be outside of it.
                if !at_start {
                    return true;
                }
                let before = match start.checked_sub(1) {
                    Some(p) => Some(expected.toggles[p].at as f64),
                    None if expected.repeats.is_some() => None,
                    None => expected.toggles.last().map(|t| t.at as f64 - expected.length as f64),
                };
                before.is_none_or(|before| {
                    let gap = (expected.toggles[start].at as f64 - before) * self.nominal;
                    edges[first].sample as f64 - gap <= 1.0 + self.extra + gap * self.tol.ppm * 1e-6
                })
            })
            .map(|start| (start, 0))
            .collect();
        if found.len() > 1 {
            for candidate in &mut found {
                candidate.1 = self.track(edges, first, expected, candidate.0, usize::MAX).matched.len();
            }
            found.sort_by_key(|c| std::cmp::Reverse(c.1));
        }
        found
    }
}

/// `repeats`: how often the pattern was played (`None`: all the time, before and after the
/// capture).
pub fn align(
    store: &CaptureStore,
    probes: &[Probe],
    pattern: &Pattern,
    repeats: Option<u64>,
    tol: &Tolerance,
) -> bus_badger_core::Result<Alignment> {
    let rate = store.sample_rate() as f64;
    let aligner = Aligner { nominal: rate / CLOCK_HZ, extra: tol.extra(rate), tol };
    let mut problems = Vec::new();

    let mut lines = Vec::new();
    for probe in probes {
        let edges = store.edges_in_range(probe.store, 0, store.sample_count(), None)?;
        let expected = Expected::new(pattern, probe.pin, repeats);
        let level = store.sample_at(probe.store, 0)?;
        if expected.toggles.is_empty() {
            if !edges.is_empty() || u16::from(level) != pattern.first_mask() >> probe.pin & 1 {
                problems.push(Problem::NotQuiet { device: probe.device, level, edges: edges.len() as u64 });
            }
            continue;
        }
        let expected_edges = expected.count_in(store.sample_count(), aligner.nominal);
        if edges.is_empty() {
            if expected_edges > 0 {
                problems.push(Problem::Stuck { device: probe.device, level, expected_edges });
            }
            continue;
        }
        lines.push((*probe, edges, expected));
    }
    // The busiest line says most about where in the pattern the capture is.
    lines.sort_by_key(|(_, edges, _)| std::cmp::Reverse(edges.len()));

    // Find the position on the first line that shows its part of the pattern.
    let mut reference = None;
    for (i, (probe, edges, expected)) in lines.iter().enumerate() {
        let candidates = aligner.locate(edges, 0, expected, true);
        let Some(&(_, best)) = candidates.first() else {
            continue;
        };
        // Equally good positions on this line are told apart by the other lines.
        let equal: Vec<usize> = candidates.iter().filter(|c| c.1 == best).map(|c| c.0).collect();
        let mut scored: Vec<(usize, usize)> = equal
            .iter()
            .take(64)
            .map(|&start| {
                let first_round = if repeats.is_none() { expected.toggles.len() } else { 0 };
                let anchors = aligner.track(edges, 0, expected, first_round + start, usize::MAX).matched;
                let misfits = if equal.len() == 1 {
                    0
                } else {
                    let fit = rough_fit(anchors, aligner.nominal);
                    lines
                        .iter()
                        .enumerate()
                        .filter(|(j, _)| *j != i)
                        .map(|(_, (p, e, x))| {
                            let mut misfits = Vec::new();
                            aligner.compare(&fit, p, e, x, store.sample_count(), &mut misfits);
                            misfits.len()
                        })
                        .sum()
                };
                (misfits, start)
            })
            .collect();
        scored.sort_unstable();
        if scored.len() > 1 && scored[0].0 == scored[1].0 {
            problems.push(Problem::Ambiguous { device: probe.device });
        }
        // Count from the second repetition, so that the start of the capture is not before 0.
        let first_round = if repeats.is_none() { expected.toggles.len() } else { 0 };
        reference = Some((i, first_round + scored[0].1));
        break;
    }
    let Some((ref_index, start)) = reference else {
        for (probe, edges, expected) in &lines {
            problems.push(Problem::NoMatch {
                device: probe.device,
                edges: edges.len() as u64,
                expected_edges: expected.count_in(store.sample_count(), aligner.nominal),
            });
        }
        return Ok(Alignment { fit: None, problems });
    };

    // Follow the pattern along that line; where it breaks off, find it again and say how far
    // it moved.
    let (ref_probe, ref_edges, ref_expected) = &lines[ref_index];
    let device = ref_probe.device;
    let track = aligner.track(ref_edges, 0, ref_expected, start, usize::MAX);
    if let Some((index, wanted, predicted)) = track.failed {
        let sample = ref_edges[index].sample;
        let resumed = (index..(index + 8).min(ref_edges.len())).find_map(|i| {
            // Too few edges left to be sure of a position.
            if ref_edges.len() - i < 6 {
                return None;
            }
            let found = aligner.locate(ref_edges, i, ref_expected, false);
            (found.len() == 1).then(|| (i, found[0].0))
        });
        let fit = rough_fit(track.matched.clone(), aligner.nominal);
        let shift = resumed.map(|(i, at)| {
            let length = ref_expected.length as f64 * fit.ratio;
            let shift = ref_edges[i].sample as f64 - fit.sample(ref_expected.toggles[at].at as f64);
            (shift - (shift / length).round() * length).round() as i64
        });
        problems.push(match (shift, wanted) {
            (Some(samples), _) if samples.abs() > 1 => Problem::Shift { device, sample, samples },
            (_, Some(toggle)) if (sample as f64) > predicted => Problem::MissingEdge {
                device,
                sample: predicted.max(0.0) as u64,
                rising: toggle.level,
            },
            _ => Problem::ExtraEdge { device, sample, rising: ref_edges[index].level == 1 },
        });
        return Ok(Alignment { fit: None, problems });
    }

    let mut fit = rough_fit(track.matched, aligner.nominal);
    let ppm = (fit.ratio / aligner.nominal - 1.0) * 1e6;
    // Edge positions are only good to a sample, which limits how well a rate can be known.
    let span = (fit.anchors[fit.anchors.len() - 1].sample - fit.anchors[0].sample).max(1) as f64;
    fit.ppm = (span > SHORT_SPAN as f64).then_some(ppm);
    if ppm.abs() > tol.ppm + 2e6 * (1.0 + aligner.extra) / span {
        problems.push(Problem::WrongRate { ppm, allowed: tol.ppm });
    }
    // An edge that should be there at the end of the capture but is not.
    if let Some(next) = ref_expected.get(start + ref_edges.len()) {
        let at = fit.sample(next.at as f64);
        if at + 2.0 + 2.0 * aligner.extra < store.sample_count() as f64 {
            problems.push(Problem::MissingEdge { device, sample: at as u64, rising: next.level });
        }
    }

    let mut matches = vec![(*ref_probe, fit.anchors.clone())];
    for (i, (probe, edges, expected)) in lines.iter().enumerate() {
        if i != ref_index {
            let mut found = Vec::new();
            let matched = aligner.compare(&fit, probe, edges, expected, store.sample_count(), &mut found);
            found.truncate(MAX_REPORTED);
            problems.append(&mut found);
            matches.push((*probe, matched));
        }
    }

    let allowed = 1.0 + aligner.extra;
    for (probe, matched) in &matches {
        fit.edges += matched.len() as u64;
        for window in windows(matched) {
            let band = narrowest_band(window, fit.ratio);
            fit.band = fit.band.max(band);
            if band > allowed {
                problems.push(Problem::Uneven {
                    device: probe.device,
                    from: window[0].sample,
                    to: window[window.len() - 1].sample,
                    band,
                    allowed,
                });
                break;
            }
        }
        if !matched.is_empty() {
            let late: f64 = matched.iter().map(|m| m.sample as f64 - fit.sample(m.cycle as f64)).sum();
            fit.skew_ns.push((probe.device, late / matched.len() as f64 / rate * 1e9, matched.len()));
        }
    }
    Ok(Alignment { fit: Some(fit), problems })
}

/// Below this many samples the nominal rate is a better estimate than the measured one.
const SHORT_SPAN: u64 = 10_000;

fn rough_fit(anchors: Vec<Match>, nominal: f64) -> Fit {
    let ratio = match (anchors.first(), anchors.last()) {
        (Some(a), Some(b)) if b.sample - a.sample > SHORT_SPAN => {
            (b.sample - a.sample) as f64 / (b.cycle - a.cycle) as f64
        }
        _ => nominal,
    };
    Fit { anchors, ratio, ppm: None, band: 0.0, edges: 0, skew_ns: Vec::new() }
}

/// Length of the stretches in which edges must lie on a straight line. Over longer times
/// crystals drift by more than a sample.
const WINDOW: u64 = 1 << 20;
const MIN_WINDOW_EDGES: usize = 8;

/// Half-overlapping stretches of [`WINDOW`] samples.
fn windows(matched: &[Match]) -> Vec<&[Match]> {
    let (Some(first), Some(last)) = (matched.first(), matched.last()) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut from = first.sample;
    loop {
        let lo = matched.partition_point(|m| m.sample < from);
        let hi = matched.partition_point(|m| m.sample <= from + WINDOW);
        if hi - lo >= MIN_WINDOW_EDGES {
            out.push(&matched[lo..hi]);
        }
        if from + WINDOW >= last.sample {
            return out;
        }
        from += WINDOW / 2;
    }
}

/// Width in samples of the narrowest band around a straight line that holds all edges.
/// Rising and falling edges may be delayed differently (the threshold is not in the middle
/// of the swing), so each direction has its own band on the common slope.
fn narrowest_band(matched: &[Match], ratio: f64) -> f64 {
    let first = matched[0];
    let points: Vec<(f64, f64, bool)> = matched
        .iter()
        .map(|m| {
            let cycle = (m.cycle - first.cycle) as f64;
            ((m.sample - first.sample) as f64 - cycle * ratio, cycle, m.rising)
        })
        .collect();
    let width = |slope: f64| {
        let mut bands = [(f64::MAX, f64::MIN); 2];
        for &(offset, cycle, rising) in &points {
            let band = &mut bands[usize::from(rising)];
            let y = offset - slope * cycle;
            *band = (band.0.min(y), band.1.max(y));
        }
        (bands[0].1 - bands[0].0).max(bands[1].1 - bands[1].0)
    };
    // The width is a convex function of the slope: close in on its minimum.
    let length = points[points.len() - 1].1.max(1.0);
    let (mut lo, mut hi) = (-8.0 / length, 8.0 / length);
    for _ in 0..40 {
        let (a, b) = (lo + (hi - lo) / 3.0, hi - (hi - lo) / 3.0);
        if width(a) <= width(b) {
            hi = b;
        } else {
            lo = a;
        }
    }
    width((lo + hi) / 2.0)
}
