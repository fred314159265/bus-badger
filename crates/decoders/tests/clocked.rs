use bus_badger_core::{CaptureStore, DecodedFrame, FrameSeverity};
use bus_badger_decoders::{default_registry, DecodeRequest};
use serde_json::json;

fn store(data: &[u8]) -> CaptureStore {
    let mut cap = CaptureStore::with_default_channels(1_000_000, 4).unwrap();
    cap.push_interleaved_bytes(data, 1);
    cap
}

fn i2c() -> DecodeRequest {
    DecodeRequest::new()
        .with_channel("scl", 0)
        .with_channel("sda", 1)
}

fn spi() -> DecodeRequest {
    DecodeRequest::new()
        .with_channel("clk", 0)
        .with_channel("mosi", 1)
        .with_channel("miso", 2)
        .with_channel("cs", 3)
}

fn decode(id: &str, data: &[u8], req: DecodeRequest) -> Vec<DecodedFrame> {
    default_registry().decode(id, &store(data), &req).unwrap()
}

fn issue(frame: &DecodedFrame, code: &str) -> bool {
    frame
        .fields
        .get("issues")
        .and_then(|i| i.as_array())
        .is_some_and(|a| a.iter().any(|i| i["code"] == code))
}

// Packed SCL/SDA. Each bit has 4 us of setup, 4 us high and 2 us of hold.
fn bus(segments: &[&[(u8, bool)]]) -> Vec<u8> {
    let mut line = vec![3; 8];
    for segment in segments {
        let setup = if line.len() == 8 { 3 } else { 2 };
        line.extend([setup, setup, 3, 3, 1, 1, 0, 0]);
        for &(byte, ack) in *segment {
            for shift in (0..9).rev() {
                let d = if shift == 0 {
                    u8::from(!ack)
                } else {
                    (byte >> (shift - 1)) & 1
                } << 1;
                line.extend([d, d, d, d, d + 1, d + 1, d + 1, d + 1, d, d]);
            }
        }
    }
    line.extend([0, 0, 1, 1, 3, 3]);
    line
}

#[test]
fn read_termination_is_normal_write_rejection_is_located_and_data_is_retained() {
    let data = bus(&[
        &[(0x90, true), (0xaa, false)],
        &[(0x91, true), (0x19, false)],
    ]);
    let f = decode("i2c", &data, i2c().with_option("detail", json!("bits")));
    assert_eq!(f[2].fields["value"], 0xaa);
    assert_eq!(f[2].severity, FrameSeverity::Warning);
    assert!(issue(&f[2], "write_nack"));
    assert_eq!(f[2].fields["issues"][0]["sample"], 190);
    assert_eq!(f[5].severity, FrameSeverity::Normal);
    assert_eq!(f[5].fields["rw"], "read");
    assert_eq!(f[5].fields["clock_trace"]["bits"][8]["name"], "NACK");
    assert_eq!(f[5].fields["transaction"], f[2].fields["transaction"]);
    assert_eq!(f[2].fields["clock_hz"], 100000);
    assert_eq!(f[2].fields["duty_pct"], 40);
}

#[test]
fn transactions_group_restarts_and_check_pec_only_when_requested() {
    for last in [4, 5] {
        let data = bus(&[
            &[(0x90, true), (0, true)],
            &[(0x91, true), (0x19, true), (0x80, true), (last, false)],
        ]);
        let regular = decode("i2c", &data, i2c());
        assert!(regular
            .iter()
            .all(|f| f.frame_type != "transaction" && !f.fields.contains_key("pec_ok")));
        let f = decode(
            "i2c",
            &data,
            i2c()
                .with_option("transactions", json!(true))
                .with_option("pec", json!(true)),
        );
        let tx = f.iter().find(|f| f.frame_type == "transaction").unwrap();
        assert_eq!(tx.row, 1);
        assert!(tx.label.contains("0x48 W") && tx.label.contains("0x48 R"));
        assert_eq!(tx.end_sample, data.len() as u64 - 1);
        let pec = f.iter().rev().find(|f| f.frame_type == "data").unwrap();
        assert_eq!(pec.fields["pec_expected"], 4);
        assert_eq!(pec.fields["pec_ok"], last == 4);
        assert_eq!(pec.severity == FrameSeverity::Error, last != 4);
        assert_eq!(tx.severity, pec.severity);
    }
}

