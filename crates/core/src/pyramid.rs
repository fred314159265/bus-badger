use crate::bitplane::{BitPlane, ResolvedChunk, BITPLANE_CHUNK_SHIFT, BITPLANE_CHUNK_WORDS};
use serde::{Deserialize, Serialize};

/// Base block size for Level 0 of the summary pyramid (1024 samples = 16 `u64` words).
/// Keeps pyramid RAM ~32x smaller on billion-sample captures while scanning `< 1024` samples
/// directly from `u64` bitplanes takes only a few nanoseconds.
pub const PYRAMID_BASE_SAMPLES: usize = 1024;

/// Reduction branching factor between pyramid levels (`1024 -> 32768 -> 1048576 -> ...`).
pub const PYRAMID_FANOUT: usize = 32;

/// Number of `u64` words per Level-0 summary bin (`1024 / 64 = 16`).
pub const PYRAMID_BASE_WORDS: usize = PYRAMID_BASE_SAMPLES / 64;

/// Log2 of the number of Level-0 bins in one full 1 MiB bitplane chunk (`131_072 / 16 = 8192 = 2^13`).
pub const L0_BINS_PER_CHUNK_SHIFT: usize = 13;

/// Exact number of Level-0 bins covered by one full 1 MiB bitplane chunk (`8192`).
pub const L0_BINS_PER_CHUNK: usize = 1 << L0_BINS_PER_CHUNK_SHIFT;

const L0_BINS_PER_CHUNK_MASK: usize = L0_BINS_PER_CHUNK - 1;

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

/// Compact chunk-aligned Level-0 summary storage.
///
/// Constant chunks (`AllZero` / `AllOne`) occupy **0 heap bytes**, keeping idle channels and
/// silent gaps virtually free even across billion-sample captures.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChunkPyramidL0 {
    AllZero { bins: usize },
    AllOne { bins: usize },
    Dense(Vec<SummaryBin>),
}

impl ChunkPyramidL0 {
    #[inline]
    pub fn len(&self) -> usize {
        match self {
            Self::AllZero { bins } | Self::AllOne { bins } => *bins,
            Self::Dense(v) => v.len(),
        }
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[inline]
    pub fn get(&self, idx: usize) -> Option<SummaryBin> {
        match self {
            Self::AllZero { bins } => (idx < *bins).then_some(SummaryBin::ALL_ZERO),
            Self::AllOne { bins } => (idx < *bins).then_some(SummaryBin::ALL_ONE),
            Self::Dense(v) => v.get(idx).copied(),
        }
    }

    #[inline]
    pub fn ram_bytes(&self) -> u64 {
        match self {
            Self::AllZero { .. } | Self::AllOne { .. } => 0,
            Self::Dense(v) => (v.len() * std::mem::size_of::<SummaryBin>()) as u64,
        }
    }
}

/// Precomputed Level-0 summary for a single bitplane chunk (computed incrementally by
/// [`crate::compactor::CaptureCompactor`] off the USB ingest hot path).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChunkL0Summary {
    pub l0: ChunkPyramidL0,
    pub chunk_bin: SummaryBin,
    /// Exact transitions strictly inside this chunk (excluding any transition at sample 0 of the chunk).
    pub internal_edges: u64,
    pub first_bit: u8,
    pub last_bit: u8,
    pub sample_count: u64,
}

impl ChunkL0Summary {
    #[inline]
    pub fn ram_bytes(&self) -> u64 {
        self.l0.ram_bytes()
    }
}

/// Construct an O(1), zero-heap-byte [`ChunkL0Summary`] for a constant chunk.
pub fn summarize_const_chunk(high: bool, sample_count: u64) -> ChunkL0Summary {
    let bins = (sample_count as usize).div_ceil(PYRAMID_BASE_SAMPLES);
    if high {
        ChunkL0Summary {
            l0: ChunkPyramidL0::AllOne { bins },
            chunk_bin: SummaryBin::ALL_ONE,
            internal_edges: 0,
            first_bit: 1,
            last_bit: 1,
            sample_count,
        }
    } else {
        ChunkL0Summary {
            l0: ChunkPyramidL0::AllZero { bins },
            chunk_bin: SummaryBin::ALL_ZERO,
            internal_edges: 0,
            first_bit: 0,
            last_bit: 0,
            sample_count,
        }
    }
}

