//! `.sr` / VCD / CSV behaviour at the edges: damaged input, unreadable storage, memory limits, and
//! captures whose chunks are compressed or spilled to disk.

use bus_badger_core::{
    export_csv, export_csv_range, export_vcd, load_sr_bytes_with_options,
    load_sr_bytes_with_session, save_sr, save_sr_bytes_with_session, BitChunk, CaptureCompactor,
    CaptureStore, ChannelInfo, CompactorConfig, CoreError, SrLoadOptions, SrLoadWarning,
};
use std::fmt::Write as _;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use zip::write::SimpleFileOptions;

const CHUNK_SAMPLES: u64 = 8_388_608;

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("bus-badger-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn file(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }

    fn entries(&self) -> usize {
        std::fs::read_dir(&self.0).unwrap().count()
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn archive(metadata: &str, members: &[(&str, &[u8])]) -> Vec<u8> {
    let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let all = [
        ("version", b"2".as_slice()),
        ("metadata", metadata.as_bytes()),
    ];
    for (name, data) in all.iter().chain(members) {
        zip.start_file(*name, SimpleFileOptions::default()).unwrap();
        zip.write_all(data).unwrap();
    }
    zip.finish().unwrap().into_inner()
}

fn metadata(samplerate_line: &str, extra: &str) -> String {
    format!(
        "[global]\nsigrok version=0.5.2\n\n[device 1]\ncapturefile=logic-1\ntotal probes=2\n\
         {samplerate_line}\nprobe1=A\nprobe2=B\nunitsize=1\n{extra}"
    )
}

fn load(bytes: &[u8]) -> CaptureStore {
    load_sr_bytes_with_session(bytes).unwrap().0
}

fn load_error(bytes: &[u8]) -> String {
    match load_sr_bytes_with_session(bytes) {
        Ok((store, _)) => panic!("loaded {} samples", store.sample_count()),
        Err(e) => e.to_string(),
    }
}

/// Deterministic traffic: noise, bursts of a square wave, a constant, and a slow clock.
fn mixed_word(word: u64, state: &mut u64) -> [u64; 4] {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    let burst = if word % 1000 < 20 {
        0x0F0F_00FF_0F0F_00FF
    } else {
        u64::MAX
    };
    let clock = if (word / 700).is_multiple_of(2) {
        0
    } else {
        u64::MAX
    };
    [*state, burst, u64::MAX, clock]
}

fn mixed_store(samples: u64, rate: u64) -> CaptureStore {
    let mut store = CaptureStore::with_default_channels(rate, 4).unwrap();
    let mut state = 0xD1B5_4A32_D192_ED03;
    for word in 0..samples.div_ceil(64) {
        let valid = (samples - word * 64).min(64);
        store
            .push_planar_block(&mixed_word(word, &mut state), valid)
            .unwrap();
    }
    store
}

/// Run the capture compactor over `store`, optionally spilling everything it can to `spool_dir`.
fn compacted(store: CaptureStore, spool_dir: Option<&Path>) -> CaptureStore {
    let shared = Arc::new(RwLock::new(store));
    let cfg = match spool_dir {
        Some(dir) => CompactorConfig {
            allow_disk_spool: true,
            spool_trigger_ram_bytes: 1,
            spool_target_ram_bytes: 0,
            keep_recent_chunks: 0,
            spool_dir: Some(dir.to_path_buf()),
            ..CompactorConfig::default()
        },
        None => CompactorConfig::default(),
    };
    CaptureCompactor::spawn(Arc::clone(&shared), cfg).finish();
    let empty = CaptureStore::with_default_channels(1, 1).unwrap();
    let mut guard = shared.write().unwrap();
    std::mem::replace(&mut *guard, empty)
}

fn count_chunks(store: &CaptureStore, pred: impl Fn(&BitChunk) -> bool) -> usize {
    (0..store.num_channels())
        .flat_map(|ch| store.channel_chunks(ch).unwrap())
        .filter(|c| pred(c))
        .count()
}

fn is_lz4(c: &BitChunk) -> bool {
    matches!(c, BitChunk::Lz4 { .. })
}

fn is_spilled(c: &BitChunk) -> bool {
    matches!(c, BitChunk::Spilled { .. })
}

fn assert_same_samples(a: &CaptureStore, b: &CaptureStore) {
    assert_eq!(a.sample_count(), b.sample_count());
    assert_eq!(a.num_channels(), b.num_channels());
    for ch in 0..a.num_channels() {
        // `assert!` rather than `assert_eq!`: a failure must not print megabytes.
        assert!(
            a.channel_words(ch).unwrap() == b.channel_words(ch).unwrap(),
            "channel {ch} differs"
        );
    }
}

// ---------------------------------------------------------------------------------------------
// Loading damaged or unusual archives
// ---------------------------------------------------------------------------------------------

#[test]
fn missing_or_invalid_sample_rate_is_reported() {
    let data: (&str, &[u8]) = ("logic-1-1", &[0, 1, 2, 3]);
    let ok = load(&archive(&metadata("samplerate=2 MHz", ""), &[data]));
    assert_eq!(ok.sample_rate(), 2_000_000);
    assert_eq!(ok.load_warnings(), []);

    for (line, raw) in [
        ("", None),
        ("samplerate=0 Hz", Some("0 Hz")),
        ("samplerate=fast", Some("fast")),
    ] {
        let store = load(&archive(&metadata(line, ""), &[data]));
        assert_eq!(store.sample_count(), 4);
        assert_eq!(
            store.load_warnings(),
            [SrLoadWarning::AssumedSampleRate {
                raw: raw.map(String::from),
                assumed_hz: 1_000_000
            }],
            "{line:?}"
        );
        assert!(store.load_warnings()[0].to_string().contains("sample rate"));
    }
}

#[test]
fn skipped_analog_channels_are_reported() {
    let analog = [0u8; 16];
    let mixed = archive(
        &metadata(
            "samplerate=1 MHz",
            "total analog=2\nanalog3=V1\nanalog4=V2\n",
        ),
        &[
            ("logic-1-1", &[0, 1, 2, 3]),
            ("analog-1-3-1", &analog),
            ("analog-1-4-1", &analog),
            ("analog-1-4-2", &analog),
        ],
    );
    let store = load(&mixed);
    assert_eq!((store.num_channels(), store.sample_count()), (2, 4));
    assert_eq!(
        store.load_warnings(),
        [SrLoadWarning::AnalogChannelsSkipped { count: 2 }]
    );

    let analog_only = archive(
        "[device 1]\nsamplerate=1 MHz\ntotal analog=1\nanalog1=V1\n",
        &[("analog-1-1-1", &analog)],
    );
    let err = load_error(&analog_only);
    assert!(err.contains("only analog data"), "{err}");
}

#[test]
fn gaps_and_partial_samples_are_not_loaded_silently() {
    let meta = "[device 1]\ncapturefile=logic-1\ntotal probes=9\nsamplerate=1 MHz\nunitsize=2\n";
    let err = load_error(&archive(
        meta,
        &[("logic-1-1", &[0; 8]), ("logic-1-3", &[0; 8])],
    ));
    assert!(
        err.contains("missing logic data chunk 'logic-1-2'"),
        "{err}"
    );

    let err = load_error(&archive(
        meta,
        &[("logic-1-1", &[0; 7]), ("logic-1-2", &[0; 8])],
    ));
    assert!(err.contains("middle of a sample"), "{err}");

    let store = load(&archive(
        meta,
        &[("logic-1-1", &[0; 8]), ("logic-1-2", &[0; 7])],
    ));
    assert_eq!(store.sample_count(), 7);
    assert_eq!(
        store.load_warnings(),
        [SrLoadWarning::IncompleteFinalSample { bytes: 1 }]
    );

    let meta = "[device 1]\ncapturefile=logic-1\ntotal probes=65\nsamplerate=1 MHz\nunitsize=8\n";
    assert!(load_error(&archive(meta, &[("logic-1-1", &[0; 8])])).contains("65"));
}

#[test]
fn trigger_and_stop_reason_survive_a_round_trip() {
    let mut store = CaptureStore::with_default_channels(1_000_000, 2).unwrap();
    store.push_interleaved_samples(&[0, 1, 2, 3, 0, 1]);
    let plain = save_sr_bytes_with_session(&store, None).unwrap();
    assert!(!archive_metadata(&plain).contains("bus-badger"));

    store.set_trigger_sample(Some(4));
    store.set_stop_reason(Some("device\nstalled"));
    let bytes = save_sr_bytes_with_session(&store, None).unwrap();
    let loaded = load(&bytes);
    assert_eq!(loaded.trigger_sample(), Some(4));
    assert_eq!(loaded.stop_reason(), Some("device stalled"));

    let loaded = load(&archive(
        &metadata("samplerate=1 MHz", "\n[bus-badger]\ntrigger sample=99\n"),
        &[("logic-1-1", &[0, 1])],
    ));
    assert_eq!(loaded.trigger_sample(), None, "outside the capture");
}

fn archive_metadata(bytes: &[u8]) -> String {
    let mut zip = zip::ZipArchive::new(std::io::Cursor::new(bytes)).unwrap();
    std::io::read_to_string(zip.by_name("metadata").unwrap()).unwrap()
}

// ---------------------------------------------------------------------------------------------
// Memory limits while loading
// ---------------------------------------------------------------------------------------------

/// 2 noisy channels x 3 chunks: 6 MiB of planar data that LZ4 cannot shrink.
fn noisy_archive() -> (CaptureStore, Vec<u8>) {
    let mut store = CaptureStore::with_default_channels(1_000_000, 2).unwrap();
    let mut state = 0x1234_5678_9ABC_DEF1;
    for word in 0..CHUNK_SAMPLES / 64 * 3 {
        let noise = mixed_word(word, &mut state)[0];
        store
            .push_planar_block(&[noise, noise.rotate_left(17)], 64)
            .unwrap();
    }
    let bytes = save_sr_bytes_with_session(&store, None).unwrap();
    (store, bytes)
}

#[test]
fn loading_respects_the_memory_limit() {
    let (original, bytes) = noisy_archive();
    let dir = TempDir::new("load-limit");
    let mut opts = SrLoadOptions {
        memory_limit_bytes: Some(5 << 20),
        spool_dir: Some(dir.0.clone()),
        ..SrLoadOptions::default()
    };
    let (loaded, _) = load_sr_bytes_with_options(&bytes, &opts, |_| {}).unwrap();
    assert!(count_chunks(&loaded, is_spilled) > 0);
    assert!(
        loaded.ram_bytes() <= 5 << 20,
        "{} bytes",
        loaded.ram_bytes()
    );
    assert_same_samples(&loaded, &original);
    drop(loaded);
    assert_eq!(dir.entries(), 0, "spool file removed with the capture");

    opts.allow_disk_spool = false;
    let result = load_sr_bytes_with_options(&bytes, &opts, |_| {});
    assert!(matches!(result, Err(CoreError::OutOfMemory(_))));

    // Without a limit a file this small stays uncompressed.
    let loaded = load(&bytes);
    assert_eq!(count_chunks(&loaded, |c| is_spilled(c) || is_lz4(c)), 0);
}

// ---------------------------------------------------------------------------------------------
// Unreadable storage
// ---------------------------------------------------------------------------------------------

#[test]
fn unreadable_spilled_data_fails_exports_and_keeps_the_old_file() {
    let spool = TempDir::new("broken-spool");
    let store = compacted(mixed_store(CHUNK_SAMPLES + 100, 1_000_000), Some(&spool.0));
    assert!(count_chunks(&store, is_spilled) > 0);
    std::fs::OpenOptions::new()
        .write(true)
        .open(store.spool_path().unwrap())
        .unwrap()
        .set_len(0)
        .unwrap();
    store.clear_read_cache();

    let out = TempDir::new("broken-out");
    let path = out.file("capture");
    std::fs::write(&path, "previous contents").unwrap();
    assert!(save_sr(&store, &path).is_err(), "sr");
    assert!(export_vcd(&store, &path).is_err(), "vcd");
    assert!(export_csv(&store, &path).is_err(), "csv");
    assert!(save_sr(&store, out.file("new.sr")).is_err());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "previous contents");
    assert_eq!(out.entries(), 1, "no partial or temporary files left");

    assert!(store.slice(0, 100).is_err(), "slice");
    assert!(store.channel_words(0).is_err(), "channel_words");
    assert!(store.sample_at(0, 5).is_err(), "sample_at");
    assert!(store.try_sample_mask_at(5).is_err(), "try_sample_mask_at");
    // The part still in memory stays readable.
    assert!(store.sample_at(0, CHUNK_SAMPLES + 1).is_ok());
}

#[cfg(unix)]
#[test]
fn saving_keeps_symlinks_and_permissions() {
    use bus_badger_core::load_sr;
    use std::os::unix::fs::PermissionsExt;
    let dir = TempDir::new("symlink");
    let (real, link) = (dir.file("real.sr"), dir.file("link.sr"));
    std::fs::write(&real, "old").unwrap();
    std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o640)).unwrap();
    std::os::unix::fs::symlink(&real, &link).unwrap();
    save_sr(&mixed_store(100, 1_000_000), &link).unwrap();
    assert!(std::fs::symlink_metadata(&link).unwrap().is_symlink());
    assert_eq!(
        std::fs::metadata(&real).unwrap().permissions().mode() & 0o777,
        0o640
    );
    assert_eq!(load_sr(&real).unwrap().sample_count(), 100);
}