#[test]
fn consecutive_nack_and_stale_ten_bit_address_are_not_accepted_silently() {
    let f = decode(
        "i2c",
        &bus(&[
            &[(0xf4, true), (0xa5, false)],
            &[(0xf5, true), (0x30, false), (0x55, true)],
        ]),
        i2c(),
    );
    assert!(!f[3].fields.contains_key("ten_bit"));
    assert!(issue(&f[3], "unmatched_read_prefix"));
    assert!(issue(&f[5], "data_after_nack"));
}

#[test]
fn distinguishes_a_configured_limit_violation_from_unresolved_edge_order() {
    let mut data = bus(&[&[(0x90, true), (0x55, true)]]);
    data[16..20].fill(0);
    let f = decode(
        "i2c",
        &data,
        i2c()
            .with_option("min_setup_ns", json!(5000))
            .with_option("max_low_ns", json!(4000)),
    );
    assert!(issue(&f[1], "coincident_data"));
    assert!(issue(&f[1], "long_low"));
    assert_eq!(f[1].fields["address"], 0x48);
    assert!(!issue(&f[2], "setup_short")); // 4 +/- 1 samples cannot prove <5.
    let f = decode("i2c", &data, i2c().with_option("min_setup_ns", json!(6000)));
    assert!(issue(&f[2], "setup_short"));
    assert_eq!(f[2].fields["min_hold_samples"], 2);
}

#[test]
fn truncated_bytes_are_capture_evidence_not_device_errors() {
    let mut data = bus(&[&[(0x90, true), (0xff, true)]]);
    data.truncate(136);
    let f = decode("i2c", &data, i2c());
    let tail = f.last().unwrap();
    assert_eq!(tail.frame_type, "incomplete_byte");
    assert_eq!(tail.fields["bits"], 3);
    assert_eq!(tail.severity, FrameSeverity::Info);
    assert!(issue(tail, "range_end"));
}

// Mode 0. MOSI alternates, MISO is its complement. Sample at 8, 16, ...
fn serial(n: usize) -> Vec<u8> {
    let mut line = vec![8; 4];
    for i in 0..n {
        let x = if i % 2 == 0 { 2 } else { 4 };
        line.extend([x, x, x, x, x + 1, x + 1, x + 1, x + 1]);
    }
    line.extend([0, 0, 8, 8]);
    line
}

#[test]
fn spi_duplex_timing_does_not_confuse_sampling_ambiguity_with_a_bus_error() {
    let mut data = serial(8);
    data[4..8].fill(0);
    let f = decode("spi", &data, spi().with_option("detail", json!("bits")));
    let word = &f[1];
    assert_eq!(word.fields["mosi"], 0xaa);
    assert_eq!(word.fields["miso"], 0x55);
    assert_eq!(word.fields["clock_trace"]["bits"][0]["sample"], 8);
    assert_eq!(word.fields["clock_trace"]["bits"][7]["miso"], 1);
    assert_eq!(word.fields["clock_hz"], 125000);
    assert_eq!(word.fields["duty_pct"], 50);
    assert!(issue(word, "coincident_data"));
    assert_eq!(word.severity, FrameSeverity::Info);
    assert_eq!(word.fields["issues"][0]["kind"], "capture");
    assert_eq!(f[0].fields["cs_setup_samples"], 4);
    assert_eq!(f[0].fields["cs_hold_samples"], 2);
}

#[test]
fn spi_timing_checks_honor_sample_uncertainty_and_cs_boundaries() {
    let data = serial(8);
    let f = decode(
        "spi",
        &data,
        spi()
            .with_option("min_setup_ns", json!(6000))
            .with_option("min_hold_ns", json!(6000)),
    );
    assert!(issue(&f[1], "setup_short") && issue(&f[1], "hold_short"));
    assert_eq!(f[1].severity, FrameSeverity::Warning);
    let f = decode("spi", &data, spi().with_option("min_setup_ns", json!(5000)));
    assert_eq!(f[1].severity, FrameSeverity::Normal);
    let f = decode("spi", &data, spi().with_range(Some(4), None));
    assert!(!issue(&f[0], "alignment_unknown"));
    let f = decode("spi", &data, spi().with_range(Some(5), None));
    assert!(issue(&f[0], "alignment_unknown"));
    assert_eq!(f[0].severity, FrameSeverity::Info);
}

