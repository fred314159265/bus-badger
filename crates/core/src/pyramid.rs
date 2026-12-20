use serde::{Deserialize, Serialize};

/// Base block size for Level 0 of the summary pyramid (1024 samples = 16 `u64` words).
/// Keeps pyramid RAM ~32x smaller on billion-sample captures while scanning `< 1024` samples
/// directly from `u64` bitplanes takes only a few nanoseconds.
pub const PYRAMID_BASE_SAMPLES: usize = 1024;

/// Reduction branching factor between pyramid levels (`1024 -> 32768 -> 1048576 -> ...`).
pub const PYRAMID_FANOUT: usize = 32;

/// A single pixel/summary bin preserving narrow glitches and transition density.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct SummaryBin {
    /// Minimum logic level observed in this bin (`0` or `1`).
    pub min: u8,
    /// Maximum logic level observed in this bin (`0` or `1`).
    pub max: u8,
    /// First logic level in the bin (`0` or `1`).
    pub first: u8,
    /// Last logic level in the bin (`0` or `1`).
    pub last: u8,
    /// Saturating count of logic transitions inside the bin.
    pub edge_count: u16,
}

impl SummaryBin {
    pub const EMPTY: Self = Self {
        min: 0,
        max: 0,
        first: 0,
        last: 0,
        edge_count: 0,
    };

    pub const ALL_ZERO: Self = Self {
        min: 0,
        max: 0,
        first: 0,
        last: 0,
        edge_count: 0,
    };

    pub const ALL_ONE: Self = Self {
        min: 1,
        max: 1,
        first: 1,
        last: 1,
        edge_count: 0,
    };

    #[inline]
    pub fn has_transition(&self) -> bool {
        self.min != self.max || self.edge_count > 0
    }

    /// Merge two consecutive bins `[a, b]` preserving exact endpoints, min/max,
    /// and internal + boundary transition counts.
    #[inline]
    pub fn merge(a: Self, b: Self) -> Self {
        let boundary = u16::from(a.last != b.first);
        Self {
            min: a.min.min(b.min),
            max: a.max.max(b.max),
            first: a.first,
            last: b.last,
            edge_count: a
                .edge_count
                .saturating_add(b.edge_count)
                .saturating_add(boundary),
        }
    }

    /// Pack bin into 4 compact bytes for zero-overhead WebGL2 texture / Tauri IPC upload:
    /// `[flags (bit0=min, bit1=max, bit2=first, bit3=last, bit4=has_transition), edge_lo, edge_hi, 0]`
    #[inline]
    pub fn to_packed_u32(&self) -> [u8; 4] {
        let flags = (self.min & 1)
            | ((self.max & 1) << 1)
            | ((self.first & 1) << 2)
            | ((self.last & 1) << 3)
            | (u8::from(self.has_transition()) << 4);
        let [lo, hi] = self.edge_count.to_le_bytes();
        [flags, lo, hi, 0]
    }
}

/// Multi-resolution peak-preserving pyramid for one digital channel.
#[derive(Debug, Clone, Default)]
pub struct ChannelPyramid {
    /// `levels[0]` summarizes `PYRAMID_BASE_SAMPLES` (1024) samples per bin,
    /// `levels[k]` summarizes `PYRAMID_BASE_SAMPLES * PYRAMID_FANOUT^k` samples per bin.
    levels: Vec<Vec<SummaryBin>>,
    /// Exact total transitions across the entire channel (computed during build for O(1) summary).
    total_edges: u64,
}

impl ChannelPyramid {
    /// Build all pyramid levels from bit-packed 64-sample words.
    pub fn build(words: &[u64], sample_count: u64) -> Self {
        if sample_count == 0 {
            return Self::default();
        }

        const BASE_WORDS: usize = PYRAMID_BASE_SAMPLES / 64;
        let num_l0 = (sample_count as usize).div_ceil(PYRAMID_BASE_SAMPLES);
        let mut l0 = Vec::with_capacity(num_l0);
        let mut total_edges: u64 = 0;
        let mut prev_last: Option<u8> = None;

        let full_bins = (sample_count as usize) / PYRAMID_BASE_SAMPLES;
        for bin_idx in 0..full_bins {
            let w0 = bin_idx * BASE_WORDS;
            let slice = &words[w0..w0 + BASE_WORDS];
            let (bin, exact_internal) = summarize_aligned_words(slice);
            if let Some(pl) = prev_last {
                if pl != bin.first {
                    total_edges += 1;
                }
            }
            total_edges += exact_internal;
            prev_last = Some(bin.last);
            l0.push(bin);
        }

        let rem_start = (full_bins * PYRAMID_BASE_SAMPLES) as u64;
        if rem_start < sample_count {
            let bin = summarize_raw_window(words, rem_start, sample_count - rem_start);
            if let Some(pl) = prev_last {
                if pl != bin.first {
                    total_edges += 1;
                }
            }
            // A partial tail is < 1024 samples so edge_count (< 1024) never saturates u16.
            total_edges += bin.edge_count as u64;
            l0.push(bin);
        }

        let mut levels = Vec::new();
        levels.push(l0);

        while levels.last().map_or(0, Vec::len) > PYRAMID_FANOUT {
            let prev = levels.last().expect("level exists");
            let next_len = prev.len().div_ceil(PYRAMID_FANOUT);
            let mut next = Vec::with_capacity(next_len);
            for chunk in prev.chunks(PYRAMID_FANOUT) {
                let mut acc = chunk[0];
                for &b in &chunk[1..] {
                    acc = SummaryBin::merge(acc, b);
                }
                next.push(acc);
            }
            levels.push(next);
        }

        Self {
            levels,
            total_edges,
        }
    }