// ---------------------------------------------------------------------------------------------
// Output format
// ---------------------------------------------------------------------------------------------

/// The straightforward sample-by-sample writers the word-wise ones must agree with.
mod reference {
    use super::*;

    pub fn logic_members(store: &CaptureStore) -> Vec<Vec<u8>> {
        let unit = store.num_channels().div_ceil(8);
        let samples: Vec<u64> = (0..store.sample_count())
            .map(|s| store.sample_mask_at(s))
            .collect();
        samples
            .chunks(65_536)
            .map(|c| {
                c.iter()
                    .flat_map(|m| m.to_le_bytes()[..unit].to_vec())
                    .collect()
            })
            .collect()
    }

    pub fn vcd_body(store: &CaptureStore, ticks_per_sample: u64) -> String {
        let id = |ch: usize| (b'!' + ch as u8) as char;
        let mut out = String::from("#0\n$dumpvars\n");
        let mut prev = store.sample_mask_at(0);
        for ch in 0..store.num_channels() {
            writeln!(out, "{}{}", (prev >> ch) & 1, id(ch)).unwrap();
        }
        out.push_str("$end\n");
        for s in 1..store.sample_count() {
            let mask = store.sample_mask_at(s);
            if mask != prev {
                writeln!(out, "#{}", s * ticks_per_sample).unwrap();
                for ch in (0..store.num_channels()).filter(|ch| ((mask ^ prev) >> ch) & 1 != 0) {
                    writeln!(out, "{}{}", (mask >> ch) & 1, id(ch)).unwrap();
                }
            }
            prev = mask;
        }
        out
    }

