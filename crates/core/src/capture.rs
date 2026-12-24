use crate::bitplane::{BitChunk, BitPlane, SpillPayload, BITPLANE_CHUNK_SHIFT, BITPLANE_CHUNK_WORDS};
use crate::block_reader::BlockReader;
use crate::error::{CoreError, Result};
use crate::io::SrLoadWarning;
use crate::memory::MIN_DISK_FREE_HEADROOM_BYTES;
use crate::pyramid::{
    bit_at, scan_next_edge_raw, scan_prev_edge_raw, summarize_live_bin, ChannelPyramid,
    ChunkL0Summary, SummaryBin,
};
use crate::spool::{ChunkReadCache, ChunkSpool};
use crate::types::{ChannelActivityBounds, ChannelInfo, ChannelStats, Edge, PulseMeasurement};
use std::path::Path;
use std::sync::Arc;

/// Snapshot of a [`CaptureStore`]'s tiered RAM + disk storage usage.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct CaptureStorageStats {
    /// Logical uncompressed planar bytes (`total_words * 8 * channels`).
    pub raw_bytes: u64,
    /// Live RAM bytes currently occupied (bitplanes + summary pyramids).
    pub ram_bytes: u64,
    /// Bytes offloaded to the temporary disk spool file.
    pub disk_bytes: u64,
    /// Effective storage compression ratio (`raw_bytes / (bitplane_ram + disk_bytes)`).
    pub compression_ratio: f32,
}

/// Planar bit-packed logic capture store with tiered in-RAM compression, optional disk spooling,
/// and per-channel multi-resolution summary pyramids.
///
/// Each channel is stored as a chunked [`BitPlane`] (64 samples per `u64` word, LSB = earliest
/// sample, fixed 1 MiB slabs). Constant chunks collapse inline to 0 heap bytes, sealed chunks
/// can be LZ4-compressed and pre-indexed off the USB hot path by [`crate::CaptureCompactor`],
/// and oldest sealed chunks can spill to a temporary [`ChunkSpool`] file on disk.
#[derive(Debug)]
pub struct CaptureStore {
    sample_rate: u64,
    sample_count: u64,
    trigger_sample: Option<u64>,
    stop_reason: Option<String>,
    load_warnings: Vec<SrLoadWarning>,
    channels: Vec<ChannelInfo>,
    cache: Arc<ChunkReadCache>,
    spool: Option<Arc<ChunkSpool>>,
    planes: Vec<BitPlane>,
    pyramids: Vec<Option<ChannelPyramid>>,
    precomputed_l0: Vec<Vec<Option<ChunkL0Summary>>>,
}

impl Clone for CaptureStore {
    fn clone(&self) -> Self {
        let fresh_cache = Arc::new(ChunkReadCache::default());
        let planes = self
            .planes
            .iter()
            .map(|p| p.clone_with_cache(Arc::clone(&fresh_cache)))
            .collect();
        Self {
            sample_rate: self.sample_rate,
            sample_count: self.sample_count,
            trigger_sample: self.trigger_sample,
            stop_reason: self.stop_reason.clone(),
            load_warnings: self.load_warnings.clone(),
            channels: self.channels.clone(),
            cache: fresh_cache,
            spool: self.spool.clone(),
            planes,
            pyramids: self.pyramids.clone(),
            precomputed_l0: self.precomputed_l0.clone(),
        }
    }
}

impl CaptureStore {
    /// Create an empty capture with the given sample rate (Hz) and channel definitions.
    pub fn new(sample_rate: u64, channels: Vec<ChannelInfo>) -> Result<Self> {
        if sample_rate == 0 {
            return Err(CoreError::InvalidConfig(
                "sample_rate must be greater than 0".into(),
            ));
        }
        if channels.is_empty() {
            return Err(CoreError::InvalidConfig(
                "capture must have at least one channel".into(),
            ));
        }
        let n = channels.len();
        let cache = Arc::new(ChunkReadCache::default());
        let planes = (0..n)
            .map(|i| BitPlane::with_shared_cache(i, Arc::clone(&cache)))
            .collect();
        Ok(Self {
            sample_rate,
            sample_count: 0,
            trigger_sample: None,
            stop_reason: None,
            load_warnings: Vec::new(),
            channels,
            cache,
            spool: None,
            planes,
            pyramids: vec![None; n],
            precomputed_l0: vec![Vec::new(); n],
        })
    }

    /// Create an empty capture with `num_channels` default-named channels (`D0`, `D1`, ...).
    pub fn with_default_channels(sample_rate: u64, num_channels: usize) -> Result<Self> {
        let channels = (0..num_channels)
            .map(|i| ChannelInfo::new(i, format!("D{i}")))
            .collect();
        Self::new(sample_rate, channels)
    }

    /// Pre-allocate planar bit storage for `sample_count` zero-initialized samples.
    pub fn allocate(sample_rate: u64, channels: Vec<ChannelInfo>, sample_count: u64) -> Result<Self> {
        let mut store = Self::new(sample_rate, channels)?;
        let word_count = (sample_count as usize).div_ceil(64);
        for plane in &mut store.planes {
            plane.try_resize_zero(word_count)?;
        }
        store.sample_count = sample_count;
        Ok(store)
    }

    pub fn sample_rate(&self) -> u64 {
        self.sample_rate
    }

    pub fn sample_count(&self) -> u64 {
        self.sample_count
    }

    pub fn trigger_sample(&self) -> Option<u64> {
        self.trigger_sample
    }

    pub fn set_trigger_sample(&mut self, sample: Option<u64>) {
        self.trigger_sample = sample;
    }

    pub fn stop_reason(&self) -> Option<&str> {
        self.stop_reason.as_deref()
    }

    pub fn set_stop_reason(&mut self, reason: Option<impl Into<String>>) {
        self.stop_reason = reason.map(Into::into);
    }

    /// Problems found while loading this capture from a file that did not prevent loading it
    /// (assumed sample rate, skipped analog channels, ...). Show these to the user.
    pub fn load_warnings(&self) -> &[SrLoadWarning] {
        &self.load_warnings
    }

    pub(crate) fn set_load_warnings(&mut self, warnings: Vec<SrLoadWarning>) {
        self.load_warnings = warnings;
    }

    pub(crate) fn planes(&self) -> &[BitPlane] {
        &self.planes
    }

    /// Uncompressed planar payload size in bytes across all channels.
    pub fn raw_bytes(&self) -> u64 {
        self.planes.iter().map(BitPlane::raw_bytes).sum()
    }

    /// Live RAM bytes currently occupied across all channel bitplanes (excluding pyramids).
    pub fn bitplane_ram_bytes(&self) -> u64 {
        self.planes.iter().map(BitPlane::ram_bytes).sum()
    }

    /// Live RAM bytes currently occupied by summary pyramids and precomputed L0 chunk summaries.
    pub fn pyramid_ram_bytes(&self) -> u64 {
        let mut total = 0u64;
        for ch in 0..self.channels.len() {
            if let Some(pyr) = &self.pyramids[ch] {
                total = total.saturating_add(pyr.ram_bytes());
            } else {
                for pre in self.precomputed_l0[ch].iter().flatten() {
                    total = total.saturating_add(pre.ram_bytes());
                }
            }
        }
        total
    }

    /// Total live RAM bytes occupied by this capture (bitplanes + summary pyramids).
    pub fn ram_bytes(&self) -> u64 {
        self.bitplane_ram_bytes()
            .saturating_add(self.pyramid_ram_bytes())
    }

    /// Total live payload RAM bytes currently occupied across all channel bitplanes.
    pub fn used_bytes(&self) -> u64 {
        self.bitplane_ram_bytes()
    }

    /// Total heap capacity reserved across all in-RAM channel bitplane chunks.
    pub fn allocated_bytes(&self) -> u64 {
        self.planes.iter().map(BitPlane::allocated_bytes).sum()
    }

    /// Total bytes offloaded to the temporary disk spool file across all channels.
    pub fn disk_bytes(&self) -> u64 {
        self.planes.iter().map(BitPlane::disk_bytes).sum()
    }

    /// Effective bitplane compression ratio (`raw_bytes / (bitplane_ram_bytes + disk_bytes)`).
    pub fn compression_ratio(&self) -> f32 {
        let raw = self.raw_bytes();
        if raw == 0 {
            return 1.0;
        }
        let stored = self.bitplane_ram_bytes().saturating_add(self.disk_bytes());
        if stored == 0 {
            return 999.0;
        }
        (raw as f64 / stored as f64).clamp(0.1, 999.0) as f32
    }

    /// Snapshot of tiered RAM + disk storage usage for UI and telemetry reporting.
    pub fn storage_stats(&self) -> CaptureStorageStats {
        CaptureStorageStats {
            raw_bytes: self.raw_bytes(),
            ram_bytes: self.ram_bytes(),
            disk_bytes: self.disk_bytes(),
            compression_ratio: self.compression_ratio(),
        }
    }

    /// Path of the temporary disk spool file if disk spooling has been activated for this capture.
    pub fn spool_path(&self) -> Option<&Path> {
        self.spool.as_deref().map(ChunkSpool::path)
    }