/// Compute the Level-0 summary and exact internal edge count for a full sealed raw chunk
/// (`words.len() == BITPLANE_CHUNK_WORDS`), collapsing constant chunks to 0 heap bytes.
pub fn summarize_sealed_chunk(words: &[u64]) -> ChunkL0Summary {
    let sample_count = (words.len() as u64) * 64;
    if words.is_empty() {
        return summarize_const_chunk(false, 0);
    }
    if words[0] == 0 && words.iter().all(|&w| w == 0) {
        return summarize_const_chunk(false, sample_count);
    }
    if words[0] == u64::MAX && words.iter().all(|&w| w == u64::MAX) {
        return summarize_const_chunk(true, sample_count);
    }
    summarize_slice_samples(words, sample_count)
}

fn summarize_slice_samples(words: &[u64], sample_count: u64) -> ChunkL0Summary {
    if sample_count == 0 || words.is_empty() {
        return summarize_const_chunk(false, 0);
    }
    let full_bins = (sample_count as usize) / PYRAMID_BASE_SAMPLES;
    let rem_samples = (sample_count as usize) % PYRAMID_BASE_SAMPLES;
    let total_bins = full_bins + usize::from(rem_samples > 0);
    let mut l0 = Vec::with_capacity(total_bins);
    let mut internal_edges: u64 = 0;
    let mut prev_last: Option<u8> = None;
    let mut chunk_bin: Option<SummaryBin> = None;

    for bin_idx in 0..full_bins {
        let w0 = bin_idx * PYRAMID_BASE_WORDS;
        let (bin, exact_internal) = summarize_aligned_words(&words[w0..w0 + PYRAMID_BASE_WORDS]);
        if let Some(pl) = prev_last {
            if pl != bin.first {
                internal_edges += 1;
            }
        }
        internal_edges += exact_internal;
        prev_last = Some(bin.last);
        chunk_bin = Some(match chunk_bin {
            Some(acc) => SummaryBin::merge(acc, bin),
            None => bin,
        });
        l0.push(bin);
    }

    if rem_samples > 0 {
        let start_bit = (full_bins * PYRAMID_BASE_SAMPLES) as u64;
        let bin = summarize_slice_window(words, start_bit, rem_samples as u64);
        if let Some(pl) = prev_last {
            if pl != bin.first {
                internal_edges += 1;
            }
        }
        internal_edges += bin.edge_count as u64;
        chunk_bin = Some(match chunk_bin {
            Some(acc) => SummaryBin::merge(acc, bin),
            None => bin,
        });
        l0.push(bin);
    }

    let cbin = chunk_bin.unwrap_or(SummaryBin::EMPTY);
    let compact_l0 = if !cbin.has_transition() && cbin.min == 0 && cbin.max == 0 {
        ChunkPyramidL0::AllZero { bins: total_bins }
    } else if !cbin.has_transition() && cbin.min == 1 && cbin.max == 1 {
        ChunkPyramidL0::AllOne { bins: total_bins }
    } else {
        ChunkPyramidL0::Dense(l0)
    };

    ChunkL0Summary {
        l0: compact_l0,
        chunk_bin: cbin,
        internal_edges,
        first_bit: cbin.first,
        last_bit: cbin.last,
        sample_count,
    }
}

/// Multi-resolution peak-preserving pyramid for one digital channel.
///
/// Level 0 is stored as chunk-aligned [`ChunkPyramidL0`] slabs so idle channels and constant
/// regions consume 0 heap bytes, and precomputed chunk summaries built during streaming are
/// reused directly without decompressing LZ4 or reading spilled chunks from disk.
#[derive(Debug, Clone, Default)]
pub struct ChannelPyramid {
    /// Chunk-aligned Level 0 (`PYRAMID_BASE_SAMPLES = 1024` samples/bin, `8192` bins/full chunk).
    l0_chunks: Vec<ChunkPyramidL0>,
    /// Total number of Level-0 bins across all chunks.
    l0_len: usize,
    /// Upper levels (`upper_levels[0]` = Level 1 with `32,768` samples/bin, etc.).
    upper_levels: Vec<Vec<SummaryBin>>,
    /// Exact total transitions across the entire channel (computed during build for O(1) summary).
    total_edges: u64,
}