    #[inline]
    pub fn level_count(&self) -> usize {
        self.levels.len()
    }

    /// Exact total number of transitions in this channel.
    #[inline]
    pub fn total_edges(&self) -> u64 {
        self.total_edges
    }

    /// O(1) check for whether this channel has any transitions at all.
    #[inline]
    pub fn has_any_transition(&self) -> bool {
        self.total_edges > 0
    }

    #[inline]
    fn level_stride(level_idx: usize) -> u64 {
        let mut s = PYRAMID_BASE_SAMPLES as u64;
        for _ in 0..level_idx {
            s = s.saturating_mul(PYRAMID_FANOUT as u64);
        }
        s
    }

    /// Query `[start_sample, end_sample)` reduced into `num_bins` bins in `O(num_bins * log N)`.
    pub fn query(
        &self,
        words: &[u64],
        sample_count: u64,
        start_sample: u64,
        end_sample: u64,
        num_bins: usize,
    ) -> Vec<SummaryBin> {
        if sample_count == 0 || num_bins == 0 || start_sample >= end_sample {
            return Vec::new();
        }

        let start = start_sample.min(sample_count);
        let end = end_sample.min(sample_count);
        if start >= end {
            return Vec::new();
        }

        let span = end - start;
        let actual_bins = (num_bins as u64).min(span) as usize;
        let mut out = Vec::with_capacity(actual_bins);

        for i in 0..actual_bins {
            let bin_start = start + ((span as u128 * i as u128) / actual_bins as u128) as u64;
            let bin_end = start + ((span as u128 * (i as u128 + 1)) / actual_bins as u128) as u64;
            let bin_end = bin_end.max(bin_start + 1).min(end);
            out.push(self.summarize_range(words, bin_start, bin_end));
        }

        out
    }

    /// Summarize an arbitrary `[start, end)` range in `O(log N)` by combining the coarsest
    /// fully-contained pyramid bins and recursing into finer levels for fractional edges.
    fn summarize_range(&self, words: &[u64], start: u64, end: u64) -> SummaryBin {
        debug_assert!(start < end);
        let len = end - start;

        // Small range: summarize directly from bit-packed u64 words (<= 32 u64 words).
        if len < (PYRAMID_BASE_SAMPLES as u64 * 2) || self.levels.is_empty() {
            return summarize_raw_window(words, start, len);
        }

        // Choose coarsest level whose stride <= len / 2.
        let mut level_idx = 0usize;
        let mut stride = PYRAMID_BASE_SAMPLES as u64;
        while level_idx + 1 < self.levels.len() {
            let next_stride = stride.saturating_mul(PYRAMID_FANOUT as u64);
            if next_stride <= len / 2 {
                level_idx += 1;
                stride = next_stride;
            } else {
                break;
            }
        }

        let first_aligned = start.div_ceil(stride) * stride;
        let last_aligned = (end / stride) * stride;

        if first_aligned >= last_aligned {
            return summarize_raw_window(words, start, len);
        }

        let mut acc: Option<SummaryBin> = None;

        if start < first_aligned {
            acc = Some(self.summarize_range(words, start, first_aligned));
        }

        let level = &self.levels[level_idx];
        let b0 = (first_aligned / stride) as usize;
        let b1 = ((last_aligned / stride) as usize).min(level.len());
        for &b in &level[b0..b1] {
            acc = Some(match acc {
                Some(prev) => SummaryBin::merge(prev, b),
                None => b,
            });
        }

        if last_aligned < end {
            let tail = self.summarize_range(words, last_aligned, end);
            acc = Some(match acc {
                Some(prev) => SummaryBin::merge(prev, tail),
                None => tail,
            });
        }

        acc.unwrap_or(SummaryBin::EMPTY)
    }

