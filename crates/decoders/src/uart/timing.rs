//! Pulse timing, framing validation and per-word edge measurements.
use super::*;
use std::collections::{BTreeMap, BTreeSet};

const RATES: &[u64] = &[
    300, 600, 1200, 2400, 4800, 9600, 14400, 19200, 28800, 31250, 38400, 57600, 76800, 100000,
    115200, 128000, 230400, 250000, 460800, 500000, 921600, 1000000, 1500000, 2000000, 3000000,
    4000000,
];

#[derive(Clone, Copy)]
pub(super) struct Estimate {
    pub baud: u64,
    pub confidence: f64,
    pub ambiguous: bool,
}

struct PulseFit {
    score: f64,
    quality: f64,
    support: f64,
    distinct_runs: u32,
    refined: f64,
}

fn pulse_fit(runs: &[((u64, bool), usize)], count: f64, period: f64) -> Option<PulseFit> {
    let (mut matched, mut total) = (0., 0.);
    let (mut support, mut units, mut xx, mut xy, mut error) = (0., 0., 0., 0., 0.);
    let mut lengths = 0u32;
    for &((width, idle), n) in runs {
        let (w, n) = (width as f64, n as f64);
        // Short chatter must not outvote longer clean runs. Cap idle gaps.
        let weight = n * w.min(4. * period);
        let k = (w / period).round();
        let residual = (w - k * period).abs();
        if w < 2. || !(1.0..=24.0).contains(&k) || residual > 1.0_f64.max(period * 0.08) {
            // An idle-level interval may include an arbitrary inter-word
            // gap. Its length need not be a whole number of bits.
            total += if idle && k >= 1. {
                weight * 0.25
            } else {
                weight
            };
            continue;
        }
        total += weight;
        lengths |= 1 << k as u32;
        if k == 1. {
            units += n;
        }
        matched += weight * (1. - residual / period);
        support += n;
        xx += n * k * k;
        xy += n * k * w;
        error += n * residual / period;
    }
    if units < 3. || support < 8. || units < support * 0.12 {
        return None;
    }
    Some(PulseFit {
        score: matched / total + 0.05 * units / count,
        quality: (support - error) / count,
        support,
        distinct_runs: lengths.count_ones(),
        refined: xy / xx,
    })
}

const EDGE_LIMIT: usize = 16384;

struct Probe {
    ch: usize,
    invert: bool,
    end: u64,
    edges: Vec<bus_badger_core::Edge>,
}

/// Verify the same start and stop samples that the decoder will actually use.
/// A parity mismatch may be precisely what the user is investigating.
fn framing_fit(
    capture: &CaptureStore,
    windows: &[Probe],
    cfg: &UartConfig,
) -> Result<Option<(f64, bool)>> {
    let (mut valid, mut total) = (0, 0);
    let mut values = BTreeSet::new();
    let (mut aligned, mut transitions) = (0, 0);
    for probe in windows {
        let mut edges = probe.edges.as_slice();
        let mut line = Line::new(capture, probe.ch, edges[0].sample, probe.end, probe.invert)?;
        let mut words = 0;
        while let Some(edge) = line.edges.next_edge()? {
            if edge.level != line.sampler.raw_level(0) {
                continue;
            }
            let Some(frame) = read_word(&mut line, cfg, edge.sample, false)? else {
                continue;
            };
            if matches!(frame.frame_type.as_str(), "break" | "truncated_frame") {
                continue;
            }
            if frame.frame_type != "framing_error" {
                valid += 1;
                values.insert(frame.fields["value"].as_u64().unwrap());
                // A stop sample can land in idle even at a wrong rate. Check
                // phase against the start of this word, excluding idle gaps.
                edges = &edges[edges.partition_point(|e| e.sample <= edge.sample)..];
                for transition in edges.iter().take_while(|e| e.sample < frame.end_sample) {
                    let t = (transition.sample - edge.sample) as f64;
                    let nearest = (t / cfg.bit_samples).round() * cfg.bit_samples;
                    transitions += 1;
                    if (nearest - t).abs() <= 1.0_f64.max(cfg.bit_samples * 0.25) {
                        aligned += 1;
                    }
                }
            }
            total += 1;
            words += 1;
            if words == 64 {
                break;
            }
        }
    }
    if valid == 0 || valid * 2 < total {
        return Ok(None);
    }
    let phase = aligned as f64 / transitions.max(1) as f64;
    Ok(Some((
        valid as f64 / total as f64 * phase,
        values.len() >= 4,
    )))
}