impl ChannelPyramid {
    /// Build all pyramid levels from a [`BitPlane`].
    pub fn build(plane: &BitPlane, sample_count: u64) -> Self {
        Self::build_with_precomputed(plane, sample_count, &mut [])
    }

    /// Build all pyramid levels, moving any matching precomputed chunk L0 summaries in with
    /// zero cloning and without touching compressed or disk-spilled chunks.
    pub fn build_with_precomputed(
        plane: &BitPlane,
        sample_count: u64,
        precomputed: &mut [Option<ChunkL0Summary>],
    ) -> Self {
        if sample_count == 0 {
            return Self::default();
        }

        let chunk_samples_cap = (BITPLANE_CHUNK_WORDS as u64) * 64;
        let num_chunks = (sample_count.div_ceil(chunk_samples_cap) as usize).min(plane.num_chunks());
        let mut l0_chunks = Vec::with_capacity(num_chunks);
        let mut l0_len = 0usize;
        let mut total_edges: u64 = 0;
        let mut prev_last: Option<u8> = None;

        for chunk_idx in 0..num_chunks {
            let chunk_start = (chunk_idx as u64) * chunk_samples_cap;
            let expected_samples = (sample_count - chunk_start).min(chunk_samples_cap);

            let taken = precomputed
                .get_mut(chunk_idx)
                .and_then(|slot| {
                    if slot
                        .as_ref()
                        .is_some_and(|pre| pre.sample_count == expected_samples)
                    {
                        slot.take()
                    } else {
                        None
                    }
                });
            let summary = match taken {
                Some(pre) => pre,
                None => summarize_plane_chunk(plane, chunk_idx, expected_samples),
            };

            if let Some(pl) = prev_last {
                if pl != summary.first_bit {
                    total_edges += 1;
                }
            }
            total_edges += summary.internal_edges;
            prev_last = Some(summary.last_bit);
            l0_len += summary.l0.len();
            l0_chunks.push(summary.l0);
        }

        // Build upper levels (`L1`, `L2`, ...). Since `L0_BINS_PER_CHUNK = 8192 = 256 * 32`,
        // every L1 group lies completely inside a single L0 chunk!
        let mut upper_levels: Vec<Vec<SummaryBin>> = Vec::new();
        if l0_len > PYRAMID_FANOUT {
            let l1_len = l0_len.div_ceil(PYRAMID_FANOUT);
            let mut l1 = Vec::with_capacity(l1_len);
            for chunk in &l0_chunks {
                match chunk {
                    ChunkPyramidL0::AllZero { bins } => {
                        l1.resize(l1.len() + bins.div_ceil(PYRAMID_FANOUT), SummaryBin::ALL_ZERO);
                    }
                    ChunkPyramidL0::AllOne { bins } => {
                        l1.resize(l1.len() + bins.div_ceil(PYRAMID_FANOUT), SummaryBin::ALL_ONE);
                    }
                    ChunkPyramidL0::Dense(v) => {
                        for group in v.chunks(PYRAMID_FANOUT) {
                            let mut acc = group[0];
                            for &b in &group[1..] {
                                acc = SummaryBin::merge(acc, b);
                            }
                            l1.push(acc);
                        }
                    }
                }
            }
            upper_levels.push(l1);

            while upper_levels.last().map_or(0, Vec::len) > PYRAMID_FANOUT {
                let prev = upper_levels.last().expect("upper level exists");
                let next_len = prev.len().div_ceil(PYRAMID_FANOUT);
                let mut next = Vec::with_capacity(next_len);
                for group in prev.chunks(PYRAMID_FANOUT) {
                    let mut acc = group[0];
                    for &b in &group[1..] {
                        acc = SummaryBin::merge(acc, b);
                    }
                    next.push(acc);
                }
                upper_levels.push(next);
            }
        }

        Self {
            l0_chunks,
            l0_len,
            upper_levels,
            total_edges,
        }
    }

