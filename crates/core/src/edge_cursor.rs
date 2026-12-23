//! Lazy, bounded-memory access to the edges of one channel.
//!
//! [`CaptureStore::edges_in_range`] returns every edge of a range in one `Vec`, which for a
//! long capture is the largest allocation a protocol decoder makes. The types here hand out
//! the same edges a batch at a time:
//!
//! * [`EdgeCursor`] is a forward-only stream (`peek` / `next_edge` / `skip_to`).
//! * [`EdgeWindow`] adds random access by sample position over a sliding window of recent
//!   edges, for decoders that look a little ahead and behind (bit-clock recovery).
//!
//! Both scan one bit-plane chunk at a time, so a chunk that was spilled to disk is loaded
//! only when the decoder gets there, and neither keeps more than a small, fixed number of
//! edges that the decoder has not asked to retain.

use crate::bitplane::BITPLANE_CHUNK_SHIFT;
use crate::capture::CaptureStore;
use crate::error::{CoreError, Result};
use crate::types::Edge;
use std::collections::VecDeque;

/// Number of samples in one bit-plane chunk.
const CHUNK_SAMPLES: u64 = 64u64 << BITPLANE_CHUNK_SHIFT;

/// Default number of edges fetched (and at most buffered) per refill.
pub const DEFAULT_EDGE_BATCH: usize = 4096;

/// Forward-only stream of the edges on one channel within `[start, end)`.
///
/// Yields exactly the edges [`CaptureStore::edges_in_range`] returns for the same range, in
/// the same order, without materialising them all.
pub struct EdgeCursor<'a> {
    store: &'a CaptureStore,
    channel: usize,
    end: u64,
    /// First sample that has not been scanned for edges yet.
    scan_pos: u64,
    batch: usize,
    buf: VecDeque<Edge>,
    peak_buffered: usize,
}

impl<'a> EdgeCursor<'a> {
    /// A cursor over the edges of `channel` in `[start, end)`; `end` is clamped to the
    /// capture length.
    pub fn new(store: &'a CaptureStore, channel: usize, start: u64, end: u64) -> Result<Self> {
        if channel >= store.num_channels() {
            return Err(CoreError::ChannelOutOfRange(channel, store.num_channels()));
        }
        let end = end.min(store.sample_count());
        Ok(Self {
            store,
            channel,
            end,
            scan_pos: start.min(end),
            batch: DEFAULT_EDGE_BATCH,
            buf: VecDeque::new(),
            peak_buffered: 0,
        })
    }

    /// Fetch at most `batch` edges per refill (default [`DEFAULT_EDGE_BATCH`]). This is also
    /// the upper bound on the number of edges the cursor ever holds.
    pub fn with_batch_size(mut self, batch: usize) -> Self {
        self.batch = batch.max(1);
        self
    }

    /// The channel this cursor reads.
    pub fn channel(&self) -> usize {
        self.channel
    }

    /// End of the range (exclusive), after clamping to the capture length.
    pub fn end(&self) -> u64 {
        self.end
    }

    /// Scan one batch: up to `batch` edges, and no further than the end of the bit-plane
    /// chunk that contains the scan position.
    fn fill(&mut self) -> Result<()> {
        while self.buf.is_empty() && self.scan_pos < self.end {
            let chunk_end = (self.scan_pos / CHUNK_SAMPLES + 1).saturating_mul(CHUNK_SAMPLES);
            let window_end = chunk_end.min(self.end);
            let edges =
                self.store
                    .edges_in_range(self.channel, self.scan_pos, window_end, Some(self.batch))?;
            self.scan_pos = match edges.last() {
                // The batch is full: there may be more edges in this window.
                Some(last) if edges.len() >= self.batch => last.sample + 1,
                _ => window_end,
            };
            self.buf.extend(edges);
            self.peak_buffered = self.peak_buffered.max(self.buf.len());
        }
        Ok(())
    }

    /// The next edge, without consuming it.
    pub fn peek(&mut self) -> Result<Option<Edge>> {
        self.fill()?;
        Ok(self.buf.front().copied())
    }