    /// Clear any cached decompressed / disk-faulted 1 MiB slabs in the read LRU cache.
    pub fn clear_read_cache(&self) {
        self.cache.clear();
    }

    pub fn duration_seconds(&self) -> f64 {
        self.sample_count as f64 / self.sample_rate as f64
    }

    pub fn num_channels(&self) -> usize {
        self.channels.len()
    }

    pub fn channels(&self) -> &[ChannelInfo] {
        &self.channels
    }

    pub fn channel_info(&self, channel: usize) -> Result<&ChannelInfo> {
        self.channels
            .get(channel)
            .ok_or(CoreError::ChannelOutOfRange(channel, self.channels.len()))
    }

    pub fn set_channel_name(&mut self, channel: usize, name: impl Into<String>) -> Result<()> {
        let len = self.channels.len();
        let ch = self
            .channels
            .get_mut(channel)
            .ok_or(CoreError::ChannelOutOfRange(channel, len))?;
        ch.name = name.into();
        Ok(())
    }

    fn invalidate_precomputed_chunk(&mut self, channel: usize, chunk_idx: usize) {
        if let Some(slot) = self
            .precomputed_l0
            .get_mut(channel)
            .and_then(|v| v.get_mut(chunk_idx))
        {
            *slot = None;
        }
    }

    fn sync_precomputed_after_truncate(&mut self) {
        for (ch, plane) in self.planes.iter().enumerate() {
            let n_chunks = plane.num_chunks();
            let pre = &mut self.precomputed_l0[ch];
            if pre.len() > n_chunks {
                pre.truncate(n_chunks);
            }
            if let Some(last) = pre.last_mut() {
                *last = None;
            }
        }
    }

    /// Set a single sample bit on a channel (grows `sample_count` if `sample >= sample_count`).
    #[inline]
    pub fn set_sample(&mut self, channel: usize, sample: u64, high: bool) -> Result<()> {
        if channel >= self.channels.len() {
            return Err(CoreError::ChannelOutOfRange(channel, self.channels.len()));
        }
        let word_idx = (sample / 64) as usize;
        let bit_off = (sample % 64) as u32;
        if sample >= self.sample_count {
            let needed = ((sample + 1) as usize).div_ceil(64);
            let prev_words = self.planes[0].len_words();
            for (ch, plane) in self.planes.iter_mut().enumerate() {
                if let Err(e) = plane.try_resize_zero(needed) {
                    for rollback in &mut self.planes[..=ch] {
                        rollback.truncate_words(prev_words);
                    }
                    self.sync_precomputed_after_truncate();
                    return Err(e);
                }
            }
            self.sample_count = sample + 1;
        }
        self.planes[channel].try_set_bit(word_idx, bit_off, high)?;
        self.pyramids[channel] = None;
        self.invalidate_precomputed_chunk(channel, word_idx >> BITPLANE_CHUNK_SHIFT);
        Ok(())
    }

    /// Fill a contiguous range `[start, end)` on `channel` with `high`.
    pub fn fill_range(&mut self, channel: usize, start: u64, end: u64, high: bool) -> Result<()> {
        if channel >= self.channels.len() {
            return Err(CoreError::ChannelOutOfRange(channel, self.channels.len()));
        }
        if start >= end {
            return Ok(());
        }
        if end > self.sample_count {
            let needed = (end as usize).div_ceil(64);
            let prev_words = self.planes[0].len_words();
            for (ch, plane) in self.planes.iter_mut().enumerate() {
                if let Err(e) = plane.try_resize_zero(needed) {
                    for rollback in &mut self.planes[..=ch] {
                        rollback.truncate_words(prev_words);
                    }
                    self.sync_precomputed_after_truncate();
                    return Err(e);
                }
            }
            self.sample_count = end;
        }
        let chunk_samples = (BITPLANE_CHUNK_WORDS as u64) * 64;
        let first_chunk = (start / chunk_samples) as usize;
        let last_chunk = ((end - 1) / chunk_samples) as usize;

        let plane = &mut self.planes[channel];
        let mut pos = start;
        while pos < end {
            let chunk_idx = (pos / chunk_samples) as usize;
            let c_start = (chunk_idx as u64) * chunk_samples;
            let chunk_len_samples = plane
                .chunk(chunk_idx)
                .map_or(0, |c| (c.len_words() as u64) * 64);
            let c_end = c_start + chunk_len_samples;

            // Fast O(1) constant-chunk collapse when filling an entire existing chunk.
            if pos == c_start && end >= c_end && chunk_len_samples > 0 {
                plane.set_whole_chunk_const(chunk_idx, high);
                pos = c_end;
                continue;
            }

            let word_idx = (pos / 64) as usize;
            let bit_off = (pos % 64) as u32;
            let take = ((64 - bit_off) as u64).min(end - pos) as u32;
            let mask = if take == 64 {
                u64::MAX
            } else {
                ((1u64 << take) - 1) << bit_off
            };
            plane.try_mask_word(word_idx, mask, high)?;
            pos += take as u64;
        }
        self.pyramids[channel] = None;
        for c in first_chunk..=last_chunk {
            self.invalidate_precomputed_chunk(channel, c);
        }
        Ok(())
    }

    /// Fallibly pre-allocate chunk-0 storage for up to one slab (`BITPLANE_CHUNK_WORDS * 64` samples).
    pub fn try_reserve_samples(&mut self, additional_samples: u64) -> Result<()> {
        let max_samples = (BITPLANE_CHUNK_WORDS as u64) * 64;
        let capped = additional_samples.min(max_samples);
        let needed_words = (capped as usize).div_ceil(64);
        for plane in &mut self.planes {
            plane.try_reserve_words(needed_words)?;
        }
        Ok(())
    }

    /// Pre-allocate planar bitplane storage in chunk 0 (up to one 1 MiB slab per channel).
    pub fn reserve_samples(&mut self, additional_samples: u64) {
        let _ = self.try_reserve_samples(additional_samples);
    }

    /// Append interleaved samples where each sample is a bitmask in `u64` (bit `i` = channel `i`).
    ///
    /// Appends nothing if memory runs out; use [`Self::try_push_interleaved_samples`] to find out.
    pub fn push_interleaved_samples(&mut self, samples: &[u64]) {
        let _ = self.try_push_interleaved_samples(samples);
    }

    /// Fallible variant of [`Self::push_interleaved_samples`] with multi-channel rollback on OOM.
    pub fn try_push_interleaved_samples(&mut self, samples: &[u64]) -> Result<()> {
        if samples.is_empty() {
            return Ok(());
        }
        let start = self.sample_count;
        let new_count = start + samples.len() as u64;
        let needed_words = (new_count as usize).div_ceil(64);
        let prev_words = self.planes[0].len_words();
        let res = self.try_or_samples(samples, start, needed_words);
        if res.is_err() {
            for plane in &mut self.planes {
                plane.truncate_words(prev_words);
            }
            self.sync_precomputed_after_truncate();
            return res;
        }
        self.sample_count = new_count;
        self.pyramids.fill(None);
        Ok(())
    }

    fn try_or_samples(&mut self, samples: &[u64], start: u64, needed_words: usize) -> Result<()> {
        for plane in &mut self.planes {
            plane.try_resize_zero(needed_words)?;
        }
        let n_ch = self.channels.len();
        for (offset, &mask) in samples.iter().enumerate() {
            let idx = start + offset as u64;
            let mut m = mask;
            while m != 0 {
                let ch = m.trailing_zeros() as usize;
                if ch < n_ch {
                    self.planes[ch].try_set_bit((idx / 64) as usize, (idx % 64) as u32, true)?;
                }
                m &= m - 1;
            }
        }
        Ok(())
    }

    /// Fast block-transposed append of raw interleaved sigrok sample bytes (`unit_bytes` in `1..=8`).
    ///
    /// Uses a constant-64-sample fast path (matching >99% of blocks in compressed `.sr` captures)
    /// and a 12-op SWAR 8x8 bit-matrix transpose for active blocks on 1-byte (<=8ch) and
    /// 2-byte (<=16ch) captures.
    ///
    /// Appends nothing if memory runs out, which shifts later data; code that ingests more than
    /// one block must use [`Self::try_push_interleaved_bytes`].
    pub fn push_interleaved_bytes(&mut self, data: &[u8], unit_bytes: usize) {
        let _ = self.try_push_interleaved_bytes(data, unit_bytes);
    }

    /// Fallible variant of [`Self::push_interleaved_bytes`] with atomic multi-channel rollback on OOM.
    pub fn try_push_interleaved_bytes(&mut self, data: &[u8], unit_bytes: usize) -> Result<()> {
        if data.is_empty() || unit_bytes == 0 || unit_bytes > 8 {
            return Ok(());
        }
        let total_samples = data.len() / unit_bytes;
        if total_samples == 0 {
            return Ok(());
        }

        let prev_sample_count = self.sample_count;
        let prev_words = self.planes[0].len_words();
        let res = self.try_push_interleaved_bytes_inner(data, unit_bytes, total_samples);
        if res.is_err() {
            for plane in &mut self.planes {
                plane.truncate_words(prev_words);
            }
            self.sync_precomputed_after_truncate();
            self.sample_count = prev_sample_count;
        }
        res
    }

