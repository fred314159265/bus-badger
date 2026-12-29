use bus_badger_core::{CaptureStore, DecodedFrame, FrameSeverity};
use bus_badger_decoders::{default_registry, DecodeRequest};
use serde_json::json;

fn decode(lows: &[(u64, u64)], end: u64) -> Vec<DecodedFrame> {
    let mut store = CaptureStore::with_default_channels(1_000_000, 1).unwrap();
    store.fill_range(0, 0, end, true).unwrap();
    for &(fall, width) in lows {
        store.fill_range(0, fall, fall + width, false).unwrap();
    }
    default_registry()
        .decode(
            "onewire",
            &store,
            &DecodeRequest::new()
                .with_channel("owr", 0)
                .with_option("detail", json!("bits")),
        )
        .unwrap()
}

fn bytes(lows: &mut Vec<(u64, u64)>, start: u64, bytes: &[u8]) -> u64 {
    let mut t = start;
    for b in bytes {
        for bit in 0..8 {
            lows.push((t, if b >> bit & 1 == 0 { 65 } else { 6 }));
            t += 80;
        }
    }
    t
}

#[test]
fn inspection_rom_crc_preserves_raw_bytes_and_decision_samples() {
    for crc in [0x9e, 0x9f] {
        let mut lows = vec![(10, 500), (540, 100)];
        let end = bytes(&mut lows, 1000, &[0x33, 40, 1, 2, 3, 4, 5, 6, crc]);
        let f = decode(&lows, end);
        assert_eq!(f[0].fields["presence_wait_us"], 30.0);
        assert_eq!(f[1].fields["clock_trace"]["bits"][0]["sample"], 1015);
        assert_eq!(f.len(), 10);
        let rom = &f[9];
        assert_eq!(rom.fields["value"], crc);
        assert_eq!(rom.fields["family_code"], 40);
        assert_eq!(rom.fields["crc_expected"], 158);
        assert_eq!(rom.fields["crc_ok"], crc == 158);
        assert_eq!(rom.severity == FrameSeverity::Error, crc != 158);
    }
}

#[test]
fn inspection_reset_interrupts_partial_and_clipped_presence_is_uncertain() {
    let f = decode(
        &[(20, 6), (100, 65), (250, 500), (780, 100), (1250, 500)],
        1760,
    );
    assert_eq!(f[0].frame_type, "incomplete_byte");
    assert_eq!(f[0].fields["bits"], 2);
    assert_eq!(f[0].fields["partial_value"], 1);
    assert_eq!(f[1].fields["presence"], true);
    assert_eq!(f[2].severity, FrameSeverity::Info);
    assert_eq!(f[2].fields["issues"][0]["code"], "presence_clipped");
}

#[test]
fn late_zero_is_not_presence_and_reset_chatter_does_not_mask_a_response() {
    for (mut lows, first, present) in [
        (vec![(50, 500)], 650, false),
        (vec![(50, 500), (551, 1), (580, 100)], 1050, true),
    ] {
        let end = bytes(&mut lows, first, &[0xcc, 0x44]);
        let f = decode(&lows, end);
        assert_eq!(f[0].fields["presence"], present);
        assert_eq!(f[1].fields["value"], 0xcc);
        assert_eq!(f[2].fields["value"], 0x44);
        assert!(f[0].fields.contains_key("issues"));
    }
}

#[test]
fn early_slot_after_a_long_high_is_visible_without_losing_the_next_bit() {
    let mut lows = vec![(10, 500), (540, 100)];
    let end = bytes(&mut lows, 1000, &[0xcc, 0x44]);
    for pulse in &mut lows[5..] {
        pulse.0 -= 30;
    }
    let frames = decode(&lows, end);
    assert_eq!(frames[1].fields["value"], 0xcc);
    assert_eq!(frames[1].fields["issues"][0]["code"], "early_slot");
    assert_eq!(frames[2].fields["value"], 0x44);
}