    /// Consume and return the next edge.
    pub fn next_edge(&mut self) -> Result<Option<Edge>> {
        self.fill()?;
        Ok(self.buf.pop_front())
    }

    /// Discard every edge before `sample`. Samples that have not been scanned yet are
    /// skipped without being read.
    pub fn skip_to(&mut self, sample: u64) {
        while self.buf.front().is_some_and(|e| e.sample < sample) {
            self.buf.pop_front();
        }
        if self.buf.is_empty() && self.scan_pos < sample {
            self.scan_pos = sample.min(self.end);
        }
    }

    /// First sample that has not been scanned for edges yet (for progress reporting).
    pub fn scan_position(&self) -> u64 {
        self.scan_pos
    }

    /// Number of edges currently buffered.
    pub fn buffered_edges(&self) -> usize {
        self.buf.len()
    }

    /// The largest number of edges this cursor has held at any one time.
    pub fn peak_buffered_edges(&self) -> usize {
        self.peak_buffered
    }
}

/// Random access by sample position over a sliding window of the edges on one channel.
///
/// Edges are pulled from an [`EdgeCursor`] as queries reach further ahead and are kept until
/// [`EdgeWindow::release_before`] lets go of them, so memory is bounded by the span the
/// decoder is working on (one protocol frame, say) plus one cursor batch.
///
/// Queries must not reach back before the last release point, with one exception: the most
/// recently released edge is remembered, so [`EdgeWindow::last_before`] still finds the edge
/// that precedes the window.
pub struct EdgeWindow<'a> {
    cursor: EdgeCursor<'a>,
    edges: VecDeque<Edge>,
    released_last: Option<Edge>,
    peak_retained: usize,
}

impl<'a> EdgeWindow<'a> {
    /// A window over the edges of `channel` in `[start, end)`.
    pub fn new(store: &'a CaptureStore, channel: usize, start: u64, end: u64) -> Result<Self> {
        Ok(Self::from_cursor(EdgeCursor::new(store, channel, start, end)?))
    }

    /// A window fed by `cursor`.
    pub fn from_cursor(cursor: EdgeCursor<'a>) -> Self {
        Self {
            cursor,
            edges: VecDeque::new(),
            released_last: None,
            peak_retained: 0,
        }
    }

    /// Pull edges until one beyond `sample` is retained, or the channel has no more.
    fn load_past(&mut self, sample: u64) -> Result<()> {
        while self.edges.back().is_none_or(|e| e.sample <= sample) {
            match self.cursor.next_edge()? {
                Some(edge) => self.edges.push_back(edge),
                None => break,
            }
        }
        self.peak_retained = self
            .peak_retained
            .max(self.edges.len() + self.cursor.buffered_edges());
        Ok(())
    }

    /// The first edge with `edge.sample > sample`.
    pub fn first_after(&mut self, sample: u64) -> Result<Option<Edge>> {
        self.load_past(sample)?;
        let idx = self.edges.partition_point(|e| e.sample <= sample);
        Ok(self.edges.get(idx).copied())
    }

    /// The last edge with `edge.sample < sample`.
    pub fn last_before(&mut self, sample: u64) -> Result<Option<Edge>> {
        if let Some(limit) = sample.checked_sub(1) {
            self.load_past(limit)?;
        }
        let idx = self.edges.partition_point(|e| e.sample < sample);
        Ok(match idx.checked_sub(1) {
            Some(i) => self.edges.get(i).copied(),
            None => self.released_last.filter(|e| e.sample < sample),
        })
    }

    /// The first edge in `[lo, hi)` that goes to `level` (or, with `None`, any edge).
    pub fn first_in(&mut self, lo: u64, hi: u64, level: Option<u8>) -> Result<Option<Edge>> {
        if lo >= hi {
            return Ok(None);
        }
        self.load_past(hi - 1)?;
        let idx = self.edges.partition_point(|e| e.sample < lo);
        Ok(self
            .edges
            .iter()
            .skip(idx)
            .take_while(|e| e.sample < hi)
            .find(|e| level.is_none_or(|l| e.level == l))
            .copied())
    }