    fn try_push_interleaved_bytes_inner(
        &mut self,
        data: &[u8],
        unit_bytes: usize,
        total_samples: usize,
    ) -> Result<()> {
        let n_ch = self.channels.len();
        let mut consumed = 0usize;

        // Align head up to a 64-sample boundary if needed.
        let head_rem = (self.sample_count % 64) as usize;
        if head_rem != 0 {
            let take = (64 - head_rem).min(total_samples);
            self.try_push_interleaved_bytes_scalar(&data[..take * unit_bytes], unit_bytes)?;
            consumed += take;
        }

        let aligned_samples = total_samples - consumed;
        let full_blocks = aligned_samples / 64;
        if full_blocks > 0 && (unit_bytes == 1 || unit_bytes == 2) {
            if unit_bytes == 1 {
                let ch_limit = n_ch.min(8);
                let base_slice = &data[consumed..consumed + full_blocks * 64];
                for block in base_slice.as_chunks::<64>().0 {
                    let b0 = block[0];
                    let splat = u64::from_ne_bytes([b0; 8]);
                    let mut all_same = true;
                    for c in block.as_chunks::<8>().0 {
                        if u64::from_ne_bytes(*c) != splat {
                            all_same = false;
                            break;
                        }
                    }

                    if all_same {
                        for (ch, plane) in self.planes.iter_mut().enumerate().take(ch_limit) {
                            let word = if ((b0 >> ch) & 1) != 0 { u64::MAX } else { 0 };
                            plane.try_push_word(word)?;
                        }
                        for plane in self.planes.iter_mut().take(n_ch).skip(ch_limit) {
                            plane.try_push_word(0)?;
                        }
                    } else {
                        let mut planar = [0u64; 8];
                        for (g, chunk) in block.as_chunks::<8>().0.iter().enumerate() {
                            let x = u64::from_le_bytes(*chunk);
                            let t = transpose_8x8(x).to_le_bytes();
                            let shift = (g * 8) as u32;
                            for (p, &byte) in planar.iter_mut().zip(t.iter()).take(ch_limit) {
                                *p |= (byte as u64) << shift;
                            }
                        }
                        for (ch, &word) in planar.iter().enumerate().take(ch_limit) {
                            self.planes[ch].try_push_word(word)?;
                        }
                        for plane in self.planes.iter_mut().take(n_ch).skip(ch_limit) {
                            plane.try_push_word(0)?;
                        }
                    }
                    self.sample_count += 64;
                }
                consumed += full_blocks * 64;
            } else {
                // unit_bytes == 2 (up to 16 channels)
                let ch_lo = n_ch.min(8);
                let ch_hi = n_ch.min(16);
                let base_slice = &data[consumed * 2..(consumed + full_blocks * 64) * 2];
                for block in base_slice.as_chunks::<128>().0 {
                    let b0 = block[0];
                    let b1 = block[1];
                    let splat = u64::from_ne_bytes([b0, b1, b0, b1, b0, b1, b0, b1]);
                    let mut all_same = true;
                    for c in block.as_chunks::<8>().0 {
                        if u64::from_ne_bytes(*c) != splat {
                            all_same = false;
                            break;
                        }
                    }

                    if all_same {
                        let mask = u16::from_le_bytes([b0, b1]);
                        for (ch, plane) in self.planes.iter_mut().enumerate().take(ch_hi) {
                            let word = if ((mask >> ch) & 1) != 0 { u64::MAX } else { 0 };
                            plane.try_push_word(word)?;
                        }
                        for plane in self.planes.iter_mut().take(n_ch).skip(ch_hi) {
                            plane.try_push_word(0)?;
                        }
                    } else {
                        let mut planar = [0u64; 16];
                        for (g, chunk) in block.as_chunks::<16>().0.iter().enumerate() {
                            let lo = u64::from_le_bytes([
                                chunk[0], chunk[2], chunk[4], chunk[6],
                                chunk[8], chunk[10], chunk[12], chunk[14],
                            ]);
                            let hi = u64::from_le_bytes([
                                chunk[1], chunk[3], chunk[5], chunk[7],
                                chunk[9], chunk[11], chunk[13], chunk[15],
                            ]);
                            let t_lo = transpose_8x8(lo).to_le_bytes();
                            let t_hi = transpose_8x8(hi).to_le_bytes();
                            let shift = (g * 8) as u32;
                            for (p, &byte) in planar.iter_mut().zip(t_lo.iter()).take(ch_lo) {
                                *p |= (byte as u64) << shift;
                            }
                            for (p, &byte) in planar[8..ch_hi].iter_mut().zip(t_hi.iter()) {
                                *p |= (byte as u64) << shift;
                            }
                        }
                        for (ch, &word) in planar.iter().enumerate().take(ch_hi) {
                            self.planes[ch].try_push_word(word)?;
                        }
                        for plane in self.planes.iter_mut().take(n_ch).skip(ch_hi) {
                            plane.try_push_word(0)?;
                        }
                    }
                    self.sample_count += 64;
                }
                consumed += full_blocks * 64;
            }
        }

        if consumed < total_samples {
            self.try_push_interleaved_bytes_scalar(
                &data[consumed * unit_bytes..total_samples * unit_bytes],
                unit_bytes,
            )?;
        }

        self.pyramids.fill(None);
        Ok(())
    }

    fn try_push_interleaved_bytes_scalar(&mut self, data: &[u8], unit_bytes: usize) -> Result<()> {
        let count = data.len() / unit_bytes;
        if count == 0 {
            return Ok(());
        }
        let start = self.sample_count;
        let new_count = start + count as u64;
        let needed_words = (new_count as usize).div_ceil(64);
        let prev_words = self.planes[0].len_words();
        for (ch, plane) in self.planes.iter_mut().enumerate() {
            if let Err(e) = plane.try_resize_zero(needed_words) {
                for rollback in &mut self.planes[..=ch] {
                    rollback.truncate_words(prev_words);
                }
                self.sync_precomputed_after_truncate();
                return Err(e);
            }
        }
        let n_ch = self.channels.len();
        for (offset, chunk) in data.chunks_exact(unit_bytes).enumerate() {
            let mut bytes = [0u8; 8];
            bytes[..unit_bytes].copy_from_slice(chunk);
            let mut m = u64::from_le_bytes(bytes);
            if m == 0 {
                continue;
            }
            let idx = start + offset as u64;
            let word_idx = (idx / 64) as usize;
            let bit_off = (idx % 64) as u32;
            while m != 0 {
                let ch = m.trailing_zeros() as usize;
                if ch < n_ch {
                    self.planes[ch].try_set_bit(word_idx, bit_off, true)?;
                }
                m &= m - 1;
            }
        }
        self.sample_count = new_count;
        Ok(())
    }

    /// Append a planar 64-sample block across all channels (zero-transpose DSLogic ingest path).
    pub fn push_planar_block(&mut self, channel_words: &[u64], valid_samples: u64) -> Result<()> {
        if channel_words.len() != self.channels.len() {
            return Err(CoreError::InvalidConfig(format!(
                "expected {} channel words, got {}",
                self.channels.len(),
                channel_words.len()
            )));
        }
        if valid_samples == 0 || valid_samples > 64 {
            return Err(CoreError::InvalidConfig(
                "valid_samples must be in 1..=64".into(),
            ));
        }
        if self.sample_count.is_multiple_of(64) {
            let mask = if valid_samples == 64 {
                u64::MAX
            } else {
                (1u64 << valid_samples) - 1
            };
            let prev_words = self.planes[0].len_words();
            for (ch, &w) in channel_words.iter().enumerate() {
                if let Err(e) = self.planes[ch].try_push_word(w & mask) {
                    for rollback in &mut self.planes[..=ch] {
                        rollback.truncate_words(prev_words);
                    }
                    self.sync_precomputed_after_truncate();
                    return Err(e);
                }
                self.pyramids[ch] = None;
            }
            self.sample_count += valid_samples;
            Ok(())
        } else {
            // Fallback for unaligned tail appends.
            for s in 0..valid_samples {
                let target = self.sample_count;
                for (ch, &w) in channel_words.iter().enumerate() {
                    self.set_sample(ch, target, ((w >> s) & 1) != 0)?;
                }
            }
            Ok(())
        }
    }

    // -------------------------------------------------------------------------
    // Compactor & Spooling Hooks
    // -------------------------------------------------------------------------

    /// Number of completely finalized 1 MiB chunks (`8,388,608` samples each) across all channels.
    #[inline]
    pub fn sealed_full_chunks(&self) -> usize {
        let chunk_samples = (BITPLANE_CHUNK_WORDS as u64) * 64;
        (self.sample_count / chunk_samples) as usize
    }

