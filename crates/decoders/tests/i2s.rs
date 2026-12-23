//! I2S decoder on synthetic signals: the framings, options and warnings that the real
//! captures in the golden corpus (Philips framing, 32-bit words, MSB first) do not cover.

use bus_badger_core::{CaptureStore, DecodedFrame, FrameSeverity};
use bus_badger_decoders::{default_registry, DecodeRequest, DecoderError};
use serde_json::{json, Value};

/// Samples per half clock period.
const HALF: u64 = 4;
const CYCLE: u64 = 2 * HALF;
/// Idle clock cycles before the first slot (with WS at the level opposite to the first slot).
const LEAD_CYCLES: u64 = 3;

#[derive(Clone, Copy, PartialEq)]
enum Format {
    Philips,
    Justified,
}

/// Build SCK (D0), WS (D1), SD (D2) from slots of `(ws level, bits in clocking order)`.
///
/// Every clock cycle starts with the data-change edge and has the sampling edge in its
/// middle. With `Format::Philips` the WS line changes one cycle before the first bit of a
/// slot; with `Format::Justified` it changes together with the first bit.
fn synthesize(format: Format, slots: &[(u8, Vec<u8>)], sample_on_rising: bool) -> CaptureStore {
    let first_ws = slots[0].0;
    let last_ws = slots[slots.len() - 1].0;
    let mut ws_track: Vec<u8> = vec![first_ws ^ 1; LEAD_CYCLES as usize];
    let mut sd_track: Vec<u8> = vec![0; LEAD_CYCLES as usize];
    for (ws, bits) in slots {
        for bit in bits {
            ws_track.push(*ws);
            sd_track.push(*bit);
        }
    }
    // Trailing cycles with WS flipped, so that the last slot is complete.
    ws_track.extend([last_ws ^ 1; 4]);
    sd_track.extend([0; 4]);
    if format == Format::Philips {
        ws_track.remove(0);
        ws_track.push(last_ws ^ 1);
    }

    let total = ws_track.len() as u64 * CYCLE + 16;
    let mut store = CaptureStore::with_default_channels(1_000_000, 3).unwrap();
    // Idle clock level: the level before the data-change edge.
    store.fill_range(0, 0, total, sample_on_rising).unwrap();
    store.fill_range(1, 0, total, ws_track[0] != 0).unwrap();
    store.fill_range(2, 0, total, false).unwrap();
    for (i, (ws, sd)) in ws_track.iter().zip(&sd_track).enumerate() {
        let t0 = 8 + i as u64 * CYCLE;
        store.fill_range(0, t0, t0 + HALF, !sample_on_rising).unwrap();
        store.fill_range(0, t0 + HALF, t0 + CYCLE, sample_on_rising).unwrap();
        store.fill_range(1, t0, t0 + CYCLE, *ws != 0).unwrap();
        store.fill_range(2, t0, t0 + CYCLE, *sd != 0).unwrap();
    }
    store
}

/// `width` bits of `value`, most significant first.
fn msb_bits(value: u64, width: u32) -> Vec<u8> {
    (0..width).rev().map(|i| ((value >> i) & 1) as u8).collect()
}

fn decode(store: &CaptureStore, options: &[(&str, Value)]) -> Vec<DecodedFrame> {
    let mut request = DecodeRequest::new()
        .with_channel("sck", 0)
        .with_channel("ws", 1)
        .with_channel("sd", 2);
    for (id, value) in options {
        request = request.with_option(*id, value.clone());
    }
    default_registry().decode("i2s", store, &request).unwrap()
}

/// `(frame type, value)` of every frame.
fn words(frames: &[DecodedFrame]) -> Vec<(&str, u64)> {
    frames
        .iter()
        .map(|f| (f.frame_type.as_str(), f.fields["value"].as_u64().unwrap()))
        .collect()
}

/// First sample of clock cycle `n`, counted from the first slot's first bit.
fn cycle_start(n: u64) -> u64 {
    8 + (LEAD_CYCLES + n) * CYCLE
}

#[test]
fn philips_framing_with_whole_slot_words() {
    let slots = [
        (0, msb_bits(0x1234, 16)),
        (1, msb_bits(0xFEDC, 16)),
        (0, msb_bits(0x8001, 16)),
        (1, msb_bits(0x0000, 16)),
    ];
    let store = synthesize(Format::Philips, &slots, true);
    let frames = decode(&store, &[]);
    assert_eq!(
        words(&frames),
        [("left", 0x1234), ("right", 0xFEDC), ("left", 0x8001), ("right", 0)]
    );
    // A word runs from the data-change edge before its first bit to the one after its last.
    for (i, frame) in frames.iter().enumerate() {
        let i = i as u64;
        assert_eq!(
            (frame.start_sample, frame.end_sample),
            (cycle_start(16 * i), cycle_start(16 * (i + 1))),
            "word {i}"
        );
        assert_eq!(frame.severity, FrameSeverity::Normal);
        assert_eq!(frame.fields["bits"], json!(16));
        assert_eq!(frame.fields["slot_bits"], json!(16));
    }
    assert_eq!(frames[0].label, "L: 0x1234");
    assert_eq!(frames[1].label, "R: 0xFEDC");
    assert_eq!((frames[0].row, frames[1].row), (0, 1));
    assert_eq!(frames[0].fields["channel"], json!("left"));
    assert_eq!(frames[1].fields["signed"], json!(-292));
    assert_eq!(frames[2].fields["signed"], json!(-32767));

    // The same signal read as left-justified is one bit out of step.
    let shifted = decode(&store, &[("format", json!("left_justified"))]);
    assert_ne!(words(&shifted), words(&frames));
}

