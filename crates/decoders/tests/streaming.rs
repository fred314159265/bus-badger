//! The streaming decode path (`decode_stream`): equivalence with `decode`, frozen frame
//! snapshots, and the streaming controls (frame cap, cancellation, progress, sink stop).

mod common;

use bus_badger_core::{CaptureStore, DecodedFrame};
use bus_badger_decoders::{
    default_registry, DecodeControl, DecodeProgress, DecodeRequest, DecodeSummary, FnSink,
    SinkControl, StopReason,
};
use common::{fixtures_dir, golden_names, load_capture, load_golden, request_for};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};

/// One decode to run: a decoder on a capture with a request.
struct Case {
    name: String,
    decoder: String,
    capture: String,
    request: DecodeRequest,
}

/// The capture produced by the built-in demo driver (`bus-badger-cli capture --device demo
/// --rate 4000000 --samples 400000`): UART on D0, SPI on D1..D4, I2C on D5/D6, PWM with
/// glitches on D7. See `tests/fixtures/README.md`.
const DEMO_CAPTURE: &str = "demo/demo_mixed_4mhz.sr";

fn demo_cases() -> Vec<Case> {
    let case = |name: &str, decoder: &str, channels: &[(&str, usize)], options: &[(&str, Value)]| {
        let mut request = DecodeRequest::new();
        for (id, ch) in channels {
            request = request.with_channel(*id, *ch);
        }
        for (id, value) in options {
            request = request.with_option(*id, value.clone());
        }
        Case {
            name: format!("demo_{name}"),
            decoder: decoder.to_string(),
            capture: DEMO_CAPTURE.to_string(),
            request,
        }
    };
    vec![
        // The demo driver's own protocol assignment.
        case("uart", "uart", &[("rx", 0)], &[("baud", json!(115_200))]),
        case(
            "spi",
            "spi",
            &[("clk", 1), ("mosi", 2), ("miso", 3), ("cs", 4)],
            &[("cpol", json!(0)), ("cpha", json!(0))],
        ),
        case("i2c", "i2c", &[("scl", 5), ("sda", 6)], &[]),
        // Decoders pointed at signals that are not theirs: error paths and resynchronisation.
        case("spi_no_cs_mode3", "spi", &[("clk", 1), ("mosi", 2)], &[("cpol", json!(1)), ("cpha", json!(1))]),
        case("uart_on_pwm_9600_7e2", "uart", &[("rx", 7)], &[
            ("baud", json!(9600)),
            ("data_bits", json!(7)),
            ("parity", json!("even")),
            ("stop_bits", json!(2)),
        ]),
        case("uart_wrong_baud", "uart", &[("rx", 0)], &[("baud", json!(57_600))]),
        case("i2c_glitch_filter", "i2c", &[("scl", 5), ("sda", 6)], &[("glitch_filter_ns", json!(600))]),
        case("i2c_on_spi_lines", "i2c", &[("scl", 1), ("sda", 2)], &[]),
        case("can_on_uart", "can", &[("rx", 0)], &[("bitrate", json!(115_200))]),
        case("can_on_spi_clk_inverted", "can", &[("rx", 1)], &[("bitrate", json!(250_000)), ("invert", json!(true))]),
        case("onewire_on_uart", "onewire", &[("owr", 0)], &[]),
        case("onewire_on_pwm_overdrive", "onewire", &[("owr", 7)], &[("speed", json!("overdrive"))]),
        case("uart_unknown_option", "uart", &[("rx", 0)], &[("baud", json!(115_200)), ("baud_rate", json!(9600))]),
        // I2S on the SPI lines (MOSI as word select): slots of ever-changing length.
        case("i2s_on_spi_lines", "i2s", &[("sck", 1), ("ws", 2), ("sd", 3)], &[]),
        case("i2s_on_spi_lines_4bit_left_justified_lsb", "i2s", &[("sck", 1), ("ws", 2), ("sd", 3)], &[
            ("format", json!("left_justified")),
            ("word_size", json!(4)),
            ("bit_order", json!("lsb")),
        ]),
        // SWD on lines that are not SWD: whatever happens to look like a request.
        case("swd_on_spi_clk_and_uart", "swd", &[("swclk", 1), ("swdio", 0)], &[]),
        case("swd_on_ch5_and_uart_overrun_turnaround_2", "swd", &[("swclk", 5), ("swdio", 0)], &[
            ("overrun_detection", json!("on")),
            ("turnaround", json!(2)),
        ]),
    ]
}