    /// Chronologically promote the earliest sealed full `Raw` chunk across all channels to
    /// `SealedRaw(Arc<Vec<u64>>)` so [`crate::CaptureCompactor`] can process it lock-free.
    pub fn seal_next_raw_chunk(&mut self) -> Option<(usize, usize, Arc<Vec<u64>>)> {
        let max_sealed = self.sealed_full_chunks();
        if max_sealed == 0 {
            return None;
        }
        for chunk_idx in 0..max_sealed {
            for (ch, plane) in self.planes.iter_mut().enumerate() {
                let is_raw = matches!(
                    plane.chunk(chunk_idx),
                    Some(BitChunk::Raw(v)) if v.len() == BITPLANE_CHUNK_WORDS
                );
                if is_raw {
                    if let Some((idx, arc)) = plane.seal_next_raw_chunk(chunk_idx + 1) {
                        return Some((ch, idx, arc));
                    }
                }
            }
        }
        None
    }

    /// Install a precomputed Level-0 chunk summary produced by [`crate::CaptureCompactor`].
    pub fn install_precomputed_l0(
        &mut self,
        channel: usize,
        chunk_idx: usize,
        summary: ChunkL0Summary,
    ) {
        if let Some(vec) = self.precomputed_l0.get_mut(channel) {
            if vec.len() <= chunk_idx {
                vec.resize_with(chunk_idx + 1, || None);
            }
            vec[chunk_idx] = Some(summary);
        }
    }

    /// Install a compacted [`BitChunk`] produced by [`crate::CaptureCompactor`].
    pub fn apply_compacted_chunk(
        &mut self,
        channel: usize,
        chunk_idx: usize,
        expected_words: usize,
        replacement: BitChunk,
    ) -> bool {
        self.planes
            .get_mut(channel)
            .is_some_and(|p| p.apply_compacted_chunk(chunk_idx, expected_words, replacement))
    }

    /// Chronologically find the oldest sealed in-RAM chunk (`Lz4` or `SealedRaw`) eligible to be
    /// spilled to disk across all channels.
    pub fn oldest_spill_candidate(
        &self,
        keep_recent_chunks: usize,
    ) -> Option<(usize, usize, SpillPayload)> {
        let mut best: Option<(usize, usize, SpillPayload)> = None;
        for (ch, plane) in self.planes.iter().enumerate() {
            if let Some((chunk_idx, payload)) = plane.oldest_spill_candidate(keep_recent_chunks) {
                let better = match &best {
                    None => true,
                    Some((_, best_idx, _)) => chunk_idx < *best_idx,
                };
                if better {
                    best = Some((ch, chunk_idx, payload));
                    if chunk_idx == 0 {
                        break;
                    }
                }
            }
        }
        best
    }

    /// Lazily create (or return) the temporary [`ChunkSpool`] backing this capture and attach it
    /// to every channel bitplane.
    pub fn ensure_spool_in(
        &mut self,
        dir: Option<&Path>,
        max_spool_bytes: Option<u64>,
    ) -> Result<Arc<ChunkSpool>> {
        if let Some(existing) = &self.spool {
            return Ok(Arc::clone(existing));
        }
        let spool = match dir {
            Some(d) => ChunkSpool::create_in(
                d,
                max_spool_bytes,
                if max_spool_bytes.is_some() {
                    0
                } else {
                    MIN_DISK_FREE_HEADROOM_BYTES
                },
            )?,
            None => ChunkSpool::create(max_spool_bytes)?,
        };
        let arc = Arc::new(spool);
        for plane in &mut self.planes {
            plane.attach_spool(Arc::clone(&arc));
        }
        self.spool = Some(Arc::clone(&arc));
        Ok(arc)
    }

    /// Swap a sealed in-RAM chunk to `BitChunk::Spilled` after writing its payload to disk.
    pub fn apply_spilled_chunk(
        &mut self,
        channel: usize,
        chunk_idx: usize,
        expected_words: usize,
        offset: u64,
        byte_len: u32,
        compressed: bool,
    ) -> bool {
        self.planes.get_mut(channel).is_some_and(|p| {
            p.apply_spilled_chunk(chunk_idx, expected_words, offset, byte_len, compressed)
        })
    }

    // -------------------------------------------------------------------------
    // Queries & Analysis
    // -------------------------------------------------------------------------

    /// Read logic level (`0` or `1`) at `sample` on `channel`. Fails if a compressed or spilled
    /// chunk cannot be read back.
    #[inline]
    pub fn sample_at(&self, channel: usize, sample: u64) -> Result<u8> {
        if channel >= self.channels.len() {
            return Err(CoreError::ChannelOutOfRange(channel, self.channels.len()));
        }
        if sample >= self.sample_count {
            return Ok(0);
        }
        let word = self.planes[channel].try_get_word((sample / 64) as usize)?;
        Ok(word.map_or(0, |w| ((w >> (sample % 64)) & 1) as u8))
    }

    /// Level of the last sample before word `word_idx` (`> 0`). Kept out of line so that the scan
    /// loops around the few calls to it stay tight.
    #[inline(never)]
    fn level_before_word(&self, channel: usize, word_idx: usize) -> Result<u64> {
        let word = self.planes[channel].try_get_word(word_idx - 1)?;
        Ok(word.unwrap_or(0) >> 63)
    }

    /// Read all channels at `sample` packed into a `u64` bitmask (bit `i` = channel `i`).
    ///
    /// Unreadable chunks read as zero; see [`Self::try_sample_mask_at`].
    #[inline]
    pub fn sample_mask_at(&self, sample: u64) -> u64 {
        if sample >= self.sample_count {
            return 0;
        }
        let word_idx = (sample / 64) as usize;
        let bit_off = (sample % 64) as u32;
        let mut mask = 0u64;
        for (ch, plane) in self.planes.iter().enumerate().take(64) {
            if let Some(w) = plane.get_word(word_idx) {
                mask |= ((w >> bit_off) & 1) << ch;
            }
        }
        mask
    }

    /// Like [`Self::sample_mask_at`], but fails if a compressed or spilled chunk is unreadable.
    #[inline]
    pub fn try_sample_mask_at(&self, sample: u64) -> Result<u64> {
        if sample >= self.sample_count {
            return Ok(0);
        }
        let mut mask = 0u64;
        for (ch, plane) in self.planes.iter().enumerate().take(64) {
            if let Some(w) = plane.try_get_word((sample / 64) as usize)? {
                mask |= ((w >> (sample % 64)) & 1) << ch;
            }
        }
        Ok(mask)
    }

    /// Copy samples `[start_sample, end_sample)` (clamped to this capture) into a new
    /// `CaptureStore` with the same sample rate and channels. The trigger sample is shifted
    /// into the slice, or dropped when it falls outside the slice.
    pub fn slice(&self, start_sample: u64, end_sample: u64) -> Result<CaptureStore> {
        let start = start_sample.min(self.sample_count);
        let end = end_sample.min(self.sample_count);
        if start >= end {
            return CaptureStore::new(self.sample_rate, self.channels.clone());
        }
        let mut out = CaptureStore::new(self.sample_rate, self.channels.clone())?;
        out.load_warnings = self.load_warnings.clone();
        let n_ch = self.channels.len();
        let mut reader = BlockReader::new(&self.planes);
        let (mut cur, mut next, mut block) = (vec![0; n_ch], vec![0; n_ch], vec![0; n_ch]);
        let shift = (start % 64) as u32;
        let last_word = ((end - 1) / 64) as usize;
        let mut word_idx = (start / 64) as usize;
        reader.read(word_idx, &mut cur)?;
        let mut pos = start;
        while pos < end {
            // An output block straddles two source words unless the slice starts on a boundary.
            if word_idx < last_word {
                reader.read(word_idx + 1, &mut next)?;
            } else {
                next.fill(0);
            }
            for ((dst, &lo), &hi) in block.iter_mut().zip(&cur).zip(&next) {
                *dst = if shift == 0 { lo } else { (lo >> shift) | (hi << (64 - shift)) };
            }
            let take = (end - pos).min(64);
            out.push_planar_block(&block, take)?;
            std::mem::swap(&mut cur, &mut next);
            word_idx += 1;
            pos += take;
        }
        out.set_trigger_sample(
            self.trigger_sample
                .and_then(|t| (t >= start && t < end).then_some(t.saturating_sub(start))),
        );
        Ok(out)
    }

    /// Copy raw planar 64-sample words for a channel into a contiguous `Vec<u64>`.
    pub fn channel_words(&self, channel: usize) -> Result<Vec<u64>> {
        self.planes
            .get(channel)
            .ok_or(CoreError::ChannelOutOfRange(channel, self.channels.len()))?
            .try_to_vec()
    }

    /// Access the tiered chunk descriptors for a channel.
    pub fn channel_chunks(&self, channel: usize) -> Result<&[BitChunk]> {
        self.planes
            .get(channel)
            .map(BitPlane::chunks)
            .ok_or(CoreError::ChannelOutOfRange(channel, self.channels.len()))
    }

