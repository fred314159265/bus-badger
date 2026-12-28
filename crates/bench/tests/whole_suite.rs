//! Every test of every suite on simulated analyzers: with nothing wrong all of them must
//! pass, and with something wrong the right ones must not.

use bus_badger_bench::judge::{check_wiring, judge};
use bus_badger_bench::rig::{simulated_device, Captured, Playback, Rig, Simulation, Stimulus};
use bus_badger_bench::run::{compare, run_case, CaseResult, Outcome, Report};
use bus_badger_bench::sim::Fault;
use bus_badger_bench::suite::{build, Check, Suite};
use bus_badger_core::TriggerCondition;
use bus_badger_driver_api::{CaptureConfig, DeviceInfo};
use std::sync::Mutex;

/// Run the tests whose name `wanted` accepts, on a few threads.
fn run(device: &str, suite: Suite, picos: usize, faults: &[Fault], wanted: impl Fn(&str) -> bool) -> Vec<CaseResult> {
    let info = simulated_device(device).unwrap();
    let (mut cases, _) = build(&info, suite, picos, 65_536, 1);
    cases.retain(|c| wanted(&c.id));
    // The long captures of real benches show nothing more here.
    cases.iter_mut().for_each(|c| c.config.sample_count = c.config.sample_count.min(300_000));
    let queue = Mutex::new(cases.into_iter().enumerate());
    let results = Mutex::new(Vec::new());
    std::thread::scope(|scope| {
        for _ in 0..3 {
            scope.spawn(|| loop {
                let next = queue.lock().unwrap().next();
                let Some((n, case)) = next else { return };
                let mut rig = Simulation::new(info.clone(), picos, n as u64);
                rig.bench.faults = faults.to_vec();
                let result = run_case(&mut rig, &case, 1, None).unwrap();
                results.lock().unwrap().push(result);
            });
        }
    });
    results.into_inner().unwrap()
}

fn all_pass(device: &str, suite: Suite) {
    let results = run(device, suite, 2, &[], |_| true);
    let bad: Vec<String> = results
        .iter()
        .filter(|r| !matches!(r.outcome, Outcome::Pass | Outcome::Skip))
        .map(|r| format!("{} {}: {:#?}", r.outcome.name(), r.id, r.problems))
        .collect();
    assert!(bad.is_empty(), "{device}: {} of {} tests:\n{}", bad.len(), results.len(), bad.join("\n"));
    let passed = results.iter().filter(|r| r.outcome == Outcome::Pass).count();
    println!("{device}: {passed} passed, {} skipped", results.len() - passed);
    assert!(passed >= 25);
}

#[test]
fn everything_passes_on_a_dslogic_plus() {
    all_pass("dslogic-plus", Suite::Soak);
}

#[test]
fn everything_passes_on_a_dslogic_u2basic() {
    all_pass("dslogic-u2basic", Suite::Full);
}

#[test]
fn everything_passes_on_a_dslogic_u2basic_pgl12() {
    all_pass("dslogic-u2basic-pgl12", Suite::Smoke);
}

#[test]
fn everything_passes_on_an_fx2_with_8_channels() {
    all_pass("fx2-8ch", Suite::Soak);
}

#[test]
fn everything_passes_on_an_fx2_with_16_channels() {
    all_pass("fx2-16ch", Suite::Full);
}

#[test]
fn a_lost_block_fails_every_integrity_test() {
    let results = run("dslogic-plus", Suite::Smoke, 1, &[Fault::Lose { at: 50_000, count: 512 }], |id| id.starts_with("integrity"));
    assert!(results.len() >= 4);
    for r in results {
        assert_eq!(r.outcome, Outcome::Fail, "{}", r.id);
        assert!(r.problems[0].contains("are missing near sample"), "{}: {:?}", r.id, r.problems);
    }
}