#[test]
fn spi_misaligned_clock_idle_and_coincident_cs_are_explained() {
    let data = serial(8);
    let f = decode("spi", &data, spi().with_option("cpol", json!(1)));
    assert!(issue(&f[0], "clock_polarity"));
    let mut data = data;
    data[4..8].fill(8);
    let f = decode("spi", &data, spi());
    let tx = f.iter().find(|f| f.frame_type == "transaction").unwrap();
    assert!(issue(tx, "coincident_cs"));
    assert_eq!(tx.severity, FrameSeverity::Info);
}

#[test]
fn invalid_sizes_and_detail_are_rejected_without_wrapping() {
    for (id, req) in [
        ("spi", spi().with_option("word_size", json!(4294967304u64))),
        ("spi", spi().with_option("detail", json!("other"))),
        ("i2c", i2c().with_option("detail", json!("other"))),
    ] {
        assert!(default_registry()
            .decode(id, &store(&serial(8)), &req)
            .is_err());
    }
}

#[test]
fn filtered_pulses_are_disclosed_and_located_even_on_idle_lines() {
    let mut data = bus(&[&[(0x90, true), (0x55, true)]]);
    data[121] ^= 2;
    let req = i2c().with_option("glitch_filter_ns", json!(2000));
    let f = decode("i2c", &data, req.clone());
    assert_eq!(f[2].fields["value"], 0x55);
    assert!(issue(&f[2], "filtered_pulse"));
    assert_eq!(f[2].fields["issues"][0]["sample"], 121);
    let f = decode("i2c", &[3, 3, 1, 3, 3], req);
    assert!(issue(&f[0], "filtered_pulse"));
}

#[test]
fn unfinished_low_is_reported_as_a_lower_bound_without_assigning_blame() {
    let f = decode(
        "i2c",
        &[3, 3, 1, 0, 0, 0, 0, 0, 0, 0],
        i2c().with_option("max_low_ns", json!(4000)),
    );
    assert!(issue(f.last().unwrap(), "low_at_end"));
    assert_eq!(f.last().unwrap().fields["scl_low_samples"], 7);
}

#[test]
fn hold_belongs_to_preceding_ack_and_ignores_the_start_condition() {
    let mut d = bus(&[&[(0x91, true), (0xff, false)]]);
    d[15] = 2; // address MSB changes one sample after START's falling clock
    d[105] = 2; // first data bit changes one sample after address ACK fall at 104
    let req = i2c().with_option("min_hold_ns", json!(3000));
    let f = decode("i2c", &d, req.clone());
    assert!(issue(&f[1], "hold_short"));
    assert_eq!(f[1].fields["issues"][0]["sample"], 104);
    assert!(!issue(&f[2], "hold_short"));
    d[105] = 0;
    d[195] = 0; // final NACK falling clock at 194
    let f = decode("i2c", &d, req);
    assert!(!issue(&f[1], "hold_short"));
    assert!(issue(&f[2], "hold_short"));
    assert_eq!(f[2].fields["issues"][0]["sample"], 194);
}

#[test]
fn low_limit_does_not_apply_to_a_run_of_zero_data_bits() {
    let f = decode(
        "i2c",
        &bus(&[&[(0x90, true), (0, true)]])[..156],
        i2c().with_option("max_low_ns", json!(15000)),
    );
    assert!(!f.iter().any(|x| issue(x, "low_at_end")));
}

#[test]
fn special_codes_are_not_rejected_targets_and_aborted_commands_are_not_pec() {
    for raw in [1, 8, 15] {
        let f = decode("i2c", &bus(&[&[(raw, false)]]), i2c());
        assert_eq!(f[1].severity, FrameSeverity::Normal);
        assert!(f[1].fields.contains_key("special"));
        assert_eq!(f[1].fields["raw"], raw);
    }
    let f = decode(
        "i2c",
        &bus(&[&[(0x90, true), (0x05, false)]]),
        i2c().with_option("pec", json!(true)),
    );
    assert_eq!(f[2].severity, FrameSeverity::Warning);
    assert!(!f[2].fields.contains_key("pec_ok"));
}