    /// Number of 1 MiB chunks currently allocated or collapsed on `channel`.
    pub fn channel_chunk_count(&self, channel: usize) -> Result<usize> {
        self.planes
            .get(channel)
            .map(BitPlane::num_chunks)
            .ok_or(CoreError::ChannelOutOfRange(channel, self.channels.len()))
    }

    /// Build or refresh all summary pyramids upfront (parallel across channels for large captures).
    ///
    /// Reuses any precomputed chunk L0 summaries built during live streaming without touching
    /// compressed or disk-spilled slabs.
    pub fn build_pyramids(&mut self) {
        let missing: Vec<usize> = (0..self.channels.len())
            .filter(|&ch| self.pyramids[ch].is_none())
            .collect();
        if missing.is_empty() {
            return;
        }
        let sample_count = self.sample_count;
        if sample_count >= 500_000 && missing.len() > 1 {
            let mut taken_pre: Vec<(usize, Vec<Option<ChunkL0Summary>>)> = missing
                .iter()
                .map(|&ch| (ch, std::mem::take(&mut self.precomputed_l0[ch])))
                .collect();
            let built: Vec<(usize, ChannelPyramid)> = std::thread::scope(|s| {
                let handles: Vec<_> = taken_pre
                    .iter_mut()
                    .map(|(ch, pre)| {
                        let ch_idx = *ch;
                        let plane = &self.planes[ch_idx];
                        s.spawn(move || {
                            (
                                ch_idx,
                                ChannelPyramid::build_with_precomputed(plane, sample_count, pre),
                            )
                        })
                    })
                    .collect();
                handles
                    .into_iter()
                    .map(|h| h.join().expect("pyramid worker thread panicked"))
                    .collect()
            });
            for (ch, pyr) in built {
                self.pyramids[ch] = Some(pyr);
            }
        } else {
            for ch in missing {
                let mut pre = std::mem::take(&mut self.precomputed_l0[ch]);
                self.pyramids[ch] = Some(ChannelPyramid::build_with_precomputed(
                    &self.planes[ch],
                    sample_count,
                    &mut pre,
                ));
            }
        }
    }

    /// O(1) channel summary `(initial_level, final_level, exact_edge_count)` when pyramids are built,
    /// or a chunk-aware bit-parallel pass (O(1) per constant chunk) otherwise.
    pub fn quick_channel_summary(&self, channel: usize) -> Result<(u8, u8, u64)> {
        if channel >= self.channels.len() {
            return Err(CoreError::ChannelOutOfRange(channel, self.channels.len()));
        }
        if self.sample_count == 0 {
            return Ok((0, 0, 0));
        }
        let plane = &self.planes[channel];
        let initial = bit_at(plane, 0);
        let final_lvl = bit_at(plane, self.sample_count - 1);
        if let Some(pyr) = &self.pyramids[channel] {
            return Ok((initial, final_lvl, pyr.total_edges()));
        }

        let full_words = (self.sample_count / 64) as usize;
        let rem_bits = (self.sample_count % 64) as u32;
        let mut prev_bit = initial as u64;
        let mut edges = 0u64;
        let mut seen = 0usize;

        for chunk_idx in 0..plane.num_chunks() {
            if seen >= full_words {
                break;
            }
            let resolved = plane.resolve_chunk(chunk_idx)?;
            let take = resolved.len_words().min(full_words - seen);
            if take == 0 {
                continue;
            }
            if let Some(val) = resolved.const_value() {
                let bit = val & 1;
                if bit != prev_bit {
                    edges += 1;
                }
                prev_bit = bit;
            } else if let Some(slice) = resolved.as_slice() {
                for &w in &slice[..take] {
                    let shifted = (w << 1) | prev_bit;
                    edges += (w ^ shifted).count_ones() as u64;
                    prev_bit = (w >> 63) & 1;
                }
            }
            seen += take;
        }
        if rem_bits > 0 {
            let w = plane.try_get_word(full_words)?.unwrap_or(0);
            let mask = (1u64 << rem_bits) - 1;
            let shifted = (w << 1) | prev_bit;
            edges += ((w ^ shifted) & mask).count_ones() as u64;
        }
        Ok((initial, final_lvl, edges))
    }

    /// Query `num_bins` peak/glitch-preserving summary bins for `[start_sample, end_sample)`.
    pub fn query_bins(
        &mut self,
        channel: usize,
        start_sample: u64,
        end_sample: u64,
        num_bins: usize,
    ) -> Result<Vec<SummaryBin>> {
        if channel >= self.channels.len() {
            return Err(CoreError::ChannelOutOfRange(channel, self.channels.len()));
        }
        if self.pyramids[channel].is_none() {
            let mut pre = std::mem::take(&mut self.precomputed_l0[channel]);
            self.pyramids[channel] = Some(ChannelPyramid::build_with_precomputed(
                &self.planes[channel],
                self.sample_count,
                &mut pre,
            ));
        }
        let pyramid = self.pyramids[channel].as_ref().expect("pyramid built");
        Ok(pyramid.query(
            &self.planes[channel],
            self.sample_count,
            start_sample,
            end_sample,
            num_bins,
        ))
    }

    /// Read-only `query_bins` usable under a shared `&CaptureStore` lock once `build_pyramids()`
    /// has run. During live streaming, uses precomputed chunk L0 summaries and constant-chunk
    /// metadata so zoomed-out overview rendering never faults spilled chunks off disk.
    pub fn query_bins_readonly(
        &self,
        channel: usize,
        start_sample: u64,
        end_sample: u64,
        num_bins: usize,
    ) -> Result<Vec<SummaryBin>> {
        if channel >= self.channels.len() {
            return Err(CoreError::ChannelOutOfRange(channel, self.channels.len()));
        }
        if let Some(pyramid) = &self.pyramids[channel] {
            return Ok(pyramid.query(
                &self.planes[channel],
                self.sample_count,
                start_sample,
                end_sample,
                num_bins,
            ));
        }

        let plane = &self.planes[channel];
        let start = start_sample.min(self.sample_count);
        let end = end_sample.min(self.sample_count);
        if self.sample_count == 0 || num_bins == 0 || start >= end {
            return Ok(Vec::new());
        }
        let span = end - start;
        let actual_bins = (num_bins as u64).min(span) as usize;
        if span / (actual_bins as u64).max(1) <= 512 {
            let empty = ChannelPyramid::default();
            return Ok(empty.query(plane, self.sample_count, start, end, num_bins));
        }

        let precomputed = &self.precomputed_l0[channel];
        let mut out = Vec::with_capacity(actual_bins);
        for i in 0..actual_bins {
            let bin_start = start + ((span as u128 * i as u128) / actual_bins as u128) as u64;
            let bin_end = start + ((span as u128 * (i as u128 + 1)) / actual_bins as u128) as u64;
            let bin_end = bin_end.max(bin_start + 1).min(end);
            out.push(summarize_live_bin(plane, precomputed, bin_start, bin_end));
        }
        Ok(out)
    }

    /// Fast bit-parallel scan returning all edges on `channel` within `[start, end)`.
    /// An edge at sample `s > 0` exists iff `sample_at(ch, s) != sample_at(ch, s - 1)`.
    pub fn edges_in_range(
        &self,
        channel: usize,
        start: u64,
        end: u64,
        max_edges: Option<usize>,
    ) -> Result<Vec<Edge>> {
        if channel >= self.channels.len() {
            return Err(CoreError::ChannelOutOfRange(channel, self.channels.len()));
        }
        if self.sample_count < 2 || start >= end {
            return Ok(Vec::new());
        }

        let plane = &self.planes[channel];
        let s_start = start.max(1).min(self.sample_count);
        let s_end = end.min(self.sample_count);
        if s_start >= s_end {
            return Ok(Vec::new());
        }

        let limit = max_edges.unwrap_or(usize::MAX);
        if limit == 0 {
            return Ok(Vec::new());
        }
        let mut edges = Vec::new();

        let first_word = (s_start / 64) as usize;
        let last_word = ((s_end - 1) / 64) as usize;
        let mut chunk_idx = first_word >> BITPLANE_CHUNK_SHIFT;
        let last_chunk_idx = last_word >> BITPLANE_CHUNK_SHIFT;

        while chunk_idx <= last_chunk_idx {
            let resolved = plane.resolve_chunk(chunk_idx)?;
            let chunk_base_word = chunk_idx << BITPLANE_CHUNK_SHIFT;
            let chunk_start_sample = (chunk_base_word as u64) * 64;

            if let Some(const_val) = resolved.const_value() {
                let const_bit = (const_val & 1) as u8;
                if chunk_start_sample >= s_start
                    && chunk_start_sample < s_end
                    && self.level_before_word(channel, chunk_base_word)? != const_bit as u64
                {
                    edges.push(Edge {
                        sample: chunk_start_sample,
                        level: const_bit,
                    });
                    if edges.len() >= limit {
                        return Ok(edges);
                    }
                }
                chunk_idx += 1;
                continue;
            }

            let Some(slice) = resolved.as_slice() else {
                chunk_idx += 1;
                continue;
            };
            let lo_off = first_word.saturating_sub(chunk_base_word);
            let hi_off = (last_word - chunk_base_word).min(slice.len().saturating_sub(1));
            if slice.is_empty() || lo_off > hi_off {
                chunk_idx += 1;
                continue;
            }

            let first_w_idx = chunk_base_word + lo_off;
            let mut prev_bit = if first_w_idx == 0 {
                slice[lo_off] & 1
            } else if lo_off > 0 {
                (slice[lo_off - 1] >> 63) & 1
            } else {
                self.level_before_word(channel, first_w_idx)?
            };

            for (rel, &word) in slice[lo_off..=hi_off].iter().enumerate() {
                let w_idx = first_w_idx + rel;
                let shifted = (word << 1) | prev_bit;
                let mut diff = word ^ shifted;
                prev_bit = (word >> 63) & 1;

                let word_base = (w_idx as u64) * 64;
                if w_idx == first_word {
                    let low_bit = (s_start - word_base) as u32;
                    diff &= !((1u64 << low_bit) - 1);
                }
                if w_idx == last_word {
                    let valid_bits = (s_end - word_base) as u32;
                    if valid_bits < 64 {
                        diff &= (1u64 << valid_bits) - 1;
                    }
                }

                while diff != 0 {
                    let tz = diff.trailing_zeros() as u64;
                    let sample = word_base + tz;
                    let level = ((word >> tz) & 1) as u8;
                    edges.push(Edge { sample, level });
                    if edges.len() >= limit {
                        return Ok(edges);
                    }
                    diff &= diff - 1;
                }
            }
            chunk_idx += 1;
        }

        Ok(edges)
    }