/// The signal is right, but what is derived from it is not: as with a decoder that gets one
/// value wrong, a trigger that is marked in the wrong place, or a glitch that is overlooked.
#[test]
fn every_kind_of_check_can_fail() {
    let info = simulated_device("dslogic-plus").unwrap();
    let (cases, _) = build(&info, Suite::Smoke, 1, 65_536, 3);
    let mut kinds = [0; 3];
    for case in cases {
        for n in 0..case.checks.len() {
            let mut broken = Vec::new();
            let mut change = |what: &'static str, edit: &dyn Fn(&mut Check)| {
                let mut case = case.clone();
                edit(&mut case.checks[n]);
                broken.push((what, case));
            };
            match &case.checks[n] {
                Check::Decode { .. } => {
                    kinds[0] += 1;
                    change("frame too many", &|c| if let Check::Decode { expected, .. } = c { expected.pop(); });
                    change("frame missing", &|c| if let Check::Decode { expected, .. } = c {
                        let mut again = expected[0].clone();
                        again.start += 1.0;
                        expected.insert(1, again);
                    });
                    change("wrong value", &|c| if let Check::Decode { expected, .. } = c {
                        let frame = expected.iter_mut().find(|e| !e.fields.is_empty()).unwrap();
                        frame.fields[0].1 = "something else".into();
                    });
                }
                Check::Trigger { .. } => {
                    kinds[1] += 1;
                    change("trigger early", &|c| if let Check::Trigger { at, .. } = c { *at += 40; });
                    change("wrong share before the trigger", &|c| if let Check::Trigger { pre_trigger, .. } = c { *pre_trigger = 0.5; });
                }
                Check::TriggerAtOnce => {}
                Check::Glitches { .. } => {
                    kinds[2] += 1;
                    change("glitch too many", &|c| if let Check::Glitches { pulses, .. } = c { pulses.remove(9); });
                    change("glitch missing", &|c| if let Check::Glitches { pulses, .. } = c { pulses.push((0, pulses[5].1)); });
                }
            }
            for (what, case) in broken {
                let result = run_case(&mut Simulation::new(info.clone(), 1, 9), &case, 1, None).unwrap();
                assert_eq!(result.outcome, Outcome::Fail, "{}: {what} was not noticed", case.id);
            }
        }
    }
    assert!(kinds.iter().all(|k| *k > 0), "{kinds:?}");
}

/// Gives the inner rig a changed request, or changes what it returns.
struct Tampered<'a> {
    rig: Simulation,
    request: &'a dyn Fn(&mut CaptureConfig),
    result: &'a dyn Fn(&mut Captured),
}

impl Rig for Tampered<'_> {
    fn device(&self) -> &DeviceInfo {
        self.rig.device()
    }
    fn picos(&self) -> usize {
        self.rig.picos()
    }
    fn words(&self) -> usize {
        self.rig.words()
    }
    fn capture(&mut self, stimuli: &[Stimulus], playback: Playback, config: &CaptureConfig) -> anyhow::Result<Captured> {
        let mut config = config.clone();
        (self.request)(&mut config);
        let mut captured = self.rig.capture(stimuli, playback, &config)?;
        (self.result)(&mut captured);
        Ok(captured)
    }
    fn swap_picos(&mut self) {
        self.rig.swap_picos();
    }
    fn cannot(&self, config: &CaptureConfig) -> Option<String> {
        self.rig.cannot(config)
    }
    fn real_time(&self) -> bool {
        self.rig.real_time()
    }
}

