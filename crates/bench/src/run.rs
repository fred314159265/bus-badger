//! Runs the tests and writes the report.

use crate::judge::{judge, Measured, Verdict};
use crate::rig::{BenchTrouble, Playback, Rig};
use crate::suite::{Before, Case};
use anyhow::{Context, Result};
use bus_badger_core::{io, CaptureStore, TriggerCondition, TriggerSpec, TriggerStage};
use bus_badger_driver_api::{CaptureConfig, DeviceInfo};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Pass,
    /// Cannot be tested on this bench.
    Skip,
    /// The bench itself had a problem, so this says nothing about Bus Badger.
    Inconclusive,
    Fail,
}

impl Outcome {
    pub fn name(self) -> &'static str {
        match self {
            Self::Pass => "PASS",
            Self::Skip => "SKIP",
            Self::Inconclusive => "INCONCLUSIVE",
            Self::Fail => "FAIL",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CaseResult {
    pub id: String,
    pub outcome: Outcome,
    /// How many of the attempts failed. A test that fails is tried again to tell a fault
    /// that is always there from one that comes and goes; one failure is enough for FAIL.
    pub failed: u32,
    pub attempts: u32,
    pub problems: Vec<String>,
    /// What the driver had to say.
    pub warnings: Vec<String>,
    pub measured: Measured,
    pub seconds: f64,
    /// What is needed to look at the first failure again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<Evidence>,
}

impl CaseResult {
    fn new(id: &str) -> Self {
        Self {
            id: id.into(),
            outcome: Outcome::Pass,
            failed: 0,
            attempts: 0,
            problems: Vec::new(),
            warnings: Vec::new(),
            measured: Measured::default(),
            seconds: 0.0,
            evidence: None,
        }
    }

    pub fn skipped(id: String, reason: String) -> Self {
        Self { outcome: Outcome::Skip, problems: vec![reason], ..Self::new(&id) }
    }
}

/// A failed capture. The `.sr` format has no place for the rest.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Evidence {
    /// Relative to the report.
    pub file: String,
    pub trigger_sample: Option<u64>,
    pub stop_reason: Option<String>,
    /// [`Case::fingerprint`]
    pub fingerprint: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Report {
    pub bus_badger: String,
    pub commit: Option<String>,
    pub started: String,
    pub os: String,
    pub device: DeviceInfo,
    /// Name and version of each Pico, or how it was simulated.
    pub picos: Vec<String>,
    pub via: String,
    pub suite: String,
    pub seed: u64,
    /// Longest pattern the Picos hold; the tests depend on it.
    pub words: usize,
    pub results: Vec<CaseResult>,
}

struct Failure {
    store: Option<CaptureStore>,
}

/// One attempt. `Err` is trouble with the bench.
fn attempt(rig: &mut dyn Rig, case: &Case, warnings: &mut Vec<String>) -> Result<(Verdict, Failure)> {
    let failed = |problem: String| {
        (Verdict { problems: vec![problem], ..Verdict::default() }, Failure { store: None })
    };
    let channels = case.channels(rig.device());
    if case.before == Before::TriggerTimeout {
        // The last channel is recorded but never changes.
        let quiet = *channels.last().context("no channels")?;
        let config = CaptureConfig {
            trigger: Some(TriggerSpec {
                stages: vec![TriggerStage { conditions: [(quiet, TriggerCondition::Rising)].into(), repeat_count: 1 }],
                pre_trigger_ratio: 0.1,
            }),
            options: [("trigger_timeout_ms".to_string(), json!(1_000))].into(),
            ..case.config.clone()
        };
        let begin = Instant::now();
        match rig.capture(&case.stimuli, Playback::Endless, &config) {
            Err(e) if e.downcast_ref::<BenchTrouble>().is_some() => return Err(e),
            // Any other error would mean that the wait for the trigger was not tested at all.
            Err(e) if !format!("{e:#}").contains("timed out") => {
                return Ok(failed(format!("waiting for a trigger that never comes ended with another error: {e:#}")));
            }
            Err(_) if rig.real_time() && begin.elapsed() < Duration::from_millis(900) => {
                return Ok(failed("the wait for a trigger ended before its time limit of 1 s".into()));
            }
            Err(_) => {}
            Ok(_) => return Ok(failed(format!("a trigger on D{quiet} fired although it never changes"))),
        }
    }
    let mut measured = Measured::default();
    for round in 0..case.repeat {
        let captured = match rig.capture(&case.stimuli, case.playback, &case.config) {
            Ok(c) => c,
            Err(e) if e.downcast_ref::<BenchTrouble>().is_some() => return Err(e),
            Err(e) => return Ok(failed(format!("the capture failed: {e:#}"))),
        };
        for w in captured.warnings {
            if !warnings.contains(&w) {
                warnings.push(w);
            }
        }
        if captured.starved {
            return Err(BenchTrouble("the Pico could not play the signal without a gap".into()).into());
        }
        let mut verdict = judge(case, &channels, &captured.store)?;
        if !verdict.problems.is_empty() {
            if case.repeat > 1 {
                verdict.problems.insert(0, format!("capture {} of {}:", round + 1, case.repeat));
            }
            return Ok((verdict, Failure { store: Some(captured.store) }));
        }
        measured = verdict.measured;
    }
    Ok((Verdict { problems: Vec::new(), measured }, Failure { store: None }))
}

/// Run one test, again if it fails. The first failing capture is saved in `dir`.
pub fn run_case(rig: &mut dyn Rig, case: &Case, attempts: u32, dir: Option<&Path>) -> Result<CaseResult> {
    let start = Instant::now();
    if let Some(reason) = rig.cannot(&case.config) {
        return Ok(CaseResult::skipped(case.id.clone(), reason));
    }
    let mut result = CaseResult::new(&case.id);
    let mut trouble = Vec::new();
    while result.attempts < attempts.max(1) {
        result.attempts += 1;
        match attempt(rig, case, &mut result.warnings) {
            Ok((verdict, _)) if verdict.problems.is_empty() => {
                if result.failed == 0 {
                    result.measured = verdict.measured;
                    trouble.clear();
                    break;
                }
            }
            Ok((verdict, failure)) => {
                result.failed += 1;
                if result.failed == 1 {
                    result.problems = verdict.problems;
                    result.measured = verdict.measured;
                    if let (Some(dir), Some(store)) = (dir, failure.store) {
                        let file = format!("{}.sr", case.id.replace('/', "-"));
                        io::save_sr(&store, dir.join(&file)).with_context(|| format!("could not save {file}"))?;
                        result.evidence = Some(Evidence {
                            file,
                            trigger_sample: store.trigger_sample(),
                            stop_reason: store.stop_reason().map(str::to_string),
                            fingerprint: case.fingerprint(),
                        });
                    }
                }
            }
            Err(e) => trouble.push(format!("{e:#}")),
        }
    }
    if result.failed > 0 {
        result.outcome = Outcome::Fail;
    } else if !trouble.is_empty() {
        result.outcome = Outcome::Inconclusive;
        trouble.dedup();
        result.problems = trouble;
    }
    result.seconds = start.elapsed().as_secs_f64();
    Ok(result)
}

impl Report {
    pub fn count(&self, outcome: Outcome) -> usize {
        self.results.iter().filter(|r| r.outcome == outcome).count()
    }

    pub fn summary(&self) -> String {
        let kinds = [Outcome::Pass, Outcome::Fail, Outcome::Inconclusive, Outcome::Skip];
        kinds.map(|o| format!("{} {}", self.count(o), o.name())).join(", ")
    }

    pub fn load(path: &Path) -> Result<Self> {
        let path = if path.is_dir() { path.join("report.json") } else { path.to_path_buf() };
        let text = std::fs::read_to_string(&path).with_context(|| format!("could not read {}", path.display()))?;
        serde_json::from_str(&text).with_context(|| format!("{} is not a report", path.display()))
    }

    pub fn save(&self, dir: &Path) -> Result<()> {
        std::fs::write(dir.join("report.json"), serde_json::to_string_pretty(self)?)?;
        std::fs::write(dir.join("report.md"), self.markdown())?;
        Ok(())
    }

    pub fn markdown(&self) -> String {
        let mut s = String::new();
        let d = &self.device;
        let _ = writeln!(s, "# Bench report: {} {}\n", d.vendor, d.model);
        let _ = writeln!(s, "**{}**\n", self.summary());
        let _ = writeln!(s, "- Started: {}", self.started);
        let _ = writeln!(s, "- Bus Badger {} ({}), {}", self.bus_badger, self.commit.as_deref().unwrap_or("unknown commit"), self.os);
        let _ = writeln!(s, "- Analyzer: {} ({}), operated by {}", d.model, d.usb_vid_pid.as_deref().unwrap_or("?"), self.via);
        for (name, pico) in ["A", "B"].iter().zip(&self.picos) {
            let _ = writeln!(s, "- Pico {name}: {pico}");
        }
        let _ = writeln!(s, "- Suite: {}, seed {}\n", self.suite, self.seed);
        for (outcome, title) in [(Outcome::Fail, "Failed"), (Outcome::Inconclusive, "Inconclusive")] {
            let list: Vec<&CaseResult> = self.results.iter().filter(|r| r.outcome == outcome).collect();
            if list.is_empty() {
                continue;
            }
            let _ = writeln!(s, "## {title}\n");
            for r in list {
                let _ = writeln!(s, "### {}\n", r.id);
                if outcome == Outcome::Fail {
                    let _ = writeln!(s, "{} of {} attempts failed.\n", r.failed, r.attempts);
                }
                for p in &r.problems {
                    let _ = writeln!(s, "- {p}");
                }
                for w in &r.warnings {
                    let _ = writeln!(s, "- driver warning: {w}");
                }
                if let Some(e) = &r.evidence {
                    let _ = writeln!(s, "- capture: [{0}]({0})", e.file);
                }
                s.push('\n');
            }
        }
        s.push_str("## All tests\n\n| Test | Result | Samples | Edges | Compared | Clock (ppm) | Spread (samples) | Skew (ns) | Time (s) |\n|---|---|--:|--:|--:|--:|--:|--:|--:|\n");
        for r in &self.results {
            let m = &r.measured;
            let ppm = m.ppm.map_or("–".into(), |p| format!("{p:.0}"));
            let band = if m.band > 0.0 { format!("{:.2}", m.band) } else { "–".into() };
            if r.outcome == Outcome::Skip {
                let _ = writeln!(s, "| {} | SKIP: {} | | | | | | | |", r.id, r.problems.join("; "));
            } else {
                let _ = writeln!(
                    s, "| {} | {} | {} | {} | {} | {} | {} | {:.1} | {:.1} |",
                    r.id, r.outcome.name(), m.samples, m.edges, m.compared, ppm, band, m.skew_ns, r.seconds
                );
            }
        }
        s
    }
}

/// What changed from `old` to `new`, and whether anything got worse.
pub fn compare(old: &Report, new: &Report) -> (Vec<String>, bool) {
    let before: BTreeMap<&str, &CaseResult> = old.results.iter().map(|r| (r.id.as_str(), r)).collect();
    let after: BTreeMap<&str, &CaseResult> = new.results.iter().map(|r| (r.id.as_str(), r)).collect();
    let mut lines = Vec::new();
    let mut worse = false;
    if (old.device.model.as_str(), &old.suite, old.seed) != (new.device.model.as_str(), &new.suite, new.seed) {
        lines.push(format!(
            "note: the runs differ: {} / {} / seed {} and {} / {} / seed {}",
            old.device.model, old.suite, old.seed, new.device.model, new.suite, new.seed
        ));
    }
    for (id, n) in &after {
        match before.get(id) {
            Some(o) if o.outcome == n.outcome => {
                let (was, is) = (o.failed * n.attempts, n.failed * o.attempts);
                if n.outcome == Outcome::Fail && was != is {
                    worse |= is > was;
                    let mark = if is > was { "WORSE" } else { "better" };
                    lines.push(format!("{mark}: {id}: failed {} of {} times, now {} of {}", o.failed, o.attempts, n.failed, n.attempts));
                }
                let (a, b) = (o.measured.band, n.measured.band);
                if n.outcome == Outcome::Pass && b > a + 0.3 {
                    lines.push(format!("{id}: still passes, but the edges spread over {b:.2} samples instead of {a:.2}"));
                }
            }
            Some(o) => {
                // A test that no longer tells anything may hide a regression.
                let bad = n.outcome == Outcome::Fail || o.outcome == Outcome::Pass;
                worse |= bad;
                let mark = if bad { "WORSE" } else { "better" };
                lines.push(format!("{mark}: {id}: {} -> {}{}", o.outcome.name(), n.outcome.name(), first_problem(n)));
            }
            None => {
                worse |= n.outcome == Outcome::Fail;
                lines.push(format!("new: {id}: {}{}", n.outcome.name(), first_problem(n)));
            }
        }
    }
    for (id, o) in &before {
        if !after.contains_key(id) {
            // Not being tested any more is no improvement.
            let bad = o.outcome != Outcome::Skip;
            worse |= bad;
            lines.push(format!("{}: {id}: {} -> not run", if bad { "WORSE" } else { "note" }, o.outcome.name()));
        }
    }
    (lines, worse)
}

fn first_problem(r: &CaseResult) -> String {
    r.problems.first().map(|p| format!(" ({p})")).unwrap_or_default()
}

/// `2026-12-28T13:05:09Z`.
pub fn now() -> String {
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let (days, rest) = ((secs / 86_400) as i64, secs % 86_400);
    // Days to civil date, Howard Hinnant's algorithm (for dates after 1970).
    let z = days + 719_468;
    let era = z / 146_097;
    let doe = z % 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z", rest / 3_600, rest / 60 % 60, rest % 60)
}
