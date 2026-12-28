//! CAN FD on synthetic signals: everything the eight real captures in the golden corpus (one
//! error-free frame each, 8 or 64 data bytes, ID 0x42, ESI dominant) do not cover.
//!
//! The frames are built by `common::can_fd_reference_bits`, an implementation of ISO 11898-1
//! frame construction (stuffing, stuff count, CRC-17/CRC-21 by long division, fixed stuff
//! bits) that shares nothing with the decoder. The golden corpus checks that same reference
//! against the real hardware-generated frames.

mod common;

use bus_badger_core::{CaptureStore, DecodedFrame, FrameSeverity};
use bus_badger_decoders::can::{
    can_fd_crc17_step, can_fd_crc21_step, can_fd_dlc_to_len, can_fd_stuff_count_gray,
    CAN_FD_CRC17_INIT, CAN_FD_CRC21_INIT,
};
use bus_badger_decoders::{default_registry, DecodeRequest, DecoderError};
use common::{
    can_fd_reference_bits, can_fd_reference_bits_with, reference_crc_fd, CanFdFaults,
    CanFdReference, CAN_FD_CRC17_GENERATOR, CAN_FD_CRC21_GENERATOR,
};
use serde_json::{json, Value};

/// Bit timing of the transmitter, in samples.
#[derive(Clone, Copy)]
struct Timing {
    sample_rate: u64,
    nominal_bitrate: u64,
    data_bitrate: u64,
    /// Sample points as fractions of a bit.
    nominal_sp: f64,
    data_sp: f64,
    /// Transmitter clock error: 1.01 = bits are 1 % longer than nominal.
    stretch: f64,
}

/// 20 MHz capture of a 500 kbit/s / 2 Mbit/s bus: 40 and 10 samples per bit.
const TIMING: Timing = Timing {
    sample_rate: 20_000_000,
    nominal_bitrate: 500_000,
    data_bitrate: 2_000_000,
    nominal_sp: 0.75,
    data_sp: 0.8,
    stretch: 1.0,
};

/// One CAN FD frame as wire bits, in pieces that tests can tamper with.
struct Wire {
    /// SOF .. last data bit, stuffed.
    head: Vec<u8>,
    brs: bool,
    brs_index: usize,
    crc_field: Vec<u8>,
    crc_delimiter: u8,
    /// ACK slot bits (one, or two for a long ACK).
    ack: Vec<u8>,
    ack_delimiter: u8,
    eof: Vec<u8>,
}

impl Wire {
    fn new(reference: &CanFdReference, brs: bool) -> Self {
        Self {
            head: reference.stuffed.clone(),
            brs,
            brs_index: reference.brs_index,
            crc_field: reference.crc_field_bits.clone(),
            crc_delimiter: 1,
            ack: vec![0],
            ack_delimiter: 1,
            eof: vec![1; 7],
        }
    }

    /// `(level, length in samples)` for every bit of the frame.
    fn runs(&self, timing: &Timing) -> Vec<(u8, f64)> {
        let nominal = timing.sample_rate as f64 / timing.nominal_bitrate as f64 * timing.stretch;
        let data = timing.sample_rate as f64 / timing.data_bitrate as f64 * timing.stretch;
        let fast = if self.brs { data } else { nominal };
        let mut runs = Vec::new();
        for (i, bit) in self.head.iter().enumerate() {
            let len = if !self.brs || i < self.brs_index {
                nominal
            } else if i == self.brs_index {
                // Nominal up to the sample point, then the rest of a data-phase bit.
                timing.nominal_sp * nominal + (1.0 - timing.data_sp) * data
            } else {
                data
            };
            runs.push((*bit, len));
        }
        runs.extend(self.crc_field.iter().map(|bit| (*bit, fast)));
        let delimiter = if self.brs {
            timing.data_sp * data + (1.0 - timing.nominal_sp) * nominal
        } else {
            nominal
        };
        runs.push((self.crc_delimiter, delimiter));
        runs.extend(self.ack.iter().map(|bit| (*bit, nominal)));
        runs.push((self.ack_delimiter, nominal));
        runs.extend(self.eof.iter().map(|bit| (*bit, nominal)));
        runs
    }
}

/// Render runs into a capture: recessive lead-in, the runs, recessive tail.
fn capture_from_runs(timing: &Timing, pieces: &[Vec<(u8, f64)>]) -> (CaptureStore, Vec<u64>) {
    let nominal = timing.sample_rate as f64 / timing.nominal_bitrate as f64;
    let gap = nominal * 14.0;
    let total: f64 = pieces.iter().flatten().map(|(_, n)| n).sum::<f64>() + gap * (pieces.len() + 2) as f64;
    let mut store = CaptureStore::with_default_channels(timing.sample_rate, 1).unwrap();
    store.fill_range(0, 0, total.ceil() as u64, true).unwrap();
    let mut pos = gap;
    let mut starts = Vec::new();
    for piece in pieces {
        starts.push(pos.round() as u64);
        for &(level, len) in piece {
            let (from, to) = (pos.round() as u64, (pos + len).round() as u64);
            store.fill_range(0, from, to, level != 0).unwrap();
            pos += len;
        }
        pos += gap;
    }
    (store, starts)
}

fn decode_with(store: &CaptureStore, timing: &Timing, options: &[(&str, Value)]) -> Vec<DecodedFrame> {
    let mut request = DecodeRequest::new()
        .with_channel("rx", 0)
        .with_option("bitrate", json!(timing.nominal_bitrate))
        .with_option("data_bitrate", json!(timing.data_bitrate));
    for (id, value) in options {
        request = request.with_option(*id, value.clone());
    }
    default_registry().decode("can", store, &request).unwrap()
}

fn decode(store: &CaptureStore, timing: &Timing) -> Vec<DecodedFrame> {
    decode_with(store, timing, &[])
}

