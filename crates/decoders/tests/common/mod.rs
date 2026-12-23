//! Shared helpers for the decoder integration tests: locating fixtures, loading golden
//! expectation files, and running a decoder the way a golden file describes.
#![allow(dead_code)]

use bus_badger_core::{load_sr, CaptureStore, DecodedFrame};
use bus_badger_decoders::{default_registry, DecodeRequest};
use serde::Deserialize;
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::PathBuf;

pub fn fixtures_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
}

/// One `tests/fixtures/golden/<name>.json` file.
#[derive(Debug, Deserialize)]
pub struct Golden {
    pub name: String,
    /// Bus Badger decoder id.
    pub decoder: String,
    /// Capture path relative to `tests/fixtures/`.
    pub capture: String,
    /// Bus Badger channel mapping and options used for the comparison.
    pub channels: BTreeMap<String, usize>,
    pub options: BTreeMap<String, Value>,
    /// When set, oracle events before this sample have no counterpart on our side; the reason
    /// is recorded next to it in the golden file (`compare_from_reason`).
    #[serde(default)]
    pub compare_from: Option<u64>,
    /// When set, the oracle dump was truncated: only frames starting at or before this sample
    /// are compared.
    #[serde(default)]
    pub compare_until: Option<u64>,
    /// When set, `events` holds only the first part of the oracle dump and this is the event
    /// count and digest of the whole dump (see `tests/fixtures/README.md`).
    #[serde(default)]
    pub oracle_digest: Option<OracleDigest>,
    /// SWD only: what the oracle reported for the data phases that follow a WAIT or FAULT
    /// response. They are not part of `events`; see the SWD section of `golden_corpus.rs`.
    #[serde(default)]
    pub oracle_ignored_data_phases: Vec<Value>,
    /// The oracle's decoded facts (see `tests/fixtures/README.md` for the vocabulary).
    pub events: Vec<Value>,
}

/// Event count and FNV-1a 64-bit digest of a whole oracle dump.
#[derive(Debug, Deserialize)]
pub struct OracleDigest {
    pub events: usize,
    pub fnv1a64: String,
}

pub fn golden_names() -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(fixtures_dir().join("golden"))
        .expect("golden directory exists")
        .map(|e| e.expect("dir entry").path())
        .filter(|p| p.extension().is_some_and(|x| x == "json"))
        .map(|p| p.file_stem().unwrap().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

pub fn load_golden(name: &str) -> Golden {
    let path = fixtures_dir().join("golden").join(format!("{name}.json"));
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("cannot read golden file {}: {e}", path.display()));
    let golden: Golden = serde_json::from_str(&text)
        .unwrap_or_else(|e| panic!("cannot parse golden file {}: {e}", path.display()));
    assert_eq!(golden.name, name, "golden file name and its 'name' field differ");
    golden
}

pub fn load_capture(relative: &str) -> CaptureStore {
    let path = fixtures_dir().join(relative);
    load_sr(&path).unwrap_or_else(|e| panic!("cannot load capture {}: {e}", path.display()))
}

pub fn request_for(golden: &Golden) -> DecodeRequest {
    let mut request = DecodeRequest::new();
    for (id, ch) in &golden.channels {
        request = request.with_channel(id.clone(), *ch);
    }
    for (id, value) in &golden.options {
        request = request.with_option(id.clone(), value.clone());
    }
    request
}

/// Decode the golden file's capture with the batch API.
pub fn run_decoder(golden: &Golden) -> Vec<DecodedFrame> {
    let capture = load_capture(&golden.capture);
    default_registry()
        .decode(&golden.decoder, &capture, &request_for(golden))
        .unwrap_or_else(|e| panic!("{}: decode failed: {e}", golden.name))
}

// ---------------------------------------------------------------------------------------------
// CAN FD reference implementation (ISO 11898-1:2015), independent of the decoder
// ---------------------------------------------------------------------------------------------

