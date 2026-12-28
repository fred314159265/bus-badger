//! The tests: which signals are played, how they are captured, and what must be found.
//!
//! The list is made from what the analyzer says it can do ([`DeviceInfo::capabilities`]), so
//! a new driver is covered without changes here. It depends on nothing but the device, the
//! suite and the seed.

use crate::encode::{can, i2c, i2s, onewire, spi, swd, uart, Expected, Traffic};
use crate::integrity::random_pulses;
use crate::rig::{Playback, Stimulus};
use crate::signal::{cycles, Pattern, Rng, Timeline, CLOCK_HZ};
use bus_badger_core::{TriggerCondition, TriggerSpec, TriggerStage};
use bus_badger_driver_api::{CaptureConfig, CaptureMode, ChannelModePreset, DeviceInfo};
use serde_json::{json, Value};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, clap::ValueEnum, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Suite {
    /// The most telling tests, in about a minute.
    Smoke,
    /// Every mode, rate, trigger condition and decoder option.
    Full,
    /// `Full`, and random combinations of mode, rate, channels and length. Meant to be
    /// repeated with one seed after another.
    Soak,
}

/// What a capture is checked for. All captures are first compared with the signal that was
/// played, edge by edge; everything here comes on top.
#[derive(Debug, Clone)]
pub enum Check {
    /// A decoder must report exactly these frames. Channels are analyzer channels.
    Decode {
        decoder: &'static str,
        channels: Vec<(&'static str, usize)>,
        options: BTreeMap<String, Value>,
        expected: Vec<Expected>,
        start_slack: f64,
    },
    /// The trigger must be marked at pattern time `at` (cycles).
    Trigger { at: u64, pre_trigger: f32 },
    /// The condition was met from the start: a trigger must be marked, anywhere.
    TriggerAtOnce,
    /// The glitch search must find exactly these pulses, `(channel, start in cycles)`, all
    /// `width` cycles wide.
    Glitches { pulses: Vec<(usize, u64)>, width: u64 },
}

/// Something done to the analyzer before the capture that counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Before {
    Nothing,
    /// A capture whose trigger never comes, which must end with an error.
    TriggerTimeout,
}

#[derive(Debug, Clone)]
pub struct Case {
    /// `group/name`, stable across versions: reports are compared by it.
    pub id: String,
    pub stimuli: Vec<Stimulus>,
    pub playback: Playback,
    pub config: CaptureConfig,
    pub before: Before,
    /// How often in a row the capture is made.
    pub repeat: u32,
    pub checks: Vec<Check>,
    /// The driver returns all channels of the port, whatever was asked for.
    pub whole_port: bool,
    /// All channels must read low instead (threshold above the signal).
    pub all_low: bool,
    /// The memory may be full before all samples are taken, but not before this many.
    pub at_least: Option<u64>,
}

impl Case {
    pub fn group(&self) -> &str {
        self.id.split('/').next().unwrap_or(&self.id)
    }

    /// Identifies signal and settings, to tell whether two versions of the bench mean the same
    /// by a name.
    pub fn fingerprint(&self) -> String {
        let text = format!("{:?} {:?} {:?} {}", self.config, self.playback, self.before, self.repeat);
        let words = self.stimuli.iter().flat_map(|s| s.pattern.words()).flat_map(u32::to_le_bytes);
        let hash = text
            .bytes()
            .chain(words)
            .fold(0xCBF2_9CE4_8422_2325u64, |h, b| (h ^ u64::from(b)).wrapping_mul(0x100_0000_01B3));
        format!("{hash:016x}")
    }

    /// Analyzer channels that are recorded.
    pub fn channels(&self, device: &DeviceInfo) -> Vec<usize> {
        if self.config.enabled_channels.is_empty() {
            (0..device.capabilities.max_channels).collect()
        } else {
            self.config.enabled_channels.clone()
        }
    }
}

/// Threshold for 3.3 V signals.
const THRESHOLD: f32 = 1.5;
/// Shortest pulse played, in cycles (53 ns). Shorter ones test the wires, not the analyzer.
const SHORTEST_PULSE: f64 = 8.0;

pub struct Builder<'a> {
    device: &'a DeviceInfo,
    seed: u64,
    suite: Suite,
    picos: usize,
    /// Longest pattern, in words.
    words: usize,
    cases: Vec<Case>,
    /// Tests that this bench cannot run, and why.
    pub skipped: Vec<(String, String)>,
}

/// All tests for `device`, and those left out with the reason.
pub fn build(device: &DeviceInfo, suite: Suite, picos: usize, words: usize, seed: u64) -> (Vec<Case>, Vec<(String, String)>) {
    let mut b = Builder { device, seed, suite, picos, words, cases: Vec::new(), skipped: Vec::new() };
    b.integrity();
    b.sparse_channels();
    b.compression();
    b.threshold();
    b.triggers();
    b.recovery();
    b.glitches();
    b.decoders();
    b.two_clocks();
    if suite == Suite::Soak {
        b.random();
    }
    (b.cases, b.skipped)
}

fn mode_name(mode: CaptureMode) -> &'static str {
    match mode {
        CaptureMode::Stream => "stream",
        CaptureMode::Buffer => "buffer",
    }
}

fn rate_name(rate: u64) -> String {
    match rate {
        r if r % 1_000_000 == 0 => format!("{}M", r / 1_000_000),
        r if r % 1_000 == 0 => format!("{}k", r / 1_000),
        r => r.to_string(),
    }
}