/// Deterministic payload bytes.
fn payload(len: usize, seed: u32) -> Vec<u8> {
    let mut state = seed.wrapping_mul(2_654_435_761).wrapping_add(12345) | 1;
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            (state >> 11) as u8
        })
        .collect()
}

/// Decode a single frame built from `reference` (optionally tampered with) and return it.
fn decode_one(reference: &CanFdReference, brs: bool, tamper: impl FnOnce(&mut Wire)) -> DecodedFrame {
    let mut wire = Wire::new(reference, brs);
    tamper(&mut wire);
    let (store, _) = capture_from_runs(&TIMING, &[wire.runs(&TIMING)]);
    let frames = decode(&store, &TIMING);
    assert_eq!(frames.len(), 1, "{frames:#?}");
    frames.into_iter().next().unwrap()
}

#[test]
fn crc_step_functions_match_polynomial_long_division() {
    // Pseudo-random bit strings of many lengths, plus the degenerate ones.
    let mut inputs: Vec<Vec<u8>> = vec![vec![0], vec![1], vec![0; 40], vec![1; 40]];
    for seed in 0..40u32 {
        let bytes = payload(1 + (seed as usize * 7) % 90, seed);
        let mut bits: Vec<u8> = bytes.iter().flat_map(|b| (0..8).map(move |i| (b >> i) & 1)).collect();
        bits.truncate(bits.len() - (seed as usize % 8));
        inputs.push(bits);
    }
    for bits in &inputs {
        let crc17 = bits.iter().fold(CAN_FD_CRC17_INIT, |crc, bit| can_fd_crc17_step(crc, *bit));
        let crc21 = bits.iter().fold(CAN_FD_CRC21_INIT, |crc, bit| can_fd_crc21_step(crc, *bit));
        assert_eq!(u64::from(crc17), reference_crc_fd(bits, &CAN_FD_CRC17_GENERATOR), "{bits:?}");
        assert_eq!(u64::from(crc21), reference_crc_fd(bits, &CAN_FD_CRC21_GENERATOR), "{bits:?}");
        assert!(crc17 < 1 << 17 && crc21 < 1 << 21);
    }

    // Known answer from real hardware: the frame in `can/can_fd_ext_brs_8.sr` (29-bit ID 0x42,
    // BRS, data 00..07, sent by a PEAK PCAN-USB Pro FD) has CRC-17 0x12F6E and stuff count 5
    // on the wire, read off the capture's bits by hand.
    let frame = can_fd_reference_bits(0x42, true, true, false, 8, &[0, 1, 2, 3, 4, 5, 6, 7]);
    assert_eq!((frame.crc, frame.crc_bits, frame.stuff_bits), (0x12F6E, 17, 13));
    assert_eq!(frame.crc_field, 0x3D2_759C);
}

#[test]
fn stuff_count_gray_code_and_dlc_table() {
    // ISO 11898-1:2015 table: stuff count modulo 8 -> Gray code.
    let gray: Vec<u8> = (0..8).map(can_fd_stuff_count_gray).collect();
    assert_eq!(gray, [0b000, 0b001, 0b011, 0b010, 0b110, 0b111, 0b101, 0b100]);
    assert_eq!(can_fd_stuff_count_gray(13), can_fd_stuff_count_gray(5));
    let lengths: Vec<usize> = (0..16).map(can_fd_dlc_to_len).collect();
    assert_eq!(lengths, [0, 1, 2, 3, 4, 5, 6, 7, 8, 12, 16, 20, 24, 32, 48, 64]);
}

#[test]
fn every_dlc_decodes_with_and_without_bit_rate_switch() {
    for dlc in 0..16u8 {
        for brs in [false, true] {
            let extended = dlc % 2 == 1;
            let esi = dlc % 3 == 0;
            let id = if extended { 0x1ABC_DE00 | u32::from(dlc) } else { 0x100 | u32::from(dlc) };
            let data = payload(can_fd_dlc_to_len(dlc), u32::from(dlc) * 2 + u32::from(brs));
            let reference = can_fd_reference_bits(id, extended, brs, esi, dlc, &data);
            let wire = Wire::new(&reference, brs);
            let runs = wire.runs(&TIMING);
            let frame_samples: f64 = runs.iter().map(|(_, n)| n).sum();
            let (store, starts) = capture_from_runs(&TIMING, &[runs]);

            // With the transmitter's data sample point, and with the default one (75 %).
            for options in [vec![("data_sample_point", json!(80.0))], vec![]] {
                let frames = decode_with(&store, &TIMING, &options);
                let context = format!("dlc {dlc} brs {brs} options {options:?}: {frames:#?}");
                assert_eq!(frames.len(), 1, "{context}");
                let f = &frames[0];
                assert_eq!(f.frame_type, "can_fd_frame", "{context}");
                assert_eq!(f.severity, FrameSeverity::Normal, "{context}");
                assert_eq!(f.fields["id"], json!(id), "{context}");
                assert_eq!(f.fields["extended"], json!(extended));
                assert_eq!(f.fields["fd"], json!(true));
                assert_eq!(f.fields["rtr"], json!(false));
                assert_eq!(f.fields["brs"], json!(brs));
                assert_eq!(f.fields["esi"], json!(esi));
                assert_eq!(f.fields["dlc"], json!(dlc));
                assert_eq!(f.fields["length"], json!(data.len()));
                assert_eq!(f.fields["data"], json!(data), "{context}");
                assert_eq!(f.fields["crc"], json!(reference.crc), "{context}");
                assert_eq!(f.fields["crc_expected"], json!(reference.crc));
                assert_eq!(f.fields["crc_bits"], json!(reference.crc_bits));
                assert_eq!(f.fields["crc_bits"], json!(if data.len() <= 16 { 17 } else { 21 }));
                assert_eq!(f.fields["stuff_bits"], json!(reference.stuff_bits));
                assert_eq!(f.fields["stuff_count"], json!(reference.stuff_bits % 8));
                for flag in ["crc_ok", "stuff_count_ok", "stuff_count_parity_ok", "fixed_stuff_ok", "ack", "form_ok"] {
                    assert_eq!(f.fields[flag], json!(true), "{flag}: {context}");
                }
                assert_eq!(f.fields["long_ack"], json!(false));
                // From the first sample of SOF to the end of EOF.
                assert_eq!(f.start_sample, starts[0], "{context}");
                let frame_end = starts[0] + frame_samples.round() as u64;
                assert!(f.end_sample.abs_diff(frame_end) <= 2, "end {} vs {frame_end}", f.end_sample);
            }
        }
    }
}