#[test]
fn word_size_selects_the_word_inside_a_longer_slot() {
    // 24-bit words in 32-bit slots; the padding bits are ones so that a wrong alignment
    // would show.
    let left_aligned = |word: u64| {
        let mut bits = msb_bits(word, 24);
        bits.extend([1; 8]);
        bits
    };
    let right_aligned = |word: u64| {
        let mut bits = vec![1; 8];
        bits.extend(msb_bits(word, 24));
        bits
    };

    let slots = [(0, left_aligned(0xABCDEF)), (1, left_aligned(0x123456))];
    let philips = synthesize(Format::Philips, &slots, true);
    assert_eq!(
        words(&decode(&philips, &[("word_size", json!(24))])),
        [("left", 0xABCDEF), ("right", 0x123456)]
    );
    // Without a word size the padding is part of the word.
    assert_eq!(
        words(&decode(&philips, &[])),
        [("left", 0xABCDEFFF), ("right", 0x123456FF)]
    );

    let left = synthesize(Format::Justified, &slots, true);
    let frames = decode(&left, &[("format", json!("left_justified")), ("word_size", json!(24))]);
    assert_eq!(words(&frames), [("left", 0xABCDEF), ("right", 0x123456)]);
    assert_eq!(frames[0].label, "L: 0xABCDEF");
    assert_eq!(frames[0].fields["bits"], json!(24));
    assert_eq!(frames[0].fields["slot_bits"], json!(32));
    assert_eq!(
        (frames[0].start_sample, frames[0].end_sample),
        (cycle_start(0), cycle_start(32))
    );
    assert_eq!(
        (frames[1].start_sample, frames[1].end_sample),
        (cycle_start(32), cycle_start(64))
    );

    let slots = [(0, right_aligned(0xABCDEF)), (1, right_aligned(0x123456))];
    let right = synthesize(Format::Justified, &slots, true);
    assert_eq!(
        words(&decode(&right, &[("format", json!("right_justified")), ("word_size", json!(24))])),
        [("left", 0xABCDEF), ("right", 0x123456)]
    );
    // Read as left-justified, the same signal yields the padding and the top 16 bits.
    assert_eq!(
        words(&decode(&right, &[("format", json!("left_justified")), ("word_size", json!(24))])),
        [("left", 0xFFABCD), ("right", 0xFF1234)]
    );
}

#[test]
fn bit_order_ws_polarity_and_clock_edge() {
    let slots = [(0, msb_bits(0b1100_1010, 8)), (1, msb_bits(0b0000_0001, 8))];
    let store = synthesize(Format::Philips, &slots, true);

    assert_eq!(
        words(&decode(&store, &[("bit_order", json!("lsb"))])),
        [("left", 0b0101_0011), ("right", 0b1000_0000)]
    );
    assert_eq!(
        words(&decode(&store, &[("ws_left", json!("high"))])),
        [("right", 0b1100_1010), ("left", 1)]
    );

    // Inverted clock: data changes on the rising edge and is sampled on the falling edge.
    let inverted = synthesize(Format::Philips, &slots, false);
    assert_eq!(
        words(&decode(&inverted, &[("sample_edge", json!("falling"))])),
        [("left", 0b1100_1010), ("right", 1)]
    );
    let frames = decode(&inverted, &[("sample_edge", json!("falling"))]);
    assert_eq!(
        (frames[0].start_sample, frames[0].end_sample),
        (cycle_start(0), cycle_start(8))
    );
}

