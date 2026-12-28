//! Compares a capture with what was played.

use crate::align::{align, Fit, Probe, Tolerance};
use crate::encode::Expected;
use crate::rig::{first_channel, incomplete, Playback, Rig, Stimulus};
use crate::signal::CLOCK_HZ;
use crate::suite::{wiring_config, wiring_pattern, Case, Check};
use anyhow::Result;
use bus_badger_core::{CaptureStore, DecodedFrame, GlitchMode};
use bus_badger_decoders::DecodeRequest;
use bus_badger_driver_api::stop_reason;
use serde::{Deserialize, Serialize};

/// Problems listed per capture. What follows the first few is usually their consequence.
const MAX_PROBLEMS: usize = 12;

/// Numbers worth comparing between two runs.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Measured {
    pub samples: u64,
    pub edges: u64,
    /// Difference of the two clocks, if the capture is long enough to tell.
    pub ppm: Option<f64>,
    /// Spread of the edges around the common clock, in samples; 1 is ideal, 0 not measured.
    pub band: f64,
    /// Largest difference in delay between two channels, in ns.
    pub skew_ns: f64,
    /// Frames, glitches or triggers that were compared.
    pub compared: u64,
}

#[derive(Debug, Clone, Default)]
pub struct Verdict {
    pub problems: Vec<String>,
    pub measured: Measured,
}

/// Index of analyzer channel `channel` in the store. Drivers name channels `D<n>`.
fn store_index(store: &CaptureStore, channel: usize) -> Option<usize> {
    let name = format!("D{channel}");
    let infos = store.channels();
    infos.iter().position(|c| c.name == name).or_else(|| {
        // Another naming scheme: only safe if nothing was left out.
        let named = infos.iter().any(|c| c.name.strip_prefix('D').is_some_and(|n| n.parse::<usize>().is_ok()));
        (!named && channel < infos.len()).then_some(channel)
    })
}

/// The channels in the capture must be those that were asked for, in order. FX2 analyzers always
/// record 8 or 16.
fn wrong_channels(case: &Case, channels: &[usize], store: &CaptureStore) -> Option<String> {
    let got: Vec<&str> = store.channels().iter().map(|c| c.name.as_str()).collect();
    let named = |list: &mut dyn Iterator<Item = usize>| list.map(|c| format!("D{c}")).collect::<Vec<_>>();
    let mut wanted = channels.to_vec();
    wanted.sort_unstable();
    if case.whole_port {
        wanted = (0..if wanted.iter().any(|c| *c >= 8) { 16 } else { 8 }).collect();
    }
    let wanted = named(&mut wanted.into_iter());
    (got != wanted).then(|| format!("the capture has the channels {}; it should have {}", got.join(" "), wanted.join(" ")))
}

/// Channels may differ by this much in delay.
const MAX_SKEW_NS: f64 = 10.0;

/// What can be expected of a signal whose edges fall anywhere between two samples.
fn check_random_signal(fit: &Fit, rate: f64, problems: &mut Vec<String>) {
    if fit.band == 0.0 {
        problems.push("bench error: too few edges to check the timing".into());
    }
    // The average over many edges is much better than one sample.
    let known: Vec<_> = fit.skew_ns.iter().filter(|s| s.2 >= 32).collect();
    let mut delays: Vec<f64> = known.iter().map(|s| s.1).collect();
    delays.sort_by(f64::total_cmp);
    let Some(&usual) = delays.get(delays.len() / 2) else { return };
    for (channel, delay, _) in known {
        if (delay - usual).abs() > MAX_SKEW_NS + 0.4e9 / rate {
            problems.push(format!("D{channel} is {:.0} ns ({:.1} samples) later than the other channels", delay - usual, (delay - usual) * rate * 1e-9));
        }
    }
}

/// Which captured channels show the pins of `stimulus`; `Err` names one that is not there.
fn probes(store: &CaptureStore, stimulus: &Stimulus, channels: &[usize]) -> Result<Vec<Probe>, String> {
    let first = first_channel(stimulus.pico);
    channels
        .iter()
        .filter(|c| (first..first + stimulus.pins).contains(c))
        .map(|&device| {
            let store = store_index(store, device).ok_or_else(|| format!("D{device} was asked for but is not in the capture"))?;
            Ok(Probe { pin: device - first, store, device })
        })
        .collect()
}