#[test]
fn labels_name_the_format_flags_and_length() {
    let reference = can_fd_reference_bits(0x123, false, true, true, 9, &[0xA5; 12]);
    let frame = decode_one(&reference, true, |_| {});
    assert_eq!(frame.label, "0x123 FD BRS ESI [12] A5 A5 A5 A5 A5 A5 A5 A5 A5 A5 A5 A5");
    assert_eq!(frame.fields["data_hex"], json!("A5 A5 A5 A5 A5 A5 A5 A5 A5 A5 A5 A5"));
    assert_eq!(frame.fields["id_hex"], json!("0x123"));

    let reference = can_fd_reference_bits(0x1234_5678, true, false, false, 0, &[]);
    let frame = decode_one(&reference, false, |_| {});
    assert_eq!(frame.label, "0x12345678X FD [0]");
}

#[test]
fn a_data_field_that_ends_on_a_five_bit_run_gets_no_dynamic_stuff_bit() {
    // 0xE0 ends in five dominant bits, 0x1F in five recessive ones: the first fixed stuff
    // bit of the CRC field follows directly, and it is not counted as a stuff bit.
    for last in [0xE0u8, 0x1F] {
        for brs in [false, true] {
            let data = [0x55, last];
            let reference = can_fd_reference_bits(0x2AA, false, brs, false, 2, &data);
            assert_eq!(reference.stuffed[reference.stuffed.len() - 5..], [last & 1; 5]);
            assert_eq!(reference.crc_field_bits[0], (last & 1) ^ 1);
            let frame = decode_one(&reference, brs, |_| {});
            assert_eq!(frame.frame_type, "can_fd_frame", "{frame:#?}");
            assert_eq!(frame.fields["data"], json!(data));
            assert_eq!(frame.fields["stuff_bits"], json!(reference.stuff_bits));
            assert_eq!(frame.fields["crc"], json!(reference.crc));
        }
    }
}

#[test]
fn crc_stuff_count_and_form_errors_are_told_apart() {
    let data = payload(12, 77);
    let build = |faults: CanFdFaults| can_fd_reference_bits_with(0x345, false, true, false, 9, &data, faults);
    let good = build(CanFdFaults::default());

    // One flipped CRC bit (the last bit of the field).
    let frame = decode_one(&good, true, |wire| *wire.crc_field.last_mut().unwrap() ^= 1);
    assert_eq!(frame.frame_type, "crc_error");
    assert_eq!(frame.severity, FrameSeverity::Error);
    assert!(frame.label.ends_with("(CRC ERR)"), "{}", frame.label);
    assert_eq!(frame.fields["crc_ok"], json!(false));
    assert_eq!(frame.fields["crc_expected"], json!(good.crc));
    assert_eq!(frame.fields["crc"], json!(good.crc ^ 1));
    assert_eq!(frame.fields["data"], json!(data));

    // A flipped data bit: the CRC no longer matches the contents.
    let frame = decode_one(&good, true, |wire| {
        // Flip the middle bit of an alternating stretch in the data field, which cannot
        // create or remove a five-bit run: the stuffing stays valid.
        let from = wire.brs_index + 8;
        let i = (from..wire.head.len() - 2)
            .find(|&i| {
                let around = &wire.head[i - 2..=i + 2];
                around.windows(2).all(|pair| pair[0] != pair[1])
            })
            .expect("the payload has an alternating stretch");
        wire.head[i] ^= 1;
    });
    assert_eq!(frame.frame_type, "crc_error", "{frame:#?}");

    // A wrong stuff count with a CRC that covers it: only the count is wrong.
    let wrong_count = ((good.stuff_bits + 3) % 8) as u8;
    let frame = decode_one(&build(CanFdFaults { stuff_count: Some(wrong_count), ..Default::default() }), true, |_| {});
    assert_eq!(frame.frame_type, "crc_error");
    assert!(frame.label.ends_with("(STUFF COUNT ERR)"), "{}", frame.label);
    assert_eq!(frame.fields["crc_ok"], json!(true));
    assert_eq!(frame.fields["stuff_count_ok"], json!(false));
    assert_eq!(frame.fields["stuff_count"], json!(wrong_count));
    assert_eq!(frame.fields["stuff_count_expected"], json!(good.stuff_bits % 8));
    assert_eq!(frame.fields["stuff_count_parity_ok"], json!(true));

    // A wrong parity bit of the stuff count.
    let frame = decode_one(&build(CanFdFaults { wrong_parity: true, ..Default::default() }), true, |_| {});
    assert_eq!(frame.frame_type, "crc_error");
    assert!(frame.label.ends_with("(STUFF COUNT ERR)"), "{}", frame.label);
    assert_eq!(frame.fields["crc_ok"], json!(true));
    assert_eq!(frame.fields["stuff_count_ok"], json!(true));
    assert_eq!(frame.fields["stuff_count_parity_ok"], json!(false));

    // A fixed stuff bit that repeats the bit before it instead of inverting it.
    let frame = decode_one(&good, true, |wire| {
        // Field layout: FSB, 4 bits, FSB, 4 bits, FSB (index 10), ...
        wire.crc_field[10] ^= 1;
        assert_eq!(wire.crc_field[10], wire.crc_field[9]);
    });
    assert_eq!(frame.frame_type, "form_error");
    assert!(frame.label.ends_with("(FORM ERR)"), "{}", frame.label);
    assert_eq!(frame.fields["fixed_stuff_ok"], json!(false));
    assert_eq!(frame.fields["crc_ok"], json!(true));
    assert_eq!(frame.fields["form_ok"], json!(false));

    // A dominant CRC delimiter.
    let frame = decode_one(&good, true, |wire| wire.crc_delimiter = 0);
    assert_eq!(frame.frame_type, "form_error");
    assert_eq!(frame.fields["fixed_stuff_ok"], json!(true));
}

