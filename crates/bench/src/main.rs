use anyhow::{bail, ensure, Context, Result};
use bus_badger_bench::judge::{check_wiring, judge, seconds};
use bus_badger_bench::pico::{find_ports, Pico};
use bus_badger_bench::rig::{simulated_device, Analyzer, Hardware, Rig, Simulation};
use bus_badger_bench::run::{compare, now, run_case, CaseResult, Outcome, Report};
use bus_badger_bench::suite::{build, Suite};
use bus_badger_core::io::load_sr;
use bus_badger_driver_api::DeviceInfo;
use clap::{Args, Parser, Subcommand};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Instant;

/// Tests Bus Badger and a logic analyzer with known signals from one or two Raspberry Pi
/// Pico 2 boards. How to wire them up: docs/hardware-bench/README.md.
///
/// Exit code: 0 everything passed, 1 something failed, 2 the bench is not usable or a result
/// is inconclusive.
#[derive(Parser)]
#[command(name = "bus-badger-bench", version, verbatim_doc_comment)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Args, Clone)]
struct RigArgs {
    /// Analyzer id as shown by `devices`; needed when there are several.
    #[arg(long)]
    device: Option<String>,
    /// Serial port of a Pico; give it twice for two. Default: all that are found.
    #[arg(long = "pico")]
    picos: Vec<String>,
    /// Operate the analyzer through this bus-badger-cli binary instead of the driver directly.
    #[arg(long, value_name = "PROGRAM")]
    via_cli: Option<PathBuf>,
    /// No hardware: simulate this analyzer (dslogic-plus, dslogic-u2basic,
    /// dslogic-u2basic-pgl12, fx2-8ch or fx2-16ch) and two Picos.
    #[arg(long, value_name = "ANALYZER", conflicts_with_all = ["device", "picos", "via_cli"])]
    simulate: Option<String>,
}

#[derive(Subcommand)]
enum Command {
    /// Show the analyzers and Picos that are connected.
    Devices,
    /// Check that every wire is where it should be.
    Check {
        #[command(flatten)]
        rig: RigArgs,
    },
    /// List the tests that would run.
    List {
        #[command(flatten)]
        rig: RigArgs,
        #[arg(long, value_enum, default_value = "full")]
        suite: Suite,
    },
    /// Check the wiring, run the tests and write a report.
    Run {
        #[command(flatten)]
        rig: RigArgs,
        #[arg(long, value_enum, default_value = "smoke")]
        suite: Suite,
        /// Only tests whose name contains this; can be given several times.
        #[arg(long)]
        only: Vec<String>,
        /// The same seed makes the same tests.
        #[arg(long, default_value_t = 1)]
        seed: u64,
        /// Start over with the next seed until this many minutes have passed.
        #[arg(long)]
        minutes: Option<u64>,
        /// How often a test that fails is tried in all.
        #[arg(long, default_value_t = 3)]
        attempts: u32,
        /// Where to put the report. Default: bench-results/<time>-<analyzer>.
        #[arg(long)]
        output: Option<PathBuf>,
    },
    /// Check the saved capture of a failed test again, e.g. after changing a decoder.
    Replay {
        /// The report, or the directory it is in.
        report: PathBuf,
        /// Only this test.
        #[arg(long)]
        only: Option<String>,
    },
    /// Show what changed between two reports; exit code 1 if anything got worse, including tests
    /// that fail more often or are no longer run.
    Compare { old: PathBuf, new: PathBuf },
}

fn main() -> ExitCode {
    match run(Cli::parse().command) {
        Ok(code) => ExitCode::from(code),
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::from(2)
        }
    }
}

struct Connected {
    rig: Box<dyn Rig>,
    picos: Vec<String>,
    via: String,
}

fn runtime() -> Result<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Builder::new_multi_thread().enable_all().build()?)
}