#[test]
fn ten_bit_context_survives_matching_reads_only_and_prefix_is_retained_at_eof() {
    let addr = [(0xf4, true), (0xa5, true)];
    let read = [(0xf5, true), (0x10, false)];
    let f = decode(
        "i2c",
        &bus(&[&addr, &read, &read, &[(0x90, true)], &read]),
        i2c(),
    );
    let addresses: Vec<_> = f
        .iter()
        .filter(|x| x.frame_type == "address")
        .map(|x| x.fields["address"].as_u64().unwrap())
        .collect();
    assert_eq!(addresses, [0x2a5, 0x2a5, 0x2a5, 0x48, 0x7a]);
    let f = decode("i2c", &bus(&[&addr])[..106], i2c());
    assert!(issue(&f[1], "missing_address_byte"));
    assert_eq!(f[1].severity, FrameSeverity::Info);
}

#[test]
fn idle_pulses_are_not_attributed_to_later_data_and_unframed_clocks_are_visible() {
    let mut d = vec![3, 1, 3, 3, 3, 3];
    d.extend([2, 2, 3, 3].repeat(9));
    d.extend(bus(&[&[(0x90, true)]]));
    let f = decode(
        "i2c",
        &d,
        i2c().with_option("glitch_filter_ns", json!(2000)),
    );
    assert_eq!(f[0].start_sample, 1);
    assert_eq!(f[0].frame_type, "bus_event");
    assert!(f.iter().any(|x| issue(x, "unframed_clocks")));
    assert!(f
        .iter()
        .any(|x| x.frame_type == "address" && x.fields["address"] == 0x48));
}

#[test]
fn long_transfer_boundary_does_not_create_a_stop_only_summary() {
    let mut bytes = vec![(0x90, true)];
    bytes.extend([(0, true); 254]);
    let f = decode(
        "i2c",
        &bus(&[&bytes]),
        i2c().with_option("transactions", json!(true)),
    );
    let tx: Vec<_> = f.iter().filter(|x| x.frame_type == "transaction").collect();
    assert_eq!(tx.len(), 1);
    assert_eq!(tx[0].fields["complete"], true);
}

#[test]
fn all_spi_modes_exclude_interword_idle_from_the_clock() {
    for mode in 0..4 {
        let mut d = serial(16);
        d.splice(68..68, [4; 1000]);
        if mode >= 2 {
            for b in &mut d {
                *b ^= 1;
            }
        }
        let f = decode(
            "spi",
            &d,
            spi()
                .with_option("cpol", json!(mode >> 1))
                .with_option("cpha", json!(mode & 1))
                .with_option("max_low_ns", json!(10000)),
        );
        assert_eq!(f[0].fields["cs_setup_samples"], 4);
        assert_eq!(f[0].fields["cs_hold_samples"], 2);
        for word in &f[1..] {
            assert_eq!(word.fields["clock_hz"], 125000, "mode {mode}");
            assert_eq!(word.fields["duty_pct"], 50);
            assert_eq!(word.fields["max_low_samples"], 4);
            assert!(!issue(word, "long_low"));
        }
    }
}

#[test]
fn spi_setup_at_the_sample_and_partial_only_windows_do_not_hide_violations() {
    let mut d = serial(3);
    d[4..8].fill(0);
    let req = spi().with_option("min_setup_ns", json!(5000));
    let f = decode("spi", &d, req.clone().with_range(Some(5), None));
    let p = f
        .iter()
        .find(|x| x.frame_type == "incomplete_word")
        .unwrap();
    assert_eq!(p.fields["min_setup_samples"], 0);
    assert!(issue(p, "coincident_data") && issue(p, "setup_short"));
    assert_eq!(p.severity, FrameSeverity::Warning);
    let f = decode("spi", &d[..28], req);
    assert!(f.iter().any(|x| issue(x, "range_end")));
    assert!(f
        .iter()
        .any(|x| x.fields.get("mosi_bits") == Some(&json!("101"))));
}