#[test]
fn ack_slot_variants() {
    let data = payload(20, 5);
    let reference = can_fd_reference_bits(0x7F, false, true, false, 11, &data);

    let nack = decode_one(&reference, true, |wire| wire.ack = vec![1]);
    assert_eq!(nack.frame_type, "can_fd_frame");
    assert_eq!(nack.severity, FrameSeverity::Warning);
    assert!(nack.label.ends_with("(NACK)"));
    assert_eq!(nack.fields["ack"], json!(false));
    assert_eq!(nack.fields["crc_bits"], json!(21));

    // Two acknowledging nodes slightly out of phase: the ACK is up to two bits long in FD.
    let long = decode_one(&reference, true, |wire| wire.ack = vec![0, 0]);
    assert_eq!(long.frame_type, "can_fd_frame");
    assert_eq!(long.severity, FrameSeverity::Normal);
    assert_eq!(long.fields["ack"], json!(true));
    assert_eq!(long.fields["long_ack"], json!(true));
    assert_eq!(long.fields["form_ok"], json!(true));

    // Three dominant bits are not an ACK any more: the delimiter is missing.
    let too_long = decode_one(&reference, true, |wire| wire.ack = vec![0, 0, 0]);
    assert_eq!(too_long.frame_type, "form_error");
}

#[test]
fn fd_and_classic_frames_mix_on_one_bus() {
    // Classic frame bits for ID 0x555, one data byte 0xA5 (CRC-15 0x5FB6... computed below
    // by long division, stuffed by hand-rolled code in this test).
    let classic = classic_frame_runs(0x555, &[0xA5], &TIMING);
    let fd_brs = can_fd_reference_bits(0x111, false, true, false, 13, &payload(32, 1));
    let fd_plain = can_fd_reference_bits(0x1555_5555, true, false, true, 4, &payload(4, 2));

    for invert in [false, true] {
        let pieces = vec![
            classic.clone(),
            Wire::new(&fd_brs, true).runs(&TIMING),
            classic.clone(),
            Wire::new(&fd_plain, false).runs(&TIMING),
            classic.clone(),
        ];
        let (mut store, starts) = capture_from_runs(&TIMING, &pieces);
        if invert {
            let total = store.sample_count();
            let edges = store.edges_in_range(0, 0, total, None).unwrap();
            let mut level = store.sample_at(0, 0).unwrap() != 0;
            let mut inverted = CaptureStore::with_default_channels(TIMING.sample_rate, 1).unwrap();
            let mut pos = 0;
            for edge in edges.iter().map(|e| e.sample).chain([total]) {
                inverted.fill_range(0, pos, edge, !level).unwrap();
                level = !level;
                pos = edge;
            }
            store = inverted;
        }
        let frames = decode_with(&store, &TIMING, &[("invert", json!(invert))]);
        let summary: Vec<(&str, u64, u64)> = frames
            .iter()
            .map(|f| (f.frame_type.as_str(), f.start_sample, f.fields["id"].as_u64().unwrap()))
            .collect();
        assert_eq!(
            summary,
            [
                ("can_frame", starts[0], 0x555),
                ("can_fd_frame", starts[1], 0x111),
                ("can_frame", starts[2], 0x555),
                ("can_fd_frame", starts[3], 0x1555_5555),
                ("can_frame", starts[4], 0x555),
            ],
            "invert {invert}"
        );
        assert!(frames.iter().all(|f| f.severity == FrameSeverity::Normal));
        // Classic frames keep their classic shape: no FD fields.
        assert!(!frames[0].fields.contains_key("fd"));
        assert_eq!(frames[0].fields["data"], json!([0xA5]));
    }
}

/// A classic CAN data frame (standard ID) as runs, built without the decoder: CRC-15 by long
/// division, five-bit stuffing, ACKed.
fn classic_frame_runs(id: u32, data: &[u8], timing: &Timing) -> Vec<(u8, f64)> {
    let mut bits = vec![0u8];
    bits.extend((0..11).rev().map(|i| ((id >> i) & 1) as u8));
    bits.extend([0, 0, 0]); // RTR, IDE, r0
    bits.extend((0..4).rev().map(|i| ((data.len() >> i) & 1) as u8));
    for byte in data {
        bits.extend((0..8).rev().map(|i| (byte >> i) & 1));
    }
    const GENERATOR: [u8; 16] = [1, 1, 0, 0, 0, 1, 0, 1, 1, 0, 0, 1, 1, 0, 0, 1];
    let mut work = bits.clone();
    work.extend([0u8; 15]);
    for i in 0..bits.len() {
        if work[i] == 1 {
            for (j, g) in GENERATOR.iter().enumerate() {
                work[i + j] ^= g;
            }
        }
    }
    let crc = work[bits.len()..].to_vec();
    bits.extend(crc);
    let mut wire = Vec::new();
    let (mut run_bit, mut run_len) = (2u8, 0u8);
    for bit in bits {
        wire.push(bit);
        if bit == run_bit {
            run_len += 1;
        } else {
            run_bit = bit;
            run_len = 1;
        }
        if run_len == 5 {
            run_bit ^= 1;
            run_len = 1;
            wire.push(run_bit);
        }
    }
    wire.extend([1, 0, 1]); // CRC delimiter, ACK, ACK delimiter
    wire.extend([1; 7]);
    let nominal = timing.sample_rate as f64 / timing.nominal_bitrate as f64;
    wire.into_iter().map(|bit| (bit, nominal)).collect()
}

