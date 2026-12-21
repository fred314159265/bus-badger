use crate::capture::CaptureStore;
use crate::error::{CoreError, Result};
use crate::types::ChannelInfo;
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufWriter, Read, Write};
use std::path::Path;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

const SR_CHUNK_SAMPLES: usize = 65_536;
const BUS_BADGER_SESSION_MEMBER: &str = "bus-badger-session.json";

/// Save a `CaptureStore` as a sigrok `.sr` ZIP v2 archive compatible with PulseView and `sigrok-cli`.
pub fn save_sr(store: &CaptureStore, path: impl AsRef<Path>) -> Result<()> {
    save_sr_with_session(store, path, None)
}

/// Save a sigrok `.sr` ZIP v2 archive with an optional `bus-badger-session.json` sidecar member
/// storing Bus Badger UI/decoder/HLA/marker state (remains 100% compatible with PulseView & `sigrok-cli`).
pub fn save_sr_with_session(
    store: &CaptureStore,
    path: impl AsRef<Path>,
    session_json: Option<&str>,
) -> Result<()> {
    let file = File::create(path)?;
    save_sr_with_session_to_writer(store, file, session_json)
}

/// Save a sigrok `.sr` ZIP v2 archive (with optional Bus Badger session sidecar) to any
/// seekable writer, e.g. a file or an in-memory cursor.
pub fn save_sr_with_session_to_writer<W: Write + std::io::Seek>(
    store: &CaptureStore,
    writer: W,
    session_json: Option<&str>,
) -> Result<()> {
    let mut zip = ZipWriter::new(writer);
    let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);

    // 1. version file
    zip.start_file("version", opts)?;
    zip.write_all(b"2")?;

    // 2. metadata INI
    let unitsize = store.num_channels().div_ceil(8).max(1);
    let mut meta = String::new();
    meta.push_str("[global]\n");
    meta.push_str("sigrok version=0.5.2\n\n");
    meta.push_str("[device 1]\n");
    meta.push_str("capturefile=logic-1\n");
    meta.push_str(&format!("total probes={}\n", store.num_channels()));
    meta.push_str(&format!("samplerate={}\n", format_sr_samplerate(store.sample_rate())));
    meta.push_str(&format!("unitsize={unitsize}\n"));
    for ch in store.channels() {
        meta.push_str(&format!("probe{}={}\n", ch.index + 1, ch.name));
    }
    zip.start_file("metadata", opts)?;
    zip.write_all(meta.as_bytes())?;

    // 3. chunked logic data files (`logic-1-1`, `logic-1-2`, ...)
    let total = store.sample_count() as usize;
    let mut chunk_idx = 1usize;
    let mut offset = 0usize;
    let mut buf = Vec::with_capacity(SR_CHUNK_SAMPLES * unitsize);

    while offset < total {
        let count = (total - offset).min(SR_CHUNK_SAMPLES);
        buf.clear();
        for i in 0..count {
            let mask = store.sample_mask_at((offset + i) as u64);
            let bytes = mask.to_le_bytes();
            buf.extend_from_slice(&bytes[..unitsize]);
        }
        zip.start_file(format!("logic-1-{chunk_idx}"), opts)?;
        zip.write_all(&buf)?;
        offset += count;
        chunk_idx += 1;
    }

    // Ensure at least one empty logic file if capture has 0 samples.
    if total == 0 {
        zip.start_file("logic-1-1", opts)?;
    }

    // 4. Optional Bus Badger session metadata sidecar (ignored by PulseView / sigrok-cli).
    if let Some(json) = session_json {
        zip.start_file(BUS_BADGER_SESSION_MEMBER, opts)?;
        zip.write_all(json.as_bytes())?;
    }

    zip.finish()?;
    Ok(())
}

/// Save a sigrok `.sr` ZIP v2 archive (with optional Bus Badger session sidecar) to memory.
pub fn save_sr_bytes_with_session(
    store: &CaptureStore,
    session_json: Option<&str>,
) -> Result<Vec<u8>> {
    let mut cursor = std::io::Cursor::new(Vec::new());
    save_sr_with_session_to_writer(store, &mut cursor, session_json)?;
    Ok(cursor.into_inner())
}

/// Progress snapshot emitted while loading a sigrok `.sr` archive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct SrLoadProgress {
    pub phase: &'static str,
    pub chunks_done: usize,
    pub chunks_total: usize,
    pub bytes_processed: u64,
    pub total_bytes: u64,
    pub percent: u8,
}

