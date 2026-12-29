//! Every built-in decoder declares the frame types it can emit
//! (`ProtocolDecoder::frame_types`); clients such as the MCP server's `list_decoders` hand
//! that list to their users. This test keeps the declarations honest in both directions:
//!
//!  * a decoder must never emit a frame type it does not declare, and
//!  * a declared frame type must really occur (a stale entry is as misleading as a missing
//!    one).
//!
//! Nothing here is a list of frame types: the decoders are run over the real captures of
//! the golden corpus (as their own protocol and as every other protocol, on rotated
//! channels and with every declared option choice) and over pseudo-random signals, and
//! whatever they emit is compared with what they declare.

mod common;

use bus_badger_core::CaptureStore;
use bus_badger_decoders::{default_registry, DecodeRequest, DecoderMeta, DecoderRegistry};
use common::{fixtures_dir, golden_names, load_capture, load_golden, request_for};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

/// Cross-protocol decodes look at this many samples of a capture at most.
const CROSS_DECODE_SAMPLES: u64 = 150_000;

struct Observed {
    registry: DecoderRegistry,
    /// decoder id -> frame types seen.
    seen: BTreeMap<String, BTreeSet<String>>,
    /// "decoder: `type`" -> the first decode that emitted it without it being declared.
    undeclared: BTreeMap<String, String>,
    decodes: usize,
}

impl Observed {
    fn new() -> Self {
        Self {
            registry: default_registry(),
            seen: BTreeMap::new(),
            undeclared: BTreeMap::new(),
            decodes: 0,
        }
    }

    /// Decode and record the frame types. A request the decoder rejects (a missing sample
    /// rate, an option value outside its range) emits nothing and is not an error here.
    fn decode(&mut self, decoder: &str, capture: &CaptureStore, request: &DecodeRequest, origin: &str) {
        let Ok(frames) = self.registry.decode(decoder, capture, request) else {
            return;
        };
        self.decodes += 1;
        let declared = self.registry.frame_types(decoder).expect("registered decoder");
        let seen = self.seen.entry(decoder.to_string()).or_default();
        for frame in frames {
            if !declared.contains(&frame.frame_type.as_str()) {
                self.undeclared
                    .entry(format!("{decoder}: `{}`", frame.frame_type))
                    .or_insert_with(|| origin.to_string());
            }
            seen.insert(frame.frame_type);
        }
    }
}

/// The request variants tried for one decoder on one capture: the defaults, each declared
/// choice of each option on its own, and an option the decoder does not know.
fn option_variants(meta: &DecoderMeta) -> Vec<Vec<(String, Value)>> {
    let mut variants = vec![vec![], vec![("no_such_option".to_string(), json!(1))]];
    for option in &meta.options {
        for choice in &option.choices {
            if *choice != option.default {
                variants.push(vec![(option.id.clone(), choice.clone())]);
            }
        }
    }
    variants
}

/// Map the decoder's channels onto consecutive capture channels starting at `first`.
fn request_on(meta: &DecoderMeta, capture: &CaptureStore, first: usize, options: &[(String, Value)]) -> DecodeRequest {
    let channel_count = capture.channels().len().max(1);
    let mut request = DecodeRequest::new();
    for (i, channel) in meta.channels.iter().enumerate() {
        request = request.with_channel(channel.id.clone(), (first + i) % channel_count);
    }
    for (id, value) in options {
        request = request.with_option(id.clone(), value.clone());
    }
    let end = capture.sample_count().min(CROSS_DECODE_SAMPLES);
    request.with_range(Some(0), Some(end))
}

/// Eight channels of pseudo-random signals with different run lengths, so that every
/// decoder finds something that looks like traffic and something that breaks its rules.
fn noise_capture(seed: u32, sample_rate: u64) -> CaptureStore {
    const SAMPLES: usize = 120_000;
    let mut state = seed | 1;
    let mut next = move || {
        // xorshift32
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        state
    };
    let mut level = 0u8;
    // Channel c holds its level for a random number of samples up to `max_run[c]`.
    let max_run = [2u32, 4, 9, 20, 45, 110, 400, 3000];
    let mut remaining = [0u32; 8];
    let mut data = Vec::with_capacity(SAMPLES);
    for _ in 0..SAMPLES {
        for c in 0..8 {
            if remaining[c] == 0 {
                level ^= 1 << c;
                remaining[c] = 1 + next() % max_run[c];
            }
            remaining[c] -= 1;
        }
        data.push(level);
    }
    let mut store = CaptureStore::with_default_channels(sample_rate, 8).unwrap();
    store.push_interleaved_bytes(&data, 1);
    store
}

fn fixture_captures() -> Vec<String> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(fixtures_dir()).unwrap() {
        let dir = entry.unwrap().path();
        if !dir.is_dir() {
            continue;
        }
        for file in std::fs::read_dir(&dir).unwrap() {
            let path = file.unwrap().path();
            if path.extension().is_some_and(|x| x == "sr") {
                let relative = path.strip_prefix(fixtures_dir()).unwrap();
                found.push(relative.to_string_lossy().into_owned());
            }
        }
    }
    found.sort();
    assert!(found.len() >= 30, "expected the fixture corpus, found {found:?}");
    found
}