pub(super) fn estimate(
    capture: &CaptureStore,
    request: &DecodeRequest,
    cfg: &UartConfig,
) -> Result<Estimate> {
    let fail = || {
        DecoderError::InvalidOption(
            "auto_baud".into(),
            "No consistent UART timing and framing in this range. Select more traffic or set the baud manually.".into(),
        )
    };
    let (start, end) = request.sample_range(capture).ok_or_else(fail)?;
    let rate = capture.sample_rate() as f64;
    let mut histogram = BTreeMap::new();
    let mut windows = Vec::new();
    for (ch, invert) in
        std::iter::once((cfg.ch, cfg.invert)).chain(cfg.tx.map(|ch| (ch, cfg.invert_tx)))
    {
        let edges = capture.edges_in_range(ch, start, end, Some(EDGE_LIMIT))?;
        for pair in edges.windows(2) {
            let idle = pair[0].level != u8::from(invert);
            *histogram
                .entry((pair[1].sample - pair[0].sample, idle))
                .or_insert(0usize) += 1;
        }
        if let Some(last) = edges.last() {
            let limit = if edges.len() == EDGE_LIMIT {
                last.sample + 1
            } else {
                end
            };
            windows.push(Probe {
                ch,
                invert,
                end: limit,
                edges,
            });
        }
    }
    let mut runs: Vec<_> = histogram.into_iter().collect();
    runs.sort_by_key(|&(_, n)| std::cmp::Reverse(n));
    let count = runs.iter().map(|p| p.1).sum::<usize>();
    if count < 8 {
        return Err(fail());
    }

    // Re-score the integer baud after refinement. Snapping to a nearby
    // standard rate after validation could invalidate its stop samples.
    let mut candidates = BTreeMap::new();
    for mut baud in runs
        .iter()
        .take(24)
        .map(|&((width, _), _)| (rate / width as f64).round() as u64)
        // At low oversampling an integer pulse width can miss the actual
        // period by a large fraction of a bit. Probe quarter-sample steps.
        .chain((9..32).map(|q| (4. * rate / q as f64).round() as u64))
        .chain(RATES.iter().copied())
    {
        for _ in 0..3 {
            if baud == 0 || baud > capture.sample_rate() / 2 || candidates.contains_key(&baud) {
                break;
            }
            let Some(fit) = pulse_fit(&runs, count as f64, rate / baud as f64) else {
                break;
            };
            let refined = (rate / fit.refined).round() as u64;
            candidates.insert(baud, fit);
            baud = refined;
        }
    }
    let mut best = None;
    let mut best_score = 0.;
    for (baud, fit) in candidates {
        if fit.score < 0.65 || fit.quality < 0.48 {
            continue;
        }
        let trial = UartConfig {
            baud,
            bit_samples: rate / baud as f64,
            detail: false,
            ..*cfg
        };
        let Some((framing, varied)) = framing_fit(capture, &windows, &trial)? else {
            continue;
        };
        if framing * fit.score < 0.55 {
            continue;
        }
        // Prefer a standard rate only when the combined fits are close.
        let score = fit.score * framing + if RATES.contains(&baud) { 0.035 } else { 0. };
        if score > best_score {
            best_score = score;
            // A repeated word can be equally well framed at a harmonic.
            // Extra copies provide no independent evidence for that rate.
            // Below four samples per bit, one sample of quantization
            // covers more than a quarter bit and phase is weak evidence.
            let ambiguous =
                !varied || fit.distinct_runs < 3 || trial.bit_samples < 4. || framing < 0.85;
            let confidence = (fit.quality * framing * (fit.support / 32.).sqrt().min(1.))
                .min(if ambiguous { 0.5 } else { 1. });
            best = Some(Estimate {
                baud,
                confidence: (confidence * 100.).round() / 100.,
                ambiguous,
            });
        }
    }
    best.ok_or_else(fail)
}

/// Fit edge time vs logical bit index with the observed start edge as origin.
/// Ignore sub-bit pulses and don't infer a baud from a single data transition.
pub(super) fn annotate(
    capture: &CaptureStore,
    ch: usize,
    period: f64,
    frame: &mut DecodedFrame,
) -> Result<()> {
    let start = frame.start_sample;
    let edges = capture.edges_in_range(ch, start, frame.end_sample, Some(64))?;
    let narrow = edges
        .windows(2)
        .filter(|p| ((p[1].sample - p[0].sample) as f64) < period * 0.45)
        .count();
    if narrow > 0 {
        frame.fields.insert("narrow_pulses".into(), json!(narrow));
        return Ok(());
    }
    // Assign bit counts to intervals, never to elapsed time on the configured
    // clock. A modest baud error can accumulate to a whole bit by the stop.
    let mut points = Vec::new();
    let mut index = 0.;
    let mut unit = false;
    for pair in edges.windows(2) {
        let interval = (pair[1].sample - pair[0].sample) as f64;
        let k = (interval / period).round();
        if k < 1. {
            return Ok(());
        }
        unit |= k == 1.;
        index += k;
        points.push((index, (pair[1].sample - start) as f64));
    }
    if !unit || points.len() < 3 || index < 4. {
        return Ok(());
    }
    // A sampled edge may be a sample either side of the line through the
    // first and last observed transitions. Allow for a misconfigured clock
    // when checking for alternative bit counts. If two grids explain every
    // edge, the word alone cannot resolve the baud.
    let elapsed = points.last().unwrap().1;
    for bits in 1..=13 {
        let alternative = elapsed / bits as f64;
        if bits as f64 == index || !(0.65..=1.4).contains(&(alternative / period)) {
            continue;
        }
        if points
            .iter()
            .all(|&(_, t)| (t - (t / alternative).round() * alternative).abs() <= 1. + 1e-9)
        {
            return Ok(());
        }
    }
    let fitted = points.iter().map(|(k, t)| k * t).sum::<f64>()
        / points.iter().map(|(k, _)| k * k).sum::<f64>();
    let jitter = points
        .iter()
        .map(|(k, t)| (t - k * fitted).abs())
        .fold(0., f64::max);
    // Long runs may still have an ambiguous bit count. Withhold an
    // inconsistent fit rather than reporting a misleadingly small error.
    if jitter > 1.0_f64.max(fitted * 0.1) {
        return Ok(());
    }
    let drift = (fitted / period - 1.) * (frame.end_sample - start) as f64;
    frame.fields.insert(
        "measured_baud".into(),
        json!((capture.sample_rate() as f64 / fitted).round() as u64),
    );
    for (key, value) in [
        ("baud_error_pct", 100. * (period / fitted - 1.)),
        ("jitter_samples", jitter),
        ("drift_samples", drift),
    ] {
        frame
            .fields
            .insert(key.into(), json!((value * 100.).round() / 100.));
    }
    Ok(())
}