    /// Bit-parallel backward scan returning the latest edge on `channel` with `sample <= max_sample_inclusive`.
    /// Uses the channel's summary pyramid for `O(log N)` flat-region skipping when available.
    pub fn find_prev_edge(
        &self,
        channel: usize,
        max_sample_inclusive: u64,
    ) -> Result<Option<Edge>> {
        if channel >= self.channels.len() {
            return Err(CoreError::ChannelOutOfRange(channel, self.channels.len()));
        }
        if self.sample_count < 2 || max_sample_inclusive == 0 {
            return Ok(None);
        }

        let plane = &self.planes[channel];
        if let Some(pyr) = &self.pyramids[channel] {
            return Ok(pyr
                .find_prev_edge(plane, self.sample_count, max_sample_inclusive)
                .map(|(sample, level)| Edge { sample, level }));
        }

        let limit = max_sample_inclusive.min(self.sample_count - 1);
        Ok(scan_prev_edge_raw(plane, 1, limit).map(|(sample, level)| Edge { sample, level }))
    }

    /// Bit-parallel forward scan returning the earliest edge on `channel` with `sample >= min_sample_inclusive`.
    /// Uses the channel's summary pyramid for `O(log N)` flat-region skipping when available.
    pub fn find_next_edge(
        &self,
        channel: usize,
        min_sample_inclusive: u64,
    ) -> Result<Option<Edge>> {
        if channel >= self.channels.len() {
            return Err(CoreError::ChannelOutOfRange(channel, self.channels.len()));
        }
        if self.sample_count < 2 || min_sample_inclusive >= self.sample_count {
            return Ok(None);
        }

        let plane = &self.planes[channel];
        if let Some(pyr) = &self.pyramids[channel] {
            return Ok(pyr
                .find_next_edge(plane, self.sample_count, min_sample_inclusive)
                .map(|(sample, level)| Edge { sample, level }));
        }

        let s_start = min_sample_inclusive.max(1);
        Ok(scan_next_edge_raw(plane, s_start, self.sample_count)
            .map(|(sample, level)| Edge { sample, level }))
    }

    /// Inspect the contiguous HIGH or LOW pulse containing `sample` on `channel`.
    ///
    /// Returns `Ok(None)` when the capture is empty or the channel has no transitions at all.
    pub fn inspect_pulse_at(
        &self,
        channel: usize,
        sample: u64,
    ) -> Result<Option<PulseMeasurement>> {
        let info = self.channel_info(channel)?;
        if self.sample_count == 0 {
            return Ok(None);
        }
        let clamped = sample.min(self.sample_count - 1);
        let level = self.sample_at(channel, clamped)?;
        let prev = self.find_prev_edge(channel, clamped)?;
        let next = self.find_next_edge(channel, clamped.saturating_add(1))?;

        if prev.is_none() && next.is_none() {
            return Ok(None);
        }

        let start_sample = prev.map_or(0, |e| e.sample);
        let end_sample = next.map_or(self.sample_count, |e| e.sample);
        let bounded = prev.is_some() && next.is_some();
        let width_samples = end_sample.saturating_sub(start_sample);
        let us_per_sample = 1_000_000.0 / self.sample_rate as f64;
        let width_us = width_samples as f64 * us_per_sample;

        let mut period_us = None;
        let mut freq_hz = None;
        let mut duty_percent = None;

        if let (Some(e0), Some(e1)) = (prev, next) {
            let period_samples = match self.find_next_edge(channel, e1.sample.saturating_add(1))? {
                Some(e2) if e2.sample > e0.sample => Some(e2.sample - e0.sample),
                _ if e0.sample > 0 => self
                    .find_prev_edge(channel, e0.sample - 1)?
                    .and_then(|ep| e1.sample.checked_sub(ep.sample))
                    .filter(|&p| p > 0),
                _ => None,
            };

            if let Some(p) = period_samples {
                period_us = Some(p as f64 * us_per_sample);
                freq_hz = Some(self.sample_rate as f64 / p as f64);
                duty_percent = Some((width_samples as f64 / p as f64) * 100.0);
            }
        }

        Ok(Some(PulseMeasurement {
            channel,
            channel_name: info.name.clone(),
            level,
            start_sample,
            end_sample,
            bounded,
            width_samples,
            width_us,
            period_us,
            freq_hz,
            duty_percent,
        }))
    }

    /// Compute visible edge endpoints and nearest off-screen edges for each requested channel
    /// relative to viewport `[start_sample, end_sample)`.
    pub fn channel_viewport_activity(
        &self,
        channels: &[usize],
        start_sample: u64,
        end_sample: u64,
    ) -> Result<Vec<ChannelActivityBounds>> {
        let targets: Vec<usize> = if channels.is_empty() {
            (0..self.channels.len()).collect()
        } else {
            channels.to_vec()
        };

        let s0 = start_sample.min(self.sample_count);
        let s1 = end_sample.min(self.sample_count).max(s0);
        let mut out = Vec::with_capacity(targets.len());

        for ch in targets {
            let _ = self.channel_info(ch)?;
            let first_visible_edge = if s0 < s1 {
                self.find_next_edge(ch, s0)?
                    .filter(|e| e.sample < s1)
                    .map(|e| e.sample)
            } else {
                None
            };
            let last_visible_edge = if s0 < s1 {
                self.find_prev_edge(ch, s1 - 1)?
                    .filter(|e| e.sample >= s0)
                    .map(|e| e.sample)
            } else {
                None
            };
            let prev_offscreen_edge = if s0 > 0 {
                self.find_prev_edge(ch, s0 - 1)?.map(|e| e.sample)
            } else {
                None
            };
            let next_offscreen_edge = self.find_next_edge(ch, s1)?.map(|e| e.sample);

            out.push(ChannelActivityBounds {
                channel: ch,
                first_visible_edge,
                last_visible_edge,
                prev_offscreen_edge,
                next_offscreen_edge,
            });
        }

        Ok(out)
    }