#[test]
fn slot_length_problems_are_reported() {
    // Whole-slot words: a slot whose length differs from the previous one is decoded and
    // flagged.
    let slots = [
        (0, msb_bits(0xAAAA, 16)),
        (1, msb_bits(0x5555, 16)),
        (0, msb_bits(0x1FF, 12)),
        (1, msb_bits(0x800, 12)),
    ];
    let store = synthesize(Format::Philips, &slots, true);
    let frames = decode(&store, &[]);
    let types: Vec<&str> = frames.iter().map(|f| f.frame_type.as_str()).collect();
    assert_eq!(types, ["left", "right", "left", "word_length_mismatch", "right"]);
    let mismatch = &frames[3];
    assert_eq!(mismatch.severity, FrameSeverity::Warning);
    assert_eq!(mismatch.label, "L: 12-bit word after a 16-bit word");
    assert_eq!(mismatch.fields["bits"], json!(12));
    assert_eq!(mismatch.fields["previous_bits"], json!(16));
    assert_eq!(
        (mismatch.start_sample, mismatch.end_sample),
        (frames[2].start_sample, frames[2].end_sample)
    );
    assert_eq!(frames[2].fields["value"], json!(0x1FF));
    assert_eq!(frames[2].label, "L: 0x1FF");

    // A configured word size: a slot with fewer bits than that is an incomplete word.
    let frames = decode(&store, &[("word_size", json!(16))]);
    let types: Vec<&str> = frames.iter().map(|f| f.frame_type.as_str()).collect();
    assert_eq!(types, ["left", "right", "incomplete_word", "incomplete_word"]);
    assert_eq!(frames[2].severity, FrameSeverity::Warning);
    assert_eq!(frames[2].label, "L: incomplete word: 12 bits of 16 before WS changed");
    assert_eq!(frames[2].fields["bits"], json!(12));
    assert_eq!(frames[2].fields["word_size"], json!(16));
    assert_eq!(frames[3].fields["channel"], json!("right"));

    // More than 64 bits between two WS changes cannot be one word.
    let mut long = vec![1u8];
    long.extend([0; 68]);
    long.push(1);
    let slots = [(0, long), (1, msb_bits(0xF0, 8))];
    let store = synthesize(Format::Philips, &slots, true);
    let frames = decode(&store, &[]);
    let types: Vec<&str> = frames.iter().map(|f| f.frame_type.as_str()).collect();
    assert_eq!(types, ["slot_too_long", "right", "word_length_mismatch"]);
    assert_eq!(frames[0].severity, FrameSeverity::Warning);
    assert_eq!(frames[0].fields["slot_bits"], json!(70));
    // With a word size the same slot decodes: its first, or its last, 64 bits.
    let frames = decode(&store, &[("word_size", json!(64))]);
    assert_eq!(frames[0].fields["value"], json!(1u64 << 63));
    assert_eq!(frames[1].frame_type, "incomplete_word");
    let frames = decode(&store, &[("word_size", json!(8)), ("format", json!("right_justified"))]);
    // (Philips-shaped signal read as right-justified: one bit out of step, so the last
    // eight bits of the slot are seven zeros and the final 1 is in the next slot.)
    assert_eq!(frames[0].fields["value"], json!(0));
}

#[test]
fn a_range_that_starts_inside_a_word_drops_only_that_word() {
    let slots = [
        (0, msb_bits(0x11, 8)),
        (1, msb_bits(0x22, 8)),
        (0, msb_bits(0x33, 8)),
        (1, msb_bits(0x44, 8)),
    ];
    let store = synthesize(Format::Philips, &slots, true);
    let request = DecodeRequest::new()
        .with_channel("sck", 0)
        .with_channel("ws", 1)
        .with_channel("sd", 2);
    let all = default_registry().decode("i2s", &store, &request).unwrap();
    assert_eq!(all.len(), 4);

    // Start in the middle of the first word, end in the middle of the last one.
    let windowed = default_registry()
        .decode(
            "i2s",
            &store,
            &request.clone().with_range(Some(cycle_start(3) + 1), Some(cycle_start(28))),
        )
        .unwrap();
    assert_eq!(windowed, all[1..3]);
}

#[test]
fn options_and_channels_are_validated() {
    let store = synthesize(Format::Philips, &[(0, msb_bits(1, 8))], true);
    let base = DecodeRequest::new()
        .with_channel("sck", 0)
        .with_channel("ws", 1)
        .with_channel("sd", 2);
    let registry = default_registry();
    for (option, value) in [
        ("format", json!("pcm")),
        ("word_size", json!(65)),
        ("word_size", json!(-1)),
        ("bit_order", json!("middle")),
        ("ws_left", json!("up")),
        ("sample_edge", json!("both")),
    ] {
        let result = registry.decode("i2s", &store, &base.clone().with_option(option, value.clone()));
        assert!(
            matches!(&result, Err(DecoderError::InvalidOption(id, _)) if id == option),
            "{option}={value}: {result:?}"
        );
    }
    for missing in ["sck", "ws", "sd"] {
        let mut request = base.clone();
        request.channels.remove(missing);
        assert!(
            matches!(registry.decode("i2s", &store, &request), Err(DecoderError::MissingChannel(id)) if id == missing)
        );
    }

    // Every declared choice of every option is accepted.
    let meta = registry.get("i2s").unwrap().meta();
    assert_eq!(meta.options.len(), 5);
    for option in &meta.options {
        assert!(option.choices.contains(&option.default), "{}", option.id);
        for choice in &option.choices {
            registry
                .decode("i2s", &store, &base.clone().with_option(option.id.clone(), choice.clone()))
                .unwrap_or_else(|e| panic!("{}={choice}: {e}", option.id));
        }
    }
}