/// Load a sigrok `.sr` ZIP v2 archive into a `CaptureStore`.
pub fn load_sr(path: impl AsRef<Path>) -> Result<CaptureStore> {
    load_sr_with_session(path).map(|(store, _)| store)
}

/// Load a sigrok `.sr` ZIP v2 archive along with any embedded `bus-badger-session.json` sidecar.
pub fn load_sr_with_session(path: impl AsRef<Path>) -> Result<(CaptureStore, Option<String>)> {
    load_sr_with_session_progress(path, |_| {})
}

/// Load a sigrok `.sr` ZIP v2 archive with chunk-level progress callbacks (0..=80% covers reading/decompression).
pub fn load_sr_with_session_progress<F: FnMut(SrLoadProgress)>(
    path: impl AsRef<Path>,
    on_progress: F,
) -> Result<(CaptureStore, Option<String>)> {
    let file = File::open(path)?;
    load_sr_with_session_from_reader_progress(file, on_progress)
}

/// Load a sigrok `.sr` ZIP v2 archive from in-memory bytes along with any embedded session sidecar.
pub fn load_sr_bytes_with_session(bytes: &[u8]) -> Result<(CaptureStore, Option<String>)> {
    load_sr_bytes_with_session_progress(bytes, |_| {})
}

/// Load a sigrok `.sr` ZIP v2 archive from in-memory bytes with chunk-level progress callbacks.
pub fn load_sr_bytes_with_session_progress<F: FnMut(SrLoadProgress)>(
    bytes: &[u8],
    on_progress: F,
) -> Result<(CaptureStore, Option<String>)> {
    load_sr_with_session_from_reader_progress(std::io::Cursor::new(bytes), on_progress)
}

fn parse_probe_key_number(key_lower: &str) -> Option<usize> {
    let rest = key_lower
        .strip_prefix("probe")
        .or_else(|| key_lower.strip_prefix("channel"))?;
    rest.trim().parse::<usize>().ok()
}

