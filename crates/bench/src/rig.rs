//! What the tests run on: Picos and an analyzer, or a simulation of them.

use crate::pico::Pico;
use crate::signal::{Pattern, Rng, CLOCK_HZ};
use crate::sim::Bench;
use anyhow::{anyhow, bail, ensure, Context, Result};
use bus_badger_core::{io::load_sr, CaptureStore, ChannelInfo, TriggerCondition, TriggerSpec};
use bus_badger_driver_api::{
    stop_reason, CaptureConfig, CaptureMode, CaptureProgressCallback, DeviceInfo, LogicDevice,
};
use bus_badger_drivers::{dslogic, fx2lafw};
use serde_json::Value;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// What one Pico plays. The pins of Pico A are analyzer channels 0..15, those of Pico B
/// channels 8..15.
#[derive(Debug, Clone)]
pub struct Stimulus {
    pub pico: usize,
    pub pattern: Pattern,
    /// 8 or 16.
    pub pins: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Playback {
    /// All the time.
    Endless,
    /// Once, some time after the capture was started.
    OnceAfterStart,
}

/// First analyzer channel of a Pico.
pub fn first_channel(pico: usize) -> usize {
    pico * 8
}

pub struct Captured {
    pub store: CaptureStore,
    pub warnings: Vec<String>,
    /// The Pico ran out of data: whatever was captured says nothing about the analyzer.
    pub starved: bool,
}

/// A problem with the bench, not with the analyzer or Bus Badger.
#[derive(Debug, Clone)]
pub struct BenchTrouble(pub String);

impl std::fmt::Display for BenchTrouble {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for BenchTrouble {}

fn pico_trouble(e: anyhow::Error) -> anyhow::Error {
    BenchTrouble(format!("{e:#}")).into()
}

pub trait Rig {
    fn device(&self) -> &DeviceInfo;
    /// Number of Picos, 1 or 2.
    fn picos(&self) -> usize;
    /// Longest pattern the Picos can play, in words.
    fn words(&self) -> usize;
    /// An error is the analyzer's (or its driver's), unless it is a [`BenchTrouble`].
    fn capture(&mut self, stimuli: &[Stimulus], playback: Playback, config: &CaptureConfig) -> Result<Captured>;
    /// Pico A is the other one.
    fn swap_picos(&mut self);
    /// Whether captures take as long as they should.
    fn real_time(&self) -> bool {
        true
    }
    /// Why this rig cannot make a capture, if it cannot.
    fn cannot(&self, config: &CaptureConfig) -> Option<String>;
}

/// How the analyzer is operated.
pub enum Analyzer {
    /// Through the driver, in this process.
    Driver(Box<dyn LogicDevice>),
    /// Through a `bus-badger-cli` binary, so that its argument handling and file output are
    /// tested as well.
    Cli { program: PathBuf, scratch: PathBuf },
}

pub struct Hardware {
    pub picos: Vec<Pico>,
    pub analyzer: Analyzer,
    pub runtime: tokio::runtime::Runtime,
    pub device: DeviceInfo,
}

/// How long after the analyzer says that it waits for the trigger a pattern is played, so
/// that there is something before it to record.
const LEAD_TIME: Duration = Duration::from_millis(200);
/// The same when nobody can tell when the analyzer is ready, i.e. with the CLI.
const BLIND_LEAD_TIME: Duration = Duration::from_secs(4);
/// The Pico switches its pins off after 15 s without a command.
const PING_INTERVAL: Duration = Duration::from_secs(4);

/// Tells the Pico thread to end, also when the capture panics.
struct Finish<'a>(&'a AtomicBool);

impl Drop for Finish<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

impl Hardware {
    /// Capture, and meanwhile play the patterns of the Picos `play` once.
    fn acquire(&mut self, config: &CaptureConfig, play: &[usize]) -> Result<(CaptureStore, Vec<String>)> {
        let Self { picos, analyzer, runtime, device: info } = self;
        let done = AtomicBool::new(false);
        let waiting = Arc::new(AtomicBool::new(false));
        let blind = matches!(analyzer, Analyzer::Cli { .. });
        std::thread::scope(|scope| {
            // The capture runs on this thread; another one starts the Picos and keeps them awake.
            let (finished, ready) = (&done, Arc::clone(&waiting));
            let companion = scope.spawn(move || -> Result<bool> {
                let begin = Instant::now();
                let mut ready_since = None;
                let mut pinged = begin;
                let mut played = play.is_empty();
                while !finished.load(Ordering::Acquire) {
                    if ready_since.is_none() && ready.load(Ordering::Acquire) {
                        ready_since = Some(Instant::now());
                    }
                    let now = ready_since.is_some_and(|t| t.elapsed() >= LEAD_TIME)
                        || blind && begin.elapsed() >= BLIND_LEAD_TIME;
                    if !played && now {
                        for &i in play {
                            picos[i].play(Some(1))?;
                        }
                        played = true;
                    }
                    if pinged.elapsed() >= PING_INTERVAL {
                        picos.iter_mut().try_for_each(Pico::ping)?;
                        pinged = Instant::now();
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                Ok(played)
            });
            let finish = Finish(&done);
            let result = match analyzer {
                Analyzer::Driver(device) => {
                    let progress: CaptureProgressCallback = Arc::new(move |p| {
                        if p.phase == "waiting_trigger" {
                            waiting.store(true, Ordering::Release);
                        }
                    });
                    let never = Arc::new(AtomicBool::new(false));
                    runtime
                        .block_on(device.capture_streaming(config, None, never, Some(progress)))
                        .map(|store| (store, device.take_capture_warnings()))
                        .map_err(anyhow::Error::from)
                }
                Analyzer::Cli { program, scratch } => capture_with_cli(program, info, scratch, config),
            };
            drop(finish);
            let companion = companion.join().map_err(|_| anyhow!("the Pico thread panicked"))?;
            // Without the signal, whatever the analyzer did is no fault of its own.
            let played = companion.map_err(pico_trouble)?;
            let result = result?;
            ensure!(played, "the capture ended before anything was sent");
            Ok(result)
        })
    }

    fn start(&mut self, stimuli: &[Stimulus], playback: Playback) -> Result<()> {
        // Switch off first, so that no two Picos ever drive the same wire.
        self.picos.iter_mut().try_for_each(Pico::stop)?;
        let mut driven = 0u32;
        for s in stimuli {
            let pins = ((1u32 << s.pins) - 1) << first_channel(s.pico);
            ensure!(driven & pins == 0, "two Picos would drive the same channel");
            driven |= pins;
            let pico = self.picos.get_mut(s.pico).with_context(|| format!("Pico {} is not connected", s.pico))?;
            pico.arm(&s.pattern, s.pins)?;
            if playback == Playback::Endless {
                pico.play(None)?;
            }
        }
        Ok(())
    }
}

impl Rig for Hardware {
    fn device(&self) -> &DeviceInfo {
        &self.device
    }

    fn picos(&self) -> usize {
        self.picos.len()
    }

    fn words(&self) -> usize {
        self.picos.iter().map(|p| p.info.words).min().unwrap_or(0)
    }

    fn capture(&mut self, stimuli: &[Stimulus], playback: Playback, config: &CaptureConfig) -> Result<Captured> {
        self.start(stimuli, playback).map_err(pico_trouble)?;
        let once: Vec<usize> = match playback {
            Playback::Endless => Vec::new(),
            Playback::OnceAfterStart => stimuli.iter().map(|s| s.pico).collect(),
        };
        let result = self.acquire(config, &once);
        // Also finds out if a Pico has switched itself off.
        let mut starved = false;
        for s in stimuli {
            starved |= self.picos[s.pico].starved().map_err(pico_trouble)?;
        }
        let (store, warnings) = result?;
        Ok(Captured { store, warnings, starved })
    }

    fn swap_picos(&mut self) {
        self.picos.reverse();
    }

    fn cannot(&self, config: &CaptureConfig) -> Option<String> {
        match &self.analyzer {
            Analyzer::Driver(_) => None,
            Analyzer::Cli { .. } => cli_arguments(&self.device, config).err().map(|e| e.to_string()),
        }
    }
}

fn capture_with_cli(
    program: &PathBuf,
    device: &DeviceInfo,
    scratch: &PathBuf,
    config: &CaptureConfig,
) -> Result<(CaptureStore, Vec<String>)> {
    std::fs::create_dir_all(scratch)?;
    let file = scratch.join("capture.sr");
    let output = std::process::Command::new(program)
        .args(cli_arguments(device, config)?)
        .arg("--output")
        .arg(&file)
        .output()
        .with_context(|| format!("could not run {}", program.display()))?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    ensure!(output.status.success(), "bus-badger-cli failed: {stdout}{}", String::from_utf8_lossy(&output.stderr));
    let summary: Value = serde_json::from_str(&stdout).context("bus-badger-cli did not print JSON")?;
    let warnings = summary["warnings"]
        .as_array()
        .map(|w| w.iter().filter_map(|w| w.as_str().map(str::to_string)).collect())
        .unwrap_or_default();
    let mut store = load_sr(&file)?;
    std::fs::remove_file(&file).ok();
    if let Some(reason) = summary["stop_reason"].as_str() {
        store.set_stop_reason(Some(reason));
    }
    if let Some(sample) = summary["trigger_sample"].as_u64() {
        store.set_trigger_sample(Some(sample));
    }
    Ok((store, warnings))
}

fn cli_arguments(device: &DeviceInfo, config: &CaptureConfig) -> Result<Vec<String>> {
    let mut args: Vec<String> = ["capture", "--json", "--force", "--device", &device.id].map(String::from).to_vec();
    let mut option = |name: &str, value: String| args.extend([format!("--{name}"), value]);
    option("rate", config.sample_rate.to_string());
    option("samples", config.sample_count.to_string());
    option("mode", if config.mode == CaptureMode::Buffer { "buffer" } else { "stream" }.into());
    if !config.enabled_channels.is_empty() {
        let list: Vec<String> = config.enabled_channels.iter().map(usize::to_string).collect();
        option("channels", list.join(","));
    }
    if let Some(volts) = config.voltage_threshold {
        option("vth", volts.to_string());
    }
    if let Some(trigger) = &config.trigger {
        option("pre-trigger", trigger.pre_trigger_ratio.to_string());
        for stage in &trigger.stages {
            ensure!(stage.repeat_count == 1, "the CLI has no way to give a repeat count");
            let conditions: Vec<String> = stage
                .conditions
                .iter()
                .map(|(channel, condition)| {
                    let c = match condition {
                        TriggerCondition::Low => '0',
                        TriggerCondition::High => '1',
                        TriggerCondition::Rising => 'r',
                        TriggerCondition::Falling => 'f',
                        TriggerCondition::EitherEdge => 'c',
                    };
                    format!("{channel}={c}")
                })
                .collect();
            option("trigger", conditions.join(","));
        }
    }
    for (key, value) in &config.options {
        option("option", format!("{key}={value}"));
    }
    if config.rle_compression {
        args.push("--rle".into());
    }
    Ok(args)
}

/// A bench that exists only in this program: ideal wires and the device's documented
/// abilities. It tests the tests, not the drivers.
pub struct Simulation {
    pub device: DeviceInfo,
    pub picos: usize,
    pub bench: Bench,
    /// Pico B was found first.
    pub crossed: bool,
}

/// Longest simulated capture (it takes 8 bytes per sample).
const SIMULATED_SAMPLES: u64 = 4_000_000;

impl Simulation {
    pub fn new(device: DeviceInfo, picos: usize, seed: u64) -> Self {
        Self { device, picos, bench: Bench::realistic(seed), crossed: false }
    }
}

/// Voltage of a Pico's high level.
const HIGH_VOLTS: f32 = 3.3;

impl Rig for Simulation {
    fn device(&self) -> &DeviceInfo {
        &self.device
    }

    fn picos(&self) -> usize {
        self.picos
    }

    fn words(&self) -> usize {
        65_536
    }

    fn capture(&mut self, stimuli: &[Stimulus], playback: Playback, config: &CaptureConfig) -> Result<Captured> {
        accepted_by_driver(&self.device, config)?;
        let rate = config.sample_rate;
        // Stands for the time the Pico needs to start.
        let quiet = 0.003;
        let mut samples = config.sample_count;
        let repeats = (playback == Playback::OnceAfterStart).then_some(1);
        if repeats.is_some() {
            let longest = stimuli.iter().map(|s| s.pattern.seconds()).fold(0.0, f64::max);
            samples += ((quiet + longest) * rate as f64) as u64;
        }
        let mut words = vec![0u64; samples as usize];
        for s in stimuli {
            let place = first_channel(if self.crossed { 1 - s.pico } else { s.pico });
            let pins: Vec<usize> = (0..s.pins).collect();
            let offset = match repeats {
                Some(_) => -quiet * CLOCK_HZ,
                None => self.bench.rng.unit() * s.pattern.length() as f64,
            };
            // Every Pico has its own crystal.
            let mut bench = Bench { ppm: self.bench.ppm + 12.0 * s.pico as f64, rng: Rng::new(self.bench.rng.bits()), ..self.bench.clone() };
            let recorded = bench.record(&s.pattern, &pins, rate, samples, offset, repeats);
            words.iter_mut().zip(recorded).for_each(|(w, r)| *w |= r << place);
        }
        if config.voltage_threshold.is_some_and(|v| v >= HIGH_VOLTS) {
            words.fill(0);
        }
        let mut trigger_sample = None;
        let mut from = 0;
        if let Some(trigger) = &config.trigger {
            let before = (config.sample_count as f64 * f64::from(trigger.pre_trigger_ratio)) as usize;
            let hit = first_trigger(&words, trigger, before)
                .ok_or_else(|| anyhow!("simulated trigger timed out"))?;
            from = hit - before;
            trigger_sample = Some(before as u64);
        }
        let to = (from + config.sample_count as usize).min(words.len());
        let words = &words[from..to];

        // Like the drivers: `dslogic` returns the enabled channels only, `fx2lafw` the port.
        let all = self.device.capabilities.max_channels;
        let channels: Vec<usize> = if self.device.driver_id == "dslogic" && !config.enabled_channels.is_empty() {
            let mut c = config.enabled_channels.clone();
            c.sort_unstable();
            c
        } else if config.enabled_channels.is_empty() || config.enabled_channels.iter().any(|c| *c >= 8) {
            (0..all).collect()
        } else {
            (0..8).collect()
        };
        let infos = channels.iter().enumerate().map(|(i, c)| ChannelInfo::new(i, format!("D{c}"))).collect();
        let mut store = CaptureStore::new(rate, infos)?;
        let packed: Vec<u64> = words
            .iter()
            .map(|w| channels.iter().enumerate().fold(0, |p, (i, c)| p | (w >> c & 1) << i))
            .collect();
        store.try_push_interleaved_samples(&packed)?;
        store.set_trigger_sample(trigger_sample);
        Ok(Captured { store, warnings: Vec::new(), starved: false })
    }

    fn swap_picos(&mut self) {
        self.crossed = !self.crossed;
    }

    fn real_time(&self) -> bool {
        false
    }

    fn cannot(&self, config: &CaptureConfig) -> Option<String> {
        (config.sample_count > SIMULATED_SAMPLES).then(|| "too long for the simulation".into())
    }
}

/// Sample at which the last stage of `trigger` is met, not looking at the first `armed`.
fn first_trigger(words: &[u64], trigger: &TriggerSpec, armed: usize) -> Option<usize> {
    let (mut stage, mut hits) = (0, 0);
    for i in armed.max(1)..words.len() {
        let met = trigger.stages[stage].conditions.iter().all(|(&channel, condition)| {
            let (was, is) = (words[i - 1] >> channel & 1, words[i] >> channel & 1);
            match condition {
                TriggerCondition::Low => is == 0,
                TriggerCondition::High => is == 1,
                TriggerCondition::Rising => was < is,
                TriggerCondition::Falling => was > is,
                TriggerCondition::EitherEdge => was != is,
            }
        });
        if met {
            hits += 1;
            if hits >= trigger.stages[stage].repeat_count {
                stage += 1;
                hits = 0;
                if stage == trigger.stages.len() {
                    return Some(i);
                }
            }
        }
    }
    None
}

/// Let the real driver check `config`, as far as it can without the analyzer.
fn accepted_by_driver(device: &DeviceInfo, config: &CaptureConfig) -> Result<()> {
    let id = device.usb_vid_pid.as_deref().and_then(|id| id.split_once(':')).context("no USB id")?;
    let (vid, pid) = (u16::from_str_radix(id.0, 16)?, u16::from_str_radix(id.1, 16)?);
    if let Some(profile) = dslogic::profiles::lookup_profile(vid, pid) {
        dslogic::protocol::DsLogicCapturePlan::build(profile, config)?;
    } else if let Some(profile) = fx2lafw::profiles::lookup_profile(vid, pid) {
        fx2lafw::protocol::Fx2CapturePlan::build(profile, config)?;
    }
    Ok(())
}

/// Why a capture is not complete, if it is not.
pub fn incomplete(store: &CaptureStore, requested: u64) -> Option<String> {
    if let Some(code) = store.stop_reason() {
        return Some(format!("the capture ended early: {}", stop_reason::describe(code).unwrap_or(code)));
    }
    (store.sample_count() < requested)
        .then(|| format!("{} samples were asked for, {} delivered", requested, store.sample_count()))
}

/// The simulated analyzers.
pub fn simulated_device(name: &str) -> Result<DeviceInfo> {
    let dslogic_ids = [("dslogic-plus", 0x0020), ("dslogic-u2basic", 0x0029), ("dslogic-u2basic-pgl12", 0x0031)];
    let fx2_ids = [("fx2-8ch", (0x0925, 0x3881)), ("fx2-16ch", (0x1D50, 0x608D))];
    let info = |driver: &str, vendor: &str, model: &str, vid: u16, pid: u16, capabilities| DeviceInfo {
        id: format!("simulated:{name}"),
        driver_id: driver.into(),
        vendor: vendor.into(),
        model: format!("{model} (simulated)"),
        serial: None,
        usb_vid_pid: Some(format!("{vid:04x}:{pid:04x}")),
        capabilities,
    };
    if let Some((_, pid)) = dslogic_ids.iter().find(|d| d.0 == name) {
        let vid = dslogic::profiles::DS_VENDOR_ID;
        let p = dslogic::profiles::lookup_profile(vid, *pid).context("unknown profile")?;
        return Ok(info("dslogic", p.vendor, p.model, vid, *pid, p.capabilities()));
    }
    if let Some((_, (vid, pid))) = fx2_ids.iter().find(|d| d.0 == name) {
        let p = fx2lafw::profiles::lookup_profile(*vid, *pid).context("unknown profile")?;
        return Ok(info("fx2lafw", p.vendor, p.model, *vid, *pid, p.capabilities()));
    }
    bail!(
        "no simulated analyzer '{name}'; there are: {}",
        dslogic_ids.iter().map(|d| d.0).chain(fx2_ids.iter().map(|d| d.0)).collect::<Vec<_>>().join(", ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use bus_badger_core::TriggerStage;
    use std::sync::Mutex;

    #[test]
    fn cli_arguments_cover_the_whole_configuration() {
        let device = simulated_device("dslogic-plus").unwrap();
        let config = CaptureConfig {
            sample_rate: 20_000_000,
            sample_count: 4096,
            mode: CaptureMode::Buffer,
            enabled_channels: vec![0, 3],
            voltage_threshold: Some(1.65),
            rle_compression: true,
            trigger: Some(TriggerSpec {
                stages: vec![TriggerStage {
                    conditions: [(0, TriggerCondition::Rising), (3, TriggerCondition::Low)].into(),
                    repeat_count: 1,
                }],
                pre_trigger_ratio: 0.25,
            }),
            options: [("trigger_timeout_ms".to_string(), Value::from(1000))].into(),
            ..CaptureConfig::default()
        };
        assert_eq!(
            cli_arguments(&device, &config).unwrap().join(" "),
            "capture --json --force --device simulated:dslogic-plus --rate 20000000 --samples 4096 --mode buffer \
             --channels 0,3 --vth 1.65 --pre-trigger 0.25 --trigger 0=r,3=0 --option trigger_timeout_ms=1000 --rle"
        );
    }

    /// Answers like the player, and writes down what it is told.
    struct FakePort {
        log: Arc<Mutex<Vec<String>>>,
        line: Vec<u8>,
        reply: Vec<u8>,
        /// The player was sent and started.
        running: bool,
        /// Commands that get no useful answer.
        broken: &'static str,
    }

    impl std::io::Write for FakePort {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            for &b in bytes {
                match b {
                    b'\r' | 3 => {}
                    1 => self.reply.extend(b"raw REPL; CTRL-B to exit\r\n>"),
                    // Nothing entered: restart. Otherwise: run it.
                    4 if self.line.is_empty() => {
                        self.reply.extend(b"OK\r\nMPY: soft reboot\r\nraw REPL; CTRL-B to exit\r\n>");
                    }
                    4 => {
                        self.reply.extend(b"OK");
                        self.line.clear();
                        self.running = true;
                    }
                    b'\n' if !self.running => {}
                    b'\n' => {
                        let line = String::from_utf8(std::mem::take(&mut self.line)).unwrap();
                        let command = line.split(' ').next().unwrap().to_string();
                        let answer = match command.as_str() {
                            c if c == self.broken => "@err broken".to_string(),
                            "hello" => r#"@ok {"version":1,"board":"b","micropython":"m","id":"i","clock":150000000,"words":65536}"#.into(),
                            "status" => r#"@ok {"on":true,"starved":false}"#.into(),
                            _ => "@ok null".into(),
                        };
                        if command != "data" {
                            self.log.lock().unwrap().push(line);
                        }
                        self.reply.extend(answer.bytes().chain(*b"\r\n"));
                    }
                    _ => self.line.push(b),
                }
            }
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl std::io::Read for FakePort {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            let n = buffer.len().min(self.reply.len());
            buffer[..n].copy_from_slice(&self.reply[..n]);
            self.reply.drain(..n);
            Ok(n)
        }
    }

    /// Takes `delay` for a capture, and notes when it begins and ends.
    struct FakeAnalyzer {
        info: DeviceInfo,
        delay: Duration,
        log: Arc<Mutex<Vec<String>>>,
    }

    #[async_trait::async_trait]
    impl LogicDevice for FakeAnalyzer {
        fn info(&self) -> &DeviceInfo {
            &self.info
        }

        async fn capture(&mut self, config: &CaptureConfig) -> bus_badger_driver_api::Result<CaptureStore> {
            self.capture_streaming(config, None, Arc::default(), None).await
        }

        async fn capture_streaming(
            &mut self,
            config: &CaptureConfig,
            _: Option<Arc<std::sync::RwLock<CaptureStore>>>,
            _: Arc<AtomicBool>,
            progress: Option<CaptureProgressCallback>,
        ) -> bus_badger_driver_api::Result<CaptureStore> {
            // Takes its time to get ready.
            tokio::time::sleep(Duration::from_millis(300)).await;
            self.log.lock().unwrap().push("capture begins".into());
            progress.unwrap()(bus_badger_driver_api::CaptureProgress {
                phase: "waiting_trigger".into(),
                sample_rate: 0,
                samples_captured: 0,
                target_samples: 0,
                percent: 0,
                continuous: false,
                memory_bytes: 0,
                memory_limit_bytes: 0,
                disk_bytes: 0,
                compression_ratio: 1.0,
            });
            tokio::time::sleep(self.delay).await;
            self.log.lock().unwrap().push("capture ends".into());
            Ok(CaptureStore::new(config.sample_rate, vec![ChannelInfo::new(0, "D0")])?)
        }
    }

    /// Pico A has a pattern, Pico B is connected but not used.
    fn capture_with_fakes(playback: Playback, delay_ms: u64, broken: &'static str) -> (Result<Captured>, Vec<String>) {
        let log = Arc::new(Mutex::new(Vec::new()));
        let port = |log, broken| FakePort { log, line: Vec::new(), reply: Vec::new(), running: false, broken };
        let a = Pico::start(Box::new(port(log.clone(), broken)), "A").unwrap();
        // Like the real one, it refuses to play what it does not have.
        let b = Pico::start(Box::new(port(Arc::default(), "play")), "B").unwrap();
        let info = simulated_device("fx2-8ch").unwrap();
        let analyzer = FakeAnalyzer { info: info.clone(), delay: Duration::from_millis(delay_ms), log: log.clone() };
        let mut rig = Hardware {
            picos: vec![a, b],
            analyzer: Analyzer::Driver(Box::new(analyzer)),
            runtime: tokio::runtime::Runtime::new().unwrap(),
            device: info,
        };
        let mut t = crate::signal::Timeline::new(0);
        t.wait(1000.0);
        let stimulus = Stimulus { pico: 0, pattern: t.finish(), pins: 8 };
        let result = rig.capture(&[stimulus], playback, &CaptureConfig::default());
        let mut log = log.lock().unwrap().clone();
        log.retain(|l| !l.starts_with("hello") && !l.starts_with("load"));
        (result, log)
    }

    #[test]
    fn the_signal_plays_around_or_during_the_capture() {
        let (result, log) = capture_with_fakes(Playback::Endless, 50, "");
        assert!(!result.unwrap().starved);
        assert_eq!(log, ["stop", "arm 8", "play 0", "capture begins", "capture ends", "status"]);

        let (result, log) = capture_with_fakes(Playback::OnceAfterStart, 600, "");
        result.unwrap();
        assert_eq!(log, ["stop", "arm 8", "capture begins", "play 1", "capture ends", "status"]);
    }

    #[test]
    fn trouble_with_the_pico_is_not_blamed_on_the_analyzer() {
        for broken in ["arm", "play", "status"] {
            let error = capture_with_fakes(Playback::Endless, 50, broken).0.err().unwrap();
            assert!(error.downcast_ref::<BenchTrouble>().is_some(), "{broken}: {error:#}");
        }
        let error = capture_with_fakes(Playback::OnceAfterStart, 600, "play").0.err().unwrap();
        assert!(error.downcast_ref::<BenchTrouble>().is_some(), "{error:#}");
        // Triggered before there was anything to trigger on: that is the analyzer.
        let error = capture_with_fakes(Playback::OnceAfterStart, 50, "").0.err().unwrap();
        assert!(error.downcast_ref::<BenchTrouble>().is_none(), "{error:#}");
    }
}