#[test]
fn frames_that_cannot_be_decoded_are_reported_as_such_and_decoding_resumes() {
    // 3 MHz capture of a 500 kbit/s / 2 Mbit/s bus: six samples per nominal bit, but only
    // one and a half per data-phase bit.
    let slow = Timing { sample_rate: 3_000_000, ..TIMING };
    let classic = classic_frame_runs(0x321, &[0xDE, 0xAD], &slow);
    let with_brs = can_fd_reference_bits(0x1F0, false, true, false, 8, &payload(8, 3));
    let without_brs = can_fd_reference_bits(0x1F1, false, false, false, 8, &payload(8, 4));
    let pieces = vec![
        classic.clone(),
        Wire::new(&with_brs, true).runs(&slow),
        classic.clone(),
        Wire::new(&without_brs, false).runs(&slow),
        classic,
    ];
    let (store, starts) = capture_from_runs(&slow, &pieces);
    let frames = decode(&store, &slow);
    let types: Vec<&str> = frames.iter().map(|f| f.frame_type.as_str()).collect();
    // The frame without bit-rate switch decodes: the data bitrate does not matter for it.
    assert_eq!(types, ["can_frame", "can_fd", "can_frame", "can_fd_frame", "can_frame"], "{frames:#?}");

    let unsupported = &frames[1];
    assert_eq!(unsupported.severity, FrameSeverity::Warning);
    assert_eq!(
        unsupported.label,
        "CAN FD frame 0x1F0 — not decoded: it switches to the data bitrate (2000000 bit/s), which needs a sample rate of at least 4000000 Hz"
    );
    assert_eq!(unsupported.fields["id"], json!(0x1F0));
    assert_eq!(unsupported.fields["fd"], json!(true));
    assert_eq!(unsupported.fields["supported"], json!(false));
    assert_eq!(unsupported.fields["reason"], json!("data_bitrate_too_high"));
    assert_eq!(unsupported.start_sample, starts[1]);
    assert!(unsupported.end_sample > starts[1] && unsupported.end_sample <= starts[2]);
    assert_eq!(frames[3].fields["id"], json!(0x1F1));
    assert_eq!(frames[3].severity, FrameSeverity::Normal);

    // The bit after FDF recessive: a later frame format (CAN XL), not CAN FD.
    let fd = can_fd_reference_bits(0x2B2, false, false, false, 1, &[0x00]);
    let mut wire = Wire::new(&fd, false);
    // Standard frame: SOF, 11 ID bits, RRS, IDE, FDF, then res. ID 0x2B2 needs no stuff bit
    // before it.
    assert_eq!(wire.head[14], 1, "FDF");
    wire.head[15] = 1;
    let (store, starts) = capture_from_runs(&TIMING, &[wire.runs(&TIMING), classic_frame_runs(0x321, &[1], &TIMING)]);
    let frames = decode(&store, &TIMING);
    let types: Vec<&str> = frames.iter().map(|f| f.frame_type.as_str()).collect();
    assert_eq!(types, ["can_fd", "can_frame"], "{frames:#?}");
    assert_eq!(frames[0].fields["reason"], json!("reserved_bit_recessive"));
    assert_eq!(frames[0].fields["supported"], json!(false));
    assert!(frames[0].label.contains("not supported by this decoder"), "{}", frames[0].label);
    assert_eq!(frames[0].start_sample, starts[0]);
    assert_eq!(frames[1].start_sample, starts[1]);
}

#[test]
fn an_error_flag_in_the_data_phase_is_an_error_frame() {
    let reference = can_fd_reference_bits(0x0F0, false, true, false, 8, &payload(8, 9));
    let wire = Wire::new(&reference, true);
    let mut runs = wire.runs(&TIMING);
    // A receiver signals an error in the middle of the data field: six dominant bits at
    // the nominal bit rate, then the eight-bit recessive delimiter.
    runs.truncate(reference.brs_index + 30);
    let nominal = TIMING.sample_rate as f64 / TIMING.nominal_bitrate as f64;
    runs.push((0, 6.0 * nominal));
    runs.push((1, 8.0 * nominal));
    let follow_up = classic_frame_runs(0x321, &[0x42], &TIMING);
    let (store, starts) = capture_from_runs(&TIMING, &[runs, follow_up]);
    let frames = decode(&store, &TIMING);
    let types: Vec<&str> = frames.iter().map(|f| f.frame_type.as_str()).collect();
    assert_eq!(types, ["error_frame", "can_frame"], "{frames:#?}");
    assert_eq!(frames[0].severity, FrameSeverity::Error);
    assert_eq!(frames[0].start_sample, starts[0]);
    assert_eq!(frames[1].fields["data"], json!([0x42]));
    let inspected = decode_with(&store, &TIMING, &[("detail", json!("bits"))]);
    let spans = inspected[0].fields["can_trace"]["fields"].as_array().unwrap();
    let flag = &spans[spans.len() - 2];
    assert_eq!(flag["name"], "Error flag");
    assert_eq!(flag["start_sample"], frames[0].fields["flag_start_sample"]);
    assert_eq!(spans.last().unwrap()["name"], "Error delimiter");
    assert!(spans[spans.len() - 3]["value"].is_null());
}