fn scan(runtime: &tokio::runtime::Runtime) -> Vec<DeviceInfo> {
    let report = runtime.block_on(bus_badger_drivers::default_registry().scan_all_detailed());
    for e in report.errors {
        eprintln!("warning: driver {}: {}", e.driver_id, e.error);
    }
    report.devices.into_iter().filter(|d| d.driver_id != "demo").collect()
}

fn choose_device(runtime: &tokio::runtime::Runtime, wanted: Option<&str>) -> Result<DeviceInfo> {
    let mut devices = scan(runtime);
    if let Some(id) = wanted {
        return devices.into_iter().find(|d| d.id == id).with_context(|| format!("no analyzer with the id {id}"));
    }
    match devices.len() {
        0 => bail!("no logic analyzer found (`bus-badger-cli doctor` may tell why); to try the bench without one use --simulate"),
        1 => Ok(devices.remove(0)),
        _ => {
            let ids: Vec<&str> = devices.iter().map(|d| d.id.as_str()).collect();
            bail!("several analyzers are connected, choose one with --device: {}", ids.join(", "))
        }
    }
}

fn connect(args: &RigArgs, seed: u64) -> Result<Connected> {
    if let Some(name) = &args.simulate {
        let rig = Simulation::new(simulated_device(name)?, 2, seed);
        return Ok(Connected { rig: Box::new(rig), picos: vec!["simulated".into(); 2], via: "simulation".into() });
    }
    let runtime = runtime()?;
    let device = choose_device(&runtime, args.device.as_deref())?;
    let ports = if args.picos.is_empty() { find_ports()? } else { args.picos.clone() };
    ensure!(!ports.is_empty(), "no Pico with MicroPython found; see docs/hardware-bench/README.md for how to prepare one");
    ensure!(ports.len() <= 2, "more than two Picos found, choose with --pico: {}", ports.join(", "));
    let picos = ports.iter().map(|p| Pico::open(p)).collect::<Result<Vec<_>>>()?;
    let names = picos.iter().map(|p| format!("{}, MicroPython {}, id {}", p.info.board, p.info.micropython, p.info.id)).collect();
    let registry = bus_badger_drivers::default_registry();
    let driver = registry.get_driver(&device.driver_id).context("the driver is gone")?;
    let opened = runtime.block_on(driver.open(&device.id))?;
    // Opening an FX2 analyzer may upload its firmware, after which it has another id.
    let device = opened.info().clone();
    let (analyzer, via) = match &args.via_cli {
        Some(program) => {
            drop(opened);
            let scratch = std::env::temp_dir().join(format!("bus-badger-bench-{}", std::process::id()));
            (Analyzer::Cli { program: program.clone(), scratch }, program.display().to_string())
        }
        None => (Analyzer::Driver(opened), "the driver".to_string()),
    };
    let rig = Hardware { picos, analyzer, runtime, device };
    Ok(Connected { rig: Box::new(rig), picos: names, via })
}

/// Name of a suite as on the command line.
fn suite_name(suite: Suite) -> String {
    clap::ValueEnum::to_possible_value(&suite).map(|v| v.get_name().to_string()).unwrap_or_default()
}

fn wiring_is_good(rig: &mut dyn Rig) -> Result<bool> {
    let problems = check_wiring(rig).context("the wiring check could not be made")?;
    if problems.is_empty() {
        println!("Wiring: every channel shows the right signal.");
        return Ok(true);
    }
    println!("Wiring: {} problems", problems.len());
    problems.iter().for_each(|p| println!("  {p}"));
    println!("See docs/hardware-bench/troubleshooting.md.");
    Ok(false)
}

