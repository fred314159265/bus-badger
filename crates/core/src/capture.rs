use crate::error::{CoreError, Result};
use crate::pyramid::{bit_at, ChannelPyramid, SummaryBin};
use crate::types::{ChannelActivityBounds, ChannelInfo, ChannelStats, Edge, PulseMeasurement};

/// Planar bit-packed logic capture store with per-channel multi-resolution summary pyramids.
///
/// Each channel is stored as `Vec<u64>` (64 samples per word, LSB = earliest sample).
/// This layout directly matches DSLogic's `LA_CROSS_DATA` hardware format, consumes only
/// 1 bit per sample per channel, and enables bit-parallel edge scanning & pyramid queries.
#[derive(Debug, Clone)]
pub struct CaptureStore {
    sample_rate: u64,
    sample_count: u64,
    trigger_sample: Option<u64>,
    channels: Vec<ChannelInfo>,
    words: Vec<Vec<u64>>,
    pyramids: Vec<Option<ChannelPyramid>>,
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
        Ok(Self {
            sample_rate,
            sample_count: 0,
            trigger_sample: None,
            channels,
            words: vec![Vec::new(); n],
            pyramids: vec![None; n],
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
        for ch_words in &mut store.words {
            ch_words.resize(word_count, 0);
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

    /// Set a single sample bit on a channel (grows `sample_count` if `sample >= sample_count`).
    #[inline]
    pub fn set_sample(&mut self, channel: usize, sample: u64, high: bool) -> Result<()> {
        if channel >= self.channels.len() {
            return Err(CoreError::ChannelOutOfRange(channel, self.channels.len()));
        }
        let word_idx = (sample / 64) as usize;
        let bit_off = (sample % 64) as u32;
        if sample >= self.sample_count {
            self.sample_count = sample + 1;
            let needed = (self.sample_count as usize).div_ceil(64);
            for w in &mut self.words {
                if w.len() < needed {
                    w.resize(needed, 0);
                }
            }
        }
        if high {
            self.words[channel][word_idx] |= 1u64 << bit_off;
        } else {
            self.words[channel][word_idx] &= !(1u64 << bit_off);
        }
        self.pyramids[channel] = None;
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
            self.sample_count = end;
            let needed = (self.sample_count as usize).div_ceil(64);
            for w in &mut self.words {
                if w.len() < needed {
                    w.resize(needed, 0);
                }
            }
        }
        let ch_words = &mut self.words[channel];
        let mut pos = start;
        while pos < end {
            let word_idx = (pos / 64) as usize;
            let bit_off = (pos % 64) as u32;
            let take = ((64 - bit_off) as u64).min(end - pos) as u32;
            let mask = if take == 64 {
                u64::MAX
            } else {
                ((1u64 << take) - 1) << bit_off
            };
            if high {
                ch_words[word_idx] |= mask;
            } else {
                ch_words[word_idx] &= !mask;
            }
            pos += take as u64;
        }
        self.pyramids[channel] = None;
        Ok(())
    }

    /// Pre-allocate planar bitplane storage for at least `additional_samples` more samples.
    pub fn reserve_samples(&mut self, additional_samples: u64) {
        let target_samples = self.sample_count.saturating_add(additional_samples);
        let needed_words = (target_samples as usize).div_ceil(64);
        for w in &mut self.words {
            if w.capacity() < needed_words {
                w.reserve(needed_words - w.len());
            }
        }
    }

    /// Append interleaved samples where each sample is a bitmask in `u64` (bit `i` = channel `i`).
    pub fn push_interleaved_samples(&mut self, samples: &[u64]) {
        if samples.is_empty() {
            return;
        }
        let start = self.sample_count;
        let new_count = start + samples.len() as u64;
        let needed_words = (new_count as usize).div_ceil(64);
        for w in &mut self.words {
            if w.len() < needed_words {
                w.resize(needed_words, 0);
            }
        }
        let n_ch = self.channels.len();
        for (offset, &mask) in samples.iter().enumerate() {
            let idx = start + offset as u64;
            let word_idx = (idx / 64) as usize;
            let bit = 1u64 << ((idx % 64) as u32);
            let mut m = mask;
            while m != 0 {
                let ch = m.trailing_zeros() as usize;
                if ch < n_ch {
                    self.words[ch][word_idx] |= bit;
                }
                m &= m - 1;
            }
        }
        self.sample_count = new_count;
        self.pyramids.fill(None);
    }

    /// Fast block-transposed append of raw interleaved sigrok sample bytes (`unit_bytes` in `1..=8`).
    ///
    /// Uses a constant-64-sample fast path (matching >99% of blocks in compressed `.sr` captures)
    /// and a 12-op SWAR 8x8 bit-matrix transpose for active blocks on 1-byte (<=8ch) and
    /// 2-byte (<=16ch) captures.
    pub fn push_interleaved_bytes(&mut self, data: &[u8], unit_bytes: usize) {
        if data.is_empty() || unit_bytes == 0 || unit_bytes > 8 {
            return;
        }
        let total_samples = data.len() / unit_bytes;
        if total_samples == 0 {
            return;
        }

        let n_ch = self.channels.len();
        let mut consumed = 0usize;

        // Align head up to a 64-sample boundary if needed.
        let head_rem = (self.sample_count % 64) as usize;
        if head_rem != 0 {
            let take = (64 - head_rem).min(total_samples);
            self.push_interleaved_bytes_scalar(&data[..take * unit_bytes], unit_bytes);
            consumed += take;
        }

        let aligned_samples = total_samples - consumed;
        let full_blocks = aligned_samples / 64;
        if full_blocks > 0 && (unit_bytes == 1 || unit_bytes == 2) {
            let target_words = (self.sample_count as usize / 64) + full_blocks;
            for w in &mut self.words {
                if w.capacity() < target_words {
                    w.reserve(target_words - w.len());
                }
            }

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
                        for (ch, words) in self.words.iter_mut().enumerate().take(ch_limit) {
                            let word = if ((b0 >> ch) & 1) != 0 { u64::MAX } else { 0 };
                            words.push(word);
                        }
                        for words in self.words.iter_mut().take(n_ch).skip(ch_limit) {
                            words.push(0);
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
                            self.words[ch].push(word);
                        }
                        for words in self.words.iter_mut().take(n_ch).skip(ch_limit) {
                            words.push(0);
                        }
                    }
                }
                self.sample_count += (full_blocks * 64) as u64;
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
                        for (ch, words) in self.words.iter_mut().enumerate().take(ch_hi) {
                            let word = if ((mask >> ch) & 1) != 0 { u64::MAX } else { 0 };
                            words.push(word);
                        }
                        for words in self.words.iter_mut().take(n_ch).skip(ch_hi) {
                            words.push(0);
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
                            self.words[ch].push(word);
                        }
                        for words in self.words.iter_mut().take(n_ch).skip(ch_hi) {
                            words.push(0);
                        }
                    }
                }
                self.sample_count += (full_blocks * 64) as u64;
                consumed += full_blocks * 64;
            }
        }

        if consumed < total_samples {
            self.push_interleaved_bytes_scalar(
                &data[consumed * unit_bytes..total_samples * unit_bytes],
                unit_bytes,
            );
        }

        self.pyramids.fill(None);
    }

    fn push_interleaved_bytes_scalar(&mut self, data: &[u8], unit_bytes: usize) {
        let count = data.len() / unit_bytes;
        if count == 0 {
            return;
        }
        let start = self.sample_count;
        let new_count = start + count as u64;
        let needed_words = (new_count as usize).div_ceil(64);
        for w in &mut self.words {
            if w.len() < needed_words {
                w.resize(needed_words, 0);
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
            let bit = 1u64 << ((idx % 64) as u32);
            while m != 0 {
                let ch = m.trailing_zeros() as usize;
                if ch < n_ch {
                    self.words[ch][word_idx] |= bit;
                }
                m &= m - 1;
            }
        }
        self.sample_count = new_count;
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
            for (ch, &w) in channel_words.iter().enumerate() {
                self.words[ch].push(w & mask);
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

    /// Read logic level (`0` or `1`) at `sample` on `channel`.
    #[inline]
    pub fn sample_at(&self, channel: usize, sample: u64) -> Result<u8> {
        if channel >= self.channels.len() {
            return Err(CoreError::ChannelOutOfRange(channel, self.channels.len()));
        }
        if sample >= self.sample_count {
            return Ok(0);
        }
        Ok(bit_at(&self.words[channel], sample))
    }

    /// Read all channels at `sample` packed into a `u64` bitmask (bit `i` = channel `i`).
    #[inline]
    pub fn sample_mask_at(&self, sample: u64) -> u64 {
        if sample >= self.sample_count {
            return 0;
        }
        let word_idx = (sample / 64) as usize;
        let bit_off = (sample % 64) as u32;
        let mut mask = 0u64;
        for (ch, ch_words) in self.words.iter().enumerate().take(64) {
            if let Some(&w) = ch_words.get(word_idx) {
                mask |= ((w >> bit_off) & 1) << ch;
            }
        }
        mask
    }

    /// Access raw planar 64-sample words for a channel.
    pub fn channel_words(&self, channel: usize) -> Result<&[u64]> {
        self.words
            .get(channel)
            .map(Vec::as_slice)
            .ok_or(CoreError::ChannelOutOfRange(channel, self.channels.len()))
    }

    /// Build or refresh all summary pyramids upfront (parallel across channels for large captures).
    pub fn build_pyramids(&mut self) {
        let missing: Vec<usize> = (0..self.channels.len())
            .filter(|&ch| self.pyramids[ch].is_none())
            .collect();
        if missing.is_empty() {
            return;
        }
        let sample_count = self.sample_count;
        if sample_count >= 500_000 && missing.len() > 1 {
            let built: Vec<(usize, ChannelPyramid)> = std::thread::scope(|s| {
                let handles: Vec<_> = missing
                    .iter()
                    .map(|&ch| {
                        let words = self.words[ch].as_slice();
                        s.spawn(move || (ch, ChannelPyramid::build(words, sample_count)))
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
                self.pyramids[ch] = Some(ChannelPyramid::build(&self.words[ch], sample_count));
            }
        }
    }

    /// O(1) channel summary `(initial_level, final_level, exact_edge_count)` when pyramids are built,
    /// or a zero-allocation bit-parallel pass otherwise.
    pub fn quick_channel_summary(&self, channel: usize) -> Result<(u8, u8, u64)> {
        if channel >= self.channels.len() {
            return Err(CoreError::ChannelOutOfRange(channel, self.channels.len()));
        }
        if self.sample_count == 0 {
            return Ok((0, 0, 0));
        }
        let words = &self.words[channel];
        let initial = bit_at(words, 0);
        let final_lvl = bit_at(words, self.sample_count - 1);
        if let Some(pyr) = &self.pyramids[channel] {
            return Ok((initial, final_lvl, pyr.total_edges()));
        }
        // Zero-allocation fallback if pyramid hasn't been built yet.
        let full_words = (self.sample_count / 64) as usize;
        let rem_bits = (self.sample_count % 64) as u32;
        let mut prev_bit = initial as u64;
        let mut edges = 0u64;
        for &w in &words[..full_words] {
            let shifted = (w << 1) | prev_bit;
            edges += (w ^ shifted).count_ones() as u64;
            prev_bit = (w >> 63) & 1;
        }
        if rem_bits > 0 {
            let w = words[full_words];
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
            self.pyramids[channel] =
                Some(ChannelPyramid::build(&self.words[channel], self.sample_count));
        }
        let pyramid = self.pyramids[channel].as_ref().expect("pyramid built");
        Ok(pyramid.query(
            &self.words[channel],
            self.sample_count,
            start_sample,
            end_sample,
            num_bins,
        ))
    }

    /// Read-only `query_bins` usable under a shared `&CaptureStore` lock once `build_pyramids()`
    /// has run (falls back to a fast O(num_bins) strided preview when pyramids are not yet built
    /// during live USB streaming so UI queries never stall hardware acquisition).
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
                &self.words[channel],
                self.sample_count,
                start_sample,
                end_sample,
                num_bins,
            ));
        }

        let words = &self.words[channel];
        let start = start_sample.min(self.sample_count);
        let end = end_sample.min(self.sample_count);
        if self.sample_count == 0 || num_bins == 0 || start >= end {
            return Ok(Vec::new());
        }
        let span = end - start;
        let actual_bins = (num_bins as u64).min(span) as usize;
        // Exact raw reduction when zoomed in (< ~512 samples/bin), bounded O(num_bins) strided
        // sampling when zoomed far out on a live unindexed stream.
        if span / (actual_bins as u64).max(1) <= 512 {
            let empty = ChannelPyramid::default();
            return Ok(empty.query(words, self.sample_count, start, end, num_bins));
        }

        let mut out = Vec::with_capacity(actual_bins);
        for i in 0..actual_bins {
            let bin_start = start + ((span as u128 * i as u128) / actual_bins as u128) as u64;
            let bin_end = start + ((span as u128 * (i as u128 + 1)) / actual_bins as u128) as u64;
            let bin_end = bin_end.max(bin_start + 1).min(end);

            let first = bit_at(words, bin_start);
            let last = bit_at(words, bin_end - 1);
            let w_start = (bin_start / 64) as usize;
            let w_end = ((bin_end - 1) / 64) as usize;
            let w_count = w_end.saturating_sub(w_start) + 1;
            let stride = (w_count / 6).max(1);

            let mut min_val = first.min(last);
            let mut max_val = first.max(last);
            let mut transitions = u16::from(first != last);
            let mut w_idx = w_start;
            while w_idx <= w_end {
                let w = words[w_idx];
                if w != 0 {
                    max_val = 1;
                }
                if w != u64::MAX {
                    min_val = 0;
                }
                if w != 0 && w != u64::MAX {
                    transitions = transitions.max(1);
                }
                if min_val == 0 && max_val == 1 && transitions > 0 {
                    break;
                }
                w_idx = w_idx.saturating_add(stride);
            }
            out.push(SummaryBin {
                min: min_val,
                max: max_val,
                first,
                last,
                edge_count: transitions,
            });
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

        let words = &self.words[channel];
        let s_start = start.max(1).min(self.sample_count);
        let s_end = end.min(self.sample_count);
        if s_start >= s_end {
            return Ok(Vec::new());
        }

        let limit = max_edges.unwrap_or(usize::MAX);
        let mut edges = Vec::new();

        let first_word = (s_start / 64) as usize;
        let last_word = ((s_end - 1) / 64) as usize;

        for w_idx in first_word..=last_word {
            let word = words[w_idx];
            let prev_bit = if w_idx == 0 {
                word & 1
            } else {
                (words[w_idx - 1] >> 63) & 1
            };
            let shifted = (word << 1) | prev_bit;
            let mut diff = word ^ shifted;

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

        let words = &self.words[channel];
        if let Some(pyr) = &self.pyramids[channel] {
            return Ok(pyr
                .find_prev_edge(words, self.sample_count, max_sample_inclusive)
                .map(|(sample, level)| Edge { sample, level }));
        }

        let limit = max_sample_inclusive.min(self.sample_count - 1);
        let last_word = (limit / 64) as usize;

        for w_idx in (0..=last_word).rev() {
            let word = words[w_idx];
            let prev_bit = if w_idx == 0 {
                word & 1
            } else {
                (words[w_idx - 1] >> 63) & 1
            };
            let shifted = (word << 1) | prev_bit;
            let mut diff = word ^ shifted;

            if w_idx == last_word {
                let max_bit = (limit % 64) as u32;
                if max_bit < 63 {
                    diff &= (1u64 << (max_bit + 1)) - 1;
                }
            }

            if diff != 0 {
                let bit = 63 - diff.leading_zeros() as u64;
                let sample = (w_idx as u64) * 64 + bit;
                let level = ((word >> bit) & 1) as u8;
                return Ok(Some(Edge { sample, level }));
            }
        }

        Ok(None)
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

        let words = &self.words[channel];
        if let Some(pyr) = &self.pyramids[channel] {
            return Ok(pyr
                .find_next_edge(words, self.sample_count, min_sample_inclusive)
                .map(|(sample, level)| Edge { sample, level }));
        }

        let s_start = min_sample_inclusive.max(1);
        let first_word = (s_start / 64) as usize;
        let last_word = ((self.sample_count - 1) / 64) as usize;

        for w_idx in first_word..=last_word {
            let word = words[w_idx];
            let prev_bit = if w_idx == 0 {
                word & 1
            } else {
                (words[w_idx - 1] >> 63) & 1
            };
            let shifted = (word << 1) | prev_bit;
            let mut diff = word ^ shifted;

            let word_base = (w_idx as u64) * 64;
            if w_idx == first_word {
                let low_bit = (s_start - word_base) as u32;
                diff &= !((1u64 << low_bit) - 1);
            }
            if w_idx == last_word {
                let valid_bits = (self.sample_count - word_base) as u32;
                if valid_bits < 64 {
                    diff &= (1u64 << valid_bits) - 1;
                }
            }

            if diff != 0 {
                let tz = diff.trailing_zeros() as u64;
                let sample = word_base + tz;
                let level = ((word >> tz) & 1) as u8;
                return Ok(Some(Edge { sample, level }));
            }
        }

        Ok(None)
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

        let words = &self.words[channel];
        let full_words = (self.sample_count / 64) as usize;
        let rem_bits = (self.sample_count % 64) as u32;
        let mut high_samples: u64 = 0;
        for &w in &words[..full_words] {
            high_samples += w.count_ones() as u64;
        }
        if rem_bits > 0 {
            let mask = (1u64 << rem_bits) - 1;
            high_samples += (words[full_words] & mask).count_ones() as u64;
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
            initial_level: bit_at(words, 0),
            final_level: bit_at(words, self.sample_count - 1),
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
    pub fn find_glitches(
        &self,
        channels: &[usize],
        mode: crate::types::GlitchMode,
        max_results: usize,
    ) -> Result<Vec<crate::types::GlitchPulse>> {
        use crate::types::{GlitchMode, GlitchPulse};

        const MEDIAN_SAMPLE_LIMIT: usize = 32_768;

        let sample_us = 1_000_000.0 / self.sample_rate as f64;
        let mut results = Vec::new();
        let target_channels: Vec<usize> = if channels.is_empty() {
            (0..self.channels.len()).collect()
        } else {
            channels.to_vec()
        };

        for ch in target_channels {
            let info = self
                .channels
                .get(ch)
                .ok_or(CoreError::ChannelOutOfRange(ch, self.channels.len()))?;

            // O(1) skip for stuck / single-edge channels when pyramid is available.
            if let Some(pyr) = &self.pyramids[ch] {
                if pyr.total_edges() < 2 {
                    continue;
                }
            }

            let Some(first_edge) = self.find_next_edge(ch, 1)? else {
                continue;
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
                        continue;
                    }
                    if widths.len() < 3 {
                        // Too few pulses to compute a meaningful median; fall back to 1-sample spike.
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
                continue;
            }

            let mut prev = first_edge;
            while let Some(next) = self.find_next_edge(ch, prev.sample + 1)? {
                let width = next.sample.saturating_sub(prev.sample);
                if width > 0 && (width as f64) <= threshold_samples {
                    // For RuntRatio, require the pulse to be strictly narrower than the median
                    // (avoid flagging uniform 1-sample square waves as glitches).
                    if !(matches!(mode, GlitchMode::RuntRatio { .. })
                        && (width as f64) >= threshold_samples + 0.5)
                    {
                        results.push(GlitchPulse {
                            channel: ch,
                            channel_name: info.name.clone(),
                            start_sample: prev.sample,
                            end_sample: next.sample,
                            width_samples: width,
                            width_us: width as f64 * sample_us,
                            level: prev.level,
                        });
                        if max_results > 0 && results.len() >= max_results {
                            break;
                        }
                    }
                }
                prev = next;
            }
            if max_results > 0 && results.len() >= max_results {
                break;
            }
        }

        results.sort_by_key(|g| (g.start_sample, g.channel));
        if max_results > 0 && results.len() > max_results {
            results.truncate(max_results);
        }
        Ok(results)
    }
}

/// Hacker's Delight 7-3 SWAR 8x8 bit-matrix transpose.
/// Converts 8 consecutive 8-channel sample bytes packed in LE `u64` into 8 per-channel bytes.
#[inline]
fn transpose_8x8(mut x: u64) -> u64 {
    let t = (x ^ (x >> 7)) & 0x00AA_00AA_00AA_00AA;
    x ^= t ^ (t << 7);
    let t = (x ^ (x >> 14)) & 0x0000_CCCC_0000_CCCC;
    x ^= t ^ (t << 14);
    let t = (x ^ (x >> 28)) & 0x0000_0000_F0F0_F0F0;
    x ^= t ^ (t << 28);
    x
}