/// An analyzer that confuses trigger conditions or skips a stage fails at least one test.
#[test]
fn wrong_trigger_conditions_are_found() {
    use TriggerCondition::{EitherEdge, Falling, High, Low, Rising};
    let info = simulated_device("dslogic-u2basic").unwrap();
    let (mut cases, _) = build(&info, Suite::Full, 1, 65_536, 1);
    cases.retain(|c| c.id.starts_with("trigger/buffer"));
    let fails = |request: &dyn Fn(&mut CaptureConfig)| {
        cases.iter().any(|case| {
            let mut rig = Tampered { rig: Simulation::new(info.clone(), 1, 4), request, result: &|_| {} };
            run_case(&mut rig, case, 1, None).unwrap().outcome == Outcome::Fail
        })
    };
    assert!(!fails(&|_| {}));
    for wanted in [Rising, Falling, EitherEdge, High, Low] {
        for done in [Rising, Falling, EitherEdge, High, Low] {
            let swap = |config: &mut CaptureConfig| {
                for c in config.trigger.iter_mut().flat_map(|t| &mut t.stages).flat_map(|s| s.conditions.values_mut()) {
                    if *c == wanted {
                        *c = done;
                    }
                }
            };
            assert_eq!(fails(&swap), wanted != done, "{wanted:?} treated as {done:?}");
        }
    }
    for left_out in 0..3 {
        let skip = |config: &mut CaptureConfig| {
            if let Some(t) = config.trigger.as_mut().filter(|t| t.stages.len() == 3) {
                t.stages.remove(left_out);
            }
        };
        assert!(fails(&skip), "stage {left_out} left out");
    }
    assert!(fails(&|c| c.trigger.iter_mut().flat_map(|t| &mut t.stages).for_each(|s| s.repeat_count = 1)));
}

#[test]
fn wrong_channels_and_faults_are_found() {
    let info = simulated_device("dslogic-u2basic").unwrap();
    let (cases, _) = build(&info, Suite::Full, 1, 65_536, 1);
    let run = |id: &str, request: &dyn Fn(&mut CaptureConfig), result: &dyn Fn(&mut Captured), faults: Vec<Fault>| {
        let mut case = cases.iter().find(|c| c.id == id).unwrap_or_else(|| panic!("no test {id}")).clone();
        // Pretend that the memory is smaller, to stay within what can be simulated.
        if case.at_least.is_some() {
            case.config.sample_count = 1_000_000;
            case.at_least = Some(400_000);
        }
        let mut rig = Tampered { rig: Simulation::new(info.clone(), 1, 4), request, result };
        rig.rig.bench.faults = faults;
        run_case(&mut rig, &case, 1, None).unwrap()
    };
    // The driver ignores which channels were asked for.
    let all = run("channels/stream-mixed", &|c| c.enabled_channels.clear(), &|_| {}, vec![]);
    assert!(all.outcome == Outcome::Fail && all.problems[0].contains("it should have D2 D9 D15"), "{:?}", all.problems);
    // One channel is a sample late, all the time.
    let late = run("integrity/stream-1M-16ch", &|_| {}, &|_| {}, vec![Fault::Late { channel: 6, samples: 1 }]);
    assert!(late.outcome == Outcome::Fail && late.problems[0].starts_with("D6 is"), "{:?}", late.problems);
    // Compressed captures may end when the memory is full, but not much earlier, and not because
    // of a fault.
    let rle = "rle/100M-16ch-dense-2x-memory";
    let stop = |samples: u64, reason: Option<&'static str>| {
        run(rle, &|c| c.sample_count = samples, &|c| c.store.set_stop_reason(reason), vec![]).outcome
    };
    assert_eq!(stop(1_000_000, None), Outcome::Pass);
    assert_eq!(stop(500_000, None), Outcome::Pass);
    assert_eq!(stop(300_000, None), Outcome::Fail);
    assert_eq!(stop(500_000, Some("usb_timeout")), Outcome::Fail);
    // The trigger wait must end with its time limit, not with any error.
    let refused = run("recovery/stream-after-trigger-timeout", &|c| if c.trigger.is_some() { c.sample_rate = 7 }, &|_| {}, vec![]);
    assert!(refused.problems[0].contains("another error"), "{:?}", refused.problems);
}