fn run(command: Command) -> Result<u8> {
    match command {
        Command::Devices => {
            let runtime = runtime()?;
            let devices = scan(&runtime);
            println!("Analyzers:");
            devices.iter().for_each(|d| println!("  {}  {} {}", d.id, d.vendor, d.model));
            if devices.is_empty() {
                println!("  none");
            }
            println!("Picos:");
            let ports = find_ports()?;
            for port in &ports {
                match Pico::open(port) {
                    Ok(p) => println!("  {port}  {}, MicroPython {}, holds {} steps", p.info.board, p.info.micropython, p.info.words),
                    Err(e) => println!("  {port}  not usable: {e:#}"),
                }
            }
            if ports.is_empty() {
                println!("  none");
            }
            Ok(0)
        }
        Command::Check { rig } => {
            let mut c = connect(&rig, 1)?;
            Ok(if wiring_is_good(&mut *c.rig)? { 0 } else { 2 })
        }
        Command::List { rig, suite } => {
            // The list needs the analyzer, but no Pico.
            let (device, picos) = match &rig.simulate {
                Some(name) => (simulated_device(name)?, 2),
                None => (choose_device(&runtime()?, rig.device.as_deref())?, 2),
            };
            let (cases, skipped) = build(&device, suite, picos, 65_536, 1);
            cases.iter().for_each(|c| println!("{}", c.id));
            skipped.iter().for_each(|(id, why)| println!("{id}  (skipped: {why})"));
            let total: f64 = cases.iter().map(seconds).sum();
            eprintln!("{} tests for {}, {} skipped; the captures alone take {total:.0} s", cases.len(), device.model, skipped.len());
            Ok(0)
        }
        Command::Run { rig, suite, only, seed, minutes, attempts, output } => {
            let connected = connect(&rig, seed)?;
            run_suite(connected, suite, &only, seed, minutes, attempts, output)
        }
        Command::Replay { report, only } => replay(&report, only.as_deref()),
        Command::Compare { old, new } => {
            let (old, new) = (Report::load(&old)?, Report::load(&new)?);
            let (lines, worse) = compare(&old, &new);
            println!("old: {}\nnew: {}", old.summary(), new.summary());
            lines.iter().for_each(|l| println!("{l}"));
            if lines.is_empty() {
                println!("No differences.");
            }
            Ok(u8::from(worse))
        }
    }
}

fn run_suite(
    mut connected: Connected,
    suite: Suite,
    only: &[String],
    seed: u64,
    minutes: Option<u64>,
    attempts: u32,
    output: Option<PathBuf>,
) -> Result<u8> {
    let rig = &mut *connected.rig;
    let device = rig.device().clone();
    println!("{} {}, {} Pico(s), via {}", device.vendor, device.model, rig.picos(), connected.via);
    if !wiring_is_good(rig)? {
        return Ok(2);
    }
    let start = Instant::now();
    let started = now();
    let mut code = 0;
    for round in 0.. {
        let seed = seed + round;
        let model: String = device.model.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
        let base = output.clone().unwrap_or_else(|| {
            Path::new("bench-results").join(format!("{}-{}", started.replace(':', ""), model.trim_matches('-').to_lowercase()))
        });
        let dir = if minutes.is_some() { base.join(format!("seed-{seed}")) } else { base };
        std::fs::create_dir_all(&dir).with_context(|| format!("could not create {}", dir.display()))?;
        ensure!(!dir.join("report.json").exists(), "{} already holds a report", dir.display());

        let words = rig.words();
        let (mut cases, mut skipped) = build(&device, suite, rig.picos(), words, seed);
        let wanted = |id: &str| only.is_empty() || only.iter().any(|o| id.contains(o.as_str()));
        cases.retain(|c| wanted(&c.id));
        skipped.retain(|s| wanted(&s.0));
        ensure!(!cases.is_empty() || !skipped.is_empty(), "no test matches --only");
        let mut report = Report {
            bus_badger: env!("CARGO_PKG_VERSION").into(),
            commit: commit(),
            started: now(),
            os: format!("{} {}", std::env::consts::OS, std::env::consts::ARCH),
            device: device.clone(),
            picos: connected.picos.clone(),
            via: connected.via.clone(),
            suite: suite_name(suite),
            seed,
            words,
            results: Vec::new(),
        };
        println!("{} tests, seed {seed}", cases.len());
        for (n, case) in cases.iter().enumerate() {
            let result = run_case(rig, case, attempts, Some(&dir))?;
            print_result(n + 1, cases.len(), &result);
            report.results.push(result);
            // After every test, so that nothing is lost if the run is interrupted.
            report.save(&dir)?;
        }
        report.results.extend(skipped.into_iter().map(|(id, why)| CaseResult::skipped(id, why)));
        report.save(&dir)?;
        println!("\n{}\nReport: {}", report.summary(), dir.join("report.md").display());
        // A failure outranks trouble with the bench.
        let nothing_tested = report.count(Outcome::Pass) == 0;
        code = match (code, report.count(Outcome::Fail), report.count(Outcome::Inconclusive)) {
            (1, ..) | (_, 1.., _) => 1,
            (0, 0, 0) if !nothing_tested => 0,
            _ => 2,
        };
        if minutes.is_none_or(|m| start.elapsed().as_secs() >= m * 60) {
            break;
        }
    }
    Ok(code)
}