pub fn judge(case: &Case, channels: &[usize], store: &CaptureStore) -> Result<Verdict> {
    let mut v = Verdict { measured: Measured { samples: store.sample_count(), ..Measured::default() }, ..Verdict::default() };
    if let Some(reason) = incomplete(store, case.config.sample_count) {
        // A full memory is fine if that is what the test is about. DSLogic gives no reason then.
        let memory_full = matches!(store.stop_reason(), None | Some(stop_reason::HARDWARE_LIMIT));
        if !(memory_full && case.at_least.is_some_and(|n| store.sample_count() >= n)) {
            v.problems.push(reason);
        }
    }
    if store.sample_rate() != case.config.sample_rate {
        v.problems.push(format!("sampled at {} Hz instead of {} Hz", store.sample_rate(), case.config.sample_rate));
        return Ok(v);
    }
    if store.sample_count() == 0 {
        return Ok(v);
    }
    if let Some(problem) = wrong_channels(case, channels, store) {
        v.problems.push(problem);
        return Ok(v);
    }
    let repeats = (case.playback == Playback::OnceAfterStart).then_some(1);
    let mut first_fit = None;
    for (i, stimulus) in case.stimuli.iter().enumerate() {
        let probes = match probes(store, stimulus, channels) {
            Ok(p) => p,
            Err(problem) => {
                v.problems.push(problem);
                return Ok(v);
            }
        };
        if case.all_low {
            for p in &probes {
                let edges = store.edges_in_range(p.store, 0, store.sample_count(), Some(10))?;
                if !edges.is_empty() || store.sample_at(p.store, 0)? != 0 {
                    v.problems.push(format!("D{} is not constantly low although the threshold is above the signal", p.device));
                }
            }
            continue;
        }
        let result = align(store, &probes, &stimulus.pattern, repeats, &Tolerance::default())?;
        v.problems.extend(result.problems.iter().map(ToString::to_string));
        match result.fit {
            Some(fit) => {
                let m = &mut v.measured;
                m.edges += fit.edges;
                m.band = m.band.max(fit.band);
                let delays = fit.skew_ns.iter().map(|s| s.1);
                if case.checks.is_empty() {
                    check_random_signal(&fit, store.sample_rate() as f64, &mut v.problems);
                }
                m.skew_ns = m.skew_ns.max(delays.clone().fold(f64::MIN, f64::max) - delays.fold(f64::MAX, f64::min));
                if i == 0 {
                    m.ppm = fit.ppm;
                    first_fit = Some(fit);
                }
            }
            None if result.problems.is_empty() => v.problems.push("the capture shows no edges to compare".into()),
            None => {}
        }
    }
    // Whatever is derived from a wrong capture is wrong as well; that says nothing new.
    if let (Some(fit), true) = (first_fit, v.problems.is_empty()) {
        for check in &case.checks {
            // An error here is one of the decoder or the search, not of the bench.
            if let Err(e) = run_check(check, case, store, &fit, &mut v) {
                v.problems.push(format!("the check could not be made: {e:#}"));
            }
        }
    }
    if v.problems.len() > MAX_PROBLEMS {
        let more = v.problems.len() - MAX_PROBLEMS;
        v.problems.truncate(MAX_PROBLEMS);
        v.problems.push(format!("... and {more} more"));
    }
    Ok(v)
}