impl Builder<'_> {
    fn full(&self) -> bool {
        self.suite != Suite::Smoke
    }

    fn rng(&self, id: &str) -> Rng {
        Rng::for_test(self.seed, id)
    }

    fn config(&self, mode: CaptureMode, rate: u64, samples: u64, channels: Vec<usize>) -> CaptureConfig {
        CaptureConfig {
            sample_rate: rate,
            sample_count: samples,
            mode,
            enabled_channels: channels,
            voltage_threshold: self.device.capabilities.voltage_threshold.as_ref().map(|_| THRESHOLD),
            ..CaptureConfig::default()
        }
    }

    /// The pins Pico A drives: all it can, so that a wire that should be quiet is known to be.
    fn pins(&self) -> usize {
        if self.device.capabilities.max_channels > 8 { 16 } else { 8 }
    }

    fn case(&self, id: String, pattern: Pattern, config: CaptureConfig) -> Case {
        Case {
            id,
            stimuli: vec![Stimulus { pico: 0, pattern, pins: self.pins() }],
            playback: Playback::Endless,
            config,
            before: Before::Nothing,
            repeat: 1,
            checks: Vec::new(),
            whole_port: self.device.driver_id == "fx2lafw",
            all_low: false,
            at_least: None,
        }
    }

    fn push(&mut self, case: Case) {
        let words = case.stimuli.iter().map(|s| s.pattern.words().len()).max().unwrap_or(0);
        if words > self.words {
            self.skipped.push((case.id, format!("pattern of {words} steps does not fit the Pico ({})", self.words)));
        } else {
            self.cases.push(case);
        }
    }

    /// Random pulses on analyzer channels 0..`lines`, resolvable at `rate`.
    fn pulses(&self, id: &str, lines: usize, rate: u64, samples: u64) -> Pattern {
        let sample = CLOCK_HZ / rate as f64;
        // Long captures get longer pulses, to keep the number of edges manageable.
        let stretch = if samples > 4_000_000 { 100.0 } else { 2.5 };
        let changes = if self.full() { 8_000 } else { 4_000 };
        random_pulses(lines, (sample * stretch).max(SHORTEST_PULSE), changes, &mut self.rng(id))
    }

    /// Samples of `preset` for a capture of moderate length.
    fn samples(&self, preset: &ChannelModePreset, rate: u64, channels: usize) -> u64 {
        let wanted = if self.full() { 2_000_000 } else { 262_144 };
        // At low rates by time, not by number.
        let limit = preset.hardware_memory_bits.map_or(u64::MAX, |bits| bits / channels as u64 / 1024 * 1024);
        wanted.min(rate * 2).clamp(4_096, limit)
    }

    /// Every channel at every rate of every mode: no sample lost, repeated or misplaced.
    fn integrity(&mut self) {
        for preset in self.device.capabilities.presets.clone() {
            let top = preset.supported_rates.iter().copied().max().unwrap_or(preset.max_sample_rate);
            for &rate in &preset.supported_rates {
                let telling = rate == top || rate == 1_000_000;
                if rate > preset.max_sample_rate || rate < 20_000 || !(telling || self.full()) {
                    continue;
                }
                let channels = preset.max_channels;
                let id = format!("integrity/{}-{}-{channels}ch", mode_name(preset.mode), rate_name(rate));
                let samples = self.samples(&preset, rate, channels);
                let config = self.config(preset.mode, rate, samples, (0..channels).collect());
                let pattern = self.pulses(&id, channels, rate, samples);
                let case = self.case(id, pattern, config);
                self.push(case);
            }
            if self.full() {
                // As long as it gets: the whole memory, or five seconds of streaming.
                let channels = preset.max_channels;
                let samples = match preset.hardware_memory_bits {
                    Some(bits) => bits / channels as u64 / 1024 * 1024,
                    None => (top * 5).min(preset.max_samples.unwrap_or(u64::MAX)).min(200_000_000),
                };
                let id = format!("integrity/{}-{}-{channels}ch-longest", mode_name(preset.mode), rate_name(top));
                let mut config = self.config(preset.mode, top, samples, (0..channels).collect());
                // As the CLI does for every stream.
                config.compress_stream = preset.mode == CaptureMode::Stream;
                let pattern = self.pulses(&id, channels, top, samples);
                let case = self.case(id, pattern, config);
                self.push(case);
            }
        }
    }

    /// Channel selections with gaps: the drivers renumber channels.
    fn sparse_channels(&mut self) {
        let last = self.device.capabilities.max_channels - 1;
        let presets = self.device.capabilities.presets.clone();
        for (name, channels) in [
            ("last", vec![last]),
            ("mixed", vec![2, last.min(9), last]),
            ("odd", (0..=last).filter(|c| c % 2 == 1).collect::<Vec<_>>()),
        ] {
            let mut channels = channels;
            channels.dedup();
            for mode in [CaptureMode::Stream, CaptureMode::Buffer] {
                let Some(preset) = presets.iter().filter(|p| p.mode == mode && p.max_channels > last).max_by_key(|p| p.max_sample_rate) else {
                    continue;
                };
                if name != "mixed" && !self.full() {
                    continue;
                }
                let rate = preset.max_sample_rate;
                let id = format!("channels/{}-{name}", mode_name(mode));
                let config = self.config(mode, rate, self.samples(preset, rate, channels.len()), channels.clone());
                let pattern = self.pulses(&id, last + 1, rate, 0);
                let case = self.case(id, pattern, config);
                self.push(case);
            }
        }
    }

    /// Combinations nobody thought of.
    fn random(&mut self) {
        let caps = self.device.capabilities.clone();
        for n in 0..60 {
            let id = format!("random/{n:02}");
            let mut rng = self.rng(&id);
            let preset = &caps.presets[rng.range(0, caps.presets.len() as u64 - 1) as usize];
            let rates: Vec<u64> =
                preset.supported_rates.iter().copied().filter(|r| (100_000..=preset.max_sample_rate).contains(r)).collect();
            if rates.is_empty() {
                continue;
            }
            let rate = rates[rng.range(0, rates.len() as u64 - 1) as usize];
            // Any channels, as many as the mode allows, but at least one.
            let mut channels: Vec<usize> = (0..selectable_channels(preset, self.device)).collect();
            let keep = rng.range(1, preset.max_channels.min(channels.len()) as u64) as usize;
            while channels.len() > keep {
                channels.remove(rng.range(0, channels.len() as u64 - 1) as usize);
            }
            let limit = self.samples(preset, rate, channels.len());
            let samples = rng.range(4_096.min(limit), limit);
            let mut config = self.config(preset.mode, rate, samples, channels);
            config.rle_compression = caps.supports_rle && preset.mode == CaptureMode::Buffer && rng.range(0, 2) == 0;
            let pattern = self.pulses(&id, self.pins(), rate, 0);
            let case = self.case(id, pattern, config);
            self.push(case);
        }
    }

    /// Run-length compression, up to and beyond what fits uncompressed.
    fn compression(&mut self) {
        if !self.device.capabilities.supports_rle {
            return;
        }
        let presets = self.device.capabilities.presets.clone();
        for preset in presets.iter().filter(|p| p.mode == CaptureMode::Buffer) {
            let rate = preset.max_sample_rate;
            let channels = preset.max_channels;
            let depth = preset.hardware_memory_bits.unwrap_or(0) / channels as u64;
            let mut sizes = vec![("fits", self.samples(preset, rate, channels), 2.5)];
            if self.full() {
                // Few edges, so that much more than the memory can be recorded.
                sizes.push(("sparse-2x-memory", depth * 2, 400.0));
                sizes.push(("dense-2x-memory", depth * 2, 60.0));
            }
            for (name, samples, stretch) in sizes {
                let id = format!("rle/{}-{channels}ch-{name}", rate_name(rate));
                let shortest = (CLOCK_HZ / rate as f64 * stretch).max(SHORTEST_PULSE);
                let pattern = random_pulses(channels, shortest, 4_000, &mut self.rng(&id));
                let mut config = self.config(CaptureMode::Buffer, rate, samples, (0..channels).collect());
                config.rle_compression = true;
                let mut case = self.case(id, pattern, config);
                // Compression must not make things worse, and must help with few edges.
                case.at_least = match name {
                    "fits" => None,
                    "sparse-2x-memory" => Some(depth * 5 / 4),
                    _ => Some(depth),
                };
                self.push(case);
            }
        }
    }

    /// The input threshold does what it says for a 3.3 V signal.
    fn threshold(&mut self) {
        let Some(spec) = self.device.capabilities.voltage_threshold.clone() else {
            return;
        };
        let volts: &[f32] = if self.full() { &[0.8, 1.0, 1.2, 1.5, 1.8, 2.0, 2.3, 4.5] } else { &[1.0, 2.0, 4.5] };
        for &v in volts.iter().filter(|v| **v <= spec.max_volts) {
            let id = format!("threshold/{v:.1}V");
            let channels = self.device.capabilities.max_channels;
            let mut config = self.config(CaptureMode::Stream, 10_000_000, 200_000, (0..channels).collect());
            config.voltage_threshold = Some(v);
            let pattern = self.pulses(&id, channels, 10_000_000, 0);
            let mut case = self.case(id, pattern, config);
            case.all_low = v > 4.0;
            self.push(case);
        }
    }

    fn triggers(&mut self) {
        use TriggerCondition::{EitherEdge, Falling, High, Low, Rising};
        if !self.device.capabilities.triggers.supports_triggers() {
            return;
        }
        let last = self.device.capabilities.max_channels - 1;
        let presets = self.device.capabilities.presets.clone();
        let modes: Vec<CaptureMode> =
            [CaptureMode::Stream, CaptureMode::Buffer].into_iter().filter(|m| presets.iter().any(|p| p.mode == *m)).collect();
        for mode in modes {
            // On the first, a middle and the last channel, at the top rate for all channels.
            for (name, condition) in [("rising", Rising), ("falling", Falling), ("either", EitherEdge), ("high", High), ("low", Low)] {
                for channel in [0, 5, last] {
                    if !self.full() && (channel != 5 || !matches!(condition, Rising | Falling)) {
                        continue;
                    }
                    self.trigger_case(&presets, mode, &format!("{name}-d{channel}"), vec![(channel, condition, 1)], 0.1, false);
                }
            }
            if self.full() {
                for percent in [0, 50, 90] {
                    let ratio = percent as f32 / 100.0;
                    self.trigger_case(&presets, mode, &format!("pre-{percent}"), vec![(3, Rising, 1)], ratio, false);
                }
                self.trigger_case(&presets, mode, "three-stages", vec![(1, Rising, 1), (6, Falling, 1), (last, Rising, 1)], 0.1, false);
                self.trigger_case(&presets, mode, "either-falls-first", vec![(5, EitherEdge, 1)], 0.1, true);
                self.level_already_there(&presets, mode);
                self.edge_and_level(&presets, mode);
                self.trigger_case(&presets, mode, "third-time", vec![(4, Rising, 3)], 0.1, false);
            }
        }
        // The narrow, fast modes copy the trigger settings to several lanes.
        if self.full() {
            for preset in presets.iter().filter(|p| p.max_channels < last + 1 && p.max_channels >= 3) {
                let id = format!("{}-rising-d2", rate_name(preset.max_sample_rate));
                self.trigger_case(std::slice::from_ref(preset), preset.mode, &id, vec![(2, Rising, 1)], 0.1, false);
            }
        }
    }

    /// A level trigger on a line that never changes. An edge trigger in its place would wait
    /// for ever.
    fn level_already_there(&mut self, presets: &[ChannelModePreset], mode: CaptureMode) {
        let Some(preset) = presets.iter().filter(|p| p.mode == mode).max_by_key(|p| (p.max_channels, p.max_sample_rate)) else {
            return;
        };
        let (rate, line) = (preset.max_sample_rate, preset.max_channels - 1);
        for (name, condition) in [("high", TriggerCondition::High), ("low", TriggerCondition::Low)] {
            let id = format!("trigger/{}-{name}-from-the-start", mode_name(mode));
            let mut pattern = self.pulses(&id, line, rate, 0);
            if condition == TriggerCondition::High {
                pattern = pattern.hold_high(line);
            }
            let mut config = self.config(mode, rate, 65_536, (0..=line).collect());
            config.trigger = Some(TriggerSpec {
                stages: vec![TriggerStage { conditions: [(line, condition)].into(), repeat_count: 1 }],
                pre_trigger_ratio: 0.1,
            });
            let mut case = self.case(id, pattern, config);
            case.checks.push(Check::TriggerAtOnce);
            self.push(case);
        }
    }

    /// The pattern is played once, after the capture started. Before the event that must
    /// trigger, everything happens that must not.
    fn trigger_case(
        &mut self,
        presets: &[ChannelModePreset],
        mode: CaptureMode,
        name: &str,
        stages: Vec<(usize, TriggerCondition, u32)>,
        pre_trigger: f32,
        either_starts_high: bool,
    ) {
        let Some(preset) = presets.iter().filter(|p| p.mode == mode).max_by_key(|p| (p.max_channels, p.max_sample_rate)) else {
            return;
        };
        let rate = preset.max_sample_rate;
        let id = format!("trigger/{}-{name}", mode_name(mode));
        let most = self.device.capabilities.triggers.max_stages;
        if stages.len() > most {
            self.skipped.push((id, format!("the analyzer has {most} trigger stages")));
            return;
        }
        let channels = preset.max_channels;
        let level_before = |c: TriggerCondition| match c {
            TriggerCondition::Falling | TriggerCondition::Low => true,
            TriggerCondition::Rising | TriggerCondition::High => false,
            TriggerCondition::EitherEdge => either_starts_high,
        };

        let unit = (CLOCK_HZ / rate as f64 * 40.0).max(400.0);
        // For an edge trigger the opposite edge comes first, which must not count.
        let level_at_start = |c| level_before(c) != matches!(c, TriggerCondition::Rising | TriggerCondition::Falling);
        let initial = stages.iter().fold(0, |m, &(ch, c, _)| if level_at_start(c) { m | 1 << ch } else { m });
        let mut t = Timeline::new(initial);
        t.wait(unit);
        for &(ch, c, _) in &stages {
            t.set(ch, level_before(c));
            t.wait(unit * 1.2);
        }
        // Decoy: other channels change, each with its own width so that the place is unique.
        let decoys: Vec<usize> = (0..channels).filter(|c| stages.iter().all(|s| s.0 != *c)).collect();
        let decoy = |t: &mut Timeline, count: usize| {
            for (i, &ch) in decoys.iter().take(count).enumerate() {
                t.set(ch, true);
                t.wait(unit * (1.0 + 0.13 * i as f64));
                t.set(ch, false);
                t.wait(unit);
            }
        };
        decoy(&mut t, 3);
        let mut at = 0.0;
        let count = stages.len();
        for (i, &(ch, c, times)) in stages.iter().enumerate() {
            // The later stages, in order: they must not count before this one is met, or it
            // would make no difference to leave this one out.
            for &(ch, c, _) in &stages[i + 1..] {
                t.set(ch, !level_before(c));
                t.wait(unit * 1.4);
                t.set(ch, level_before(c));
                t.wait(unit * 0.8);
            }
            for n in 0..times {
                at = t.now();
                t.set(ch, !level_before(c));
                t.wait(unit * 1.7);
                // After the last event the line stays, unless it must happen again.
                if n + 1 < times || i + 1 < count {
                    t.set(ch, level_before(c));
                    t.wait(unit * 0.9);
                }
            }
        }
        decoy(&mut t, 8);
        // The pattern ends as it began.
        for &(ch, c, _) in &stages {
            // Every line changes at least once after the trigger, to have something to compare.
            t.set(ch, level_before(c));
            t.wait(unit * 0.6);
            t.set(ch, level_at_start(c));
            t.wait(unit * 0.7);
        }
        let pattern = t.finish();

        let stages = stages
            .iter()
            .map(|&(ch, c, n)| TriggerStage { conditions: [(ch, c)].into(), repeat_count: n })
            .collect();
        self.play_once(id, preset, pattern, stages, pre_trigger, at);
    }

    /// Two conditions that must hold at the same time, on channels of different bytes.
    fn edge_and_level(&mut self, presets: &[ChannelModePreset], mode: CaptureMode) {
        let Some(preset) = presets.iter().filter(|p| p.mode == mode).max_by_key(|p| (p.max_channels, p.max_sample_rate)) else {
            return;
        };
        let (edge, level) = (2, preset.max_channels - 2);
        let unit = (CLOCK_HZ / preset.max_sample_rate as f64 * 40.0).max(400.0);
        let mut t = Timeline::new(0);
        let pulse = |t: &mut Timeline, line: usize, width: f64| {
            t.wait(unit);
            t.set(line, true);
            t.wait(unit * width);
            t.set(line, false);
        };
        // Each alone, twice.
        pulse(&mut t, edge, 1.0);
        pulse(&mut t, level, 1.3);
        pulse(&mut t, edge, 1.7);
        pulse(&mut t, level, 2.1);
        t.wait(unit);
        t.set(level, true);
        t.wait(unit * 1.5);
        let at = t.now();
        t.set(edge, true);
        t.wait(unit);
        t.set(level, false);
        t.wait(unit * 1.2);
        t.set(edge, false);
        pulse(&mut t, 4, 1.1);
        pulse(&mut t, level, 0.8);
        t.wait(unit);
        let stage = TriggerStage {
            conditions: [(edge, TriggerCondition::Rising), (level, TriggerCondition::High)].into(),
            repeat_count: 1,
        };
        let id = format!("trigger/{}-edge-and-level", mode_name(mode));
        self.play_once(id, preset, t.finish(), vec![stage], 0.1, at);
    }

    /// Play `pattern` once and expect the trigger at `at` cycles. With compression as well, if
    /// the analyzer can do that.
    fn play_once(
        &mut self,
        id: String,
        preset: &ChannelModePreset,
        pattern: Pattern,
        stages: Vec<TriggerStage>,
        pre_trigger: f32,
        at: f64,
    ) {
        let rate = preset.max_sample_rate;
        // Everything after the trigger must fit into what is recorded after it.
        let after = f64::from(1.0 - pre_trigger);
        let samples = ((pattern.seconds() * 1.8 / after * rate as f64) as u64).max(16_384) / 1024 * 1024;
        let mut config = self.config(preset.mode, rate, samples, (0..preset.max_channels).collect());
        config.trigger = Some(TriggerSpec { stages, pre_trigger_ratio: pre_trigger });
        let mut case = self.case(id, pattern, config);
        case.playback = Playback::OnceAfterStart;
        case.checks.push(Check::Trigger { at: at.round() as u64, pre_trigger });
        let compressed = self.full()
            && self.device.capabilities.supports_rle
            && preset.mode == CaptureMode::Buffer
            && (case.id.ends_with("rising-d5") || case.id.ends_with("pre-50"));
        if compressed {
            let mut case = case.clone();
            case.id.push_str("-rle");
            case.config.rle_compression = true;
            self.push(case);
        }
        self.push(case);
    }

    /// The analyzer works again right after a capture that failed, and many times in a row.
    fn recovery(&mut self) {
        let presets = self.device.capabilities.presets.clone();
        for mode in [CaptureMode::Stream, CaptureMode::Buffer] {
            let Some(preset) = presets.iter().filter(|p| p.mode == mode).max_by_key(|p| (p.max_channels, p.max_sample_rate)) else {
                continue;
            };
            let (rate, channels) = (preset.max_sample_rate, preset.max_channels);
            let name = mode_name(mode);
            if self.device.capabilities.triggers.supports_triggers() {
                let id = format!("recovery/{name}-after-trigger-timeout");
                let config = self.config(mode, rate, 100_000, (0..channels).collect());
                let pattern = self.pulses(&id, channels - 1, rate, 0);
                let mut case = self.case(id, pattern, config);
                case.before = Before::TriggerTimeout;
                self.push(case);
            }
            let id = format!("recovery/{name}-back-to-back");
            let config = self.config(mode, rate, 65_536, (0..channels).collect());
            let pattern = self.pulses(&id, channels, rate, 0);
            let mut case = self.case(id, pattern, config);
            case.repeat = if self.full() { 50 } else { 8 };
            self.push(case);
        }
    }

    /// Pulses little longer than a sample must be recorded, and found by the glitch search.
    fn glitches(&mut self) {
        let presets = self.device.capabilities.presets.clone();
        for preset in &presets {
            let rate = preset.max_sample_rate;
            let channels = preset.max_channels;
            if !self.full() && channels != self.device.capabilities.max_channels.min(16) {
                continue;
            }
            let id = format!("glitch/{}-{}-{channels}ch", mode_name(preset.mode), rate_name(rate));
            let sample = CLOCK_HZ / rate as f64;
            let width = (1.4 * sample).ceil().max(SHORTEST_PULSE);
            let mut rng = self.rng(&id);
            let mut t = Timeline::new(0);
            t.wait(sample * 200.0);
            let mut pulses = Vec::new();
            for i in 0..channels * 6 {
                let ch = i % channels;
                // A normal pulse, then a glitch, high or low.
                t.set(ch, !t.level(ch));
                t.wait(sample * (40.0 + 60.0 * rng.unit()));
                let before = t.level(ch);
                pulses.push((ch, t.now().round() as u64));
                t.set(ch, !before);
                t.wait(width);
                t.set(ch, before);
                t.wait(sample * (40.0 + 60.0 * rng.unit()));
            }
            for ch in 0..channels {
                t.set(ch, false);
                t.wait(sample * 50.0);
            }
            t.wait(sample * 200.0);
            let pattern = t.finish();
            let samples = ((pattern.seconds() * 2.5 * rate as f64) as u64).max(16_384);
            let config = self.config(preset.mode, rate, samples, (0..channels).collect());
            let mut case = self.case(id, pattern, config);
            case.checks.push(Check::Glitches { pulses, width: width as u64 });
            self.push(case);
        }
    }

    /// Both Picos at once, on half the channels each: two unrelated clocks.
    fn two_clocks(&mut self) {
        if self.device.capabilities.max_channels < 16 {
            return;
        }
        for preset in self.device.capabilities.presets.clone().iter().filter(|p| p.max_channels >= 16) {
            let rate = preset.max_sample_rate;
            let id = format!("two-clocks/{}-{}", mode_name(preset.mode), rate_name(rate));
            if self.picos < 2 {
                self.skipped.push((id, "needs a second Pico".into()));
                continue;
            }
            let config = self.config(preset.mode, rate, self.samples(preset, rate, 16), (0..16).collect());
            let mut case = self.case(id.clone(), self.pulses(&id, 8, rate, 0), config);
            case.stimuli[0].pins = 8;
            case.stimuli.push(Stimulus { pico: 1, pattern: self.pulses(&format!("{id}-b"), 8, rate, 0), pins: 8 });
            self.push(case);
        }
    }

    /// Capture `traffic` on a different set of channels each time and decode it.
    fn decode_case(
        &mut self,
        decoder: &'static str,
        name: &str,
        lines: &[&'static str],
        options: Value,
        traffic: Traffic,
        samples_per_shortest: f64,
    ) {
        let id = format!("decode/{decoder}-{name}");
        let caps = &self.device.capabilities;
        let needed = samples_per_shortest / traffic.shortest * CLOCK_HZ;
        // The slowest rate that is fast enough; when both modes have it, one or the other.
        // Depends on nothing but the name and the seed, so that adding a test changes no other.
        let mut rng = self.rng(&format!("place of {id}"));
        let turn = rng.range(0, 1) == 0;
        let choice = caps
            .presets
            .iter()
            .filter(|p| p.max_channels >= lines.len())
            .flat_map(|p| p.supported_rates.iter().map(move |r| (*r, p)))
            .filter(|(r, p)| *r as f64 >= needed && *r <= p.max_sample_rate)
            .min_by_key(|(r, p)| (*r, (p.mode == CaptureMode::Buffer) != turn, std::cmp::Reverse(p.max_channels)));
        let Some((rate, preset)) = choice else {
            self.skipped.push((id, format!("needs {:.0} MHz on {} channels", needed / 1e6, lines.len())));
            return;
        };
        let places = selectable_channels(preset, self.device) - lines.len() + 1;
        let first = rng.range(0, places as u64 - 1) as usize;
        let mut channels: Vec<usize> = (first..first + lines.len()).collect();
        if rng.range(0, 1) == 0 {
            channels.reverse();
        }
        let pattern = traffic.timeline.finish().remap(&channels);
        // At least one complete repetition, wherever the capture starts.
        let samples = (pattern.seconds() * 2.2 * rate as f64) as u64 + 1_024;
        let mode = preset.mode;
        if preset.hardware_memory_bits.is_some_and(|bits| samples > bits / lines.len() as u64) {
            self.skipped.push((id, "too long for the analyzer's memory".into()));
            return;
        }
        let mut enabled = channels.clone();
        enabled.sort_unstable();
        let config = self.config(mode, rate, samples, enabled);
        let mut case = self.case(id, pattern, config);
        case.checks.push(Check::Decode {
            decoder,
            channels: lines.iter().copied().zip(channels).collect(),
            options: options.as_object().cloned().unwrap_or_default().into_iter().collect(),
            expected: traffic.expected,
            start_slack: traffic.start_slack,
        });
        self.push(case);
    }

    fn decoders(&mut self) {
        self.uart();
        self.spi();
        self.i2c();
        self.can();
        self.onewire();
        self.i2s();
        self.swd();
    }

    fn uart(&mut self) {
        use uart::{Config, Item, Parity};
        let mut list = vec![("115200-8n1", Config::new(115_200.0)), ("1M-8n1", Config::new(1e6))];
        if self.full() {
            for baud in [9_600.0, 19_200.0, 57_600.0, 230_400.0, 460_800.0, 921_600.0, 3e6] {
                let name: &'static str = match baud as u32 {
                    9_600 => "9600-8n1",
                    19_200 => "19200-8n1",
                    57_600 => "57600-8n1",
                    230_400 => "230400-8n1",
                    460_800 => "460800-8n1",
                    921_600 => "921600-8n1",
                    _ => "3M-8n1",
                };
                list.push((name, Config::new(baud)));
            }
            let base = Config::new(250_000.0);
            list.extend([
                ("5n1", Config { data_bits: 5, ..base }),
                ("7o1", Config { data_bits: 7, parity: Parity::Odd, ..base }),
                ("8o2", Config { parity: Parity::Odd, stop_bits: 2, ..base }),
                ("9n1", Config { data_bits: 9, ..base }),
                ("msb-first", Config { msb_first: true, ..base }),
                ("inverted", Config { invert: true, ..base }),
            ]);
        }
        list.push(("8e1-errors", Config { parity: Parity::Even, ..Config::new(250_000.0) }));
        for (name, cfg) in list {
            let mut rng = self.rng(name);
            let mask = (1u16 << cfg.data_bits) - 1;
            let mut items: Vec<Item> = [0x00, 0xFF, 0x55, 0xAA].map(|v: u16| Item::Data((v | v << 8) & mask)).into();
            for i in 0..60 {
                items.push(Item::Data(rng.bits() as u16 & mask));
                if i % 7 == 6 {
                    items.push(Item::Gap(rng.range(1, 60) as u32));
                }
                if name.ends_with("errors") && i % 9 == 4 {
                    let value = rng.bits() as u16 & mask | 1;
                    items.extend([Item::BadParity(value), Item::Data(0x31), Item::BadStop(value), Item::Break(25)]);
                }
            }
            let parity = match cfg.parity {
                Parity::None => "none",
                Parity::Even => "even",
                Parity::Odd => "odd",
            };
            let options = json!({
                "baud": cfg.baud as u64, "data_bits": cfg.data_bits, "parity": parity, "stop_bits": cfg.stop_bits,
                "bit_order": if cfg.msb_first { "msb" } else { "lsb" }, "invert": cfg.invert,
            });
            self.decode_case("uart", name, &["rx"], options, uart::encode(&cfg, &items), 6.0);
        }
    }

    fn spi(&mut self) {
        use spi::{Config, Transaction};
        let mut list: Vec<(String, Config)> =
            (0..4).map(|mode| (format!("1M-mode{mode}"), Config::new(1e6, mode))).collect();
        list.push(("4M-mode0".into(), Config::new(4e6, 0)));
        if self.full() {
            list.push(("100k-mode3".into(), Config::new(100e3, 3)));
            list.push(("8M-mode0".into(), Config::new(7.5e6, 0)));
            for word_size in [16, 24, 32] {
                list.push((format!("{word_size}bit"), Config { word_size, ..Config::new(1e6, 1) }));
            }
            list.push(("lsb-first".into(), Config { lsb_first: true, ..Config::new(1e6, 0) }));
            list.push(("cs-high".into(), Config { cs_active_low: false, ..Config::new(1e6, 2) }));
        }
        for (name, cfg) in list {
            let mut rng = self.rng(&name);
            let mask = u32::MAX >> (32 - cfg.word_size);
            let transactions: Vec<Transaction> = (0..12)
                .map(|i| Transaction {
                    words: (0..rng.range(1, 6)).map(|_| (rng.bits() as u32 & mask, rng.bits() as u32 & mask)).collect(),
                    extra_bits: if i % 4 == 3 { rng.range(1, 7) as u32 } else { 0 },
                })
                .collect();
            let options = json!({
                "cpol": u8::from(cfg.cpol), "cpha": u8::from(cfg.cpha), "word_size": cfg.word_size,
                "bit_order": if cfg.lsb_first { "lsb" } else { "msb" }, "cs_active_low": cfg.cs_active_low,
            });
            self.decode_case("spi", &name, &["clk", "mosi", "miso", "cs"], options, spi::encode(&cfg, &transactions), 2.5);
        }
    }

    fn i2c(&mut self) {
        use i2c::Op;
        let rates: &[(&str, f64)] =
            if self.full() { &[("10k", 10e3), ("100k", 100e3), ("400k", 400e3), ("1M", 1e6)] } else { &[("100k", 100e3), ("400k", 400e3)] };
        for &(name, clock) in rates {
            let mut rng = self.rng(name);
            let mut ops = Vec::new();
            for i in 0..8u8 {
                let address = rng.range(0x08, 0x77) as u8;
                ops.extend([Op::Start, Op::Address { address, read: false, ack: true }]);
                ops.push(Op::Data { value: rng.byte(), ack: true });
                ops.extend([Op::Start, Op::Address { address, read: true, ack: true }]);
                let n = rng.range(1, 4);
                ops.extend((0..n).map(|k| Op::Data { value: rng.byte(), ack: k + 1 < n }));
                ops.extend([Op::Stop, Op::Idle(u32::from(i) + 1)]);
            }
            // Nobody there; a 10-bit address; a byte cut short.
            ops.extend([Op::Start, Op::Address { address: 0x5A, read: false, ack: false }, Op::Stop]);
            ops.extend([Op::Start, Op::Address10 { address: 0x2A5, ack: true }, Op::Data { value: 0x81, ack: true }, Op::Stop]);
            ops.extend([Op::Start, Op::Address { address: 0x21, read: false, ack: true }, Op::Partial { value: 0xC0, bits: 3 }, Op::Stop]);
            self.decode_case("i2c", name, &["scl", "sda"], json!({}), i2c::encode(clock, &ops), 2.5);
        }
    }

    fn can(&mut self) {
        use can::{Config, Fault, Fd, Frame};
        let classic = |rng: &mut Rng| {
            let mut frames: Vec<Frame> = (0..8)
                .map(|n| {
                    let extended = n % 2 == 1;
                    let id = rng.bits() as u32 & if extended { 0x1FFF_FFFF } else { 0x7FF };
                    Frame { id, extended, data: rng.bytes(n), ..Frame::default() }
                })
                .collect();
            // Long runs of equal bits need the most stuffing.
            frames.push(Frame { data: vec![0; 8], ..Frame::default() });
            frames.push(Frame { id: 0x7FF, data: vec![0xFF; 8], ..Frame::default() });
            frames.push(Frame { id: 0x123, remote: true, data: vec![0; 4], ..Frame::default() });
            for fault in [Fault::NoAck, Fault::Crc, Fault::Form] {
                frames.push(Frame { id: 0x2AA, data: rng.bytes(3), fault, ..Frame::default() });
                frames.push(Frame { id: 0x155, data: rng.bytes(2), ..Frame::default() });
            }
            frames
        };
        let rates: &[(&str, u64)] = if self.full() {
            &[("125k", 125_000), ("250k", 250_000), ("500k", 500_000), ("1M", 1_000_000)]
        } else {
            &[("500k", 500_000)]
        };
        for &(name, bitrate) in rates {
            let cfg = Config { bitrate: bitrate as f64, data_bitrate: 2e6, sample_point: 0.75, data_sample_point: 0.75 };
            let traffic = can::encode(&cfg, &classic(&mut self.rng(name)));
            self.decode_case("can", name, &["rx"], json!({ "bitrate": bitrate }), traffic, 8.0);
        }
        let fd_rates: &[(&str, u64, u64)] = if self.full() {
            &[("fd-500k-2M", 500_000, 2_000_000), ("fd-1M-5M", 1_000_000, 5_000_000), ("fd-500k-1M", 500_000, 1_000_000)]
        } else {
            &[("fd-500k-2M", 500_000, 2_000_000)]
        };
        for &(name, bitrate, data_bitrate) in fd_rates {
            let mut rng = self.rng(name);
            let mut frames: Vec<Frame> = [0, 1, 8, 12, 16, 20, 24, 32, 48, 64]
                .into_iter()
                .enumerate()
                .map(|(i, length)| Frame {
                    id: rng.bits() as u32 & if i % 3 == 1 { 0x1FFF_FFFF } else { 0x7FF },
                    extended: i % 3 == 1,
                    fd: Some(Fd { brs: i % 4 != 0, esi: i % 5 == 2 }),
                    data: rng.bytes(length),
                    ..Frame::default()
                })
                .collect();
            for fault in [Fault::NoAck, Fault::Crc] {
                frames.push(Frame { id: 0x321, fd: Some(Fd { brs: true, esi: false }), data: rng.bytes(12), fault, ..Frame::default() });
                frames.push(Frame { id: 0x100, data: rng.bytes(1), ..Frame::default() });
            }
            let cfg = Config { bitrate: bitrate as f64, data_bitrate: data_bitrate as f64, sample_point: 0.75, data_sample_point: 0.75 };
            let options = json!({ "bitrate": bitrate, "data_bitrate": data_bitrate });
            self.decode_case("can", name, &["rx"], options, can::encode(&cfg, &frames), 6.0);
        }
    }

    fn onewire(&mut self) {
        use onewire::Op;
        for (name, overdrive) in [("standard", false), ("overdrive", true)] {
            let mut rng = self.rng(name);
            let mut ops = vec![Op::Reset { presence: true }, Op::RomCommand(0xCC), Op::Byte(0x44)];
            ops.extend([Op::Reset { presence: true }, Op::RomCommand(0x55)]);
            ops.extend(rng.bytes(10).into_iter().map(Op::Byte));
            ops.push(Op::Reset { presence: false });
            let options = json!({ "speed": name });
            self.decode_case("onewire", name, &["owr"], options, onewire::encode(overdrive, &ops), 4.0);
        }
    }

    fn i2s(&mut self) {
        use i2s::{Config, Format};
        let mut list = vec![("48k-16bit", Config { bit_clock_hz: 1.536e6, format: Format::Philips, word_size: 16, slot_bits: 16, left_high: false })];
        if self.full() {
            list.extend([
                ("48k-24in32", Config { bit_clock_hz: 3.072e6, format: Format::Philips, word_size: 24, slot_bits: 32, left_high: false }),
                ("44k1-32bit", Config { bit_clock_hz: 2.8224e6, format: Format::Philips, word_size: 32, slot_bits: 32, left_high: false }),
                ("left-justified", Config { bit_clock_hz: 1.536e6, format: Format::LeftJustified, word_size: 16, slot_bits: 24, left_high: true }),
                ("right-justified", Config { bit_clock_hz: 1.536e6, format: Format::RightJustified, word_size: 16, slot_bits: 24, left_high: true }),
            ]);
        }
        for (name, cfg) in list {
            let mut rng = self.rng(name);
            let mask = u32::MAX >> (32 - cfg.word_size);
            let frames: Vec<(u32, u32)> = (0..24).map(|_| (rng.bits() as u32 & mask, rng.bits() as u32 & mask)).collect();
            let format = match cfg.format {
                Format::Philips => "i2s",
                Format::LeftJustified => "left_justified",
                Format::RightJustified => "right_justified",
            };
            let options = json!({ "format": format, "word_size": cfg.word_size, "ws_left": if cfg.left_high { "high" } else { "low" } });
            self.decode_case("i2s", name, &["sck", "ws", "sd"], options, i2s::encode(&cfg, &frames), 2.5);
        }
    }

    fn swd(&mut self) {
        use swd::{Ack, Op};
        let clocks: &[(&str, f64)] = if self.full() { &[("100k", 100e3), ("1M", 1e6), ("4M", 4e6)] } else { &[("1M", 1e6)] };
        for &(name, clock) in clocks {
            let mut rng = self.rng(name);
            let mut ops = vec![Op::LineReset, Op::JtagToSwd, Op::LineReset, Op::Idle(4)];
            let ok = |ap, read, address, value| Op::Transfer { ap, read, address, ack: Ack::Ok, value, bad_parity: false };
            // The identification register of a Cortex-M debug port, then power up and select.
            ops.extend([ok(false, true, 0x0, 0x0BC1_1477), Op::Idle(2), ok(false, false, 0x4, 0x5000_0000), Op::Idle(2)]);
            ops.extend([ok(false, false, 0x8, 0), Op::Idle(2)]);
            for i in 0..12u32 {
                let value = rng.bits() as u32;
                ops.extend([ok(true, i % 2 == 0, (i % 4 * 4) as u8, value), Op::Idle(8)]);
            }
            for (ack, bad_parity) in [(Ack::Wait, false), (Ack::Fault, false), (Ack::Ok, true)] {
                let value = rng.bits() as u32;
                ops.extend([Op::Transfer { ap: true, read: true, address: 0xC, ack, value, bad_parity }, Op::Idle(10)]);
            }
            self.decode_case("swd", name, &["swclk", "swdio"], json!({}), swd::encode(clock, &ops), 4.0);
        }
    }
}