fn print_result(n: usize, of: usize, r: &CaseResult) {
    let tries = if r.failed > 0 { format!(" ({} of {} attempts failed)", r.failed, r.attempts) } else { String::new() };
    println!("[{n}/{of}] {:<12} {}{tries}", r.outcome.name(), r.id);
    if r.outcome != Outcome::Pass {
        r.problems.iter().take(4).for_each(|p| println!("        {p}"));
    }
}

fn replay(path: &Path, only: Option<&str>) -> Result<u8> {
    let report = Report::load(path)?;
    let dir = if path.is_dir() { path } else { path.parent().unwrap_or(Path::new(".")) };
    let suite = <Suite as clap::ValueEnum>::from_str(&report.suite, true).map_err(anyhow::Error::msg)?;
    // Two Picos: more tests than needed do no harm, their names tell them apart.
    let (cases, _) = build(&report.device, suite, 2, report.words, report.seed);
    let (mut looked_at, mut failed) = (0, 0);
    for result in &report.results {
        let Some(evidence) = result.evidence.as_ref().filter(|_| only.is_none_or(|o| result.id.contains(o))) else {
            continue;
        };
        // Judging a capture by a signal that was not played would be misleading.
        let Some(case) = cases.iter().find(|c| c.id == result.id && c.fingerprint() == evidence.fingerprint) else {
            println!("SKIP         {}: this version of the bench has no such test, or plays another signal in it", result.id);
            continue;
        };
        looked_at += 1;
        let mut store = load_sr(dir.join(&evidence.file)).with_context(|| format!("could not load {}", evidence.file))?;
        store.set_trigger_sample(evidence.trigger_sample);
        store.set_stop_reason(evidence.stop_reason.as_deref());
        let verdict = judge(case, &case.channels(&report.device), &store)?;
        let outcome = if verdict.problems.is_empty() { Outcome::Pass } else { Outcome::Fail };
        failed += u32::from(outcome == Outcome::Fail);
        println!("{:<12} {}", outcome.name(), result.id);
        verdict.problems.iter().for_each(|p| println!("        {p}"));
    }
    println!("{looked_at} saved captures checked, {failed} still fail");
    Ok(if failed > 0 {
        1
    } else if looked_at == 0 {
        2
    } else {
        0
    })
}

/// The commit of the source tree this runs in, with `+` if there are changes.
fn commit() -> Option<String> {
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git").args(args).current_dir(env!("CARGO_MANIFEST_DIR")).output().ok()?;
        out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
    };
    let hash = git(&["rev-parse", "--short", "HEAD"])?;
    let changed = git(&["status", "--porcelain", "--untracked-files=no"]).is_some_and(|s| !s.is_empty());
    Some(if changed { format!("{hash}+") } else { hash })
}