    /// O(log N) pyramid-accelerated forward search for the earliest edge with
    /// `sample >= min_sample_inclusive` (and `sample >= 1`).
    pub fn find_next_edge(
        &self,
        words: &[u64],
        sample_count: u64,
        min_sample_inclusive: u64,
    ) -> Option<(u64, u8)> {
        if sample_count < 2 || min_sample_inclusive >= sample_count || self.total_edges == 0 {
            return None;
        }
        let s_start = min_sample_inclusive.max(1);
        if self.levels.is_empty() {
            return scan_next_edge_raw(words, s_start, sample_count);
        }

        let base = PYRAMID_BASE_SAMPLES as u64;
        // 1. Scan fractional prefix up to the next L0 boundary.
        let first_aligned = s_start.div_ceil(base) * base;
        if s_start < first_aligned {
            let prefix_end = first_aligned.min(sample_count);
            if let Some(edge) = scan_next_edge_raw(words, s_start, prefix_end) {
                return Some(edge);
            }
            if prefix_end >= sample_count {
                return None;
            }
        }

        // 2. Walk forward from `pos` (always aligned to L0), escalating up the pyramid
        //    to skip long flat regions in O(log N).
        let mut pos = first_aligned;
        while pos < sample_count {
            let prev_bit = bit_at(words, pos - 1);

            // Try skipping the largest aligned flat bin starting at `pos`.
            let mut skipped = false;
            for lvl in (0..self.levels.len()).rev() {
                let stride = Self::level_stride(lvl);
                if !pos.is_multiple_of(stride) {
                    continue;
                }
                let bin_idx = (pos / stride) as usize;
                let Some(&bin) = self.levels[lvl].get(bin_idx) else {
                    continue;
                };
                if bin.first == prev_bit && !bin.has_transition() {
                    pos = pos.saturating_add(stride).min(sample_count);
                    skipped = true;
                    break;
                }
            }
            if skipped {
                continue;
            }

            // The L0 bin at `pos` is guaranteed to contain an edge (either at `pos` or inside).
            let bin_idx = (pos / base) as usize;
            let bin = self.levels[0][bin_idx];
            if bin.first != prev_bit {
                return Some((pos, bin.first));
            }
            let block_end = pos.saturating_add(base).min(sample_count);
            return scan_next_edge_raw(words, pos, block_end);
        }

        None
    }

    /// O(log N) pyramid-accelerated backward search for the latest edge with
    /// `sample <= max_sample_inclusive` (and `sample >= 1`).
    pub fn find_prev_edge(
        &self,
        words: &[u64],
        sample_count: u64,
        max_sample_inclusive: u64,
    ) -> Option<(u64, u8)> {
        if sample_count < 2 || max_sample_inclusive == 0 || self.total_edges == 0 {
            return None;
        }
        let limit = max_sample_inclusive.min(sample_count - 1);
        if self.levels.is_empty() {
            return scan_prev_edge_raw(words, 1, limit);
        }

        let base = PYRAMID_BASE_SAMPLES as u64;
        // 1. Scan the partial/current L0 block covering `limit`.
        let block_start = (limit / base) * base;
        let scan_lo = block_start.max(1);
        if let Some(edge) = scan_prev_edge_raw(words, scan_lo, limit) {
            return Some(edge);
        }

        // 2. Walk backward from `pos` (exclusive upper bound, always aligned to L0),
        //    escalating up the pyramid to skip long flat regions in O(log N).
        let mut pos = block_start;
        while pos > 0 {
            let mut skipped = false;
            for lvl in (0..self.levels.len()).rev() {
                let stride = Self::level_stride(lvl);
                if !pos.is_multiple_of(stride) {
                    continue;
                }
                let bin_idx = (pos / stride) as usize - 1;
                let Some(&bin) = self.levels[lvl].get(bin_idx) else {
                    continue;
                };
                let b_start = pos - stride;
                let boundary_flip = b_start > 0 && bin.first != bit_at(words, b_start - 1);
                if !bin.has_transition() && !boundary_flip {
                    pos = b_start;
                    skipped = true;
                    break;
                }
            }
            if skipped {
                continue;
            }

            // The L0 bin `[pos - base, pos)` is guaranteed to contain an edge.
            let b_start = pos - base;
            let bin = self.levels[0][(b_start / base) as usize];
            if !bin.has_transition() {
                // Only the entry boundary at `b_start` flipped!
                return Some((b_start, bin.first));
            }
            return scan_prev_edge_raw(words, b_start.max(1), pos - 1);
        }

        None
    }
}

/// Bit-parallel forward edge scan over `[s_start, s_end)` (requires `s_start >= 1`).
fn scan_next_edge_raw(words: &[u64], s_start: u64, s_end: u64) -> Option<(u64, u8)> {
    if s_start >= s_end {
        return None;
    }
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

        if diff != 0 {
            let tz = diff.trailing_zeros() as u64;
            let sample = word_base + tz;
            let level = ((word >> tz) & 1) as u8;
            return Some((sample, level));
        }
    }
    None
}

