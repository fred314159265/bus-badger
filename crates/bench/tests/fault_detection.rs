//! Who tests the tests: the bench must accept good captures whatever the clocks do, and must
//! notice the faults it exists to find.

use bus_badger_bench::align::{align, Alignment, Probe, Problem, Tolerance};
use bus_badger_bench::integrity::random_pulses;
use bus_badger_bench::signal::{Pattern, Rng, CLOCK_HZ};
use bus_badger_bench::sim::{Bench, Fault};

fn probes(n: usize) -> Vec<Probe> {
    (0..n).map(|i| Probe { pin: i, store: i, device: i }).collect()
}

/// The pattern the real integrity test uses at this rate: nothing shorter than 2.5 samples.
fn pattern(lines: usize, rate: u64, seed: u64) -> Pattern {
    let shortest = (CLOCK_HZ / rate as f64 * 2.5).max(8.0);
    random_pulses(lines, shortest, 4_000, &mut Rng::new(seed))
}

fn run(rate: u64, lines: usize, samples: u64, seed: u64, faults: Vec<Fault>) -> Alignment {
    let pattern = pattern(lines, rate, seed);
    let mut bench = Bench { faults, ..Bench::realistic(seed) };
    let offset = bench.rng.unit() * pattern.length() as f64;
    let pins: Vec<usize> = (0..lines).collect();
    let store = bench.capture(&pattern, &pins, rate, samples, offset, None).unwrap();
    align(&store, &probes(lines), &pattern, None, &Tolerance::default()).unwrap()
}

const RATES: [u64; 12] = [
    1_000_000, 3_000_000, 8_000_000, 12_000_000, 16_000_000, 20_000_000, 24_000_000, 25_000_000,
    50_000_000, 100_000_000, 200_000_000, 400_000_000,
];

#[test]
fn good_captures_pass_at_every_rate() {
    for rate in RATES {
        for seed in 0..12 {
            let lines = [3, 4, 8, 16][seed as usize % 4];
            let result = run(rate, lines, 60_000, seed, vec![]);
            assert_eq!(result.problems, [], "{rate} Hz, seed {seed}");
            let fit = result.fit.unwrap();
            assert!(fit.edges > 100 && fit.band > 0.5 && fit.ppm.unwrap().abs() < 100.0, "{rate} Hz, seed {seed}: {fit:?}", fit = (fit.edges, fit.ppm));
        }
    }
}

/// The limits stated in docs/hardware-bench/design.md. A single sample can hide in the
/// uncertainty of two free-running clocks, and above 100 MHz a few can hide in the allowance
/// for edge delays (5 ns is two samples at 400 MHz). Real faults are far larger: transfers
/// are 512 bytes, DSLogic blocks 64 samples.
#[test]
fn lost_and_repeated_samples_are_found_at_every_rate() {
    for rate in RATES {
        for count in [1, 2, 4, 64, 256, 512, 1024] {
            let (mut runs, mut missed) = (0, 0);
            for seed in 0..8 {
                let at = 5_000 + seed * 4_321;
                for fault in [Fault::Lose { at, count }, Fault::Repeat { at, count }] {
                    let result = run(rate, 8, 60_000, 100 + seed, vec![fault.clone()]);
                    runs += 1;
                    missed += u32::from(result.problems.is_empty());
                    if count >= 64 {
                        let signed = if matches!(fault, Fault::Lose { .. }) { -(count as i64) } else { count as i64 };
                        assert!(
                            matches!(result.problems[..], [Problem::Shift { samples, sample, .. }]
                                if (samples - signed).abs() <= 4 && sample.abs_diff(at) < 1_500),
                            "{rate} Hz, seed {seed}: {fault:?} reported as {:?}", result.problems
                        );
                    }
                }
            }
            println!("{:>4} MHz, {count:>4} samples: {missed} of {runs} not noticed", rate / 1_000_000);
            let must_find_all = count >= 4 || (count == 2 && rate <= 100_000_000);
            assert!(!must_find_all || missed == 0, "{rate} Hz: {missed} of {runs} faults of {count} samples missed");
        }
    }
}

#[test]
fn wiring_faults_name_the_channels() {
    let devices = |faults: Vec<Fault>| {
        let mut d: Vec<usize> = run(20_000_000, 16, 40_000, 7, faults)
            .problems
            .iter()
            .map(|p| match p {
                Problem::Stuck { device, .. } | Problem::MissingEdge { device, .. } | Problem::ExtraEdge { device, .. }
                | Problem::NoMatch { device, .. } | Problem::Shift { device, .. } | Problem::Uneven { device, .. } => *device,
                other => panic!("{other:?}"),
            })
            .collect();
        d.sort_unstable();
        d.dedup();
        d
    };
    assert_eq!(devices(vec![Fault::Swap(3, 5)]), [3, 5]);
    assert_eq!(devices(vec![Fault::Stuck { channel: 9, high: true }]), [9]);
    assert_eq!(devices(vec![Fault::Short(0, 1)]), [0, 1]);
    assert_eq!(devices(vec![Fault::Invert(12)]), [12]);
    assert_eq!(devices(vec![Fault::Spike { channel: 4, at: 20_000 }]), [4]);
}

#[test]
fn a_wrong_sample_rate_is_found() {
    let p = pattern(4, 20_000_000, 3);
    let mut bench = Bench { ppm: 900.0, ..Bench::realistic(3) };
    let store = bench.capture(&p, &[0, 1, 2, 3], 20_000_000, 60_000, 1234.5, None).unwrap();
    let result = align(&store, &probes(4), &p, None, &Tolerance::default()).unwrap();
    assert!(matches!(result.problems[..], [Problem::WrongRate { ppm, .. }] if (ppm - 900.0).abs() < 60.0), "{:?}", result.problems);
}

#[test]
fn a_pattern_played_once_is_found_after_a_quiet_start() {
    let p = pattern(8, 24_000_000, 5);
    let pins: Vec<usize> = (0..8).collect();
    let samples = 1_000_000;
    let store = Bench::realistic(5).capture(&p, &pins, 24_000_000, samples, -2_000_000.0, Some(1)).unwrap();
    let result = align(&store, &probes(8), &p, Some(1), &Tolerance::default()).unwrap();
    assert_eq!(result.problems, []);
    let start = result.fit.unwrap().sample(0.0);
    assert!((start - 2_000_000.0 * 24.0 / 150.0).abs() < 30.0, "{start}");
}

#[test]
fn channels_that_should_be_quiet_are_checked() {
    let mut p = probes(4);
    p[3].pin = 15; // constant low in the pattern
    let pattern = pattern(3, 20_000_000, 1);
    let mut bench = Bench { faults: vec![Fault::Spike { channel: 3, at: 100 }], ..Bench::realistic(1) };
    let store = bench.capture(&pattern, &[0, 1, 2, 15], 20_000_000, 30_000, 0.0, None).unwrap();
    let result = align(&store, &p, &pattern, None, &Tolerance::default()).unwrap();
    assert_eq!(result.problems, [Problem::NotQuiet { device: 3, level: 0, edges: 2 }]);
}