    pub fn csv(store: &CaptureStore) -> String {
        let mut out = String::from("sample,time_s");
        for ch in store.channels() {
            write!(out, ",{}", ch.name).unwrap();
        }
        out.push('\n');
        let dt = 1.0 / store.sample_rate() as f64;
        for s in 0..store.sample_count() {
            write!(out, "{s},{:.9}", s as f64 * dt).unwrap();
            for ch in 0..store.num_channels() {
                write!(out, ",{}", (store.sample_mask_at(s) >> ch) & 1).unwrap();
            }
            out.push('\n');
        }
        out
    }
}

#[test]
fn exports_match_the_sample_by_sample_reference() {
    let dir = TempDir::new("reference");
    // Channel counts around byte boundaries; lengths around word and archive-member boundaries.
    for (channels, samples) in [
        (1, 1),
        (3, 64),
        (8, 65),
        (9, 65_536),
        (13, 65_537),
        (64, 70_001),
    ] {
        let mut store = CaptureStore::with_default_channels(24_000_000, channels).unwrap();
        let mut state = 0xA5A5_1234_DEAD_BEEFu64;
        let mut mask = 0u64;
        let data: Vec<u64> = (0..samples)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                if state.is_multiple_of(5) {
                    mask ^= 1 << (state >> 32 & 63);
                }
                mask
            })
            .collect();
        store.push_interleaved_samples(&data);
        let what = format!("{channels} channels, {samples} samples");

        let bytes = save_sr_bytes_with_session(&store, None).unwrap();
        let mut zip = zip::ZipArchive::new(std::io::Cursor::new(&bytes)).unwrap();
        let expected = reference::logic_members(&store);
        for (i, member) in expected.iter().enumerate() {
            let mut data = Vec::new();
            let mut entry = zip.by_name(&format!("logic-1-{}", i + 1)).unwrap();
            std::io::copy(&mut entry, &mut data).unwrap();
            assert!(&data == member, "{what}: member {}", i + 1);
        }
        assert!(zip
            .by_name(&format!("logic-1-{}", expected.len() + 1))
            .is_err());
        assert_same_samples(&load(&bytes), &store);

        let path = dir.file("out");
        export_csv(&store, &path).unwrap();
        assert!(
            std::fs::read_to_string(&path).unwrap() == reference::csv(&store),
            "{what}: csv"
        );

        export_vcd(&store, &path).unwrap();
        let vcd = std::fs::read_to_string(&path).unwrap();
        let (_, body) = vcd.split_once("$enddefinitions $end\n").unwrap();
        if channels == 64 {
            continue; // multi-character ids are covered by the round trip above
        }
        let mut exact = CaptureStore::with_default_channels(100_000_000, channels).unwrap();
        exact.push_interleaved_samples(&data);
        export_vcd(&exact, &path).unwrap();
        let exact_vcd = std::fs::read_to_string(&path).unwrap();
        assert!(exact_vcd.contains("$timescale 10ns $end"));
        let (_, exact_body) = exact_vcd.split_once("$enddefinitions $end\n").unwrap();
        assert!(exact_body == reference::vcd_body(&exact, 1), "{what}: vcd");
        assert_eq!(
            body.lines().count(),
            exact_body.lines().count(),
            "{what}: vcd edges"
        );
    }
}

