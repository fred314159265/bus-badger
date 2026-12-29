use bus_badger_core::CaptureStore;
use bus_badger_decoders::{default_registry, DecodeRequest};
use serde_json::json;

fn setup() -> (CaptureStore, DecodeRequest) {
    let mut c = CaptureStore::with_default_channels(1_000_000, 2).unwrap();
    c.fill_range(0, 0, 2048, true).unwrap();
    c.fill_range(1, 0, 2048, true).unwrap();
    (
        c,
        DecodeRequest::new()
            .with_channel("rx", 0)
            .with_option("baud", json!(50_000))
            .with_option("detail", json!("bits")),
    )
}
fn word(c: &mut CaptureStore, ch: usize, start: u64, value: u8) {
    for i in 0..9 {
        let a = start + i * 20;
        c.fill_range(ch, a, a + 20, i > 0 && value & (1 << (i - 1)) != 0)
            .unwrap();
    }
}
#[test]
fn fractional_stop_and_stick_parity() {
    let (mut c, q) = setup();
    word(&mut c, 0, 100, 0x55);
    word(&mut c, 0, 330, 0x8a);
    c.fill_range(0, 510, 530, false).unwrap();
    let frames = default_registry()
        .decode(
            "uart",
            &c,
            &q.with_option("stop_bits", json!(1.5))
                .with_option("parity", json!("mark")),
        )
        .unwrap();
    assert_eq!(frames.len(), 2);
    let bits = &frames[0].fields["uart_trace"]["bits"];
    assert_eq!(bits[11]["sample"], 325);
    assert_eq!(bits[11]["end_sample"], 330);
    assert_eq!(frames[1].frame_type, "parity_error");
    assert_eq!(frames[1].fields["parity_expected"], 1);
    assert_eq!(frames[1].fields["parity_received"], 0);
    assert_eq!(frames[1].fields["gap_samples"], 0);
}
#[test]
fn full_duplex_interleaves_without_trimming_or_inventing_latency() {
    let (mut c, q) = setup();
    word(&mut c, 0, 40, 1);
    word(&mut c, 1, 40, 2);
    word(&mut c, 0, 300, 3);
    word(&mut c, 1, 520, 4);
    let rows = default_registry()
        .decode("uart", &c, &q.with_channel("tx", 1))
        .unwrap();
    assert_eq!(
        rows.iter()
            .map(|f| (f.start_sample, f.row, f.end_sample))
            .collect::<Vec<_>>(),
        [(40, 0, 240), (40, 1, 240), (300, 0, 500), (520, 1, 720)]
    );
    assert_eq!(rows[1].fields["direction"], "TX");
    assert!(!rows[1].fields.contains_key("turnaround_samples"));
    assert_eq!(rows[3].fields["turnaround_samples"], 20);
}
#[test]
fn noise_auto_baud_and_cut() {
    let (mut c, q) = setup();
    c.fill_range(0, 10, 11, false).unwrap();
    for i in 0..9 {
        word(&mut c, 0, 60 + 210 * i, 0x55);
    }
    let q = q
        .with_option("baud", json!(9600))
        .with_option("auto_baud", json!(true))
        .with_range(None, Some(1800));
    let rows = default_registry().decode("uart", &c, &q).unwrap();
    assert_eq!(rows.len(), 9);
    assert_eq!(rows[0].fields["baud"], 50_000);
    assert_eq!(rows[0].fields["rejected_starts"], 1);
    assert_eq!(rows[0].fields["measured_baud"], 50_000);
    assert_eq!(rows.last().unwrap().frame_type, "truncated_frame");
    assert!(default_registry().decode("uart", &setup().0, &q).is_err());
}

#[test]
fn sample_points_are_inside_even_half_stop_cells_at_minimum_rate() {
    let (mut c, q) = setup();
    c.fill_range(0, 10, 12, false).unwrap();
    let q = q
        .with_option("baud", json!(500000))
        .with_option("sample_point", json!(90))
        .with_option("stop_bits", json!(0.5));
    let rows = default_registry().decode("uart", &c, &q).unwrap();
    let frame = &rows[0];
    assert_eq!(frame.fields["value"], 255);
    for b in frame.fields["uart_trace"]["bits"].as_array().unwrap() {
        assert!(b["start_sample"].as_u64() <= b["sample"].as_u64());
        assert!(b["sample"].as_u64() < b["end_sample"].as_u64());
    }
    assert_eq!(frame.fields["uart_trace"]["bits"][9]["sample"], 28);
    for (key, bad) in [
        ("sample_point", json!(91)),
        ("stop_bits", json!(1.25)),
        ("detail", json!("unknown")),
    ] {
        assert!(default_registry()
            .decode("uart", &c, &q.clone().with_option(key, bad))
            .is_err());
    }
    assert!(default_registry()
        .decode("uart", &c, &q.with_channel("tx", 0))
        .is_err());
}