#[test]
fn search_triplets_cross_byte_boundaries_and_empty_alarm_search_can_stop_after_two_bits() {
    let mut lows = vec![(10, 500), (540, 100)];
    let mut t = bytes(&mut lows, 1000, &[0xf0]);
    for b in [40, 1, 2, 3, 4, 5, 6, 158] {
        for i in 0..8 {
            let bit = b >> i & 1;
            for level in [bit, 1 - bit, bit] {
                lows.push((t, if level == 1 { 6 } else { 65 }));
                t += 80;
            }
        }
    }
    lows.extend([(t, 500), (t + 530, 100)]);
    t = bytes(&mut lows, t + 1000, &[0xec]);
    lows.extend([(t, 6), (t + 80, 6)]);
    let f = decode(&lows, t + 160);
    assert_eq!(f[25].fields["rom"], "28-01-02-03-04-05-06-9E");
    assert_eq!(f[25].fields["crc_ok"], true);
    assert!(f.last().unwrap().fields["issues"]
        .as_array()
        .unwrap()
        .iter()
        .any(|i| i["code"] == "search_empty"));
}

#[test]
fn clipped_presence_is_not_a_second_word_and_stuck_low_is_different() {
    for (len, code) in [(30, "presence_clipped"), (1000, "presence_held_low")] {
        let f = decode(&[(50, 500), (580, len)], 580 + len);
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].fields["issues"][0]["code"], code);
    }
}

#[test]
fn automatic_overdrive_transitions_and_exits_at_one_sample_boundary() {
    let mut lows = vec![(10, 500), (540, 100)];
    let mut t = bytes(&mut lows, 1000, &[0x3c]);
    for i in 0..8 {
        lows.push((t, if 0xa5 >> i & 1 == 1 { 1 } else { 7 }));
        t += 10;
    }
    lows.extend([(t, 479), (t + 510, 100)]);
    let end = bytes(&mut lows, t + 1000, &[0xcc]);
    let f = decode(&lows, end);
    assert_eq!(f[2].fields["value"], 0xa5);
    assert_eq!(f[2].fields["speed"], "overdrive");
    assert_eq!(f[3].fields["speed"], "standard");
    assert_eq!(f[4].fields["command"], "SKIP ROM");
}

#[test]
fn overlong_standard_reset_is_an_observation_and_short_reset_warns() {
    for (width, expected) in [(350, FrameSeverity::Warning), (1100, FrameSeverity::Info)] {
        let f = decode(&[(10, width), (40 + width, 100)], width + 600);
        assert_eq!(f[0].severity, expected);
        assert_eq!(f[0].fields["issues"][0]["code"], "reset_width");
    }
}

#[test]
fn reset_recovery_uses_the_first_real_pulse_after_filtered_glitches() {
    // 4 MHz. A one-sample spike is 0.25 µs, below the standard recognition threshold.
    for (first, early) in [(450, true), (480, false)] {
        let mut store = CaptureStore::with_default_channels(4_000_000, 1).unwrap();
        let rise = 2040;
        let slot = rise + first * 4;
        store.fill_range(0, 0, slot + 320, true).unwrap();
        for (start, width) in [
            (40, 2000),
            (rise + 120, 400),
            (rise + 800, 1),
            (rise + 1200, 1),
            (slot, 24),
        ] {
            store.fill_range(0, start, start + width, false).unwrap();
        }
        let f = default_registry()
            .decode(
                "onewire",
                &store,
                &DecodeRequest::new().with_channel("owr", 0),
            )
            .unwrap();
        assert_eq!(f[0].fields["presence"], true);
        assert_eq!(
            f[0].severity,
            if early {
                FrameSeverity::Warning
            } else {
                FrameSeverity::Info
            }
        );
        let issues: Vec<_> = f
            .iter()
            .filter_map(|f| f.fields.get("issues"))
            .flat_map(|v| v.as_array().unwrap())
            .collect();
        let warning = issues.iter().find(|i| i["code"] == "reset_recovery");
        assert_eq!(warning.map(|i| &i["sample"]), early.then_some(&json!(slot)));
        assert!(issues
            .iter()
            .any(|i| i["code"] == "short_pulse" && i["sample"] == rise + 800));
    }
}
