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