/// x^17 + x^16 + x^14 + x^13 + x^11 + x^6 + x^4 + x^3 + x + 1
pub const CAN_FD_CRC17_GENERATOR: [u8; 18] = [1, 1, 0, 1, 1, 0, 1, 0, 0, 0, 0, 1, 0, 1, 1, 0, 1, 1];
/// x^21 + x^20 + x^13 + x^11 + x^7 + x^4 + x^3 + 1
pub const CAN_FD_CRC21_GENERATOR: [u8; 22] =
    [1, 1, 0, 0, 0, 0, 0, 0, 1, 0, 1, 0, 0, 0, 1, 0, 0, 1, 1, 0, 0, 1];

/// A CAN FD CRC by polynomial long division (no shared code or algorithm shape with the
/// decoder's shift-register implementation). `generator` lists the coefficients of the
/// generator polynomial, highest power first. ISO 11898-1 presets the CRC register to 1 in
/// its most significant bit; in long division that is one extra 1 at the very front.
pub fn reference_crc_fd(message_bits: &[u8], generator: &[u8]) -> u64 {
    let width = generator.len() - 1;
    let mut work = message_bits.to_vec();
    work.extend(std::iter::repeat_n(0u8, width));
    work[0] ^= 1;
    for i in 0..message_bits.len() {
        if work[i] == 1 {
            for (j, g) in generator.iter().enumerate() {
                work[i + j] ^= g;
            }
        }
    }
    work[message_bits.len()..]
        .iter()
        .fold(0u64, |crc, &bit| (crc << 1) | u64::from(bit))
}

/// The bits of a CAN FD CRC field as transmitted: the stuff count (Gray coded), its even
/// parity bit and the CRC, with a fixed stuff bit (the inverse of the bit before it) in
/// front of every group of four bits.
pub fn can_fd_crc_field_bits(last_bit_before: u8, stuff_count: u8, crc: u64, crc_bits: u32) -> Vec<u8> {
    let gray = stuff_count ^ (stuff_count >> 1);
    let mut payload: Vec<u8> = (0..3).rev().map(|i| (gray >> i) & 1).collect();
    payload.push(payload.iter().sum::<u8>() % 2);
    payload.extend((0..crc_bits).rev().map(|i| ((crc >> i) & 1) as u8));

    let mut previous = last_bit_before;
    let mut field = Vec::new();
    for (i, bit) in payload.into_iter().enumerate() {
        if i % 4 == 0 {
            field.push(previous ^ 1);
        }
        field.push(bit);
        previous = bit;
    }
    field
}

/// [`can_fd_crc_field_bits`] packed into a number, first bit most significant (the form in
/// which libsigrokdecode reports the field).
pub fn can_fd_crc_field(last_bit_before: u8, stuff_count: u8, crc: u64, crc_bits: u32) -> u64 {
    can_fd_crc_field_bits(last_bit_before, stuff_count, crc, crc_bits)
        .into_iter()
        .fold(0u64, |field, bit| (field << 1) | u64::from(bit))
}

/// What an ISO CAN FD data frame with given contents looks like on the wire, up to the end
/// of its CRC field.
pub struct CanFdReference {
    /// SOF to the last bit of the data field, dynamic stuff bits included.
    pub stuffed: Vec<u8>,
    /// Index of the BRS bit in `stuffed`.
    pub brs_index: usize,
    /// Number of dynamic stuff bits.
    pub stuff_bits: usize,
    pub crc: u64,
    pub crc_bits: u32,
    /// The CRC field as transmitted (see [`can_fd_crc_field_bits`]).
    pub crc_field_bits: Vec<u8>,
    /// The same, packed (see [`can_fd_crc_field`]).
    pub crc_field: u64,
}

/// Deliberate faults for [`can_fd_reference_bits_with`]. In both cases the CRC is computed
/// over the faulty value, so that the fault is the only thing wrong with the frame.
#[derive(Default, Clone, Copy)]
pub struct CanFdFaults {
    /// Transmit this stuff count instead of the real one.
    pub stuff_count: Option<u8>,
    /// Transmit the stuff count's parity bit inverted.
    pub wrong_parity: bool,
}