#[test]
fn spi_coincident_non_sampling_release_is_normal() {
    let mut d = serial(8);
    d[68..].fill(8);
    let f = decode("spi", &d, spi());
    assert!(!f.iter().any(|x| issue(x, "coincident_cs")));
    let f = decode("spi", &d, spi().with_option("cpha", json!(1)));
    assert!(f.iter().any(|x| issue(x, "coincident_cs")));
    // The excluded edge might have completed the word. Do not blame the device.
    assert!(f.iter().all(|x| x.severity == FrameSeverity::Info));
    assert!(!f.iter().any(|x| issue(x, "partial_word")));
}

#[test]
fn wire_budget_can_be_moved_without_realigning_the_stream() {
    let d = serial(8 * 513);
    let req = spi().with_option("detail", json!("bits"));
    let f = decode("spi", &d, req.clone());
    assert!(f[512].fields.contains_key("clock_trace"));
    assert_eq!(f[513].fields["clock_trace_omitted"], true);
    let t = f[513].start_sample;
    let f = decode("spi", &d, req.with_option("trace_start_sample", json!(t)));
    assert_eq!(f[513].fields["clock_trace"]["bits"][0]["sample"], t);
    assert_eq!(f[513].fields["mosi"], 0xaa);
}

#[test]
fn spi_caps_preserve_a_resume_position_and_bound_tied_low_chip_select() {
    use bus_badger_decoders::DecodeControl;
    let cap = store(&serial(8 * 2100));
    let mut frames = Vec::new();
    let summary = default_registry()
        .decode_stream(
            "spi",
            &cap,
            &spi(),
            &mut frames,
            DecodeControl::new().with_max_frames(1),
        )
        .unwrap();
    assert!(summary.truncated());
    assert!(summary.position <= 8);
    assert!(frames[0].fields["mosi_words"].as_array().unwrap().len() <= 1024);
    let all = default_registry().decode("spi", &cap, &spi()).unwrap();
    assert_eq!(
        all.iter().filter(|f| f.frame_type == "transfer").count(),
        2100
    );
    assert_eq!(
        all.iter().filter(|f| f.frame_type == "transaction").count(),
        3
    );
    assert!(all.iter().all(|f| f.fields["transaction"] == 0));
    assert!(all
        .windows(2)
        .all(|w| w[0].start_sample <= w[1].start_sample));
}

#[test]
fn spi_phase_hint_requires_repeated_evidence_and_never_changes_the_sample_edge() {
    let mut d = serial(8);
    for i in 0..8 {
        let start = 4 + i * 8;
        let prev = d[start - 1] & 6;
        d[start..start + 4].fill(prev);
    }
    let f = decode("spi", &d, spi());
    assert_eq!(f[0].fields["mode_hint"], 1);
    assert_eq!(f[1].fields["mosi"], 0xaa);
    assert_eq!(f[1].start_sample, 8);
    let clean = decode("spi", &serial(8), spi());
    assert!(!clean[0].fields.contains_key("mode_hint"));
}

#[test]
fn real_clock_pause_has_duration_and_location_without_assuming_a_fault() {
    let mut d = bus(&[&[(0x90, true), (0x55, true)]]);
    d.splice(106..106, [0; 100]);
    let f = decode("i2c", &d, i2c());
    assert_eq!(f[2].fields["max_low_samples"], 106);
    assert_eq!(f[2].fields["max_low_start"], 104);
    assert!(issue(&f[2], "extended_low"));
    assert_eq!(f[2].severity, FrameSeverity::Info);
}

#[test]
fn read_ack_before_stop_is_not_silently_treated_as_a_normal_read_end() {
    let frames = decode("i2c", &bus(&[&[(0x91, true), (0x55, true)]]), i2c());
    assert!(issue(&frames[2], "read_end_ack"));
    assert_eq!(frames[2].severity, FrameSeverity::Warning);
    assert_eq!(frames[2].fields["value"], 0x55);
}

#[test]
fn complete_bytes_without_stop_and_a_clipped_constant_low_are_visible() {
    let frames = decode("i2c", &bus(&[&[(0x90, true), (0, true)]])[..196], i2c());
    assert!(frames.iter().any(|f| issue(f, "missing_stop")));
    let low = decode("i2c", &[2; 100], i2c());
    assert!(low
        .iter()
        .any(|f| issue(f, "low_at_end") && f.severity == FrameSeverity::Info));
}