#[test]
fn decoders_emit_exactly_the_frame_types_they_declare() {
    let mut observed = Observed::new();
    let metas = observed.registry.list();

    // Every decoder declares something, without repeats, and always the shared warning.
    for meta in &metas {
        let declared = observed.registry.frame_types(&meta.id).unwrap();
        assert!(!declared.is_empty(), "{} declares no frame types", meta.id);
        let unique: BTreeSet<_> = declared.iter().collect();
        assert_eq!(unique.len(), declared.len(), "{} declares a frame type twice", meta.id);
        assert!(declared.contains(&"unknown_option"), "{}", meta.id);
    }
    assert_eq!(observed.registry.frame_types("no_such_decoder"), None);

    // 1. The real captures, decoded as the protocol they carry (whole capture).
    for name in golden_names() {
        let golden = load_golden(&name);
        let capture = load_capture(&golden.capture);
        observed.decode(&golden.decoder, &capture, &request_for(&golden), &format!("golden {name}"));
    }

    // 2. The real captures decoded as every protocol: default options on four channel
    //    rotations, and every option choice on the first.
    for relative in fixture_captures() {
        let capture = load_capture(&relative);
        for meta in &metas {
            for first in 0..capture.channels().len().min(4) {
                let variants = if first == 0 { option_variants(meta) } else { vec![vec![]] };
                for options in variants {
                    let request = request_on(meta, &capture, first, &options);
                    observed.decode(&meta.id, &capture, &request, &format!("{relative} from D{first} {options:?}"));
                }
            }
        }
    }

    // 3. Pseudo-random signals at two sample rates, every option choice, every rotation.
    for (seed, sample_rate) in [(0x1234_5678u32, 1_000_000u64), (0x9E37_79B9, 16_000_000)] {
        let capture = noise_capture(seed, sample_rate);
        for meta in &metas {
            for first in 0..8 {
                for options in option_variants(meta) {
                    let request = request_on(meta, &capture, first, &options);
                    observed.decode(&meta.id, &capture, &request, &format!("noise {seed:#x} from D{first} {options:?}"));
                }
            }
        }
    }

    // SWD-to-Dormant, sent least significant bit first.
    let mut mode = CaptureStore::with_default_channels(1_000_000, 2).unwrap();
    for i in 0..16 {
        let bit = ((0xe3bcu16 >> i) as u8 & 1) << 1;
        mode.push_interleaved_bytes(&[bit,bit,bit|1,bit|1],1);
    }
    let swd = DecodeRequest::new().with_channel("swclk",0).with_channel("swdio",1);
    observed.decode("swd", &mode, &swd, "dormant entry");

    // A filtered pulse on an otherwise idle bus has no byte to attach to.
    let mut idle = CaptureStore::with_default_channels(1_000_000, 2).unwrap();
    idle.push_interleaved_bytes(&[3, 3, 1, 3, 3], 1);
    let filter = DecodeRequest::new().with_channel("scl", 0).with_channel("sda", 1)
        .with_option("glitch_filter_ns", json!(2000));
    observed.decode("i2c", &idle, &filter, "idle glitch");

    // 4. An overload frame, which no capture in the corpus contains and random signals do
    //    not produce: a real CAN capture with six dominant bits written over the start of
    //    the intermission that follows its first frame.
    {
        let golden = load_golden("can_mcp2515_125k_std_id222_5bytes");
        let mut capture = load_capture(&golden.capture);
        let request = request_for(&golden);
        let frames = observed.registry.decode("can", &capture, &request).unwrap();
        let first = frames.iter().find(|f| f.frame_type == "can_frame").expect("a CAN frame");
        let bit = capture.sample_rate() / 125_000;
        let flag_start = first.end_sample;
        capture
            .fill_range(golden.channels["rx"], flag_start, flag_start + 6 * bit, false)
            .unwrap();
        observed.decode("can", &capture, &request, "real capture with an overload flag written in");
    }

    assert!(
        observed.undeclared.is_empty(),
        "frame types emitted but missing from `ProtocolDecoder::frame_types`:\n  {}",
        observed
            .undeclared
            .iter()
            .map(|(what, origin)| format!("{what} (first seen in {origin})"))
            .collect::<Vec<_>>()
            .join("\n  ")
    );

    // The converse: everything declared was produced by at least one of the decodes above.
    let mut never_seen = Vec::new();
    for meta in &metas {
        let seen = observed.seen.get(&meta.id).cloned().unwrap_or_default();
        for declared in observed.registry.frame_types(&meta.id).unwrap() {
            if !seen.contains(*declared) {
                never_seen.push(format!("{}: `{declared}`", meta.id));
            }
        }
    }
    assert!(
        never_seen.is_empty(),
        "frame types declared but never emitted in {} decodes (stale declaration, or this \
         test needs an input that provokes them):\n  {}",
        observed.decodes,
        never_seen.join("\n  ")
    );
}