fn load_sr_with_session_from_reader_progress<R: Read + std::io::Seek, F: FnMut(SrLoadProgress)>(
    reader: R,
    mut on_progress: F,
) -> Result<(CaptureStore, Option<String>)> {
    let mut archive = ZipArchive::new(reader)?;

    // Read metadata
    let mut meta_str = String::new();
    archive
        .by_name("metadata")
        .map_err(|_| CoreError::InvalidSrArchive("missing metadata file".into()))?
        .read_to_string(&mut meta_str)?;

    let mut capturefile = String::from("logic-1");
    let mut total_probes: Option<usize> = None;
    let mut sample_rate: Option<u64> = None;
    let mut unitsize: Option<usize> = None;
    let mut raw_probe_names: BTreeMap<usize, String> = BTreeMap::new();

    for raw_line in meta_str.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('[') || line.starts_with('#') || line.starts_with(';')
        {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            let key = k.trim();
            let key_lower = key.to_ascii_lowercase();
            let val = v.trim();
            match key_lower.as_str() {
                "capturefile" if !val.is_empty() => capturefile = val.to_string(),
                "total probes" => {
                    total_probes = val.parse::<usize>().ok();
                }
                "samplerate" => {
                    sample_rate = parse_sr_samplerate(val);
                }
                "unitsize" => {
                    unitsize = val.parse::<usize>().ok();
                }
                _ => {
                    if let Some(n) = parse_probe_key_number(&key_lower) {
                        if !val.is_empty() {
                            raw_probe_names.insert(n, val.to_string());
                        }
                    }
                }
            }
        }
    }

    // Standard sigrok .sr archives use 1-based keys (`probe1` = bit 0).
    // If an archive explicitly starts at `probe0`, treat keys as 0-based.
    let zero_based = raw_probe_names.contains_key(&0);
    let mut probe_names: BTreeMap<usize, String> = BTreeMap::new();
    for (n, name) in raw_probe_names {
        let idx = if zero_based { n } else { n.saturating_sub(1) };
        probe_names.insert(idx, name);
    }

    let rate = sample_rate.unwrap_or(1_000_000);
    let num_channels = total_probes
        .or_else(|| probe_names.keys().next_back().map(|&idx| idx + 1))
        .or_else(|| unitsize.map(|u| u * 8))
        .ok_or_else(|| CoreError::InvalidSrArchive("could not determine channel count".into()))?;
    let unit_bytes = unitsize.unwrap_or_else(|| num_channels.div_ceil(8).max(1));
    if unit_bytes == 0 || unit_bytes > 8 {
        return Err(CoreError::InvalidSrArchive(format!(
            "unsupported unitsize {unit_bytes} (supported: 1..=8)"
        )));
    }

    let channels: Vec<ChannelInfo> = (0..num_channels)
        .map(|i| {
            let name = probe_names
                .get(&i)
                .cloned()
                .unwrap_or_else(|| format!("D{i}"));
            ChannelInfo::new(i, name)
        })
        .collect();

    let mut store = CaptureStore::new(rate, channels)?;

    // Gather logic chunks: either `logic-1-1`, `logic-1-2`, ... or single `logic-1`.
    let prefix = format!("{capturefile}-");
    let mut chunk_entries: Vec<(usize, usize, u64)> = Vec::new();
    let mut single_entry: Option<(usize, u64)> = None;

    for i in 0..archive.len() {
        let entry = archive.by_index_raw(i)?;
        let name = entry.name().to_string();
        let uncompressed_size = entry.size();
        if name == capturefile {
            single_entry = Some((i, uncompressed_size));
        } else if let Some(rest) = name.strip_prefix(&prefix) {
            if let Ok(num) = rest.parse::<usize>() {
                chunk_entries.push((num, i, uncompressed_size));
            }
        }
    }
    chunk_entries.sort_by_key(|(num, _, _)| *num);

    let ordered_indices: Vec<(usize, u64)> = if !chunk_entries.is_empty() {
        chunk_entries
            .into_iter()
            .map(|(_, idx, sz)| (idx, sz))
            .collect()
    } else if let Some(single) = single_entry {
        vec![single]
    } else {
        Vec::new()
    };

    let total_uncompressed_bytes: u64 = ordered_indices.iter().map(|(_, sz)| *sz).sum();
    let chunks_total = ordered_indices.len();
    on_progress(SrLoadProgress {
        phase: "reading",
        chunks_done: 0,
        chunks_total,
        bytes_processed: 0,
        total_bytes: total_uncompressed_bytes,
        percent: 2,
    });
    store.reserve_samples(total_uncompressed_bytes / unit_bytes as u64);

    let max_chunk_bytes = ordered_indices
        .iter()
        .map(|(_, sz)| *sz as usize)
        .max()
        .unwrap_or(0)
        .min(16 * 1024 * 1024);
    let mut raw = Vec::with_capacity(max_chunk_bytes);
    let mut bytes_processed = 0u64;
    let mut last_reported_pct = 2u8;

    for (idx, (entry_idx, _)) in ordered_indices.into_iter().enumerate() {
        raw.clear();
        archive.by_index(entry_idx)?.read_to_end(&mut raw)?;
        store.push_interleaved_bytes(&raw, unit_bytes);
        bytes_processed = bytes_processed.saturating_add(raw.len() as u64);
        let chunks_done = idx + 1;
        let pct = if total_uncompressed_bytes > 0 {
            2 + (((bytes_processed.min(total_uncompressed_bytes) as u128) * 78)
                / (total_uncompressed_bytes as u128)) as u8
        } else {
            2 + ((chunks_done * 78) / chunks_total.max(1)) as u8
        };
        if pct > last_reported_pct || chunks_done == 1 || chunks_done == chunks_total {
            last_reported_pct = pct;
            on_progress(SrLoadProgress {
                phase: "decompressing",
                chunks_done,
                chunks_total,
                bytes_processed,
                total_bytes: total_uncompressed_bytes,
                percent: pct.min(80),
            });
        }
    }

    let session_json = match archive.by_name(BUS_BADGER_SESSION_MEMBER) {
        Ok(mut f) => {
            let mut s = String::new();
            f.read_to_string(&mut s)?;
            Some(s)
        }
        Err(_) => None,
    };

    Ok((store, session_json))
}