    /// Compute full statistics for `channel` (edge counts, duty cycle, pulse widths, estimated frequency).
    pub fn channel_stats(&self, channel: usize) -> Result<ChannelStats> {
        let info = self.channel_info(channel)?;
        if self.sample_count == 0 {
            return Ok(ChannelStats {
                channel,
                name: info.name.clone(),
                sample_count: 0,
                initial_level: 0,
                final_level: 0,
                edge_count: 0,
                rising_edges: 0,
                falling_edges: 0,
                high_samples: 0,
                duty_cycle: 0.0,
                min_pulse_samples: None,
                max_pulse_samples: None,
                min_pulse_us: None,
                max_pulse_us: None,
                estimated_freq_hz: None,
            });
        }

        let plane = &self.planes[channel];
        let full_words = (self.sample_count / 64) as usize;
        let rem_bits = (self.sample_count % 64) as u32;
        let mut high_samples: u64 = 0;
        let mut seen = 0usize;
        for chunk_idx in 0..plane.num_chunks() {
            if seen >= full_words {
                break;
            }
            let resolved = plane.resolve_chunk(chunk_idx)?;
            let take = resolved.len_words().min(full_words - seen);
            if let Some(val) = resolved.const_value() {
                if val != 0 {
                    high_samples += (take as u64) * 64;
                }
            } else if let Some(slice) = resolved.as_slice() {
                for &w in &slice[..take] {
                    high_samples += w.count_ones() as u64;
                }
            }
            seen += take;
        }
        if rem_bits > 0 {
            let mask = (1u64 << rem_bits) - 1;
            high_samples += (plane.try_get_word(full_words)?.unwrap_or(0) & mask).count_ones() as u64;
        }

        let edges = self.edges_in_range(channel, 0, self.sample_count, None)?;
        let mut rising = 0u64;
        let mut falling = 0u64;
        let mut min_pulse: Option<u64> = None;
        let mut max_pulse: Option<u64> = None;
        let mut first_rising: Option<u64> = None;
        let mut last_rising: Option<u64> = None;

        for (i, e) in edges.iter().enumerate() {
            if e.level == 1 {
                rising += 1;
                if first_rising.is_none() {
                    first_rising = Some(e.sample);
                }
                last_rising = Some(e.sample);
            } else {
                falling += 1;
            }
            if i > 0 {
                let width = e.sample - edges[i - 1].sample;
                min_pulse = Some(min_pulse.map_or(width, |m| m.min(width)));
                max_pulse = Some(max_pulse.map_or(width, |m| m.max(width)));
            }
        }

        let estimated_freq_hz = match (first_rising, last_rising) {
            (Some(a), Some(b)) if rising >= 2 && b > a => {
                let avg_period_samples = (b - a) as f64 / (rising - 1) as f64;
                Some(self.sample_rate as f64 / avg_period_samples)
            }
            _ => None,
        };

        let sample_us = 1_000_000.0 / self.sample_rate as f64;
        Ok(ChannelStats {
            channel,
            name: info.name.clone(),
            sample_count: self.sample_count,
            initial_level: bit_at(plane, 0),
            final_level: bit_at(plane, self.sample_count - 1),
            edge_count: edges.len() as u64,
            rising_edges: rising,
            falling_edges: falling,
            high_samples,
            duty_cycle: high_samples as f64 / self.sample_count as f64,
            min_pulse_samples: min_pulse,
            max_pulse_samples: max_pulse,
            min_pulse_us: min_pulse.map(|p| p as f64 * sample_us),
            max_pulse_us: max_pulse.map(|p| p as f64 * sample_us),
            estimated_freq_hz,
        })
    }

    /// Detect narrow or anomalous runt pulses across the specified channels.
    ///
    /// Using [`crate::GlitchMode::RuntRatio`] compares each pulse width against the channel's
    /// own median pulse width so high-frequency clocks (e.g. 25 MHz SPI_CLK) are not false-flagged.
    /// Streams edges via `find_next_edge` (pyramid-accelerated) so billion-sample captures
    /// never allocate unbounded edge buffers.
    ///
    /// `max_results` (`0` = unlimited) is shared fairly between the channels, see
    /// [`CaptureStore::scan_glitches_in_range`], which also reports what was left out.
    pub fn find_glitches(
        &self,
        channels: &[usize],
        mode: crate::types::GlitchMode,
        max_results: usize,
    ) -> Result<Vec<crate::types::GlitchPulse>> {
        self.find_glitches_in_range(channels, mode, 0, None, max_results)
    }

    /// [`CaptureStore::find_glitches`] restricted to `[start_sample, end_sample)`.
    pub fn find_glitches_in_range(
        &self,
        channels: &[usize],
        mode: crate::types::GlitchMode,
        start_sample: u64,
        end_sample: Option<u64>,
        max_results: usize,
    ) -> Result<Vec<crate::types::GlitchPulse>> {
        // Nobody sees the counts here, so do not count past what can be returned.
        self.scan_glitches_counting(
            channels,
            mode,
            start_sample,
            end_sample,
            max_results,
            max_results as u64,
        )
        .map(|scan| scan.glitches)
    }

    /// Scan `[start_sample, end_sample)` for glitches and say what the result leaves out.
    ///
    /// Every requested channel is scanned (each once, even if listed twice; an empty list
    /// means all). When more than `max_results` glitches exist (`0` = unlimited), the cap is
    /// shared fairly: channels with few glitches keep all of theirs and the noisy ones split
    /// the rest evenly, each keeping its earliest. The glitches are sorted by start sample.
    ///
    /// Counting stops at [`GLITCH_COUNT_LIMIT`] glitches per channel (or at `max_results` if
    /// that is higher); such a count is marked `found_is_lower_bound`.
    pub fn scan_glitches_in_range(
        &self,
        channels: &[usize],
        mode: crate::types::GlitchMode,
        start_sample: u64,
        end_sample: Option<u64>,
        max_results: usize,
    ) -> Result<crate::types::GlitchScan> {
        self.scan_glitches_counting(
            channels,
            mode,
            start_sample,
            end_sample,
            max_results,
            GLITCH_COUNT_LIMIT.max(max_results as u64),
        )
    }

    /// `count_limit` bounds how many glitches are counted per channel; it only applies when
    /// `max_results` does (`max_results > 0`) and must not be below it.
    fn scan_glitches_counting(
        &self,
        channels: &[usize],
        mode: crate::types::GlitchMode,
        start_sample: u64,
        end_sample: Option<u64>,
        max_results: usize,
        count_limit: u64,
    ) -> Result<crate::types::GlitchScan> {
        use crate::types::{GlitchChannelCount, GlitchPulse, GlitchScan};

        let s_end = end_sample
            .unwrap_or(self.sample_count)
            .min(self.sample_count);
        let cap = if max_results == 0 { usize::MAX } else { max_results };
        let count_limit = if max_results == 0 { u64::MAX } else { count_limit };

        let mut target_channels: Vec<usize> = if channels.is_empty() {
            (0..self.channels.len()).collect()
        } else {
            channels.to_vec()
        };
        target_channels.sort_unstable();
        target_channels.dedup();
        for &ch in &target_channels {
            self.channel_info(ch)?;
        }

        let mut scans: Vec<ChannelGlitches> = Vec::with_capacity(target_channels.len());
        for &ch in &target_channels {
            scans.push(self.scan_channel_glitches(ch, mode, start_sample, s_end, cap, count_limit)?);
            // A channel's share only shrinks as more channels are scanned, so the surplus can
            // go now: about `max_results` pulses are held between channels, not that many
            // for each of them.
            let found: Vec<usize> = scans.iter().map(|s| s.kept.len()).collect();
            for (scan, share) in scans.iter_mut().zip(fair_shares(&found, cap)) {
                if share < scan.kept.len() {
                    scan.kept.truncate(share);
                    scan.kept.shrink_to_fit();
                }
            }
        }

        let sample_us = 1_000_000.0 / self.sample_rate as f64;
        let mut glitches = Vec::with_capacity(scans.iter().map(|s| s.kept.len()).sum());
        let mut counts = Vec::with_capacity(scans.len());
        for (&ch, scan) in target_channels.iter().zip(scans) {
            let name = &self.channels[ch].name;
            counts.push(GlitchChannelCount {
                channel: ch,
                channel_name: name.clone(),
                found: scan.found,
                returned: scan.kept.len(),
                found_is_lower_bound: scan.found_is_lower_bound,
            });
            glitches.extend(scan.kept.into_iter().map(|(start, end, level)| GlitchPulse {
                channel: ch,
                channel_name: name.clone(),
                start_sample: start,
                end_sample: end,
                width_samples: end - start,
                width_us: (end - start) as f64 * sample_us,
                level,
            }));
        }
        glitches.sort_by_key(|g| (g.start_sample, g.channel));
        Ok(GlitchScan {
            truncated: counts.iter().any(GlitchChannelCount::is_truncated),
            glitches,
            channels: counts,
        })
    }

    /// Scan one channel, keeping its first `keep` glitches and counting up to `count_limit`.
    fn scan_channel_glitches(
        &self,
        ch: usize,
        mode: crate::types::GlitchMode,
        start_sample: u64,
        s_end: u64,
        keep: usize,
        count_limit: u64,
    ) -> Result<ChannelGlitches> {
        use crate::types::GlitchMode;

        const MEDIAN_SAMPLE_LIMIT: usize = 32_768;

        let mut out = ChannelGlitches::default();
        if start_sample >= s_end {
            return Ok(out);
        }

        // O(1) skip for stuck / single-edge channels when pyramid is available.
        if let Some(pyr) = &self.pyramids[ch] {
            if pyr.total_edges() < 2 {
                return Ok(out);
            }
        }

        // First edge on the whole channel: used for the full-channel median
        // so narrow zoom windows still know the true median pulse width.
        let Some(first_edge) = self.find_next_edge(ch, 1)? else {
            return Ok(out);
        };

        let threshold_samples: f64 = match mode {
            GlitchMode::SingleSample => 1.0,
            GlitchMode::MaxWidthSamples { max_samples } => max_samples.max(1) as f64,
            GlitchMode::RuntRatio { ratio } => {
                let mut widths: Vec<u64> = Vec::with_capacity(256);
                let mut prev = first_edge;
                while widths.len() < MEDIAN_SAMPLE_LIMIT {
                    let Some(next) = self.find_next_edge(ch, prev.sample + 1)? else {
                        break;
                    };
                    widths.push(next.sample.saturating_sub(prev.sample));
                    prev = next;
                }
                if widths.is_empty() {
                    return Ok(out);
                }
                if widths.len() < 6 {
                    1.0
                } else {
                    widths.sort_unstable();
                    let median = widths[widths.len() / 2] as f64;
                    let r = ratio.clamp(0.01, 0.95);
                    (median * r).floor().max(0.0)
                }
            }
        };

        if threshold_samples < 1.0 {
            return Ok(out);
        }

        let Some(mut prev) = self.find_next_edge(ch, start_sample.max(1))? else {
            return Ok(out);
        };
        while prev.sample < s_end {
            let Some(next) = self.find_next_edge(ch, prev.sample + 1)? else {
                break;
            };
            if next.sample > s_end {
                break;
            }
            let width = next.sample.saturating_sub(prev.sample);
            if width > 0 && (width as f64) <= threshold_samples {
                if out.found >= count_limit {
                    out.found_is_lower_bound = true;
                    break;
                }
                out.found += 1;
                if out.kept.len() < keep {
                    out.kept.push((prev.sample, next.sample, prev.level));
                }
            }
            prev = next;
        }
        Ok(out)
    }
}