#[test]
fn empty_cs_is_an_observation_and_unclocked_cs_gaps_are_visible() {
    let mut d = vec![8, 8, 0, 0, 8, 8];
    d.extend(serial(8));
    let f = decode("spi", &d, spi());
    assert!(issue(&f[0], "empty_cs"));
    assert_eq!(f[0].severity, FrameSeverity::Info);
    assert_eq!(f[1].fields["transaction"], 1);
}

#[test]
fn trailing_clock_missing_at_release_is_distinct_from_a_whole_word() {
    let mut data = serial(8);
    data[68..70].fill(1);
    data[70] = 9; // Clock remains high across CS release and falls one sample later
    let frames = decode("spi", &data, spi());
    assert!(issue(&frames[0], "clock_not_idle"));
    assert_eq!(frames[1].fields["mosi"], 0xaa);
}

#[test]
fn spi_without_cs_preserves_partial_bits_as_capture_evidence() {
    let mut request = spi().with_option("detail", json!("bits"));
    request.channels.remove("cs");
    let frames = decode("spi", &serial(11), request);
    assert_eq!(frames.len(), 2);
    assert_eq!(frames[0].fields["mosi"], 0xaa);
    let tail = &frames[1];
    assert_eq!(tail.frame_type, "partial_capture");
    assert_eq!(tail.severity, FrameSeverity::Info);
    assert!(issue(tail, "range_end"));
    assert_eq!(tail.fields["mosi_bits"], "101");
    assert_eq!(tail.fields["clock_trace"]["bits"][2]["sample"], 88);
}

#[test]
fn filtered_pulse_between_bytes_does_not_implicate_the_previous_byte() {
    let mut data = bus(&[&[(0x90, true), (0x55, true)]]);
    data[107] ^= 1; // After the ACK clock, before the next D7 rise.
    let frames = decode(
        "i2c",
        &data,
        i2c().with_option("glitch_filter_ns", json!(2000)),
    );
    assert!(!issue(&frames[1], "filtered_pulse"));
    assert!(issue(&frames[2], "filtered_pulse"));
    assert_eq!(frames[2].fields["issues"][0]["sample"], 107);
}

#[test]
fn spi_short_clocks_keep_each_pulse_in_its_own_word() {
    let mut data = serial(24);
    for start in [24, 32, 80] {
        for sample in &mut data[start + 1..start + 4] {
            *sample &= !1;
        }
    }
    for detail in ["summary", "bits"] {
        let frames = decode("spi", &data, spi().with_option("detail", json!(detail)));
        let first = &frames[1];
        assert_eq!(first.severity, FrameSeverity::Info);
        assert_eq!(first.fields["mosi"], 0xaa);
        assert_eq!(first.fields["miso"], 0x55);
        let report = &first.fields["issues"][0];
        assert_eq!(report["code"], "single_sample_clock");
        assert_eq!(report["sample"], 24);
        assert_eq!(report["count"], 2);
        assert_eq!(report["level"], 1);
        assert_eq!(frames[2].fields["issues"][0]["count"], 1);
        if detail == "bits" {
            assert_eq!(
                first.fields["clock_trace"]["pulses"],
                json!([{"sample":24,"level":1},{"sample":32,"level":1}])
            );
            assert_eq!(
                frames[2].fields["clock_trace"]["pulses"],
                json!([{"sample":80,"level":1}])
            );
        }
        assert!(!issue(&frames[3], "single_sample_clock"));
    }
    let checked = decode("spi", &data, spi().with_option("min_high_ns", json!(3000)));
    assert_eq!(checked[1].severity, FrameSeverity::Warning);
    assert!(issue(&checked[1], "high_short") && issue(&checked[1], "single_sample_clock"));
}

#[test]
fn spi_short_high_and_low_have_distinct_wire_locations_in_all_modes() {
    for mode in 0..4 {
        let polarity = mode >> 1;
        let mut data = serial(8);
        // Two adjacent one-sample pulses around the second leading edge.
        for sample in &mut data[12..15] {
            *sample |= 1;
        }
        for sample in &mut data[17..20] {
            *sample &= !1;
        }
        for sample in &mut data {
            *sample ^= polarity;
        }
        let frames = decode(
            "spi",
            &data,
            spi()
                .with_option("detail", json!("bits"))
                .with_option("cpol", json!(polarity))
                .with_option("cpha", json!(mode & 1)),
        );
        let report = frames[1].fields["issues"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["code"] == "single_sample_clock")
            .unwrap();
        assert_eq!(report["sample"], 15);
        assert_eq!(
            frames[1].fields["clock_trace"]["pulses"],
            json!([{"sample":15,"level":polarity},{"sample":16,"level":1-polarity}])
        );
    }
}