    #[inline]
    pub fn level_count(&self) -> usize {
        if self.l0_len == 0 {
            0
        } else {
            1 + self.upper_levels.len()
        }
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

    /// Heap RAM bytes occupied by this pyramid's bins.
    pub fn ram_bytes(&self) -> u64 {
        let l0: u64 = self.l0_chunks.iter().map(ChunkPyramidL0::ram_bytes).sum();
        let upper: u64 = self
            .upper_levels
            .iter()
            .map(|lvl| (lvl.len() * std::mem::size_of::<SummaryBin>()) as u64)
            .sum();
        l0 + upper
    }

    #[inline]
    fn level_len(&self, level_idx: usize) -> usize {
        if level_idx == 0 {
            self.l0_len
        } else {
            self.upper_levels.get(level_idx - 1).map_or(0, Vec::len)
        }
    }

    #[inline]
    fn get_bin(&self, level_idx: usize, bin_idx: usize) -> Option<SummaryBin> {
        if level_idx == 0 {
            let chunk_idx = bin_idx >> L0_BINS_PER_CHUNK_SHIFT;
            let local = bin_idx & L0_BINS_PER_CHUNK_MASK;
            self.l0_chunks.get(chunk_idx)?.get(local)
        } else {
            self.upper_levels.get(level_idx - 1)?.get(bin_idx).copied()
        }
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
        plane: &BitPlane,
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
            out.push(self.summarize_range(plane, bin_start, bin_end));
        }

        out
    }