/// How many of the device's channels can be chosen from in `preset`. In the fast modes that is
/// only the first few, except when DSLogic streams: then any channels can be combined.
fn selectable_channels(preset: &ChannelModePreset, device: &DeviceInfo) -> usize {
    let all = device.capabilities.max_channels;
    if preset.mode == CaptureMode::Stream && device.driver_id == "dslogic" { all } else { preset.max_channels.min(all) }
}

/// The signal of the wiring check: a frame of slots of one unit each. All lines are high for
/// [`WIRING_SYNC`] slots, low for as many, and then one after the other.
pub const WIRING_SYNC: usize = 3;
pub const WIRING_RATE: u64 = 1_000_000;

pub fn wiring_pattern(pins: usize) -> (Pattern, f64) {
    let unit = cycles(50e-6);
    let all = ((1u32 << pins) - 1) as u16;
    let mut t = Timeline::new(all);
    t.wait(unit * WIRING_SYNC as f64);
    (0..pins).for_each(|p| t.set(p, false));
    t.wait(unit * WIRING_SYNC as f64);
    for p in 0..pins {
        t.set(p, true);
        t.wait(unit);
        t.set(p, false);
    }
    t.wait(unit);
    (t.finish(), unit)
}

pub fn wiring_config(device: &DeviceInfo, pins: usize) -> CaptureConfig {
    // Four repetitions.
    let slots = 4 * (2 * WIRING_SYNC + pins + 1) as u64;
    CaptureConfig {
        sample_rate: WIRING_RATE,
        sample_count: slots * 50,
        mode: CaptureMode::Stream,
        enabled_channels: (0..device.capabilities.max_channels).collect(),
        voltage_threshold: device.capabilities.voltage_threshold.as_ref().map(|_| THRESHOLD),
        ..CaptureConfig::default()
    }
}