/// Bit-parallel backward edge scan over `[s_min, s_max]` (inclusive, requires `s_min >= 1`).
fn scan_prev_edge_raw(words: &[u64], s_min: u64, s_max: u64) -> Option<(u64, u8)> {
    if s_min > s_max {
        return None;
    }
    let first_word = (s_min / 64) as usize;
    let last_word = (s_max / 64) as usize;

    for w_idx in (first_word..=last_word).rev() {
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
            let low_bit = (s_min - word_base) as u32;
            diff &= !((1u64 << low_bit) - 1);
        }
        if w_idx == last_word {
            let max_bit = (s_max - word_base) as u32;
            if max_bit < 63 {
                diff &= (1u64 << (max_bit + 1)) - 1;
            }
        }

        if diff != 0 {
            let bit = 63 - diff.leading_zeros() as u64;
            let sample = word_base + bit;
            let level = ((word >> bit) & 1) as u8;
            return Some((sample, level));
        }
    }
    None
}

/// Fast aligned summary over a slice of full 64-sample `u64` words (returns `(SummaryBin, exact_edges)`).
#[inline]
fn summarize_aligned_words(slice: &[u64]) -> (SummaryBin, u64) {
    debug_assert!(!slice.is_empty());
    let first_w = slice[0];
    if first_w == 0 && slice.iter().all(|&w| w == 0) {
        return (SummaryBin::ALL_ZERO, 0);
    }
    if first_w == u64::MAX && slice.iter().all(|&w| w == u64::MAX) {
        return (SummaryBin::ALL_ONE, 0);
    }

    let first = (first_w & 1) as u8;
    let last = ((slice[slice.len() - 1] >> 63) & 1) as u8;
    let mut any_zero = false;
    let mut any_one = false;
    let mut prev_bit = first;
    let mut edges: u64 = 0;

    for &w in slice {
        if w != 0 {
            any_one = true;
        }
        if w != u64::MAX {
            any_zero = true;
        }
        let shifted = (w << 1) | (prev_bit as u64);
        edges += (w ^ shifted).count_ones() as u64;
        prev_bit = ((w >> 63) & 1) as u8;
    }

    let bin = SummaryBin {
        min: if any_zero { 0 } else { 1 },
        max: if any_one { 1 } else { 0 },
        first,
        last,
        edge_count: edges.min(u16::MAX as u64) as u16,
    };
    (bin, edges)
}

/// Fast bit-parallel summary over `[start, start + len)` directly from 64-bit planar words.
pub fn summarize_raw_window(words: &[u64], start: u64, len: u64) -> SummaryBin {
    debug_assert!(len > 0);
    let end = start + len;
    let first = bit_at(words, start);
    let last = bit_at(words, end - 1);

    let mut any_zero = false;
    let mut any_one = false;
    let mut edges: u16 = 0;

    let mut pos = start;
    let mut prev_bit: Option<u8> = None;

    while pos < end {
        let word_idx = (pos / 64) as usize;
        let bit_off = (pos % 64) as u32;
        let take = ((64 - bit_off) as u64).min(end - pos) as u32;

        let raw = words.get(word_idx).copied().unwrap_or(0) >> bit_off;
        let mask = if take == 64 {
            u64::MAX
        } else {
            (1u64 << take) - 1
        };
        let chunk = raw & mask;

        if chunk != 0 {
            any_one = true;
        }
        if chunk != mask {
            any_zero = true;
        }

        let chunk_first = (chunk & 1) as u8;
        if let Some(pb) = prev_bit {
            if pb != chunk_first {
                edges = edges.saturating_add(1);
            }
        }

        if take > 1 {
            let internal_mask = if take == 64 {
                u64::MAX >> 1
            } else {
                (1u64 << (take - 1)) - 1
            };
            let transitions = ((chunk ^ (chunk >> 1)) & internal_mask).count_ones() as u16;
            edges = edges.saturating_add(transitions);
        }

        prev_bit = Some(((chunk >> (take - 1)) & 1) as u8);
        pos += take as u64;
    }

    SummaryBin {
        min: if any_zero { 0 } else { 1 },
        max: if any_one { 1 } else { 0 },
        first,
        last,
        edge_count: edges,
    }
}

#[inline]
pub fn bit_at(words: &[u64], sample: u64) -> u8 {
    let word_idx = (sample / 64) as usize;
    let bit_off = (sample % 64) as u32;
    words
        .get(word_idx)
        .map_or(0, |&w| ((w >> bit_off) & 1) as u8)
}

/// Convert a slice of `SummaryBin` into packed bytes suitable for GPU texture upload or binary IPC.
pub fn pack_bins(bins: &[SummaryBin]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bins.len() * 4);
    for b in bins {
        out.extend_from_slice(&b.to_packed_u32());
    }
    out
}