    /// Let go of every edge before `sample`.
    pub fn release_before(&mut self, sample: u64) {
        while let Some(front) = self.edges.front().copied() {
            if front.sample >= sample {
                break;
            }
            self.released_last = Some(front);
            self.edges.pop_front();
        }
    }

    /// Number of edges currently retained by the window (excluding the cursor's read-ahead).
    pub fn retained_edges(&self) -> usize {
        self.edges.len()
    }

    /// The largest number of edges held at any one time, including the cursor's read-ahead.
    pub fn peak_buffered_edges(&self) -> usize {
        self.peak_retained.max(self.cursor.peak_buffered_edges())
    }

    /// First sample that has not been scanned for edges yet (for progress reporting).
    pub fn scan_position(&self) -> u64 {
        self.cursor.scan_position()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Deterministic pseudo-random run lengths (xorshift), so the tests need no extra crate.
    fn pseudo_random_store(samples: u64, seed: u64, max_run: u64) -> CaptureStore {
        let mut store = CaptureStore::with_default_channels(1_000_000, 2).unwrap();
        let mut state = seed | 1;
        let mut pos = 0u64;
        let mut level = false;
        while pos < samples {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            let run = 1 + state % max_run;
            let next = (pos + run).min(samples);
            store.fill_range(0, pos, next, level).unwrap();
            store.fill_range(1, pos, next, !level).unwrap();
            level = !level;
            pos = next;
        }
        store
    }

    fn drain(mut cursor: EdgeCursor<'_>) -> Vec<Edge> {
        let mut out = Vec::new();
        while let Some(edge) = cursor.next_edge().unwrap() {
            out.push(edge);
        }
        out
    }

    #[test]
    fn cursor_yields_the_same_edges_as_edges_in_range() {
        let store = pseudo_random_store(50_000, 0x1234_5678, 40);
        let total = store.sample_count();
        for (start, end) in [
            (0, total),
            (0, 1),
            (1, total),
            (63, 65),
            (64, 4096),
            (777, 31_001),
            (total - 1, total),
            (total, total),
            (10, 5),
            (0, total + 1000),
        ] {
            let expected = store.edges_in_range(0, start, end, None).unwrap();
            for batch in [1, 2, 7, 4096] {
                let cursor = EdgeCursor::new(&store, 0, start, end)
                    .unwrap()
                    .with_batch_size(batch);
                assert_eq!(drain(cursor), expected, "range {start}..{end}, batch {batch}");
            }
        }
        assert!(matches!(
            EdgeCursor::new(&store, 2, 0, 10),
            Err(CoreError::ChannelOutOfRange(2, 2))
        ));
    }

    #[test]
    fn cursor_crosses_chunk_boundaries_and_constant_chunks() {
        // Three chunks: activity in the first, an edge exactly on the second chunk boundary,
        // a constant third chunk, then activity again.
        let mut store = CaptureStore::with_default_channels(1_000_000, 1).unwrap();
        let total = CHUNK_SAMPLES * 3 + 5000;
        store.fill_range(0, 0, total, false).unwrap();
        store.fill_range(0, 100, 200, true).unwrap();
        store.fill_range(0, CHUNK_SAMPLES - 1, CHUNK_SAMPLES, true).unwrap();
        store.fill_range(0, CHUNK_SAMPLES * 2, CHUNK_SAMPLES * 3, true).unwrap();
        store.fill_range(0, CHUNK_SAMPLES * 3 + 10, CHUNK_SAMPLES * 3 + 20, true).unwrap();

        let expected = store.edges_in_range(0, 0, total, None).unwrap();
        assert_eq!(expected.len(), 8);
        assert_eq!(drain(EdgeCursor::new(&store, 0, 0, total).unwrap()), expected);
        assert_eq!(
            drain(EdgeCursor::new(&store, 0, 0, total).unwrap().with_batch_size(1)),
            expected
        );

        // A range that starts on the chunk boundary sees the edge at its first sample.
        let from_boundary = store
            .edges_in_range(0, CHUNK_SAMPLES * 2, total, None)
            .unwrap();
        assert_eq!(from_boundary[0].sample, CHUNK_SAMPLES * 2);
        assert_eq!(
            drain(EdgeCursor::new(&store, 0, CHUNK_SAMPLES * 2, total).unwrap()),
            from_boundary
        );
    }

    #[test]
    fn cursor_peek_and_skip_to() {
        let store = pseudo_random_store(20_000, 99, 25);
        let all = store.edges_in_range(0, 0, 20_000, None).unwrap();
        let mut cursor = EdgeCursor::new(&store, 0, 0, 20_000)
            .unwrap()
            .with_batch_size(16);

        assert_eq!(cursor.peek().unwrap(), Some(all[0]));
        assert_eq!(cursor.peek().unwrap(), Some(all[0]), "peek does not consume");
        assert_eq!(cursor.next_edge().unwrap(), Some(all[0]));

        // Skip within the buffered batch, then far beyond it.
        for target in [all[5].sample, all[5].sample + 1, 9_000, 9_000, 19_990, 30_000] {
            cursor.skip_to(target);
            let expected = all.iter().find(|e| e.sample >= target).copied();
            assert_eq!(cursor.peek().unwrap(), expected, "skip_to({target})");
        }
        assert_eq!(cursor.next_edge().unwrap(), None);
    }

    #[test]
    fn cursor_never_buffers_more_than_one_batch() {
        let store = pseudo_random_store(400_000, 7, 6);
        let total_edges = store.edges_in_range(0, 0, 400_000, None).unwrap().len();
        assert!(total_edges > 100_000);

        let mut cursor = EdgeCursor::new(&store, 0, 0, 400_000)
            .unwrap()
            .with_batch_size(64);
        let mut seen = 0usize;
        while cursor.next_edge().unwrap().is_some() {
            seen += 1;
            assert!(cursor.buffered_edges() <= 64);
        }
        assert_eq!(seen, total_edges);
        assert_eq!(cursor.peak_buffered_edges(), 64);
    }

    #[test]
    fn window_queries_match_a_fully_materialised_edge_list() {
        let store = pseudo_random_store(30_000, 4242, 30);
        let all = store.edges_in_range(0, 100, 29_000, None).unwrap();
        let mut window = EdgeWindow::from_cursor(
            EdgeCursor::new(&store, 0, 100, 29_000)
                .unwrap()
                .with_batch_size(8),
        );

        let first_after = |s: u64| all.iter().find(|e| e.sample > s).copied();
        let last_before = |s: u64| all.iter().rev().find(|e| e.sample < s).copied();
        let first_in = |lo: u64, hi: u64, level: Option<u8>| {
            all.iter()
                .find(|e| e.sample >= lo && e.sample < hi && level.is_none_or(|l| e.level == l))
                .copied()
        };

        // Walk forward the way a decoder does: query around a position, release behind it.
        let mut pos = 0u64;
        while pos < 30_500 {
            assert_eq!(window.first_after(pos).unwrap(), first_after(pos), "first_after({pos})");
            assert_eq!(window.last_before(pos).unwrap(), last_before(pos), "last_before({pos})");
            assert_eq!(
                window.last_before(pos + 40).unwrap(),
                last_before(pos + 40),
                "last_before({})",
                pos + 40
            );
            for level in [None, Some(0), Some(1)] {
                assert_eq!(
                    window.first_in(pos, pos + 55, level).unwrap(),
                    first_in(pos, pos + 55, level),
                    "first_in({pos}, {}, {level:?})",
                    pos + 55
                );
            }
            assert_eq!(window.first_in(pos + 5, pos + 5, None).unwrap(), None);
            window.release_before(pos);
            assert!(
                window.retained_edges() <= 70,
                "window retained {} edges",
                window.retained_edges()
            );
            pos += 37;
        }
        assert!(window.peak_buffered_edges() <= 70 + 8);
        assert_eq!(window.first_after(40_000).unwrap(), None);
        assert_eq!(window.last_before(u64::MAX).unwrap(), all.last().copied());
    }
}