/// A failed capture is saved, gives the same verdict when it is looked at again, and shows up
/// in a comparison with a good run.
#[test]
fn a_failure_can_be_replayed_and_compared() {
    let info = simulated_device("fx2-8ch").unwrap();
    let (cases, _) = build(&info, Suite::Smoke, 1, 65_536, 1);
    let case = cases.iter().find(|c| c.id.starts_with("integrity")).unwrap();
    let dir = std::env::temp_dir().join(format!("bus-badger-bench-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut rig = Simulation::new(info.clone(), 1, 2);
    let good = run_case(&mut rig, case, 3, Some(&dir)).unwrap();
    rig.bench.faults = vec![Fault::Swap(1, 2)];
    let bad = run_case(&mut rig, case, 3, Some(&dir)).unwrap();
    assert_eq!((good.outcome, good.attempts), (Outcome::Pass, 1));
    assert_eq!((bad.outcome, bad.failed, bad.attempts), (Outcome::Fail, 3, 3));

    let report = |result: &CaseResult| Report {
        bus_badger: "test".into(),
        commit: None,
        started: String::new(),
        os: String::new(),
        device: info.clone(),
        picos: vec!["simulated".into()],
        via: "simulation".into(),
        suite: "smoke".into(),
        seed: 1,
        words: 65_536,
        results: vec![result.clone()],
    };
    report(&bad).save(&dir).unwrap();
    let loaded = Report::load(&dir).unwrap();
    let evidence = loaded.results[0].evidence.clone().unwrap();
    let store = bus_badger_core::io::load_sr(dir.join(evidence.file)).unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    assert_eq!(judge(case, &case.channels(&info), &store).unwrap().problems, bad.problems);

    let (lines, worse) = compare(&report(&good), &loaded);
    assert!(worse && lines.len() == 1 && lines[0].contains("PASS -> FAIL"), "{lines:?}");
    let (lines, worse) = compare(&loaded, &report(&good));
    assert!(!worse && lines[0].starts_with("better"), "{lines:?}");
    let rarely = CaseResult { failed: 1, ..bad.clone() };
    assert!(compare(&report(&rarely), &loaded).1);
    assert!(!compare(&loaded, &report(&rarely)).1);
}

#[test]
fn the_wiring_check_names_the_wire() {
    let check = |device: &str, picos: usize, crossed: bool, faults: Vec<Fault>| {
        let mut rig = Simulation::new(simulated_device(device).unwrap(), picos, 5);
        rig.bench.faults = faults;
        rig.crossed = crossed;
        (check_wiring(&mut rig).unwrap(), rig.crossed)
    };
    for device in ["dslogic-plus", "fx2-8ch", "fx2-16ch"] {
        for picos in [1, 2] {
            assert_eq!(check(device, picos, false, vec![]), (vec![], false), "{device}");
        }
    }
    // The Picos were found in the wrong order: put right without a word.
    assert_eq!(check("dslogic-plus", 2, true, vec![]), (vec![], false));

    let one = |fault| check("dslogic-plus", 1, false, vec![fault]).0;
    let swapped = one(Fault::Swap(2, 9));
    assert!(swapped.len() == 2 && swapped[0].starts_with("D2 shows GP9") && swapped[1].starts_with("D9 shows GP2"), "{swapped:?}");
    let open = one(Fault::Stuck { channel: 6, high: false });
    assert!(open.len() == 1 && open[0].starts_with("D6 is always low"), "{open:?}");
    let shorted = one(Fault::Short(4, 5));
    assert!(shorted.len() == 2 && shorted[0].starts_with("D4 shows something else"), "{shorted:?}");
}

#[test]
fn test_names_are_unique() {
    for device in ["dslogic-plus", "dslogic-u2basic", "dslogic-u2basic-pgl12", "fx2-8ch", "fx2-16ch"] {
        for suite in [Suite::Smoke, Suite::Full, Suite::Soak] {
            let (cases, skipped) = build(&simulated_device(device).unwrap(), suite, 2, 65_536, 1);
            let mut ids: Vec<&str> = cases.iter().map(|c| c.id.as_str()).chain(skipped.iter().map(|s| s.0.as_str())).collect();
            let total = ids.len();
            println!("{device} {suite:?}: {} tests, skipped: {skipped:?}", cases.len());
            ids.sort_unstable();
            ids.dedup();
            assert_eq!(ids.len(), total, "{device} {suite:?}");
        }
    }
}