    /// Summarize an arbitrary `[start, end)` range in `O(log N)` by combining the coarsest
    /// fully-contained pyramid bins and recursing into finer levels for fractional edges.
    fn summarize_range(&self, plane: &BitPlane, start: u64, end: u64) -> SummaryBin {
        debug_assert!(start < end);
        let len = end - start;
        let levels = self.level_count();

        // Small range: summarize directly from bit-packed u64 words (<= 32 u64 words).
        if len < (PYRAMID_BASE_SAMPLES as u64 * 2) || levels == 0 {
            return summarize_raw_window(plane, start, len);
        }

        // Choose coarsest level whose stride <= len / 2.
        let mut level_idx = 0usize;
        let mut stride = PYRAMID_BASE_SAMPLES as u64;
        while level_idx + 1 < levels {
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
            return summarize_raw_window(plane, start, len);
        }

        let mut acc: Option<SummaryBin> = None;

        if start < first_aligned {
            acc = Some(self.summarize_range(plane, start, first_aligned));
        }

        let b0 = (first_aligned / stride) as usize;
        let b1 = ((last_aligned / stride) as usize).min(self.level_len(level_idx));
        for b_idx in b0..b1 {
            if let Some(b) = self.get_bin(level_idx, b_idx) {
                acc = Some(match acc {
                    Some(prev) => SummaryBin::merge(prev, b),
                    None => b,
                });
            }
        }

        if last_aligned < end {
            let tail = self.summarize_range(plane, last_aligned, end);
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
        plane: &BitPlane,
        sample_count: u64,
        min_sample_inclusive: u64,
    ) -> Option<(u64, u8)> {
        if sample_count < 2 || min_sample_inclusive >= sample_count || self.total_edges == 0 {
            return None;
        }
        let s_start = min_sample_inclusive.max(1);
        let levels = self.level_count();
        if levels == 0 {
            return scan_next_edge_raw(plane, s_start, sample_count);
        }

        let base = PYRAMID_BASE_SAMPLES as u64;
        // 1. Scan fractional prefix up to the next L0 boundary.
        let first_aligned = s_start.div_ceil(base) * base;
        if s_start < first_aligned {
            let prefix_end = first_aligned.min(sample_count);
            if let Some(edge) = scan_next_edge_raw(plane, s_start, prefix_end) {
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
            let prev_bit = bit_at(plane, pos - 1);

            // Try skipping the largest aligned flat bin starting at `pos`.
            let mut skipped = false;
            for lvl in (0..levels).rev() {
                let stride = Self::level_stride(lvl);
                if !pos.is_multiple_of(stride) {
                    continue;
                }
                let bin_idx = (pos / stride) as usize;
                let Some(bin) = self.get_bin(lvl, bin_idx) else {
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
            let bin = self.get_bin(0, bin_idx)?;
            if bin.first != prev_bit {
                return Some((pos, bin.first));
            }
            let block_end = pos.saturating_add(base).min(sample_count);
            return scan_next_edge_raw(plane, pos, block_end);
        }

        None
    }

    /// O(log N) pyramid-accelerated backward search for the latest edge with
    /// `sample <= max_sample_inclusive` (and `sample >= 1`).
    pub fn find_prev_edge(
        &self,
        plane: &BitPlane,
        sample_count: u64,
        max_sample_inclusive: u64,
    ) -> Option<(u64, u8)> {
        if sample_count < 2 || max_sample_inclusive == 0 || self.total_edges == 0 {
            return None;
        }
        let limit = max_sample_inclusive.min(sample_count - 1);
        let levels = self.level_count();
        if levels == 0 {
            return scan_prev_edge_raw(plane, 1, limit);
        }

        let base = PYRAMID_BASE_SAMPLES as u64;
        // 1. Scan the partial/current L0 block covering `limit`.
        let block_start = (limit / base) * base;
        let scan_lo = block_start.max(1);
        if let Some(edge) = scan_prev_edge_raw(plane, scan_lo, limit) {
            return Some(edge);
        }

        // 2. Walk backward from `pos` (exclusive upper bound, always aligned to L0),
        //    escalating up the pyramid to skip long flat regions in O(log N).
        let mut pos = block_start;
        while pos > 0 {
            let mut skipped = false;
            for lvl in (0..levels).rev() {
                let stride = Self::level_stride(lvl);
                if !pos.is_multiple_of(stride) {
                    continue;
                }
                let bin_idx = (pos / stride) as usize - 1;
                let Some(bin) = self.get_bin(lvl, bin_idx) else {
                    continue;
                };
                let b_start = pos - stride;
                let boundary_flip = b_start > 0 && bin.first != bit_at(plane, b_start - 1);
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
            let bin = self.get_bin(0, (b_start / base) as usize)?;
            if !bin.has_transition() {
                // Only the entry boundary at `b_start` flipped!
                return Some((b_start, bin.first));
            }
            return scan_prev_edge_raw(plane, b_start.max(1), pos - 1);
        }

        None
    }
}

fn summarize_plane_chunk(plane: &BitPlane, chunk_idx: usize, expected_samples: u64) -> ChunkL0Summary {
    match plane.resolve_chunk(chunk_idx) {
        Ok(ResolvedChunk::Const { value, .. }) => summarize_const_chunk(value != 0, expected_samples),
        Ok(ResolvedChunk::Borrowed(slice)) => summarize_slice_samples(slice, expected_samples),
        Ok(ResolvedChunk::Cached(vec)) => summarize_slice_samples(&vec, expected_samples),
        Err(_) => summarize_const_chunk(false, expected_samples),
    }
}

/// Fast live-streaming bin summary over `[bin_start, bin_end)` using `precomputed` chunk L0
/// summaries and constant-chunk metadata whenever possible so zoomed-out live overviews never
/// fault spilled chunks off disk or decompress LZ4 slabs.
pub fn summarize_live_bin(
    plane: &BitPlane,
    precomputed: &[Option<ChunkL0Summary>],
    bin_start: u64,
    bin_end: u64,
) -> SummaryBin {
    debug_assert!(bin_start < bin_end);
    let chunk_samples = (BITPLANE_CHUNK_WORDS as u64) * 64;
    let first_chunk = (bin_start / chunk_samples) as usize;
    let last_chunk = ((bin_end - 1) / chunk_samples) as usize;

    let mut acc: Option<SummaryBin> = None;
    for chunk_idx in first_chunk..=last_chunk {
        let c_start = (chunk_idx as u64) * chunk_samples;
        let c_end = c_start + chunk_samples;
        let seg_start = bin_start.max(c_start);
        let seg_end = bin_end.min(c_end);

        let part = if let Some(chunk) = plane.chunk(chunk_idx) {
            if let Some(high) = chunk.const_level() {
                if high {
                    SummaryBin::ALL_ONE
                } else {
                    SummaryBin::ALL_ZERO
                }
            } else if let Some(Some(pre)) = precomputed.get(chunk_idx) {
                if seg_start == c_start && seg_end == c_end && pre.sample_count == chunk_samples {
                    pre.chunk_bin
                } else {
                    summarize_precomputed_subrange(pre, seg_start - c_start, seg_end - c_start)
                }
            } else {
                // Active uncompacted Raw tail chunk in RAM: bounded strided sample preview.
                summarize_raw_strided_preview(plane, seg_start, seg_end)
            }
        } else {
            SummaryBin::ALL_ZERO
        };

        acc = Some(match acc {
            Some(prev) => SummaryBin::merge(prev, part),
            None => part,
        });
    }
    acc.unwrap_or(SummaryBin::EMPTY)
}

fn summarize_precomputed_subrange(
    pre: &ChunkL0Summary,
    rel_start: u64,
    rel_end: u64,
) -> SummaryBin {
    let base = PYRAMID_BASE_SAMPLES as u64;
    let b0 = (rel_start / base) as usize;
    let b1 = ((rel_end - 1) / base) as usize;
    let max_idx = pre.l0.len().saturating_sub(1);
    let b0 = b0.min(max_idx);
    let b1 = b1.min(max_idx);
    let count = b1.saturating_sub(b0) + 1;
    // Stride if a huge sub-chunk slice is requested without upper levels built yet.
    let step = (count / 64).max(1);
    let mut acc = pre.l0.get(b0).unwrap_or(SummaryBin::EMPTY);
    let mut idx = b0.saturating_add(step);
    while idx < b1 {
        if let Some(b) = pre.l0.get(idx) {
            acc = SummaryBin::merge(acc, b);
        }
        idx = idx.saturating_add(step);
    }
    if b1 > b0 {
        if let Some(last) = pre.l0.get(b1) {
            acc = SummaryBin::merge(acc, last);
        }
    }
    acc
}

fn summarize_raw_strided_preview(plane: &BitPlane, bin_start: u64, bin_end: u64) -> SummaryBin {
    let first = bit_at(plane, bin_start);
    let last = bit_at(plane, bin_end - 1);
    let w_start = (bin_start / 64) as usize;
    let w_end = ((bin_end - 1) / 64) as usize;
    let w_count = w_end.saturating_sub(w_start) + 1;
    let stride = (w_count / 6).max(1);

    let mut min_val = first.min(last);
    let mut max_val = first.max(last);
    let mut transitions = u16::from(first != last);
    let mut w_idx = w_start;
    while w_idx <= w_end {
        let w = plane.word_at(w_idx);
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
    SummaryBin {
        min: min_val,
        max: max_val,
        first,
        last,
        edge_count: transitions,
    }
}

/// Bit-parallel forward edge scan over `[s_start, s_end)` (requires `s_start >= 1`).
pub(crate) fn scan_next_edge_raw(plane: &BitPlane, s_start: u64, s_end: u64) -> Option<(u64, u8)> {
    if s_start >= s_end {
        return None;
    }
    let first_word = (s_start / 64) as usize;
    let last_word = ((s_end - 1) / 64) as usize;

    let mut chunk_idx = first_word >> BITPLANE_CHUNK_SHIFT;
    let last_chunk_idx = last_word >> BITPLANE_CHUNK_SHIFT;
    while chunk_idx <= last_chunk_idx {
        let resolved = plane.resolve_chunk(chunk_idx).ok()?;
        let chunk_base_word = chunk_idx << BITPLANE_CHUNK_SHIFT;
        let chunk_start_sample = (chunk_base_word as u64) * 64;

        if let Some(const_val) = resolved.const_value() {
            let const_bit = (const_val & 1) as u8;
            if chunk_start_sample >= s_start
                && chunk_start_sample < s_end
                && bit_at(plane, chunk_start_sample - 1) != const_bit
            {
                return Some((chunk_start_sample, const_bit));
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
            (plane.word_at(first_w_idx - 1) >> 63) & 1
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

            if diff != 0 {
                let tz = diff.trailing_zeros() as u64;
                let sample = word_base + tz;
                let level = ((word >> tz) & 1) as u8;
                return Some((sample, level));
            }
        }
        chunk_idx += 1;
    }
    None
}

/// Bit-parallel backward edge scan over `[s_min, s_max]` (inclusive, requires `s_min >= 1`).
pub(crate) fn scan_prev_edge_raw(plane: &BitPlane, s_min: u64, s_max: u64) -> Option<(u64, u8)> {
    if s_min > s_max {
        return None;
    }
    let first_word = (s_min / 64) as usize;
    let last_word = (s_max / 64) as usize;

    let first_chunk_idx = first_word >> BITPLANE_CHUNK_SHIFT;
    let mut chunk_idx = last_word >> BITPLANE_CHUNK_SHIFT;
    loop {
        let Ok(resolved) = plane.resolve_chunk(chunk_idx) else {
            if chunk_idx <= first_chunk_idx {
                break;
            }
            chunk_idx -= 1;
            continue;
        };
        let chunk_base_word = chunk_idx << BITPLANE_CHUNK_SHIFT;
        let chunk_start_sample = (chunk_base_word as u64) * 64;

        if let Some(const_val) = resolved.const_value() {
            let const_bit = (const_val & 1) as u8;
            if chunk_start_sample >= s_min
                && chunk_start_sample <= s_max
                && bit_at(plane, chunk_start_sample - 1) != const_bit
            {
                return Some((chunk_start_sample, const_bit));
            }
            if chunk_idx <= first_chunk_idx {
                break;
            }
            chunk_idx -= 1;
            continue;
        }

        if let Some(slice) = resolved.as_slice() {
            let lo_off = first_word.saturating_sub(chunk_base_word);
            let hi_off = (last_word - chunk_base_word).min(slice.len().saturating_sub(1));
            if !slice.is_empty() && lo_off <= hi_off {
                for rel in (lo_off..=hi_off).rev() {
                    let w_idx = chunk_base_word + rel;
                    let word = slice[rel];
                    let prev_bit = if w_idx == 0 {
                        word & 1
                    } else if rel > 0 {
                        (slice[rel - 1] >> 63) & 1
                    } else {
                        (plane.word_at(w_idx - 1) >> 63) & 1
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
            }
        }
        if chunk_idx <= first_chunk_idx {
            break;
        }
        chunk_idx -= 1;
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

fn summarize_slice_window(words: &[u64], start: u64, len: u64) -> SummaryBin {
    debug_assert!(len > 0);
    let end = start + len;
    let first = words
        .get((start / 64) as usize)
        .map_or(0, |&w| ((w >> (start % 64)) & 1) as u8);
    let last = words
        .get(((end - 1) / 64) as usize)
        .map_or(0, |&w| ((w >> ((end - 1) % 64)) & 1) as u8);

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

/// Fast bit-parallel summary over `[start, start + len)` resolving each bitplane chunk at most once.
pub fn summarize_raw_window(plane: &BitPlane, start: u64, len: u64) -> SummaryBin {
    debug_assert!(len > 0);
    let end = start + len;
    let chunk_samples = (BITPLANE_CHUNK_WORDS as u64) * 64;
    let first_chunk = (start / chunk_samples) as usize;
    let last_chunk = ((end - 1) / chunk_samples) as usize;

    let mut acc: Option<SummaryBin> = None;
    for chunk_idx in first_chunk..=last_chunk {
        let c_start = (chunk_idx as u64) * chunk_samples;
        let c_end = c_start + chunk_samples;
        let seg_start = start.max(c_start);
        let seg_end = end.min(c_end);
        let seg_len = seg_end - seg_start;

        let part = match plane.resolve_chunk(chunk_idx) {
            Ok(ResolvedChunk::Const { value, .. }) => {
                if value != 0 {
                    SummaryBin::ALL_ONE
                } else {
                    SummaryBin::ALL_ZERO
                }
            }
            Ok(ResolvedChunk::Borrowed(slice)) => {
                summarize_slice_window(slice, seg_start - c_start, seg_len)
            }
            Ok(ResolvedChunk::Cached(vec)) => {
                summarize_slice_window(&vec, seg_start - c_start, seg_len)
            }
            Err(_) => SummaryBin::ALL_ZERO,
        };

        acc = Some(match acc {
            Some(prev) => SummaryBin::merge(prev, part),
            None => part,
        });
    }
    acc.unwrap_or(SummaryBin::EMPTY)
}

#[inline]
pub fn bit_at(plane: &BitPlane, sample: u64) -> u8 {
    plane.bit_at(sample)
}

/// Convert a slice of `SummaryBin` into packed bytes suitable for GPU texture upload or binary IPC.
pub fn pack_bins(bins: &[SummaryBin]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bins.len() * 4);
    for b in bins {
        out.extend_from_slice(&b.to_packed_u32());
    }
    out
}