#[test]
fn vcd_uses_a_legal_timescale_with_scaled_timestamps() {
    let dir = TempDir::new("timescale");
    let export = |rate| {
        let mut store = CaptureStore::with_default_channels(rate, 1).unwrap();
        store.push_interleaved_samples(&[0, 0, 0, 1, 1, 0]);
        let path = dir.file("out.vcd");
        export_vcd(&store, &path).unwrap();
        std::fs::read_to_string(&path).unwrap()
    };
    // 250 ns per sample; the standard only allows 1, 10 or 100 of a unit.
    let vcd = export(4_000_000);
    assert!(vcd.contains("$timescale 10ns $end"), "{vcd}");
    assert!(vcd.ends_with("#75\n1!\n#125\n0!\n"), "{vcd}");
    let vcd = export(1_000_000);
    assert!(vcd.contains("$timescale 1us $end"), "{vcd}");
    assert!(vcd.ends_with("#3\n1!\n#5\n0!\n"), "{vcd}");
    // 333333.33 ps per sample must not accumulate rounding: sample 3 is exactly 1 us.
    let vcd = export(3_000_000);
    assert!(
        vcd.contains("$timescale 1ps $end") && vcd.contains("#1000000\n1!"),
        "{vcd}"
    );
}

#[test]
fn csv_quotes_names_and_exports_ranges() {
    let names = ["plain", "a,b", "say \"hi\"", "two\nlines"];
    let channels = names
        .iter()
        .enumerate()
        .map(|(i, n)| ChannelInfo::new(i, *n))
        .collect();
    let mut store = CaptureStore::new(1_000_000, channels).unwrap();
    store.push_interleaved_samples(&(0..200).collect::<Vec<u64>>());
    let dir = TempDir::new("csv");
    let path = dir.file("out.csv");
    let header = "sample,time_s,plain,\"a,b\",\"say \"\"hi\"\"\",\"two\nlines\"\n";

    export_csv(&store, &path).unwrap();
    let full = std::fs::read_to_string(&path).unwrap();
    assert!(full.starts_with(header), "{}", &full[..80]);
    let rows: Vec<&str> = full[header.len()..].lines().collect();
    assert_eq!(rows.len(), 200);

    for (start, end) in [
        (0, 1),
        (63, 65),
        (70, 130),
        (150, u64::MAX),
        (200, 300),
        (9, 3),
    ] {
        export_csv_range(&store, &path, start, end).unwrap();
        let part = std::fs::read_to_string(&path).unwrap();
        let end = end.min(200) as usize;
        let expected = rows.get(start as usize..end).unwrap_or(&[]);
        assert_eq!(
            part[header.len()..].lines().collect::<Vec<_>>(),
            expected,
            "{start}..{end}"
        );
    }
}