#[test]
fn bit_rate_switch_follows_a_transmitter_with_a_clock_error() {
    // 64 data bytes at a 1:5 ratio (500 kbit/s nominal, 2.5 Mbit/s data: 8 samples per data
    // bit) from a transmitter that is 0.5 % slow or fast: resynchronisation on the falling
    // edges has to keep the sample point inside ~700 data-phase bits.
    for stretch in [0.995, 1.0, 1.005] {
        let timing = Timing { data_bitrate: 2_500_000, stretch, ..TIMING };
        let data = payload(64, 21);
        let reference = can_fd_reference_bits(0x18DA_F110, true, true, false, 15, &data);
        let (store, _) = capture_from_runs(&timing, &[Wire::new(&reference, true).runs(&timing)]);
        let frames = decode_with(&store, &timing, &[("data_sample_point", json!(80.0))]);
        assert_eq!(frames.len(), 1, "stretch {stretch}: {frames:#?}");
        assert_eq!(frames[0].frame_type, "can_fd_frame", "stretch {stretch}: {:#?}", frames[0]);
        assert_eq!(frames[0].fields["data"], json!(data));
        assert_eq!(frames[0].fields["crc"], json!(reference.crc));
    }
}

#[test]
fn fd_options_are_validated_and_declared() {
    let reference = can_fd_reference_bits(0x100, false, true, false, 1, &[0x5A]);
    let (store, _) = capture_from_runs(&TIMING, &[Wire::new(&reference, true).runs(&TIMING)]);
    let registry = default_registry();
    let base = DecodeRequest::new().with_channel("rx", 0).with_option("bitrate", json!(500_000));
    for (option, value) in [
        ("data_bitrate", json!(0)),
        ("data_bitrate", json!("fast")),
        ("detail", json!("wide")),
        ("fd_variant", json!("maybe")),
        ("recovery", json!("always")),
        ("data_sample_point", json!(5.0)),
        ("data_sample_point", json!(99.0)),
    ] {
        let result = registry.decode("can", &store, &base.clone().with_option(option, value.clone()));
        assert!(
            matches!(&result, Err(DecoderError::InvalidOption(id, _)) if id == option),
            "{option}={value}: {result:?}"
        );
    }

    let meta = registry.get("can").unwrap().meta();
    let ids: Vec<&str> = meta.options.iter().map(|o| o.id.as_str()).collect();
    assert_eq!(ids, ["bitrate", "sample_point", "data_bitrate", "data_sample_point", "invert", "detail", "fd_variant", "recovery"]);
    for option in &meta.options {
        assert!(option.choices.contains(&option.default), "{}", option.id);
    }
    let data_bitrate = meta.options.iter().find(|o| o.id == "data_bitrate").unwrap();
    assert_eq!(data_bitrate.default, json!(2_000_000));
    for choice in &data_bitrate.choices {
        // Every declared data bitrate is accepted, also those the capture cannot resolve.
        let frames = registry
            .decode("can", &store, &base.clone().with_option("data_bitrate", choice.clone()))
            .unwrap();
        assert_eq!(frames.len(), 1, "data_bitrate {choice}");
    }
    let data_sample_point = meta.options.iter().find(|o| o.id == "data_sample_point").unwrap();
    for choice in &data_sample_point.choices {
        let frames = registry
            .decode(
                "can",
                &store,
                &base
                    .clone()
                    .with_option("data_bitrate", json!(2_000_000))
                    .with_option("data_sample_point", choice.clone()),
            )
            .unwrap();
        assert_eq!(frames[0].frame_type, "can_fd_frame", "data_sample_point {choice}");
    }
}

#[test]
fn adaptive_retries_only_when_the_alternative_checks_out() {
    let data: Vec<_> = (0..8).collect();
    let reference = can_fd_reference_bits(0x123, false, true, false, 8, &data);
    let timing = Timing {
        sample_rate: 40_000_000,
        nominal_bitrate: 1_000_000,
        data_sp: 0.75,
        ..TIMING
    };
    let wire = Wire::new(&reference, true);
    let opts = [("recovery", json!("adaptive")), ("detail", json!("bits"))];
    for offset in [10, 14, 30] {
        let (mut store, starts) = capture_from_runs(&timing, &[wire.runs(&timing), wire.runs(&timing)]);
        let glitch = starts[0] + 5 * 40 + offset;
        let invert = store.sample_at(0, glitch).unwrap() == 0;
        store.fill_range(0, glitch, glitch + 1, invert).unwrap();
        assert_eq!(decode(&store, &timing)[0].severity, FrameSeverity::Error);
        let frames = decode_with(&store, &timing, &opts);
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].severity, FrameSeverity::Warning);
        assert_eq!(frames[0].fields["recovered"], true);
        assert!(frames[0].fields["original_error"].is_string());
        assert_eq!(frames[0].fields["data"], json!(data));
        assert_eq!(frames[1].severity, FrameSeverity::Normal);
        assert_eq!(frames[1].start_sample, starts[1]);
    }
    let mut bad = wire;
    *bad.crc_field.last_mut().unwrap() ^= 1;
    let (store, _) = capture_from_runs(&timing, &[bad.runs(&timing)]);
    let frames = decode_with(&store, &timing, &opts);
    let frame = &frames[0];
    assert_eq!(frame.frame_type, "crc_error");
    assert!(!frame.fields.contains_key("recovered"));
    let crc = frame.fields["can_trace"]["fields"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == "CRC")
        .unwrap();
    assert!(crc["issue"].is_string());
    assert!(crc["error_sample"].is_null());
    assert_eq!(crc["value"], frame.fields["crc"]);
}