#[test]
fn timing_fit_uses_actual_edges_and_flags_narrow_pulses() {
    let (mut c, q) = setup();
    word(&mut c, 0, 20, 0x55);
    c.fill_range(0, 50, 51, false).unwrap();
    word(&mut c, 0, 320, 0x55);
    let rows = default_registry()
        .decode("uart", &c, &q.with_option("baud", json!(51000)))
        .unwrap();
    assert_eq!(rows[0].fields["narrow_pulses"], 1);
    assert!(!rows[0].fields.contains_key("measured_baud"));
    assert_eq!(rows[1].fields["measured_baud"], 50000);
    assert_eq!(rows[1].fields["baud_error_pct"], -1.96);
    assert_eq!(rows[1].fields["jitter_samples"], 0.0);
    assert!(rows[1].fields["drift_samples"].as_f64().unwrap() > 3.);
}

#[test]
fn inverted_tx_space_and_ignore_have_distinct_checks() {
    let (mut c, q) = setup();
    c.fill_range(1, 0, 2048, false).unwrap();
    c.fill_range(1, 100, 120, true).unwrap();
    let q = q
        .with_channel("tx", 1)
        .with_option("invert_tx", json!(true));
    for (parity, kind) in [("ignore", "data"), ("space", "parity_error")] {
        let rows = default_registry()
            .decode("uart", &c, &q.clone().with_option("parity", json!(parity)))
            .unwrap();
        assert_eq!(rows[0].frame_type, kind);
        assert_eq!(rows[0].fields["value"], 255);
        assert_eq!(rows[0].fields["parity_received"], 1);
        assert_eq!(
            rows[0].fields.contains_key("parity_expected"),
            parity != "ignore"
        );
    }
}

#[test]
fn noisy_auto_baud_rejects_chatter_and_shares_trace_budget() {
    use bus_badger_decoders::{DecodeControl, StopReason};
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/uart/trekstor_ebr30_a_uart.sr");
    let store = bus_badger_core::load_sr(path).unwrap();
    let request = DecodeRequest::new()
        .with_channel("rx", 1)
        .with_option("auto_baud", json!(true))
        .with_option("detail", json!("bits"));
    let registry = default_registry();
    let frames = registry.decode("uart", &store, &request).unwrap();
    assert_eq!(frames.len(), 1109);
    assert_eq!(frames[0].frame_type, "break");
    assert_eq!(frames[0].fields["baud"], 115200);
    assert_eq!(frames[0].fields["rejected_starts"], 1235);
    assert!(frames[511].fields.contains_key("uart_trace"));
    assert_eq!(frames[512].fields["uart_trace_omitted"], true);
    let mut page = Vec::new();
    let summary = registry
        .decode_stream(
            "uart",
            &store,
            &request,
            &mut page,
            DecodeControl::new().with_max_frames(2),
        )
        .unwrap();
    assert_eq!(summary.stop_reason, StopReason::FrameLimit);
    assert_eq!(page, frames[..2]);
    let start = frames[512].start_sample;
    let end = frames[512].end_sample;
    let one = request.with_range(Some(start), Some(end));
    assert!(registry
        .decode(
            "uart",
            &store,
            &one.clone().with_range(Some(start), Some(start + 3))
        )
        .is_err());
    let word = registry
        .decode(
            "uart",
            &store,
            &one.with_option("auto_baud", json!(false))
                .with_option("baud", json!(115200)),
        )
        .unwrap();
    assert!(word[0].fields.contains_key("uart_trace"));
    assert_eq!(word[0].fields["value"], frames[512].fields["value"]);
}

#[test]
fn auto_baud_does_not_take_repeated_three_bit_runs_as_one_bit() {
    let (mut c, q) = setup();
    for i in 0..10 {
        word(&mut c, 0, 20 + i * 200, 0xc7);
    }
    let frames = default_registry()
        .decode("uart", &c, &q.with_option("auto_baud", json!(true)))
        .unwrap();
    assert_eq!(frames[0].fields["baud"], 50000);
    assert_eq!(frames.len(), 10);
}

#[test]
fn irregular_edges_are_not_evidence_for_auto_baud() {
    let (mut c, q) = setup();
    let mut at = 1;
    for i in 0..99 {
        let end = at + 2 + i % 33;
        c.fill_range(0, at, end, i % 2 == 1).unwrap();
        at = end;
    }
    assert!(default_registry()
        .decode("uart", &c, &q.with_option("auto_baud", json!(true)))
        .is_err());
}