/// How many glitches [`CaptureStore::scan_glitches_in_range`] counts on one channel before it
/// settles for a lower bound, so that a fast clock in a huge capture cannot stall a scan.
pub const GLITCH_COUNT_LIMIT: u64 = 1_000_000;

/// One channel's part of a glitch scan.
#[derive(Default)]
struct ChannelGlitches {
    found: u64,
    found_is_lower_bound: bool,
    /// Start sample, end sample and level of the earliest glitches.
    kept: Vec<(u64, u64, u8)>,
}

/// Split `cap` between channels that have `found` glitches each: whoever needs no more than
/// an even share gets everything, the others split what remains (the first ones get the odd
/// extra).
fn fair_shares(found: &[usize], cap: usize) -> Vec<usize> {
    let mut order: Vec<usize> = (0..found.len()).collect();
    order.sort_by_key(|&i| found[i]);
    let mut shares = vec![0; found.len()];
    let mut left = cap;
    for (done, &i) in order.iter().enumerate() {
        let even = left / (found.len() - done);
        if found[i] > even {
            // This channel and all that follow want more than an even share.
            let mut noisy = order[done..].to_vec();
            noisy.sort_unstable();
            let extra = left % noisy.len();
            for (n, &i) in noisy.iter().enumerate() {
                shares[i] = (even + usize::from(n < extra)).min(found[i]);
            }
            break;
        }
        shares[i] = found[i];
        left -= found[i];
    }
    shares
}

/// Hacker's Delight 7-3 SWAR 8x8 bit-matrix transpose.
/// Converts 8 consecutive 8-channel sample bytes packed in LE `u64` into 8 per-channel bytes, and
/// back (a transpose is its own inverse).
#[inline]
pub(crate) fn transpose_8x8(mut x: u64) -> u64 {
    let t = (x ^ (x >> 7)) & 0x00AA_00AA_00AA_00AA;
    x ^= t ^ (t << 7);
    let t = (x ^ (x >> 14)) & 0x0000_CCCC_0000_CCCC;
    x ^= t ^ (t << 14);
    let t = (x ^ (x >> 28)) & 0x0000_0000_F0F0_F0F0;
    x ^= t ^ (t << 28);
    x
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::GlitchMode;

    /// D0 has `noisy` single-sample spikes; D1 has one, near the end; D2 is silent.
    fn noisy_and_quiet_store(noisy: u64) -> CaptureStore {
        let mut store = CaptureStore::with_default_channels(1_000_000, 3).unwrap();
        let len = noisy * 4 + 100;
        for ch in 0..3 {
            store.fill_range(ch, 0, len, false).unwrap();
        }
        for i in 0..noisy {
            store.set_sample(0, 10 + i * 4, true).unwrap();
        }
        store.set_sample(1, len - 20, true).unwrap();
        store
    }

    #[test]
    fn a_noisy_channel_does_not_hide_a_glitch_on_a_quiet_one() {
        let store = noisy_and_quiet_store(500);
        let glitches = store.find_glitches(&[], GlitchMode::SingleSample, 100).unwrap();
        assert_eq!(glitches.len(), 100);
        assert_eq!(glitches.iter().filter(|g| g.channel == 1).count(), 1);
        assert!(glitches.windows(2).all(|w| w[0].start_sample <= w[1].start_sample));

        let scan = store
            .scan_glitches_in_range(&[0, 1, 2, 0], GlitchMode::SingleSample, 0, None, 100)
            .unwrap();
        assert_eq!(scan.glitches, glitches);
        assert!(scan.truncated);
        let counts: Vec<_> = scan
            .channels
            .iter()
            .map(|c| (c.channel, c.found, c.returned, c.found_is_lower_bound))
            .collect();
        assert_eq!(counts, [(0, 500, 99, false), (1, 1, 1, false), (2, 0, 0, false)]);

        // Exactly as many as fit is not a truncation; neither is an unlimited scan.
        for max in [501, 0] {
            let all = store
                .scan_glitches_in_range(&[], GlitchMode::SingleSample, 0, None, max)
                .unwrap();
            assert!(!all.truncated);
            assert_eq!(all.glitches.len(), 501);
        }
    }

    #[test]
    fn a_glitch_count_that_stopped_early_says_it_is_a_lower_bound() {
        let store = noisy_and_quiet_store(500);
        let scan = |limit| {
            store
                .scan_glitches_counting(&[], GlitchMode::SingleSample, 0, None, 10, limit)
                .unwrap()
        };
        let stopped = scan(200);
        assert!(stopped.truncated);
        assert_eq!(stopped.channels[0].found, 200);
        assert!(stopped.channels[0].found_is_lower_bound);
        assert!(!stopped.channels[1].found_is_lower_bound);
        // A count that ends exactly at the limit is still exact.
        assert!(!scan(500).channels[0].found_is_lower_bound);
    }

    #[test]
    fn fair_shares_fill_quiet_channels_first_and_never_exceed_the_cap() {
        assert_eq!(fair_shares(&[1000, 1, 1000, 0], 100), [50, 1, 49, 0]);
        assert_eq!(fair_shares(&[3, 2], 100), [3, 2]);
        assert_eq!(fair_shares(&[9, 9, 9], 2), [1, 1, 0]);
        assert_eq!(fair_shares(&[9, 1], usize::MAX), [9, 1]);
        assert_eq!(fair_shares(&[], 5), Vec::<usize>::new());
    }

    #[test]
    fn edges_in_range_zero_limit_returns_empty() {
        let mut store = CaptureStore::with_default_channels(1_000_000, 1).unwrap();
        store.fill_range(0, 0, 200, false).unwrap();
        store.fill_range(0, 64, 100, true).unwrap();
        assert!(store.edges_in_range(0, 0, 200, Some(0)).unwrap().is_empty());
        // Sanity: without the zero limit the edges are present.
        assert!(!store.edges_in_range(0, 0, 200, None).unwrap().is_empty());
    }

    #[test]
    fn runt_ratio_does_not_false_flag_three_pulse_cs_channel() {
        // Widths [375, 40, 195]: a 40-wide inter-transaction gap must not be
        // flagged as a runt (median-based detection needs >= 6 pulses).
        let mut store =
            CaptureStore::new(1_000_000, vec![ChannelInfo::new(0, "SPI_CS")]).unwrap();
        store.fill_range(0, 0, 1_000, false).unwrap();
        store.fill_range(0, 10, 385, true).unwrap(); // 375 high
        store.fill_range(0, 425, 620, true).unwrap(); // 40 low gap, then 195 high

        let glitches = store
            .find_glitches(&[0], GlitchMode::RuntRatio { ratio: 0.25 }, 100)
            .unwrap();
        assert!(glitches.is_empty(), "unexpected glitches: {glitches:?}");
    }

    #[test]
    fn find_glitches_in_range_restricts_window_and_validates_channels() {
        let mut store =
            CaptureStore::new(1_000_000, vec![ChannelInfo::new(0, "SIG")]).unwrap();
        store.fill_range(0, 0, 2_000, false).unwrap();
        for s in [100u64, 500, 1_100] {
            store.set_sample(0, s, true).unwrap();
        }

        let glitches = store
            .find_glitches_in_range(&[0], GlitchMode::SingleSample, 300, Some(1_000), 0)
            .unwrap();
        assert_eq!(glitches.len(), 1);
        assert_eq!(glitches[0].start_sample, 500);
        assert_eq!(glitches[0].width_samples, 1);
        assert!(glitches
            .iter()
            .all(|g| g.start_sample >= 300 && g.start_sample < 1_000));

        // Invalid channel is rejected even for an empty range.
        assert!(matches!(
            store.find_glitches_in_range(&[99], GlitchMode::SingleSample, 500, Some(500), 0),
            Err(CoreError::ChannelOutOfRange(99, 1))
        ));
        // Empty range with a valid channel returns no glitches.
        assert!(store
            .find_glitches_in_range(&[0], GlitchMode::SingleSample, 500, Some(500), 0)
            .unwrap()
            .is_empty());
    }
}