/// Export a `CaptureStore` to standard IEEE 1364 VCD (Value Change Dump) format.
pub fn export_vcd(store: &CaptureStore, path: impl AsRef<Path>) -> Result<()> {
    let file = File::create(path)?;
    let mut w = BufWriter::new(file);

    // Compute integer timescale in picoseconds or nanoseconds.
    let (ts_num, ts_unit, step_ticks) = if 1_000_000_000 % store.sample_rate() == 0 {
        (1_000_000_000 / store.sample_rate(), "ns", 1u64)
    } else if 1_000_000_000_000 % store.sample_rate() == 0 {
        (1_000_000_000_000 / store.sample_rate(), "ps", 1u64)
    } else {
        let ps = (1_000_000_000_000.0 / store.sample_rate() as f64)
            .round()
            .max(1.0) as u64;
        (1, "ps", ps)
    };

    writeln!(w, "$version Bus Badger $end")?;
    writeln!(w, "$timescale {ts_num}{ts_unit} $end")?;
    writeln!(w, "$scope module logic $end")?;
    let ids: Vec<String> = (0..store.num_channels()).map(vcd_id).collect();
    for (i, ch) in store.channels().iter().enumerate() {
        let safe_name: String = ch
            .name
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || c == '_' { c } else { '_' })
            .collect();
        writeln!(w, "$var wire 1 {} {} $end", ids[i], safe_name)?;
    }
    writeln!(w, "$upscope $end")?;
    writeln!(w, "$enddefinitions $end")?;

    if store.sample_count() == 0 {
        w.flush()?;
        return Ok(());
    }

    writeln!(w, "#0")?;
    writeln!(w, "$dumpvars")?;
    let mut prev_mask = store.sample_mask_at(0);
    for (i, id) in ids.iter().enumerate() {
        let bit = (prev_mask >> i) & 1;
        writeln!(w, "{bit}{id}")?;
    }
    writeln!(w, "$end")?;

    for s in 1..store.sample_count() {
        let mask = store.sample_mask_at(s);
        let diff = mask ^ prev_mask;
        if diff != 0 {
            writeln!(w, "#{}", s * step_ticks)?;
            let mut d = diff;
            while d != 0 {
                let ch = d.trailing_zeros() as usize;
                if ch < ids.len() {
                    let bit = (mask >> ch) & 1;
                    writeln!(w, "{bit}{}", ids[ch])?;
                }
                d &= d - 1;
            }
            prev_mask = mask;
        }
    }

    w.flush()?;
    Ok(())
}

/// Export a `CaptureStore` to CSV with sample index, time in seconds, and per-channel columns.
pub fn export_csv(store: &CaptureStore, path: impl AsRef<Path>) -> Result<()> {
    let file = File::create(path)?;
    let mut w = BufWriter::new(file);

    write!(w, "sample,time_s")?;
    for ch in store.channels() {
        write!(w, ",{}", ch.name)?;
    }
    writeln!(w)?;

    let dt = 1.0 / store.sample_rate() as f64;
    let n_ch = store.num_channels();
    for s in 0..store.sample_count() {
        let mask = store.sample_mask_at(s);
        write!(w, "{s},{:.9}", s as f64 * dt)?;
        for ch in 0..n_ch {
            write!(w, ",{}", (mask >> ch) & 1)?;
        }
        writeln!(w)?;
    }
    w.flush()?;
    Ok(())
}

fn vcd_id(mut idx: usize) -> String {
    // Printable ASCII 33 ('!') ..= 126 ('~') => 94 symbols.
    let mut s = String::new();
    loop {
        s.push((33 + (idx % 94)) as u8 as char);
        if idx < 94 {
            break;
        }
        idx = idx / 94 - 1;
    }
    s
}

pub fn format_sr_samplerate(rate: u64) -> String {
    if rate >= 1_000_000_000 && rate.is_multiple_of(1_000_000_000) {
        format!("{} GHz", rate / 1_000_000_000)
    } else if rate >= 1_000_000 && rate.is_multiple_of(1_000_000) {
        format!("{} MHz", rate / 1_000_000)
    } else if rate >= 1_000 && rate.is_multiple_of(1_000) {
        format!("{} kHz", rate / 1_000)
    } else {
        format!("{rate} Hz")
    }
}

pub fn parse_sr_samplerate(raw: &str) -> Option<u64> {
    let s = raw.trim();
    let lower = s.to_ascii_lowercase();
    let (num_str, mult) = if let Some(n) = lower.strip_suffix("ghz") {
        (n.trim(), 1_000_000_000.0)
    } else if let Some(n) = lower.strip_suffix("mhz") {
        (n.trim(), 1_000_000.0)
    } else if let Some(n) = lower.strip_suffix("khz") {
        (n.trim(), 1_000.0)
    } else if let Some(n) = lower.strip_suffix("hz") {
        (n.trim(), 1.0)
    } else {
        (lower.as_str(), 1.0)
    };
    let val: f64 = num_str.parse().ok()?;
    let hz = (val * mult).round();
    if hz >= 1.0 {
        Some(hz as u64)
    } else {
        None
    }
}