#[test]
fn glitch_then_early_start_clips_the_previous_stop_only_at_the_real_start() {
    let (mut c, q) = setup();
    word(&mut c, 0, 100, 0xff);
    c.fill_range(0, 287, 288, false).unwrap();
    word(&mut c, 0, 296, 0x41);
    let rows = default_registry()
        .decode("uart", &c, &q.with_option("sample_point", json!(25)))
        .unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].end_sample, 296);
    assert_eq!(rows[0].fields["uart_trace"]["bits"][9]["end_sample"], 296);
    assert_eq!(rows[1].fields["rejected_starts"], 1);
}

#[test]
fn confirmed_early_start_also_clips_a_half_stop_in_summary() {
    let (mut c, q) = setup();
    word(&mut c, 0, 100, 0xff);
    word(&mut c, 0, 286, 0x41);
    let rows = default_registry()
        .decode(
            "uart",
            &c,
            &q.with_option("detail", json!("summary"))
                .with_option("stop_bits", json!(0.5))
                .with_range(None, Some(470)),
        )
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].end_sample, 286);
}

#[test]
fn long_break_never_trims_or_delays_the_other_line() {
    let (mut c, q) = setup();
    c.fill_range(0, 10, 1800, false).unwrap();
    for i in 0..8 {
        word(&mut c, 1, 30 + 210 * i, 0x41);
    }
    let frames = default_registry()
        .decode("uart", &c, &q.with_channel("tx", 1))
        .unwrap();
    assert_eq!(frames.len(), 9);
    assert_eq!(frames[0].frame_type, "break");
    assert_eq!(frames[0].end_sample, 1800);
    for word in &frames[1..] {
        assert_eq!(word.row, 1);
        assert!(!word.fields.contains_key("turnaround_samples"));
        assert_eq!(word.fields["value"], 65);
    }
}

#[test]
fn cut_inside_start_does_not_invent_a_sample() {
    let (mut c, q) = setup();
    word(&mut c, 0, 100, 0xff);
    let frames = default_registry()
        .decode("uart", &c, &q.with_range(None, Some(105)))
        .unwrap();
    assert_eq!(frames[0].frame_type, "truncated_frame");
    assert_eq!(frames[0].fields["missing"], "Start");
    assert!(!frames[0].fields.contains_key("uart_trace"));
}

fn repeated(value: u8, baud: u64, gap: f64) -> CaptureStore {
    let mut c = CaptureStore::with_default_channels(1_000_000, 1).unwrap();
    let boundary = |bits: f64| ((5. + bits) * 1e6 / baud as f64).round() as u64;
    c.fill_range(0, 0, boundary(64. * (10. + gap)) + 100, true)
        .unwrap();
    for n in 0..64 {
        for i in 0..9 {
            let t = n as f64 * (10. + gap) + i as f64;
            if i == 0 || value & (1 << (i - 1)) == 0 {
                c.fill_range(0, boundary(t), boundary(t + 1.), false)
                    .unwrap();
            }
        }
    }
    c
}

#[test]
fn sparse_patterns_never_silently_return_empty_or_confident_harmonics() {
    let registry = default_registry();
    let q = DecodeRequest::new()
        .with_channel("rx", 0)
        .with_option("auto_baud", json!(true));
    for baud in [50_000, 115_200, 230_400, 300_000] {
        for (byte, gap) in [
            (0x2f, 10.),
            (0xfe, 0.5),
            (0xfc, 0.),
            (0xff, 0.5),
            (0x80, 0.),
            (0xe6, 0.),
            (0x1c, 0.5),
        ] {
            match registry.decode("uart", &repeated(byte, baud, gap), &q) {
                Ok(rows) => {
                    assert!(!rows.is_empty(), "{byte:#x}");
                    if rows[0].fields["baud"] != baud {
                        assert_eq!(rows[0].fields["baud_ambiguous"], true, "{byte:#x}");
                        assert!(rows[0].fields["baud_confidence"].as_f64().unwrap() <= 0.5);
                    } else {
                        assert_eq!(rows.len(), 64);
                        assert!(rows.iter().all(|r| r.fields["value"] == byte));
                    }
                }
                Err(e) => assert!(e.to_string().contains("auto_baud")),
            }
        }
    }
}