fn run_check(check: &Check, case: &Case, store: &CaptureStore, fit: &Fit, v: &mut Verdict) -> Result<()> {
    let samples = store.sample_count();
    let rate = store.sample_rate() as f64;
    match check {
        Check::TriggerAtOnce => {
            v.measured.compared += 1;
            if store.trigger_sample().is_none() {
                v.problems.push("the capture does not say where the trigger was".into());
            }
        }
        Check::Trigger { at, pre_trigger } => {
            let Some(marked) = store.trigger_sample() else {
                v.problems.push("the capture does not say where the trigger was".into());
                return Ok(());
            };
            v.measured.compared += 1;
            let event = fit.sample(*at as f64);
            // The first sample after the edge is up to one late, and the hardware may count
            // from the sample before.
            if (marked as f64 - event).abs() > 2.0 + 5e-9 * rate {
                v.problems.push(format!("the trigger is marked at sample {marked}, but the event is at {event:.1}"));
            }
            let wanted = samples as f64 * f64::from(*pre_trigger);
            if (marked as f64 - wanted).abs() > PRE_TRIGGER_SLACK {
                v.problems.push(format!(
                    "{:.0} % of the capture should be before the trigger, but {:.1} % are",
                    pre_trigger * 100.0, 100.0 * marked as f64 / samples as f64
                ));
            }
        }
        Check::Glitches { pulses, width } => {
            let length = case.stimuli[0].pattern.length();
            let slack = 2.0 + 5e-9 * rate;
            let max_samples = (*width as f64 * fit.samples_per_cycle() + slack).ceil() as u64;
            let inside = |s: f64| s > 4.0 * max_samples as f64 && s < samples as f64 - 4.0 * max_samples as f64;
            let mut missing: Vec<(usize, f64)> = loops(fit, length, samples)
                .flat_map(|k| pulses.iter().map(move |&(ch, at)| (ch, (at + k * length) as f64)))
                .map(|(ch, cycle)| (ch, fit.sample(cycle)))
                .filter(|p| inside(p.1))
                .collect();
            v.measured.compared += missing.len() as u64;
            let names: Vec<usize> = (0..store.channels().len()).collect();
            for g in store.find_glitches(&names, GlitchMode::MaxWidthSamples { max_samples }, 0)? {
                let at = g.start_sample as f64;
                let channel = |ch: usize| store_index(store, ch) == Some(g.channel);
                match missing.iter().position(|&(ch, s)| channel(ch) && (s - at).abs() <= slack) {
                    Some(i) => {
                        missing.swap_remove(i);
                        let real = *width as f64 * fit.samples_per_cycle();
                        let level = store.sample_at(g.channel, g.start_sample)?;
                        if g.end_sample != g.start_sample + g.width_samples
                            || (g.width_samples as f64 - real).abs() > slack
                            || g.level != level
                        {
                            v.problems.push(format!(
                                "the glitch on {} at sample {at} is {real:.1} samples wide and at level {level}, but reported as {} samples ({} to {}) at level {}",
                                g.channel_name, g.width_samples, g.start_sample, g.end_sample, g.level
                            ));
                        }
                    }
                    None if !inside(at) => {}
                    None => v.problems.push(format!("a glitch was reported on {} at sample {at} where none was sent", g.channel_name)),
                }
            }
            v.problems.extend(missing.iter().map(|(ch, s)| format!("the glitch on D{ch} near sample {s:.0} was not reported")));
        }
        Check::Decode { decoder, channels, options, expected, start_slack } => {
            let length = case.stimuli[0].pattern.length();
            let registry = bus_badger_decoders::default_registry();
            let mut request = DecodeRequest { options: options.clone(), ..DecodeRequest::new() };
            for (name, channel) in channels {
                if let Some(index) = store_index(store, *channel) {
                    request = request.with_channel(*name, index);
                }
            }
            registry.check_options(decoder, &request)?;
            let mut complete = 0;
            for k in loops(fit, length, samples) {
                let (from, to) = (fit.sample((k * length) as f64), fit.sample(((k + 1) * length) as f64));
                if from < 0.0 || to > samples as f64 {
                    continue;
                }
                complete += 1;
                // The pattern starts with an idle line, but its last edge may be a sample late.
                let request = request.clone().with_range(Some(from.ceil() as u64 + 1), Some(to as u64));
                let frames = registry.decode(decoder, store, &request)?;
                v.measured.compared += expected.len() as u64;
                let place = |cycle: f64| fit.sample((k * length) as f64 + cycle);
                compare_frames(expected, &frames, place, start_slack * fit.samples_per_cycle() + 2.0, &mut v.problems);
            }
            if complete == 0 {
                v.problems.push("bench error: no complete repetition was captured".into());
            }
        }
    }
    Ok(())
}

/// DSLogic counts in blocks of 64 samples, and records at least one before the trigger.
const PRE_TRIGGER_SLACK: f64 = 128.0;

/// Repetitions of the pattern that are at least partly in the capture.
fn loops(fit: &Fit, length: u64, samples: u64) -> std::ops::RangeInclusive<u64> {
    let first = fit.first_cycle().max(0.0);
    let last = first + samples as f64 / fit.samples_per_cycle();
    (first / length as f64) as u64..=(last / length as f64) as u64
}

/// The frames must be the expected ones, no more and no less.
fn compare_frames(expected: &[Expected], frames: &[DecodedFrame], place: impl Fn(f64) -> f64, slack: f64, problems: &mut Vec<String>) {
    let mut left: Vec<&DecodedFrame> = frames.iter().collect();
    for want in expected {
        let at = place(want.start);
        let distance = |f: &DecodedFrame| (f.start_sample as f64 - at).abs();
        let nearest = left
            .iter()
            .enumerate()
            .filter(|(_, f)| f.frame_type == want.frame_type && distance(f) <= slack)
            .min_by(|a, b| distance(a.1).total_cmp(&distance(b.1)))
            .map(|(i, _)| i);
        let Some(frame) = nearest.map(|i| left.remove(i)) else {
            problems.push(format!("{} near sample {at:.0} was not decoded; sent: {}", want.frame_type, fields(want)));
            continue;
        };
        if frame.severity != want.severity {
            problems.push(format!(
                "{} '{}' at sample {} is reported as {:?}, not {:?}", frame.frame_type, frame.label, frame.start_sample, frame.severity, want.severity
            ));
        }
        for (name, value) in &want.fields {
            let found = frame.fields.get(*name);
            if found != Some(value) {
                problems.push(format!(
                    "{} at sample {}: {name} is {}, sent was {value}",
                    frame.frame_type, frame.start_sample, found.map_or("missing".into(), ToString::to_string)
                ));
            }
        }
    }
    problems.extend(left.iter().map(|f| format!("unexpected {} '{}' at sample {}", f.frame_type, f.label, f.start_sample)));
}