#[test]
fn non_iso_crc_uses_zero_seed_and_omits_count() {
    for (dlc, len) in [(0, 0), (8, 8), (10, 16), (11, 20), (15, 64)] {
        let data = payload(len, 10);
        let reference = can_fd_reference_bits(0x123, false, true, true, dlc, &data);
        let mut wire = Wire::new(&reference, true);
        // Cancel the reference divider's ISO seed before dividing the stuffed head.
        let mut input = wire.head.clone();
        input[0] ^= 1;
        let crc = if len <= 16 {
            reference_crc_fd(&input, &CAN_FD_CRC17_GENERATOR)
        } else {
            reference_crc_fd(&input, &CAN_FD_CRC21_GENERATOR)
        };
        wire.crc_field.clear();
        let mut last = *wire.head.last().unwrap();
        for idx in 0..reference.crc_bits {
            if idx % 4 == 0 {
                wire.crc_field.push(last ^ 1);
            }
            last = ((crc >> (reference.crc_bits - 1 - idx)) & 1) as u8;
            wire.crc_field.push(last);
        }
        let (store, _) = capture_from_runs(&TIMING, &[wire.runs(&TIMING)]);
        let frames = decode_with(
            &store,
            &TIMING,
            &[("fd_variant", json!("non_iso")), ("detail", json!("fields"))],
        );
        let f = &frames[0];
        assert_eq!(f.severity, FrameSeverity::Normal);
        assert_eq!(f.fields["crc"], crc);
        assert_eq!(f.fields["fd_variant"], "non_iso");
        assert!(!f.fields.contains_key("stuff_count_ok"));
        assert!(f.fields["can_trace"]["bits"].is_null());
        assert!(!f.fields["can_trace"]["fields"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["name"] == "SBC"));
        assert_ne!(decode(&store, &TIMING)[0].severity, FrameSeverity::Normal);
    }
}

#[test]
fn inspect_wire_bits_and_cut_frame() {
    let data = payload(64, 7);
    let reference = can_fd_reference_bits(0x1abcdef, true, true, false, 15, &data);
    let wire = Wire::new(&reference, true);
    let runs = wire.runs(&TIMING);
    let (store, starts) = capture_from_runs(&TIMING, std::slice::from_ref(&runs));
    assert!(!decode(&store, &TIMING)[0].fields.contains_key("can_trace"));
    let frames = decode_with(
        &store,
        &TIMING,
        &[("detail", json!("bits")), ("data_sample_point", json!(80))],
    );
    let f = &frames[0];
    let trace = &f.fields["can_trace"];
    let spans = trace["fields"].as_array().unwrap();
    assert_eq!(spans[0]["start_sample"], starts[0]);
    assert_eq!(spans.last().unwrap()["end_sample"], f.end_sample);
    assert!(spans
        .windows(2)
        .all(|p| p[0]["end_sample"] == p[1]["start_sample"]));
    assert!(spans.iter().any(|s| s["name"] == "D63" && s["value"] == data[63]));
    let bits = &trace["bits"];
    let samples = bits["samples"].as_array().unwrap();
    let values: String = runs.iter().map(|(b, _)| char::from(b'0' + b)).collect();
    assert_eq!(bits["values"], values);
    assert_eq!(samples.len(), runs.len());
    assert_eq!(
        bits["kinds"].as_str().unwrap().matches('s').count(),
        reference.stuff_bits
    );
    assert_eq!(bits["kinds"].as_str().unwrap().matches('f').count(), 7);
    let mut pos = starts[0] as f64;
    for (i, (_, width)) in runs.iter().enumerate() {
        let fast = i > wire.brs_index && i <= wire.head.len() + wire.crc_field.len();
        assert_eq!(samples[i], pos as u64 + if fast { 8 } else { 30 });
        assert_eq!(
            bits["phases"].as_str().unwrap().as_bytes()[i],
            if fast { b'D' } else { b'N' }
        );
        pos += width;
    }
    let cut = starts[0] + 1800;
    let req = DecodeRequest::new()
        .with_channel("rx", 0)
        .with_range(None, Some(cut));
    assert!(default_registry().decode("can", &store, &req).unwrap().is_empty());
    let partial = default_registry()
        .decode("can", &store, &req.with_option("detail", json!("fields")))
        .unwrap();
    assert_eq!(partial.len(), 1);
    assert_eq!(partial[0].frame_type, "truncated_frame");
    assert_eq!(partial[0].end_sample, cut);
    assert_eq!(partial[0].severity, FrameSeverity::Warning);
    assert!(partial[0].fields["can_trace"]["fields"]
        .as_array()
        .unwrap()
        .last()
        .unwrap()["issue"]
        .is_string());
}

#[test]
fn a_corrupt_frame_cannot_swallow_the_next_sof() {
    let reference = can_fd_reference_bits(0x123, false, false, false, 8, &[0, 1, 2, 3, 4, 5, 6, 7]);
    let fd = Wire::new(&reference, false).runs(&TIMING);
    let classic = classic_frame_runs(0x555, &[0xA5], &TIMING);
    for head in [&classic, &fd] {
        for bit in 1..head.len() - 10 {
            let mut pieces = head.clone();
            pieces[bit].0 ^= 1;
            pieces.push((1, 120.0)); // minimum three-bit intermission
            let next = 560 + pieces.len() as u64 * 40 + 80;
            pieces.extend_from_slice(&fd);
            let (store, _) = capture_from_runs(&TIMING, &[pieces]);
            for mode in ["strict", "adaptive"] {
                let frames = decode_with(&store, &TIMING, &[("recovery", json!(mode))]);
                assert!(
                    frames.iter().any(|f| f.start_sample == next
                        && f.severity == FrameSeverity::Normal
                        && f.fields["id"] == 0x123),
                    "{mode}, {} bits, flipped {bit}, got {:?}",
                    head.len(),
                    frames
                        .iter()
                        .map(|f| (&f.frame_type, f.start_sample))
                        .collect::<Vec<_>>()
                );
                assert!(!frames.iter().any(|f| f.fields.contains_key("recovered")));
            }
        }
    }
}

#[test]
fn late_ack_after_two_recessive_delimiter_bits() {
    let reference = can_fd_reference_bits(0x123, false, true, false, 8, &[1; 8]);
    let frame = decode_one(&reference, true, |wire| wire.ack = vec![1, 0]);
    assert_eq!(frame.severity, FrameSeverity::Normal);
    assert_eq!(frame.fields["ack"], true);
    assert_eq!(frame.fields["long_crc_delimiter"], true);
}