fn golden_cases() -> Vec<Case> {
    golden_names()
        .into_iter()
        .map(|name| {
            let golden = load_golden(&name);
            Case {
                request: request_for(&golden),
                name,
                decoder: golden.decoder,
                capture: golden.capture,
            }
        })
        .collect()
}

/// Every case, plus two windowed variants of each (a window that starts and ends in the
/// middle of the traffic, and one that covers only the tail).
fn all_cases() -> Vec<(Case, CaptureStore)> {
    let mut out = Vec::new();
    for case in demo_cases().into_iter().chain(golden_cases()) {
        let capture = load_capture(&case.capture);
        let total = capture.sample_count();
        let windows = [
            ("", None, None),
            ("@middle", Some(total / 3 + 1), Some(total * 2 / 3)),
            ("@tail", Some(total * 5 / 8 + 3), None),
        ];
        for (suffix, start, end) in windows {
            out.push((
                Case {
                    name: format!("{}{suffix}", case.name),
                    decoder: case.decoder.clone(),
                    capture: case.capture.clone(),
                    request: case.request.clone().with_range(start, end),
                },
                load_capture(&case.capture),
            ));
        }
        drop(capture);
    }
    out
}

fn decode_batch(case: &Case, capture: &CaptureStore) -> Vec<DecodedFrame> {
    default_registry()
        .decode(&case.decoder, capture, &case.request)
        .unwrap_or_else(|e| panic!("{}: decode failed: {e}", case.name))
}

fn decode_streamed(
    case: &Case,
    capture: &CaptureStore,
    control: DecodeControl<'_>,
) -> (Vec<DecodedFrame>, DecodeSummary) {
    let mut frames = Vec::new();
    let summary = default_registry()
        .decode_stream(&case.decoder, capture, &case.request, &mut frames, control)
        .unwrap_or_else(|e| panic!("{}: decode_stream failed: {e}", case.name));
    (frames, summary)
}

fn first_difference(a: &[DecodedFrame], b: &[DecodedFrame]) -> String {
    for (i, (x, y)) in a.iter().zip(b).enumerate() {
        if x != y {
            return format!("frame #{i} differs:\n  batch:  {x:?}\n  stream: {y:?}");
        }
    }
    format!("lengths differ: batch {} frames, stream {} frames", a.len(), b.len())
}

// ---------------------------------------------------------------------------------------------
// Frame snapshots
// ---------------------------------------------------------------------------------------------

/// Frames are hashed in blocks of this many, so a mismatch points at a small neighbourhood.
const SNAPSHOT_BLOCK: usize = 64;

fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0000_0100_0000_01B3);
    }
    hash
}

/// A compact fingerprint of a frame list: the frame count and one hash per block of
/// frames, over each frame's canonical JSON (every field of every frame is covered).
fn snapshot_of(frames: &[DecodedFrame]) -> Value {
    let blocks: Vec<String> = frames
        .chunks(SNAPSHOT_BLOCK)
        .map(|block| {
            let mut text = String::new();
            for frame in block {
                text.push_str(&serde_json::to_string(frame).expect("frame serialises"));
                text.push('\n');
            }
            format!("{:016x}", fnv1a64(text.as_bytes()))
        })
        .collect();
    json!({ "frames": frames.len(), "blocks": blocks })
}

fn snapshot_path() -> std::path::PathBuf {
    fixtures_dir().join("snapshots").join("frames.json")
}