#[test]
fn spi_partial_word_preserves_both_clipped_boundaries_and_raw_bits() {
    let data = serial(6);
    let frames = decode(
        "spi",
        &data[4..52],
        spi().with_option("detail", json!("bits")),
    );
    let tail = frames
        .iter()
        .find(|f| f.frame_type == "partial_capture")
        .unwrap();
    assert!(issue(tail, "range_end") && issue(tail, "alignment_unknown"));
    assert_eq!(tail.fields["began_before_range"], true);
    assert_eq!(tail.fields["alignment_unknown"], true);
    assert!(!issue(tail, "partial_word"));
    assert_eq!(tail.severity, FrameSeverity::Info);
    assert_eq!(tail.fields["mosi_bits"], "101010");
    assert_eq!(tail.fields["miso_bits"], "010101");
    assert_eq!(tail.fields["clock_trace"]["bits"][5]["sample"], 44);
    let right = decode("spi", &data[..52], spi());
    assert!(issue(&right[1], "range_end"));
    assert!(!issue(&right[1], "alignment_unknown"));
    let left = decode("spi", &data[4..], spi());
    assert!(issue(&left[1], "alignment_unknown"));
    assert!(!issue(&left[1], "range_end"));
    assert_eq!(left[1].severity, FrameSeverity::Info);
    let observed = decode("spi", &data, spi());
    assert!(issue(&observed[1], "partial_word"));
    assert_eq!(observed[1].severity, FrameSeverity::Warning);
}

#[test]
fn i2c_keeps_short_clocks_from_both_parts_of_a_ten_bit_address() {
    let mut data = bus(&[&[(0xf4, true), (0xa5, true), (0x42, true)]]);
    for start in [30, 120] {
        for sample in &mut data[start + 1..start + 4] {
            *sample &= !1;
        }
    }
    let frames = decode("i2c", &data, i2c().with_option("detail", json!("bits")));
    assert_eq!(frames[1].fields["address"], 0x2a5);
    assert_eq!(
        frames[1].fields["clock_trace"]["pulses"],
        json!([{"sample":30,"level":1},{"sample":120,"level":1}])
    );
    assert!(!issue(&frames[2], "single_sample_clock"));
}

#[test]
fn spi_clipped_words_are_provisional_until_the_next_assertion() {
    for extra in [0, 7] {
        let mut data = serial(16 + extra)[4..].to_vec();
        data.extend(serial(8));
        let frames = decode("spi", &data, spi());
        let words: Vec<_> = frames
            .iter()
            .filter(|f| f.frame_type == "transfer")
            .collect();
        assert_eq!(words.len(), 3);
        for word in &words[..2] {
            assert_eq!(word.fields["mosi"], 0xaa);
            assert_eq!(word.fields["miso"], 0x55);
            assert_eq!(word.severity, FrameSeverity::Info);
            assert!(issue(word, "alignment_unknown"));
            assert_eq!(word.fields["issues"][0]["sample"], 0);
        }
        assert_eq!(words[2].severity, FrameSeverity::Normal);
        assert!(!words[2].fields.contains_key("alignment_unknown"));
        assert_eq!(words[2].fields["transaction"], 1);
        assert_eq!(words[2].fields["mosi"], 0xaa);
    }
}

#[test]
fn i2c_filtered_pulses_on_either_side_of_ack_stay_with_their_bytes() {
    let mut data = bus(&[&[(0x90, true), (0x55, true)]]);
    for sample in [27, 67, 107] {
        data[sample] ^= 1;
    }
    let f = decode(
        "i2c",
        &data,
        i2c().with_option("glitch_filter_ns", json!(2000)),
    );
    assert_eq!(f[1].fields["address"], 0x48);
    assert_eq!(f[1].fields["filtered_scl"], 2);
    assert_eq!(f[1].fields["issues"][0]["sample"], 27);
    assert_eq!(f[2].fields["value"], 0x55);
    assert_eq!(f[2].fields["filtered_scl"], 1);
    assert_eq!(f[2].fields["issues"][0]["sample"], 107);
}