#[test]
fn isolated_sample_at_each_wire_position_and_real_nack() {
    let timing = Timing {
        sample_rate: 40_000_000,
        nominal_bitrate: 1_000_000,
        data_sp: 0.75,
        ..TIMING
    };
    let data: Vec<_> = (0..8).collect();
    let reference = can_fd_reference_bits(0x123, false, true, false, 8, &data);
    let mut wire = Wire::new(&reference, true);
    let opts = [("detail", json!("bits")), ("recovery", json!("adaptive"))];
    let (mut store, _) = capture_from_runs(&timing, &[wire.runs(&timing)]);
    let baseline = decode_with(&store, &timing, &opts);
    let trace = &baseline[0].fields["can_trace"];
    for sample in trace["bits"]["samples"].as_array().unwrap() {
        let pos = sample.as_u64().unwrap();
        let level = store.sample_at(0, pos).unwrap() != 0;
        store.fill_range(0, pos, pos + 1, !level).unwrap();
        let frames = decode_with(&store, &timing, &opts);
        assert_eq!(frames.len(), 1, "sample {pos}");
        let f = &frames[0];
        assert_eq!(f.fields.get("data"), Some(&json!(data)), "sample {pos}");
        assert_eq!(f.fields["crc_ok"], true);
        assert_eq!(f.fields["ack"], true, "sample {pos}");
        assert_eq!(f.fields["form_ok"], true);
        // A resync can place the strict sample outside the injected pulse.
        // Only insist on a recovery warning where strict sampling actually failed.
        let strict = decode(&store, &timing);
        if strict.first().is_none_or(|f| f.severity != FrameSeverity::Normal) {
            assert_eq!(f.severity, FrameSeverity::Warning, "sample {pos}");
            assert_eq!(f.fields["recovered"], true);
        }
        store.fill_range(0, pos, pos + 1, level).unwrap();
    }
    wire.ack = vec![1];
    let (store, _) = capture_from_runs(&timing, &[wire.runs(&timing)]);
    let frames = decode_with(&store, &timing, &opts);
    assert_eq!(frames[0].fields["ack"], false);
    assert!(!frames[0].fields.contains_key("recovered"));
}

#[test]
fn nack_followed_by_active_error_flag_is_not_a_late_ack() {
    for brs in [true, false] {
        let reference = can_fd_reference_bits(0x123, false, brs, false, 8, &[1; 8]);
        let mut wire = Wire::new(&reference, brs);
        wire.ack = vec![1];
        wire.ack_delimiter = 0;
        wire.eof[..5].fill(0);
        let (store, _) = capture_from_runs(&TIMING, &[wire.runs(&TIMING)]);
        for recovery in ["strict", "adaptive"] {
            let frames = decode_with(
                &store,
                &TIMING,
                &[("recovery", json!(recovery)), ("detail", json!("bits"))],
            );
            let f = &frames[0];
            assert_eq!(f.fields["ack"], false);
            assert_eq!(f.fields["long_ack"], false);
            assert!(!f.fields.contains_key("long_crc_delimiter"));
            assert!(f.fields["can_trace"]["fields"]
                .as_array()
                .unwrap()
                .iter()
                .any(|s| s["name"] == "ACK" && s["issue"].is_string()));
        }
    }
}

#[test]
fn wire_trace_matches_decoded_values_on_hardware_including_recovered_stuff() {
    let mut recovered = false;
    for name in common::golden_names() {
        let golden = common::load_golden(&name);
        if golden.decoder != "can" {
            continue;
        }
        let capture = common::load_capture(&golden.capture);
        let req = common::request_for(&golden).with_option("detail", json!("bits"));
        for frame in default_registry().decode("can", &capture, &req).unwrap() {
            let f = &frame.fields;
            if !f.contains_key("crc") {
                continue;
            }
            let trace = &f["can_trace"];
            recovered |= trace["bits"]["kinds"].as_str().unwrap().contains('r');
            let value = |name: &str| {
                trace["fields"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|s| s["name"] == name)
                    .unwrap()["value"]
                    .as_u64()
                    .unwrap()
            };
            let id = if f["extended"] == true {
                (value("ID") << 18) | value("ID_EXT")
            } else {
                value("ID")
            };
            assert_eq!(f["id"], id);
            assert_eq!(f["dlc"], value("DLC"));
            assert_eq!(f["crc"], value("CRC"));
            for (i, b) in f["data"].as_array().unwrap().iter().enumerate() {
                assert_eq!(
                    *b,
                    value(&format!("D{i}")),
                    "{name} at sample {}",
                    frame.start_sample
                );
            }
        }
    }
    assert!(recovered);
}

#[test]
fn malformed_length_cannot_borrow_bits_from_another_frame() {
    let data: Vec<_> = (0..8).collect();
    let reference = can_fd_reference_bits(0x123, false, false, false, 8, &data);
    let runs = Wire::new(&reference, false).runs(&TIMING);
    let mut damaged = runs.clone();
    damaged[reference.brs_index + 5].0 ^= 1; // DLC 8 -> 9 (12 bytes)
    damaged.push((1, 120.0));
    let next = 560 + runs.len() as u64 * 40 + 120;
    damaged.extend(runs);
    let (store, _) = capture_from_runs(&TIMING, &[damaged]);
    for end in [Some(next + 400), None] {
        let request = DecodeRequest::new()
            .with_channel("rx", 0)
            .with_range(None, end)
            .with_option("detail", json!("bits"));
        let frames = default_registry().decode("can", &store, &request).unwrap();
        assert_eq!(frames.len(), 2, "window {end:?}");
        let f = &frames[0];
        assert_eq!(f.severity, FrameSeverity::Error);
        assert!(f.end_sample <= next);
        assert!(f.fields["can_trace"]["bits"]["samples"]
            .as_array()
            .unwrap()
            .iter()
            .all(|s| s.as_u64().unwrap() < next));
        assert_eq!(frames[1].start_sample, next);
    }
}