/// The recorded fingerprints of every case's frames. They were recorded from the original
/// (pre-streaming) decoder implementations, immediately before those were replaced, and
/// guarantee that the streaming implementations still produce exactly the same frames.
///
/// A deliberate change of decoder output must update them:
/// `BUS_BADGER_UPDATE_SNAPSHOTS=1 cargo test -p bus-badger-decoders --test streaming`.
#[test]
fn decoded_frames_match_the_recorded_snapshots() {
    let mut actual = BTreeMap::new();
    let mut frames_by_case = BTreeMap::new();
    for (case, capture) in all_cases() {
        let frames = decode_batch(&case, &capture);
        actual.insert(case.name.clone(), snapshot_of(&frames));
        frames_by_case.insert(case.name.clone(), frames);
    }

    if std::env::var_os("BUS_BADGER_UPDATE_SNAPSHOTS").is_some() {
        std::fs::create_dir_all(snapshot_path().parent().unwrap()).unwrap();
        let text = serde_json::to_string_pretty(&actual).unwrap();
        std::fs::write(snapshot_path(), text + "\n").unwrap();
        eprintln!("wrote {} snapshots to {}", actual.len(), snapshot_path().display());
        return;
    }

    let text = std::fs::read_to_string(snapshot_path())
        .unwrap_or_else(|e| panic!("cannot read {}: {e}", snapshot_path().display()));
    let recorded: BTreeMap<String, Value> = serde_json::from_str(&text).expect("snapshot file parses");

    let mut problems = Vec::new();
    for (name, snapshot) in &actual {
        match recorded.get(name) {
            None => problems.push(format!("{name}: no recorded snapshot")),
            Some(expected) if expected == snapshot => {}
            Some(expected) => {
                let block = expected["blocks"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .zip(snapshot["blocks"].as_array().into_iter().flatten())
                    .position(|(a, b)| a != b);
                let detail = match block {
                    Some(block) => {
                        let lo = block * SNAPSHOT_BLOCK;
                        let frames = &frames_by_case[name];
                        let hi = (lo + SNAPSHOT_BLOCK).min(frames.len());
                        format!(
                            "first differing block is frames {lo}..{hi}; it now starts with {:?}",
                            frames.get(lo)
                        )
                    }
                    None => "the frame count changed".to_string(),
                };
                problems.push(format!(
                    "{name}: recorded {} frames, now {} frames; {detail}",
                    expected["frames"], snapshot["frames"]
                ));
            }
        }
    }
    for name in recorded.keys() {
        if !actual.contains_key(name) {
            problems.push(format!("{name}: recorded snapshot has no case any more"));
        }
    }
    assert!(
        problems.is_empty(),
        "{} snapshot mismatches:\n  {}",
        problems.len(),
        problems.join("\n  ")
    );
    assert!(actual.len() >= 100, "expected the full case matrix, got {}", actual.len());
}

// ---------------------------------------------------------------------------------------------
// Equivalence of the two entry points
// ---------------------------------------------------------------------------------------------

/// `decode` and `decode_stream` must deliver the same frames in the same order. (`decode` is
/// now `decode_stream` collected into a `Vec`, so this guards the wrapper and the summary;
/// that the streaming implementations match the ones they replaced is what the snapshots
/// above pin.)
#[test]
fn streaming_decode_produces_exactly_the_frames_of_decode() {
    let mut non_trivial = 0;
    for (case, capture) in all_cases() {
        let batch = decode_batch(&case, &capture);
        let (streamed, summary) = decode_streamed(&case, &capture, DecodeControl::new());
        assert!(
            batch == streamed,
            "{}: streaming and batch decode disagree; {}",
            case.name,
            first_difference(&batch, &streamed)
        );
        assert_eq!(summary.frames_emitted, batch.len(), "{}", case.name);
        assert_eq!(summary.stop_reason, StopReason::Completed, "{}", case.name);
        assert!(!summary.truncated(), "{}", case.name);
        assert_eq!(summary.position, summary.end_sample, "{}", case.name);
        if batch.len() > 3 {
            non_trivial += 1;
        }
    }
    assert!(non_trivial >= 60, "only {non_trivial} cases decoded more than three frames");
}

// ---------------------------------------------------------------------------------------------
// Streaming controls
// ---------------------------------------------------------------------------------------------

#[test]
fn frame_cap_stops_cleanly_and_reports_truncation() {
    let mut truncated_runs = 0;
    for (case, capture) in all_cases() {
        let full = decode_batch(&case, &capture);
        let caps = [0, 1, 5, full.len().saturating_sub(1), full.len(), full.len() + 10];
        for cap in caps {
            let (frames, summary) =
                decode_streamed(&case, &capture, DecodeControl::new().with_max_frames(cap));
            let expected = &full[..cap.min(full.len())];
            assert!(
                frames == expected,
                "{} with cap {cap}: frames are not the first {} of the full decode",
                case.name,
                expected.len()
            );
            assert_eq!(summary.frames_emitted, expected.len(), "{} cap {cap}", case.name);
            if cap < full.len() {
                assert_eq!(summary.stop_reason, StopReason::FrameLimit, "{} cap {cap}", case.name);
                assert!(summary.truncated());
                assert!(summary.position <= summary.end_sample);
                truncated_runs += 1;
            } else {
                // Exactly as many frames as the cap allows is not a truncation.
                assert_eq!(summary.stop_reason, StopReason::Completed, "{} cap {cap}", case.name);
                assert!(!summary.truncated());
            }
        }
    }
    assert!(truncated_runs > 200);
}

#[test]
fn cancellation_stops_the_decode() {
    for (case, capture) in all_cases() {
        let full = decode_batch(&case, &capture);

        // Cancelled before it starts: nothing is delivered.
        let cancelled = AtomicBool::new(true);
        let (frames, summary) =
            decode_streamed(&case, &capture, DecodeControl::new().with_cancel(&cancelled));
        if case.request.sample_range(&capture).is_some() {
            assert!(frames.is_empty(), "{}", case.name);
            assert_eq!(summary.stop_reason, StopReason::Cancelled, "{}", case.name);
            assert!(summary.truncated());
        }

        // Cancelled from another party while frames are flowing (here: by the sink, after
        // the third frame). No frame is delivered after the flag is set.
        if full.len() > 3 {
            let flag = AtomicBool::new(false);
            let mut received = Vec::new();
            let mut sink = FnSink(|frame: DecodedFrame| {
                received.push(frame);
                if received.len() == 3 {
                    flag.store(true, Ordering::Relaxed);
                }
                SinkControl::Continue
            });
            let summary = default_registry()
                .decode_stream(
                    &case.decoder,
                    &capture,
                    &case.request,
                    &mut sink,
                    DecodeControl::new().with_cancel(&flag),
                )
                .unwrap();
            assert_eq!(summary.stop_reason, StopReason::Cancelled, "{}", case.name);
            assert_eq!(summary.frames_emitted, 3, "{}", case.name);
            assert!(received == full[..3], "{}", case.name);
            assert!(summary.position < summary.end_sample, "{}", case.name);
        }
    }
}

#[test]
fn sink_can_stop_the_decode() {
    for (case, capture) in all_cases() {
        let full = decode_batch(&case, &capture);
        if full.len() < 2 {
            continue;
        }
        let stop_after = (full.len() / 2).max(1);
        let mut received = Vec::new();
        let mut sink = FnSink(|frame: DecodedFrame| {
            received.push(frame);
            if received.len() == stop_after {
                SinkControl::Stop
            } else {
                SinkControl::Continue
            }
        });
        let summary = default_registry()
            .decode_stream(&case.decoder, &capture, &case.request, &mut sink, DecodeControl::new())
            .unwrap();
        assert_eq!(summary.stop_reason, StopReason::SinkStopped, "{}", case.name);
        assert!(summary.truncated());
        assert_eq!(summary.frames_emitted, stop_after, "{}", case.name);
        assert!(received == full[..stop_after], "{}", case.name);
    }
}

#[test]
fn progress_is_reported_from_start_to_end() {
    let mut busy_cases = 0;
    for (case, capture) in all_cases() {
        let Some((start, end)) = case.request.sample_range(&capture) else {
            continue;
        };
        let mut reports: Vec<DecodeProgress> = Vec::new();
        let mut on_progress = |p: DecodeProgress| reports.push(p);
        let (frames, summary) = decode_streamed(
            &case,
            &capture,
            DecodeControl::new().with_progress(&mut on_progress),
        );

        assert!(reports.len() >= 2, "{}: {} reports", case.name, reports.len());
        // About 256 steps over the range, plus the first and the last report.
        assert!(reports.len() <= 260, "{}: {} reports", case.name, reports.len());
        let first = reports.first().unwrap();
        let last = reports.last().unwrap();
        assert_eq!((first.position, first.frames_emitted), (start, 0), "{}", case.name);
        assert_eq!(first.fraction(), 0.0);
        assert_eq!(last.position, end, "{}", case.name);
        assert_eq!(last.fraction(), 1.0);
        assert_eq!(last.frames_emitted, frames.len(), "{}", case.name);
        assert_eq!(summary.frames_emitted, frames.len());
        for pair in reports.windows(2) {
            assert!(pair[0].position <= pair[1].position, "{}: position went back", case.name);
            assert!(pair[0].frames_emitted <= pair[1].frames_emitted, "{}", case.name);
            assert_eq!((pair[1].start_sample, pair[1].end_sample), (start, end));
        }
        if reports.len() > 20 {
            busy_cases += 1;
        }
    }
    assert!(busy_cases > 30, "only {busy_cases} cases reported progress along the way");
}

#[test]
fn request_range_helpers() {
    let capture = load_capture(DEMO_CAPTURE);
    let total = capture.sample_count();
    let request = DecodeRequest::new();
    assert_eq!(request.sample_range(&capture), Some((0, total)));
    assert_eq!(
        request.clone().with_range(Some(10), Some(20)).sample_range(&capture),
        Some((10, 20))
    );
    assert_eq!(
        request.clone().with_range(Some(10), Some(total + 500)).sample_range(&capture),
        Some((10, total)),
        "the end is clamped to the capture"
    );
    assert_eq!(request.clone().with_range(Some(20), Some(20)).sample_range(&capture), None);
    assert_eq!(request.clone().with_range(Some(total), None).sample_range(&capture), None);

    // An empty range decodes to nothing, completed.
    let empty = Case {
        name: "empty".into(),
        decoder: "uart".into(),
        capture: DEMO_CAPTURE.into(),
        request: DecodeRequest::new().with_channel("rx", 0).with_range(Some(50), Some(50)),
    };
    let (frames, summary) = decode_streamed(&empty, &capture, DecodeControl::new());
    assert!(frames.is_empty());
    assert_eq!(summary.stop_reason, StopReason::Completed);
    assert_eq!((summary.start_sample, summary.end_sample, summary.position), (50, 50, 50));
}

/// A decoder written against the pre-streaming trait (only `meta` and `decode`) still works
/// through the streaming entry point, with the controls applied to its finished frames.
#[test]
fn decoders_that_only_implement_decode_can_still_be_streamed() {
    use bus_badger_decoders::{DecoderMeta, DecoderRegistry, ProtocolDecoder, Result};

    struct EveryThousandSamples;
    impl ProtocolDecoder for EveryThousandSamples {
        fn meta(&self) -> DecoderMeta {
            DecoderMeta {
                id: "ticks".into(),
                name: "Ticks".into(),
                description: "One frame per 1000 samples".into(),
                tier: "test".into(),
                channels: vec![],
                options: vec![],
            }
        }
        fn decode(&self, capture: &CaptureStore, request: &DecodeRequest) -> Result<Vec<DecodedFrame>> {
            let Some((start, end)) = request.sample_range(capture) else {
                return Ok(Vec::new());
            };
            Ok((start..end)
                .step_by(1000)
                .map(|s| DecodedFrame::new(s, s + 1, "tick", format!("{s}")))
                .collect())
        }
    }

    let mut registry = DecoderRegistry::new();
    registry.register(EveryThousandSamples);
    let capture = load_capture(DEMO_CAPTURE);
    let request = DecodeRequest::new().with_range(Some(0), Some(50_000));
    let all = registry.decode("ticks", &capture, &request).unwrap();
    assert_eq!(all.len(), 50);

    let mut frames = Vec::new();
    let summary = registry
        .decode_stream("ticks", &capture, &request, &mut frames, DecodeControl::new())
        .unwrap();
    assert_eq!(frames, all);
    assert_eq!(summary.stop_reason, StopReason::Completed);

    let mut frames = Vec::new();
    let summary = registry
        .decode_stream(
            "ticks",
            &capture,
            &request,
            &mut frames,
            DecodeControl::new().with_max_frames(7),
        )
        .unwrap();
    assert_eq!(frames, all[..7]);
    assert_eq!(summary.stop_reason, StopReason::FrameLimit);
    assert_eq!(summary.frames_emitted, 7);

    assert!(registry
        .decode_stream("nope", &capture, &request, &mut Vec::new(), DecodeControl::new())
        .is_err());
}

// ---------------------------------------------------------------------------------------------
// Memory
// ---------------------------------------------------------------------------------------------

/// A capture with dense activity on four channels, built from a repeating byte pattern:
///  * D0: back-to-back UART frames at 4 samples per bit (edges while D1 is high);
///  * D1: a clock that toggles every 2 samples;
///  * D2: data that changes on the clock's falling edges;
///  * D3: a chip select that is low for 180 of every 200 samples.
fn dense_capture(samples: usize) -> CaptureStore {
    let mut data = Vec::with_capacity(samples);
    let mut lfsr = 0xACE1u32;
    let mut d2 = 0u8;
    for i in 0..samples {
        // UART: 44-sample period = start bit, 8 data bits, stop bit, idle bit. Shifted by one
        // sample against the clock on D1, so that D0 changes while D1 is high.
        let frame_pos = (i + 1) % 44;
        let byte = (((i + 1) / 44) as u32).wrapping_mul(0x9E37_79B9) >> 24;
        let d0 = match frame_pos / 4 {
            0 => 0,
            bit @ 1..=8 => ((byte >> (bit - 1)) & 1) as u8,
            _ => 1,
        };
        let d1 = ((i / 2) % 2) as u8;
        if i % 4 == 0 {
            lfsr = (lfsr >> 1) ^ (0xB400 & 0u32.wrapping_sub(lfsr & 1));
            d2 = (lfsr & 1) as u8;
        }
        let d3 = u8::from(i % 200 >= 180);
        data.push(d0 | (d1 << 1) | (d2 << 2) | (d3 << 3));
    }
    let mut store = CaptureStore::with_default_channels(4_000_000, 4).unwrap();
    store.push_interleaved_bytes(&data, 1);
    assert_eq!(store.sample_count(), samples as u64);
    store
}

/// The point of the streaming path: the number of edges a decoder holds in memory depends
/// on the cursor's batch size, not on how many edges the capture has. (Before streaming,
/// the decoders read every edge of the range into a `Vec` before decoding.) The figure
/// checked is `DecodeSummary::peak_buffered_edges`, which the edge cursors count themselves.
#[test]
fn edge_buffer_does_not_grow_with_the_capture() {
    // Both are long enough to fill a cursor batch on every line (the slowest line, the chip
    // select, has 10 000 edges in the short capture).
    let short = dense_capture(1_000_000);
    let long = dense_capture(8_000_000);
    let registry = default_registry();
    let batch = bus_badger_core::DEFAULT_EDGE_BATCH;

    type Run<'a> = (&'a str, &'a [(&'a str, usize)], &'a [(&'a str, Value)]);
    let runs: &[Run<'_>] = &[
        ("uart", &[("rx", 0)], &[("baud", json!(1_000_000))]),
        ("spi", &[("clk", 1), ("mosi", 2)], &[]),
        ("spi", &[("clk", 1), ("mosi", 2), ("cs", 3)], &[]),
        // SDA on the UART line: it changes while the clock is high, so the bus is full of
        // START and STOP conditions.
        ("i2c", &[("scl", 1), ("sda", 0)], &[]),
        ("can", &[("rx", 0)], &[("bitrate", json!(1_000_000))]),
        ("onewire", &[("owr", 0)], &[("speed", json!("overdrive"))]),
        // Word select on the chip-select line: slots of 45 and 5 bits.
        ("i2s", &[("sck", 1), ("ws", 3), ("sd", 2)], &[]),
        // Random data: some of it reads as requests, and everything after as a transaction.
        ("swd", &[("swclk", 1), ("swdio", 2)], &[]),
    ];
    for (decoder, channels, options) in runs {
        let mut request = DecodeRequest::new();
        for (id, ch) in *channels {
            request = request.with_channel(*id, *ch);
        }
        for (id, value) in *options {
            request = request.with_option(*id, value.clone());
        }

        let run = |capture: &CaptureStore| {
            let mut count = 0usize;
            let mut sink = FnSink(|_frame: DecodedFrame| {
                count += 1;
                SinkControl::Continue
            });
            let summary = registry
                .decode_stream(decoder, capture, &request, &mut sink, DecodeControl::new())
                .unwrap();
            assert_eq!(summary.stop_reason, StopReason::Completed);
            assert_eq!(summary.frames_emitted, count);
            summary
        };
        let short_summary = run(&short);
        let long_summary = run(&long);

        // How many edges reading the busiest line up front would put in memory.
        let total_edges: usize = channels
            .iter()
            .map(|(_, ch)| long.edges_in_range(*ch, 0, long.sample_count(), None).unwrap().len())
            .max()
            .unwrap();
        assert!(total_edges > 800_000, "{decoder}: only {total_edges} edges in the long capture");
        assert!(long_summary.frames_emitted > 1000, "{decoder} {channels:?}: decoded too little");

        // At most one batch per line a decoder follows (two lines at most), plus slack for
        // the few edges a decoder retains around the frame it is working on.
        let bound = 2 * batch + 300;
        for summary in [&short_summary, &long_summary] {
            assert!(
                summary.peak_buffered_edges > 0 && summary.peak_buffered_edges <= bound,
                "{decoder} {channels:?}: peak edge buffer {} exceeds {bound}",
                summary.peak_buffered_edges
            );
        }
        // Eight times the capture, the same buffer. (The slack is one CAN frame's worth of
        // edges: the CAN decoder retains the edges of the frame it is reading, and how
        // long the longest frame is depends on the data.)
        assert!(
            long_summary.peak_buffered_edges <= short_summary.peak_buffered_edges + 200,
            "{decoder} {channels:?}: edge buffer grew from {} to {} with the capture length",
            short_summary.peak_buffered_edges,
            long_summary.peak_buffered_edges
        );
        assert!(total_edges > 90 * bound);
    }
}
