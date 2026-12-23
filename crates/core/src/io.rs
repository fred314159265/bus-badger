use crate::block_reader::BlockReader;
use crate::capture::{transpose_8x8, CaptureStore};
use crate::error::{CoreError, Result};
use crate::types::ChannelInfo;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

const SR_CHUNK_SAMPLES: usize = 65_536;
const BUS_BADGER_SESSION_MEMBER: &str = "bus-badger-session.json";
/// Text exports flush to the file whenever their buffer reaches this size.
const TEXT_FLUSH_BYTES: usize = 256 * 1024;

static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Write `path` through a temporary sibling that replaces it only on success, so a failed save or
/// export neither leaves a truncated file behind nor destroys an existing one.
fn write_replacing(path: &Path, write: impl FnOnce(&mut File) -> Result<()>) -> Result<()> {
    let existing = fs::metadata(path).ok();
    // Follow symlinks to the real file so the link itself survives the rename.
    let target = match &existing {
        Some(meta) if !meta.is_file() => return write(&mut File::create(path)?),
        Some(_) => fs::canonicalize(path)?,
        None => path.to_path_buf(),
    };
    let Some(name) = target.file_name() else {
        return write(&mut File::create(path)?);
    };
    let mut tmp_name = OsString::from(".");
    tmp_name.push(name);
    tmp_name.push(format!(
        ".{}.{}.tmp",
        std::process::id(),
        TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let tmp = target.with_file_name(tmp_name);
    let Ok(mut file) = OpenOptions::new().write(true).create_new(true).open(&tmp) else {
        // E.g. a writable file in a read-only directory: fall back to writing in place.
        return write(&mut File::create(path)?);
    };
    let result = write(&mut file).and_then(|()| {
        if let Some(meta) = existing {
            file.set_permissions(meta.permissions())?;
        }
        drop(file);
        Ok(fs::rename(&tmp, &target)?)
    });
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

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
    write_replacing(path.as_ref(), |file| {
        save_sr_with_session_to_writer(store, file, session_json)
    })
}

/// Save a sigrok `.sr` ZIP v2 archive (with optional Bus Badger session sidecar) to any
/// seekable writer, e.g. a file or an in-memory cursor.
pub fn save_sr_with_session_to_writer<W: Write + std::io::Seek>(
    store: &CaptureStore,
    writer: W,
    session_json: Option<&str>,
) -> Result<()> {
    if store.num_channels() > 64 {
        return Err(CoreError::InvalidConfig(format!(
            "cannot save {} channels to .sr (maximum 64)",
            store.num_channels()
        )));
    }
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
        meta.push_str(&format!("probe{}={}\n", ch.index + 1, ini_value(&ch.name)));
    }
    zip.start_file("metadata", opts)?;
    zip.write_all(meta.as_bytes())?;

    // 3. chunked logic data files (`logic-1-1`, `logic-1-2`, ...)
    let total = store.sample_count() as usize;
    let mut chunk_idx = 1usize;
    let mut offset = 0usize;
    let mut buf = Vec::with_capacity(SR_CHUNK_SAMPLES * unitsize);
    let mut reader = BlockReader::new(store.planes());
    let mut words = vec![0u64; store.num_channels()];

    while offset < total {
        let count = (total - offset).min(SR_CHUNK_SAMPLES);
        buf.clear();
        for start in (0..count).step_by(64) {
            reader.read((offset + start) / 64, &mut words)?;
            push_interleaved_block(&words, unitsize, (count - start).min(64), &mut buf);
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

/// Make a string safe as a single-line INI value.
fn ini_value(s: &str) -> String {
    s.replace(|c: char| c.is_control(), " ")
}

/// Append `count` (`<= 64`) samples of one planar block as interleaved sigrok sample units.
#[inline]
fn push_interleaved_block(words: &[u64], unitsize: usize, count: usize, out: &mut Vec<u8>) {
    let mut block = [0u8; 64 * 8];
    for (byte_idx, group) in words.chunks(8).enumerate() {
        if group.iter().all(|&w| w == 0) {
            continue;
        }
        for g in 0..8 {
            let mut bits = 0u64;
            for (ch, &w) in group.iter().enumerate() {
                bits |= ((w >> (g * 8)) & 0xFF) << (ch * 8);
            }
            for (i, byte) in transpose_8x8(bits).to_le_bytes().into_iter().enumerate() {
                block[(g * 8 + i) * unitsize + byte_idx] = byte;
            }
        }
    }
    out.extend_from_slice(&block[..count * unitsize]);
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

/// Text output buffer with allocation-free integer formatting.
struct TextWriter<W: Write> {
    out: W,
    buf: Vec<u8>,
}

impl<W: Write> TextWriter<W> {
    fn new(out: W) -> Self {
        Self {
            out,
            buf: Vec::with_capacity(TEXT_FLUSH_BYTES + 4096),
        }
    }

    #[inline]
    fn push_u64(&mut self, mut v: u64) {
        let mut digits = [0u8; 20];
        let mut i = digits.len();
        loop {
            i -= 1;
            digits[i] = b'0' + (v % 10) as u8;
            v /= 10;
            if v == 0 {
                break;
            }
        }
        self.buf.extend_from_slice(&digits[i..]);
    }

    /// Append `x` exactly as `format!("{x:.9}")` would.
    #[inline]
    fn push_fixed9(&mut self, x: f64) {
        let Some(nanos) = round_to_nanos(x) else {
            self.buf.extend_from_slice(format!("{x:.9}").as_bytes());
            return;
        };
        self.push_u64(nanos / 1_000_000_000);
        self.buf.push(b'.');
        let mut frac = nanos % 1_000_000_000;
        let mut digits = [0u8; 9];
        for d in digits.iter_mut().rev() {
            *d = b'0' + (frac % 10) as u8;
            frac /= 10;
        }
        self.buf.extend_from_slice(&digits);
    }

    #[inline]
    fn flush_if_full(&mut self) -> Result<()> {
        if self.buf.len() >= TEXT_FLUSH_BYTES {
            self.out.write_all(&self.buf)?;
            self.buf.clear();
        }
        Ok(())
    }

    fn finish(mut self) -> Result<()> {
        self.out.write_all(&self.buf)?;
        Ok(self.out.flush()?)
    }
}

/// `x * 1e9` rounded to the nearest integer (ties to even) in exact arithmetic, or `None` when `x`
/// is outside the range this fast path handles.
#[inline]
fn round_to_nanos(x: f64) -> Option<u64> {
    if x == 0.0 && x.is_sign_positive() {
        return Some(0);
    }
    if !(1e-15..1e9).contains(&x) {
        return None;
    }
    // x = mantissa * 2^-shift, with 0 < shift < 128 for the range above.
    let bits = x.to_bits();
    let mantissa = (bits & ((1 << 52) - 1)) | (1 << 52);
    let shift = 1075 - (bits >> 52) as u32;
    let scaled = mantissa as u128 * 1_000_000_000;
    let quotient = (scaled >> shift) as u64;
    let remainder = scaled & ((1u128 << shift) - 1);
    let half = 1u128 << (shift - 1);
    let round_up = remainder > half || (remainder == half && quotient & 1 == 1);
    Some(quotient + u64::from(round_up))
}

/// VCD time base: the header text and the timestamp of a sample as `sample * num / den` ticks.
struct VcdTimescale {
    text: String,
    num: u128,
    den: u128,
}

impl VcdTimescale {
    /// Pick the coarsest IEEE 1364 timescale (1, 10 or 100 of a unit) that represents the sample
    /// period exactly. Periods that are not a whole number of femtoseconds use 1 ps, rounding each
    /// timestamp on its own so the error never accumulates.
    fn for_rate(rate: u64) -> Self {
        const FS_PER_SECOND: u128 = 1_000_000_000_000_000;
        let rate = rate as u128;
        if FS_PER_SECOND.is_multiple_of(rate) {
            let period_fs = FS_PER_SECOND / rate;
            let mut tick_fs = FS_PER_SECOND;
            for unit in ["s", "ms", "us", "ns", "ps", "fs"] {
                for count in [100, 10, 1] {
                    // `tick_fs` is 1 of `unit`; 100 s and 10 s are valid but never needed.
                    if period_fs.is_multiple_of(tick_fs * count) {
                        return Self {
                            text: format!("{count}{unit}"),
                            num: period_fs / (tick_fs * count),
                            den: 1,
                        };
                    }
                }
                tick_fs /= 1_000;
            }
        }
        // Above 1 THz neighbouring samples would share a picosecond.
        let (text, ticks_per_second) = if rate <= FS_PER_SECOND / 1_000 {
            ("1ps", FS_PER_SECOND / 1_000)
        } else {
            ("1fs", FS_PER_SECOND)
        };
        Self {
            text: text.into(),
            num: ticks_per_second,
            den: rate,
        }
    }

    #[inline]
    fn ticks(&self, sample: u64) -> u64 {
        if self.den == 1 {
            return sample * self.num as u64;
        }
        ((sample as u128 * self.num + self.den / 2) / self.den) as u64
    }
}

/// Export a `CaptureStore` to standard IEEE 1364 VCD (Value Change Dump) format.
pub fn export_vcd(store: &CaptureStore, path: impl AsRef<Path>) -> Result<()> {
    write_replacing(path.as_ref(), |file| write_vcd(store, file))
}

fn write_vcd(store: &CaptureStore, out: impl Write) -> Result<()> {
    let mut w = TextWriter::new(out);
    let timescale = VcdTimescale::for_rate(store.sample_rate());

    writeln!(w.buf, "$version Bus Badger $end")?;
    writeln!(w.buf, "$timescale {} $end", timescale.text)?;
    writeln!(w.buf, "$scope module logic $end")?;
    let ids: Vec<String> = (0..store.num_channels()).map(vcd_id).collect();
    for (i, ch) in store.channels().iter().enumerate() {
        let safe_name: String = ch
            .name
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || c == '_' { c } else { '_' })
            .collect();
        writeln!(w.buf, "$var wire 1 {} {} $end", ids[i], safe_name)?;
    }
    writeln!(w.buf, "$upscope $end")?;
    writeln!(w.buf, "$enddefinitions $end")?;

    let total = store.sample_count();
    if total == 0 {
        return w.finish();
    }

    let mut reader = BlockReader::new(store.planes());
    let mut words = vec![0u64; ids.len()];
    let mut diffs = vec![0u64; ids.len()];
    reader.read(0, &mut words)?;
    let mut prev_bits: Vec<u64> = words.iter().map(|w| w & 1).collect();
    writeln!(w.buf, "#0")?;
    writeln!(w.buf, "$dumpvars")?;
    for (bit, id) in prev_bits.iter().zip(&ids) {
        writeln!(w.buf, "{bit}{id}")?;
    }
    writeln!(w.buf, "$end")?;

    for word_idx in 0..total.div_ceil(64) {
        reader.read(word_idx as usize, &mut words)?;
        let base = word_idx * 64;
        let valid = u64::MAX >> (64 - (total - base).min(64));
        let mut changed = 0u64;
        for ((diff, prev), &word) in diffs.iter_mut().zip(&mut prev_bits).zip(&words) {
            *diff = (word ^ ((word << 1) | *prev)) & valid;
            *prev = word >> 63;
            changed |= *diff;
        }
        while changed != 0 {
            let bit = changed.trailing_zeros();
            w.buf.push(b'#');
            w.push_u64(timescale.ticks(base + bit as u64));
            w.buf.push(b'\n');
            for ((diff, word), id) in diffs.iter().zip(&words).zip(&ids) {
                if (diff >> bit) & 1 != 0 {
                    w.buf.push(b'0' + ((word >> bit) & 1) as u8);
                    w.buf.extend_from_slice(id.as_bytes());
                    w.buf.push(b'\n');
                }
            }
            changed &= changed - 1;
        }
        w.flush_if_full()?;
    }
    w.finish()
}

/// Export a `CaptureStore` to CSV with sample index, time in seconds, and per-channel columns.
pub fn export_csv(store: &CaptureStore, path: impl AsRef<Path>) -> Result<()> {
    export_csv_range(store, path, 0, u64::MAX)
}

/// Export only samples `[start_sample, end_sample)` (clamped to the capture) to CSV. Sample
/// indices and times stay relative to the start of the whole capture.
pub fn export_csv_range(
    store: &CaptureStore,
    path: impl AsRef<Path>,
    start_sample: u64,
    end_sample: u64,
) -> Result<()> {
    write_replacing(path.as_ref(), |file| {
        write_csv(store, file, start_sample, end_sample)
    })
}

/// Quote a CSV field if RFC 4180 requires it.
fn csv_field(s: &str) -> std::borrow::Cow<'_, str> {
    if s.contains([',', '"', '\r', '\n']) {
        format!("\"{}\"", s.replace('"', "\"\"")).into()
    } else {
        s.into()
    }
}

fn write_csv(store: &CaptureStore, out: impl Write, start: u64, end: u64) -> Result<()> {
    let mut w = TextWriter::new(out);
    write!(w.buf, "sample,time_s")?;
    for ch in store.channels() {
        write!(w.buf, ",{}", csv_field(&ch.name))?;
    }
    writeln!(w.buf)?;

    let end = end.min(store.sample_count());
    let dt = 1.0 / store.sample_rate() as f64;
    let mut reader = BlockReader::new(store.planes());
    let mut words = vec![0u64; store.num_channels()];
    let mut sample = start;
    while sample < end {
        reader.read((sample / 64) as usize, &mut words)?;
        let block_end = ((sample / 64 + 1) * 64).min(end);
        for s in sample..block_end {
            w.push_u64(s);
            w.buf.push(b',');
            w.push_fixed9(s as f64 * dt);
            for word in &words {
                w.buf.extend_from_slice(&[b',', b'0' + ((word >> (s % 64)) & 1) as u8]);
            }
            w.buf.push(b'\n');
        }
        w.flush_if_full()?;
        sample = block_end;
    }
    w.finish()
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

#[cfg(test)]
mod tests {
    use super::*;

    fn fixed9(x: f64) -> String {
        let mut w = TextWriter::new(Vec::new());
        w.push_fixed9(x);
        String::from_utf8(w.buf).unwrap()
    }

    #[test]
    fn fast_time_formatting_matches_std() {
        // 1024 Hz and friends put many values exactly halfway between two nanoseconds.
        for rate in [1u64, 3, 7, 1000, 1024, 4096, 32_768, 1 << 20, 1 << 30, 24_000_000, 999_999_937] {
            let dt = 1.0 / rate as f64;
            for s in (0..3000).chain((0..40).map(|p| (1u64 << p) + 1)) {
                let x = s as f64 * dt;
                assert_eq!(fixed9(x), format!("{x:.9}"), "sample {s} at {rate} Hz");
            }
        }
        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        for _ in 0..100_000 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            // Random mantissa with an exponent between 2^-60 and 2^40.
            let x = f64::from_bits((state >> 12) | ((1023 - 60 + state % 100) << 52));
            assert_eq!(fixed9(x), format!("{x:.9}"));
        }
        for x in [0.0, 1e-300, 5e-10, 1e-15, 999_999_999.999_999_9, 1e9, 1e18] {
            assert_eq!(fixed9(x), format!("{x:.9}"));
        }
    }

    #[test]
    fn vcd_timescales_are_legal_and_exact() {
        for (rate, text, ticks_of_sample_3) in [
            (1, "1s", 3),
            (10, "100ms", 3),
            (1_000_000, "1us", 3),
            (4_000_000, "10ns", 75),
            (8_000_000, "1ns", 375),
            (24_000_000, "1ps", 125_000),
            (100_000_000, "10ns", 3),
            (500_000_000, "1ns", 6),
            (400_000_000, "100ps", 75),
            // 333333.33 ps per sample: each timestamp is rounded on its own.
            (3_000_000, "1ps", 1_000_000),
        ] {
            let ts = VcdTimescale::for_rate(rate);
            assert_eq!((ts.text.as_str(), ts.ticks(3)), (text, ticks_of_sample_3), "{rate} Hz");
        }
    }
}