fn fields(e: &Expected) -> String {
    e.fields.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join(" ")
}

/// What the wiring check sees on an analyzer channel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Seen {
    /// The signal of this GP number.
    Pin(usize),
    Low,
    High,
    /// Something else, with this many edges.
    Unknown(u64),
}

/// Let Pico `pico` identify each of its first `pins` pins, and look for them on all channels.
pub fn look_at_wiring(rig: &mut dyn Rig, pico: usize, pins: usize) -> Result<Vec<Seen>> {
    let (pattern, _) = wiring_pattern(pins);
    let config = wiring_config(rig.device(), pins);
    let channels = rig.device().capabilities.max_channels;
    let stimulus = Stimulus { pico, pattern, pins };
    let captured = rig.capture(std::slice::from_ref(&stimulus), Playback::Endless, &config)?;
    let store = &captured.store;
    (0..channels)
        .map(|channel| {
            let Some(index) = store_index(store, channel) else {
                return Ok(Seen::Unknown(0));
            };
            let edges = store.edges_in_range(index, 0, store.sample_count(), None)?.len() as u64;
            if edges == 0 {
                return Ok(if store.sample_at(index, 0)? == 0 { Seen::Low } else { Seen::High });
            }
            for pin in 0..pins {
                let probe = Probe { pin, store: index, device: channel };
                if align(store, &[probe], &stimulus.pattern, None, &Tolerance::default())?.problems.is_empty() {
                    return Ok(Seen::Pin(pin));
                }
            }
            Ok(Seen::Unknown(edges))
        })
        .collect()
}

/// What is wrong with the wires of Pico `pico`, given what each channel shows.
pub fn wiring_problems(pico: usize, pins: usize, seen: &[Seen]) -> Vec<String> {
    let first = first_channel(pico);
    let name = ["A", "B"].get(pico).copied().unwrap_or("?");
    let mut problems = Vec::new();
    for (channel, what) in seen.iter().enumerate() {
        let wanted = channel.checked_sub(first).filter(|p| *p < pins);
        let problem = match (what, wanted) {
            (Seen::Pin(p), Some(w)) if *p == w => continue,
            (Seen::Pin(p), Some(w)) => format!("shows GP{p} instead of GP{w}: wires swapped, or two wires on one pin"),
            (Seen::Pin(p), None) => format!("shows GP{p} but should not be connected to Pico {name}"),
            (Seen::Low | Seen::High, None) => continue,
            // An open input may pick up its neighbours.
            (Seen::Unknown(_), None) => continue,
            (Seen::Low, Some(w)) => format!("is always low; is the wire from GP{w} connected?"),
            (Seen::High, Some(w)) => format!("is always high; is the wire from GP{w} connected?"),
            (Seen::Unknown(edges), Some(w)) => {
                format!("shows something else than GP{w} ({edges} edges): a loose or shorted wire, or no common ground")
            }
        };
        problems.push(format!("D{channel} {problem}"));
    }
    problems
}

/// Check the wires of every Pico. Puts the Picos in the right order first, because the
/// computer lists them in any order.
pub fn check_wiring(rig: &mut dyn Rig) -> Result<Vec<String>> {
    let wide = rig.device().capabilities.max_channels >= 16;
    if rig.picos() > 1 && wide {
        // Eight pins, because that is all Pico B may drive.
        let seen = look_at_wiring(rig, 0, 8)?;
        let on = |from: usize| seen.iter().skip(from).take(8).filter(|s| matches!(s, Seen::Pin(_))).count();
        if on(8) > on(0) {
            rig.swap_picos();
        }
    }
    let mut problems = Vec::new();
    let pins = if wide { 16 } else { 8 };
    problems.extend(wiring_problems(0, pins, &look_at_wiring(rig, 0, pins)?));
    if rig.picos() > 1 && wide {
        let seen = look_at_wiring(rig, 1, 8)?;
        problems.extend(wiring_problems(1, 8, &seen).into_iter().map(|p| format!("Pico B: {p}")));
    }
    Ok(problems)
}

/// Seconds a capture of this length takes.
pub fn seconds(case: &Case) -> f64 {
    let capture = case.config.sample_count as f64 / case.config.sample_rate as f64;
    let pattern = case.stimuli.iter().map(|s| s.pattern.length()).max().unwrap_or(0) as f64 / CLOCK_HZ;
    f64::from(case.repeat) * (capture + if case.playback == Playback::OnceAfterStart { 0.2 + pattern } else { 0.0 })
}