/// Build a CAN FD frame from its contents, from the standard alone. `data` must have the
/// length `dlc` stands for.
pub fn can_fd_reference_bits(id: u32, ext: bool, brs: bool, esi: bool, dlc: u8, data: &[u8]) -> CanFdReference {
    can_fd_reference_bits_with(id, ext, brs, esi, dlc, data, CanFdFaults::default())
}

/// [`can_fd_reference_bits`] with deliberate faults in the stuff count.
pub fn can_fd_reference_bits_with(
    id: u32,
    ext: bool,
    brs: bool,
    esi: bool,
    dlc: u8,
    data: &[u8],
    faults: CanFdFaults,
) -> CanFdReference {
    let field = |value: u32, width: u32| (0..width).rev().map(move |i| ((value >> i) & 1) as u8);
    let mut bits = vec![0u8]; // SOF
    if ext {
        bits.extend(field(id >> 18, 11));
        bits.extend([1, 1]); // SRR, IDE
        bits.extend(field(id, 18));
        bits.push(0); // RRS
    } else {
        bits.extend(field(id, 11));
        bits.extend([0, 0]); // RRS, IDE
    }
    bits.extend([1, 0]); // FDF, res
    let brs_position = bits.len();
    bits.extend([u8::from(brs), u8::from(esi)]);
    bits.extend(field(u32::from(dlc), 4));
    for byte in data {
        bits.extend(field(u32::from(*byte), 8));
    }

    // Dynamic bit stuffing from SOF to the end of the data field. A five-bit run at the very
    // end gets no stuff bit: the first fixed stuff bit of the CRC field follows instead.
    let mut stuffed = Vec::new();
    let mut stuff_bits = 0usize;
    let mut brs_index = 0;
    let (mut run_bit, mut run_len) = (2u8, 0u8);
    for (i, &bit) in bits.iter().enumerate() {
        if i == brs_position {
            brs_index = stuffed.len();
        }
        stuffed.push(bit);
        if bit == run_bit {
            run_len += 1;
        } else {
            run_bit = bit;
            run_len = 1;
        }
        if run_len == 5 && i + 1 < bits.len() {
            run_bit ^= 1;
            run_len = 1;
            stuffed.push(run_bit);
            stuff_bits += 1;
        }
    }

    // The CRC covers the stuffed bit stream plus the stuff count and its parity.
    let stuff_count = faults.stuff_count.unwrap_or((stuff_bits % 8) as u8);
    let gray = stuff_count ^ (stuff_count >> 1);
    let mut crc_input = stuffed.clone();
    let count_bits: Vec<u8> = (0..3).rev().map(|i| (gray >> i) & 1).collect();
    crc_input.extend(&count_bits);
    crc_input.push((count_bits.iter().sum::<u8>() + u8::from(faults.wrong_parity)) % 2);
    let (crc, crc_bits) = if data.len() <= 16 {
        (reference_crc_fd(&crc_input, &CAN_FD_CRC17_GENERATOR), 17)
    } else {
        (reference_crc_fd(&crc_input, &CAN_FD_CRC21_GENERATOR), 21)
    };
    let last_bit = *stuffed.last().unwrap();
    let mut crc_field_bits = can_fd_crc_field_bits(last_bit, stuff_count, crc, crc_bits);
    if faults.wrong_parity {
        // Field layout: fixed stuff bit, three count bits, parity, fixed stuff bit, ...
        crc_field_bits[4] ^= 1;
        crc_field_bits[5] = crc_field_bits[4] ^ 1;
    }
    CanFdReference {
        crc_field: crc_field_bits.iter().fold(0u64, |field, bit| (field << 1) | u64::from(*bit)),
        crc_field_bits,
        stuffed,
        brs_index,
        stuff_bits,
        crc,
        crc_bits,
    }
}