// ---------------------------------------------------------------------------------------------
// Compressed and spilled captures
// ---------------------------------------------------------------------------------------------

#[test]
fn compressed_and_spilled_captures_save_load_and_query_like_raw_ones() {
    let samples = CHUNK_SAMPLES * 2 + 4_321;
    let raw = mixed_store(samples, 100_000_000);
    let spool = TempDir::new("spool");
    let lz4 = compacted(raw.clone(), None);
    let spilled = compacted(raw.clone(), Some(&spool.0));
    assert!(count_chunks(&lz4, is_lz4) > 0 && count_chunks(&lz4, is_spilled) == 0);
    for compressed in [true, false] {
        let n = count_chunks(
            &spilled,
            |c| matches!(c, BitChunk::Spilled { compressed: k, .. } if *k == compressed),
        );
        assert!(n > 0, "no spilled chunk with compressed={compressed}");
    }

    let raw_sr = save_sr_bytes_with_session(&raw, None).unwrap();
    assert_same_samples(&load(&raw_sr), &raw);

    let mut raw_pyramid = raw.clone();
    raw_pyramid.build_pyramids();
    let boundary = CHUNK_SAMPLES;
    let windows = [
        (0, samples),
        (boundary - 1000, boundary + 1000),
        (boundary * 2 - 77, samples),
        (12_345, 12_999),
    ];

    for (what, mut store) in [("lz4", lz4), ("spilled", spilled)] {
        store.clear_read_cache();
        let sr = save_sr_bytes_with_session(&store, None).unwrap();
        assert!(
            sr == raw_sr,
            "{what}: .sr bytes differ from the raw capture"
        );
        assert_same_samples(&store, &raw);

        for &(start, end) in &windows[1..] {
            store.clear_read_cache();
            let (part, expected) = (
                store.slice(start, end).unwrap(),
                raw.slice(start, end).unwrap(),
            );
            assert_eq!(part.sample_count(), end - start);
            assert_same_samples(&part, &expected);
            for s in (start..end).step_by(37) {
                assert_eq!(
                    store.sample_mask_at(s),
                    raw.sample_mask_at(s),
                    "{what}: sample {s}"
                );
                assert_eq!(part.sample_mask_at(s - start), raw.sample_mask_at(s));
            }
            for ch in 0..4 {
                assert_eq!(
                    store.edges_in_range(ch, start, end, None).unwrap(),
                    raw.edges_in_range(ch, start, end, None).unwrap(),
                    "{what}: channel {ch} edges in {start}..{end}"
                );
            }
        }

        store.build_pyramids();
        store.clear_read_cache();
        for ch in 0..4 {
            for &(start, end) in &windows {
                for bins in [7, 400] {
                    assert_eq!(
                        store.query_bins(ch, start, end, bins).unwrap(),
                        raw_pyramid.query_bins(ch, start, end, bins).unwrap(),
                        "{what}: channel {ch}, {bins} bins over {start}..{end}"
                    );
                }
            }
            assert_eq!(
                store.quick_channel_summary(ch).unwrap(),
                raw_pyramid.quick_channel_summary(ch).unwrap()
            );
        }
    }
}