#[test]
fn i2c_filter_combines_both_address_bytes_without_swallowing_the_next_pulse() {
    let mut data = bus(&[&[(0xf4, true), (0xa5, true), (0x42, true)]]);
    for sample in [27, 107, 197] {
        data[sample] ^= 1;
    }
    let f = decode(
        "i2c",
        &data,
        i2c().with_option("glitch_filter_ns", json!(2000)),
    );
    assert_eq!(f[1].fields["address"], 0x2a5);
    assert_eq!(f[1].fields["filtered_scl"], 2);
    assert_eq!(f[1].fields["issues"][0]["sample"], 27);
    assert_eq!(f[2].fields["filtered_scl"], 1);
    assert_eq!(f[2].fields["issues"][0]["sample"], 197);
}

#[test]
fn dense_spi_summaries_preserve_counts_but_budget_pulse_positions_with_bits() {
    let mut data: Vec<u8> = [0, 1].repeat(32 * 513);
    data.push(0);
    let mut req = spi().with_option("word_size", json!(32));
    req.channels.remove("cs");
    let summary = decode("spi", &data, req.clone());
    assert_eq!(summary.len(), 513);
    for f in &summary {
        let report = &f.fields["issues"][0];
        assert_eq!(report["count"], 63);
        assert_eq!(report["sample"], f.start_sample);
        assert!(report.get("pulses").is_none());
        assert!(!f.fields.contains_key("clock_trace"));
    }
    let detail = decode("spi", &data, req.with_option("detail", json!("bits")));
    assert_eq!(
        detail[511].fields["clock_trace"]["pulses"]
            .as_array()
            .unwrap()
            .len(),
        63
    );
    assert_eq!(detail[512].fields["clock_trace_omitted"], true);
    assert_eq!(detail[512].fields["issues"], summary[512].fields["issues"]);
}

#[test]
fn last_low_in_clipped_byte_uses_the_other_measured_lows_as_baseline() {
    for low in [9, 12, 13] {
        let mut d = vec![3, 3, 1, 1];
        d.extend([0, 0, 0, 0, 1, 1, 1, 1].repeat(4));
        d.extend(vec![0; low]);
        d.extend([1, 1]);
        let f = decode("i2c", &d, i2c());
        assert_eq!(f[1].fields["max_low_start"], 36);
        assert_eq!(f[1].fields["clock_hz"], 125000);
        assert_eq!(issue(&f[1], "extended_low"), low > 12);
        let checked = decode(
            "i2c",
            &d,
            i2c()
                .with_option("max_low_ns", json!(6000))
                .with_option("min_high_ns", json!(6000))
                .with_option("min_low_ns", json!(6000)),
        );
        let issues = checked[1].fields["issues"].as_array().unwrap();
        for code in ["long_low", "low_short", "high_short"] {
            let i = issues.iter().find(|i| i["code"] == code).unwrap();
            assert!(i["message"].as_str().unwrap().starts_with("SCL "));
            if code == "long_low" {
                assert_eq!(i["sample"], 36);
            }
        }
    }
}

#[test]
fn pec_requires_a_data_byte_before_the_checksum() {
    for (addr, ack) in [(0x90, true), (0x91, false)] {
        let f = decode(
            "i2c",
            &bus(&[&[(addr, true), (0x55, ack)]]),
            i2c().with_option("pec", json!(true)),
        );
        assert_eq!(f[2].fields["value"], 0x55);
        assert!(!f[2].fields.contains_key("pec_ok"));
        assert!(!issue(&f[2], "pec_mismatch"));
    }
}

#[test]
fn spi_summary_inherits_strongest_child_severity_without_duplicating_issues() {
    let mut d = serial(8);
    d[9..12].fill(2);
    for (limit, expected) in [(0, FrameSeverity::Info), (3000, FrameSeverity::Warning)] {
        let f = decode("spi", &d, spi().with_option("min_high_ns", json!(limit)));
        assert_eq!(f[1].severity, expected);
        assert_eq!(f[0].severity, expected);
        assert!(!issue(&f[0], "single_sample_clock"));
    }
}