#[test]
fn quantized_pulses_use_framing_to_disambiguate_rates() {
    let q = DecodeRequest::new()
        .with_channel("rx", 0)
        .with_option("auto_baud", json!(true));
    for (byte, gap) in [(0x55, 10.), (0xff, 0.), (0x85, 0.5), (0x91, 0.5)] {
        let rows = default_registry()
            .decode("uart", &repeated(byte, 230_400, gap), &q)
            .unwrap();
        assert_eq!(rows[0].fields["baud"], 230_400);
        assert_eq!(rows.len(), 64);
        assert!(rows
            .iter()
            .all(|r| r.frame_type == "data" && r.fields["value"] == byte));
    }
}

#[test]
fn timing_fit_does_not_slip_a_bit_when_the_configured_baud_is_wrong() {
    let registry = default_registry();
    for byte in [0x55, 0xa5, 0x81, 0x38, 0x23, 0xf1] {
        let (mut c, q) = setup();
        word(&mut c, 0, 100, byte);
        for baud in [42500, 45455, 46296, 48500, 51500, 54000, 57500] {
            let rows = registry
                .decode("uart", &c, &q.clone().with_option("baud", json!(baud)))
                .unwrap();
            let fields = &rows[0].fields;
            if byte == 0x55 || fields.contains_key("measured_baud") {
                assert_eq!(
                    fields.get("measured_baud"),
                    Some(&json!(50000)),
                    "{byte:#x} @ {baud}"
                );
            }
        }
    }
}

#[test]
fn sparse_quantized_edges_cannot_confirm_a_wrong_manual_rate() {
    // A sampled 115200 baud 0x7F. The middle run can be mistaken for
    // eight bit times at a faster rate instead of seven.
    let (mut c, q) = setup();
    c.fill_range(0, 100, 108, false).unwrap();
    c.fill_range(0, 169, 178, false).unwrap();
    let frames = default_registry()
        .decode("uart", &c, &q.with_option("baud", json!(126720)))
        .unwrap();
    assert!(!frames[0].fields.contains_key("measured_baud"));
}

#[test]
fn wrong_manual_rate_on_a_short_sampled_word_is_inconclusive() {
    let (mut c, q) = setup();
    // 0x11 at 4.34 samples per bit, configured 22.5% fast.
    for (start, end) in [(22, 26), (30, 43), (48, 61)] {
        c.fill_range(0, start, end, false).unwrap();
    }
    let rows = default_registry()
        .decode("uart", &c, &q.with_option("baud", json!(282258)))
        .unwrap();
    assert!(!rows[0].fields.contains_key("measured_baud"));
}

#[test]
fn confirmed_early_start_clips_the_stop_even_when_the_next_word_is_incomplete() {
    let (mut c, q) = setup();
    word(&mut c, 0, 100, 0x55);
    word(&mut c, 0, 296, 0x41);
    let registry = default_registry();
    let full = registry.decode("uart", &c, &q).unwrap();
    let q = q.with_range(None, Some(410));
    let detailed = registry.decode("uart", &c, &q).unwrap();
    let summary = registry.decode("uart", &c, &q.with_option("detail", json!("summary"))).unwrap();
    assert_eq!(summary.len(), 1);
    assert_eq!(summary[0].end_sample, 296);
    assert_eq!(detailed[0], full[0]);
    assert_eq!(detailed[0].fields["measured_baud"], 50000);
    assert_eq!(detailed[0].fields["uart_trace"]["bits"][9]["end_sample"], 296);
    assert_eq!(detailed[1].start_sample, 296);
    assert_eq!(detailed[1].frame_type, "truncated_frame");
    assert_eq!(detailed[1].fields["missing"], "D5");
}

#[test]
fn a_transition_wholly_inside_the_final_stop_is_not_a_nested_partial_word() {
    let (mut c, q) = setup();
    word(&mut c, 0, 100, 0x55);
    c.fill_range(0, 294, 300, false).unwrap();
    for point in [20, 50] {
        let q = q.clone().with_option("sample_point", json!(point)).with_range(None, Some(300));
        let rows = default_registry().decode("uart", &c, &q).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].end_sample, 300);
    }
}

#[test]
fn low_oversampling_recovers_the_word_but_warns_about_rate_ambiguity() {
    let q = DecodeRequest::new()
        .with_channel("rx", 0)
        .with_option("auto_baud", json!(true));
    let rows = default_registry()
        .decode("uart", &repeated(0x2f, 300_000, 10.), &q)
        .unwrap();
    assert_eq!(rows.len(), 64);
    for row in rows {
        assert_eq!(row.fields["value"], 0x2f);
        assert_eq!(row.frame_type, "data");
        assert!(row.fields["baud"].as_u64().unwrap().abs_diff(300_000) < 3_000);
        assert_eq!(row.fields["baud_ambiguous"], true);
    }
}
