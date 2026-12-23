use crate::bitplane::{BitChunk, SpillPayload};
use crate::capture::CaptureStore;
use crate::error::Result;
use crate::pyramid::{summarize_sealed_chunk, ChunkL0Summary, ChunkPyramidL0};
use crate::spool::{compress_words_lz4, words_to_le_bytes, ChunkSpool};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, RwLock};
use std::thread::JoinHandle;
use std::time::Duration;

/// Default maximum in-RAM watermark before spilling sealed compressed chunks to disk (2 GiB).
pub const DEFAULT_SPOOL_TRIGGER_CAP_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// Configuration for the background [`CaptureCompactor`].
#[derive(Debug, Clone)]
pub struct CompactorConfig {
    /// Compress sealed 1 MiB chunks with LZ4 in the background (incompressible chunks stay raw).
    pub enable_compression: bool,
    /// Spill oldest sealed chunks to a temporary disk spool when live RAM crosses
    /// `spool_trigger_ram_bytes`.
    pub allow_disk_spool: bool,
    /// Live RAM watermark above which disk spilling starts.
    pub spool_trigger_ram_bytes: u64,
    /// Live RAM target to spill down to once spilling begins (hysteresis).
    pub spool_target_ram_bytes: u64,
    /// Optional explicit cap on total bytes written to the temporary disk spool.
    pub max_disk_spool_bytes: Option<u64>,
    /// Number of newest chunks per channel kept resident in RAM when spilling.
    pub keep_recent_chunks: usize,
    /// Optional spool directory override (defaults to [`crate::spool::default_spool_dir`]).
    pub spool_dir: Option<PathBuf>,
}

impl Default for CompactorConfig {
    fn default() -> Self {
        Self::for_budget(DEFAULT_SPOOL_TRIGGER_CAP_BYTES, true, false, None)
    }
}

impl CompactorConfig {
    /// Build a compactor configuration scaled to a host RAM capture budget.
    pub fn for_budget(
        ram_budget_bytes: u64,
        enable_compression: bool,
        allow_disk_spool: bool,
        max_disk_spool_bytes: Option<u64>,
    ) -> Self {
        let trigger = ((ram_budget_bytes as u128 * 60) / 100)
            .min(DEFAULT_SPOOL_TRIGGER_CAP_BYTES as u128) as u64;
        let target = ((trigger as u128 * 75) / 100) as u64;
        Self {
            enable_compression,
            allow_disk_spool,
            spool_trigger_ram_bytes: trigger,
            spool_target_ram_bytes: target,
            max_disk_spool_bytes,
            keep_recent_chunks: 1,
            spool_dir: None,
        }
    }
}

/// Lock-free-handoff background worker that compacts sealed 1 MiB bitplane chunks off the USB
/// streaming hot path:
///
/// 1. Promotes a sealed full `Raw` chunk to `SealedRaw(Arc<Vec<u64>>)` under a ~1 µs write lock.
/// 2. With **zero locks held**: computes its Level-0 summary pyramid (collapsing constant chunks
///    to 0 heap bytes) and runs LZ4 block compression.
/// 3. Installs the compacted chunk + precomputed L0 summary under a ~1 µs write lock.
/// 4. If `allow_disk_spool` is enabled and live RAM exceeds `spool_trigger_ram_bytes`, writes
///    the oldest sealed chunks to [`crate::spool::ChunkSpool`] **with zero locks held** and swaps
///    them to `BitChunk::Spilled`.
pub struct CaptureCompactor {
    store: Arc<RwLock<CaptureStore>>,
    cfg: CompactorConfig,
    stop_flag: Arc<AtomicBool>,
    disk_limit_hit: Arc<AtomicBool>,
    tx: SyncSender<()>,
    handle: Option<JoinHandle<()>>,
}

impl CaptureCompactor {
    /// Spawn the background compactor thread attached to `store`.
    pub fn spawn(store: Arc<RwLock<CaptureStore>>, cfg: CompactorConfig) -> Self {
        let stop_flag = Arc::new(AtomicBool::new(false));
        let disk_limit_hit = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::sync_channel::<()>(4);

        let worker_store = Arc::clone(&store);
        let worker_cfg = cfg.clone();
        let worker_stop = Arc::clone(&stop_flag);
        let worker_disk_hit = Arc::clone(&disk_limit_hit);

        let handle = std::thread::Builder::new()
            .name("bus-badger-compactor".into())
            .spawn(move || {
                while !worker_stop.load(Ordering::Relaxed) {
                    let mut did_work = false;
                    while step_compact_one(&worker_store, worker_cfg.enable_compression) {
                        did_work = true;
                        if step_spill_if_needed(&worker_store, &worker_cfg, &worker_disk_hit) {
                            did_work = true;
                        }
                        if worker_stop.load(Ordering::Relaxed) {
                            break;
                        }
                    }
                    if !worker_stop.load(Ordering::Relaxed)
                        && step_spill_if_needed(&worker_store, &worker_cfg, &worker_disk_hit)
                    {
                        did_work = true;
                    }
                    if !did_work {
                        let _ = rx.recv_timeout(Duration::from_millis(50));
                    }
                }
            })
            .ok();

        Self {
            store,
            cfg,
            stop_flag,
            disk_limit_hit,
            tx,
            handle,
        }
    }

    /// Wake the background compactor without ever blocking the caller (USB ingest hot path).
    #[inline]
    pub fn notify(&self) {
        let _ = self.tx.try_send(());
    }

    /// Returns `true` if disk spooling hit its explicit cap or free-disk headroom guard.
    #[inline]
    pub fn disk_limit_reached(&self) -> bool {
        self.disk_limit_hit.load(Ordering::Relaxed)
    }

    /// Cleanly stop the background thread and finish compacting all remaining sealed chunks so
    /// post-capture RAM is minimized and L0 pyramids are ready before `build_pyramids()`.
    pub fn finish(mut self) {
        self.stop_worker();
        while step_compact_one(&self.store, self.cfg.enable_compression) {
            let _ = step_spill_if_needed(&self.store, &self.cfg, &self.disk_limit_hit);
        }
        let _ = step_spill_if_needed(&self.store, &self.cfg, &self.disk_limit_hit);
    }

    fn stop_worker(&mut self) {
        self.stop_flag.store(true, Ordering::Relaxed);
        let _ = self.tx.try_send(());
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for CaptureCompactor {
    fn drop(&mut self) {
        self.stop_worker();
    }
}

/// Summarize one sealed chunk and pick its cheaper storage form (`None` keeps it raw).
fn compact_chunk(words: &[u64], enable_compression: bool) -> (ChunkL0Summary, Option<BitChunk>) {
    let summary = summarize_sealed_chunk(words);
    let replacement = match &summary.l0 {
        ChunkPyramidL0::AllZero { .. } => Some(BitChunk::ConstLow(words.len())),
        ChunkPyramidL0::AllOne { .. } => Some(BitChunk::ConstHigh(words.len())),
        ChunkPyramidL0::Dense(_) if enable_compression => {
            compress_words_lz4(words).map(|compressed| BitChunk::Lz4 {
                words: words.len(),
                compressed,
            })
        }
        ChunkPyramidL0::Dense(_) => None,
    };
    (summary, replacement)
}

fn write_spill_payload(spool: &ChunkSpool, payload: &SpillPayload) -> Result<(u64, u32)> {
    match payload {
        SpillPayload::Lz4 { compressed, .. } => spool.append_chunk(compressed),
        SpillPayload::Raw { data, .. } => spool.append_chunk(&words_to_le_bytes(data)),
    }
}

/// Compact every sealed chunk of an exclusively owned store, then spill to disk if it is still
/// above the configured watermark.
///
/// This is the file-loading counterpart of [`CaptureCompactor`]: a loader owns the store and has
/// no USB deadline, so it can do the work inline (in parallel across chunks).
pub(crate) fn compact_and_spill_now(
    store: &mut CaptureStore,
    cfg: &CompactorConfig,
    disk_limit_hit: &mut bool,
) {
    let workers = std::thread::available_parallelism().map_or(1, |n| n.get());
    loop {
        let batch: Vec<_> = std::iter::from_fn(|| store.seal_next_raw_chunk())
            .take(workers)
            .collect();
        if batch.is_empty() {
            break;
        }
        let compacted: Vec<_> = std::thread::scope(|s| {
            let handles: Vec<_> = batch
                .iter()
                .map(|(_, _, words)| s.spawn(|| compact_chunk(words, cfg.enable_compression)))
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().expect("chunk compaction thread panicked"))
                .collect()
        });
        for ((ch, chunk_idx, words), (summary, replacement)) in batch.into_iter().zip(compacted) {
            store.install_precomputed_l0(ch, chunk_idx, summary);
            if let Some(chunk) = replacement {
                store.apply_compacted_chunk(ch, chunk_idx, words.len(), chunk);
            }
        }
    }

    if !cfg.allow_disk_spool || store.ram_bytes() <= cfg.spool_trigger_ram_bytes {
        return;
    }
    while !*disk_limit_hit && store.ram_bytes() > cfg.spool_target_ram_bytes {
        let Some((ch, chunk_idx, payload)) = store.oldest_spill_candidate(cfg.keep_recent_chunks)
        else {
            return;
        };
        let written = store
            .ensure_spool_in(cfg.spool_dir.as_deref(), cfg.max_disk_spool_bytes)
            .and_then(|spool| write_spill_payload(&spool, &payload));
        match written {
            Ok((offset, byte_len)) => {
                store.apply_spilled_chunk(
                    ch,
                    chunk_idx,
                    payload.words(),
                    offset,
                    byte_len,
                    payload.is_compressed(),
                );
            }
            Err(_) => *disk_limit_hit = true,
        }
    }
}

fn step_compact_one(store: &Arc<RwLock<CaptureStore>>, enable_compression: bool) -> bool {
    let candidate = {
        let Ok(mut guard) = store.write() else {
            return false;
        };
        guard.seal_next_raw_chunk()
    };

    let Some((ch, chunk_idx, words_arc)) = candidate else {
        return false;
    };

    // Heavy work (L0 summary + constant check + LZ4 compression) runs with ZERO locks held.
    let expected_words = words_arc.len();
    let (l0_summary, replacement) = compact_chunk(&words_arc, enable_compression);

    if let Ok(mut guard) = store.write() {
        guard.install_precomputed_l0(ch, chunk_idx, l0_summary);
        if let Some(chunk) = replacement {
            let _ = guard.apply_compacted_chunk(ch, chunk_idx, expected_words, chunk);
        }
    }

    true
}

fn step_spill_if_needed(
    store: &Arc<RwLock<CaptureStore>>,
    cfg: &CompactorConfig,
    disk_limit_hit: &AtomicBool,
) -> bool {
    if !cfg.allow_disk_spool || disk_limit_hit.load(Ordering::Relaxed) {
        return false;
    }

    let over_trigger = {
        let Ok(guard) = store.read() else {
            return false;
        };
        guard.ram_bytes() > cfg.spool_trigger_ram_bytes
    };
    if !over_trigger {
        return false;
    }

    let mut spilled_any = false;
    loop {
        if disk_limit_hit.load(Ordering::Relaxed) {
            break;
        }

        let next_job = {
            let Ok(mut guard) = store.write() else {
                break;
            };
            if guard.ram_bytes() <= cfg.spool_target_ram_bytes {
                None
            } else if let Some((ch, chunk_idx, payload)) =
                guard.oldest_spill_candidate(cfg.keep_recent_chunks)
            {
                match guard.ensure_spool_in(cfg.spool_dir.as_deref(), cfg.max_disk_spool_bytes) {
                    Ok(spool) => Some((ch, chunk_idx, payload, spool)),
                    Err(_) => {
                        disk_limit_hit.store(true, Ordering::Relaxed);
                        None
                    }
                }
            } else {
                None
            }
        };

        let Some((ch, chunk_idx, payload, spool)) = next_job else {
            break;
        };

        // Disk write runs with ZERO store locks held.
        let expected_words = payload.words();
        let compressed = payload.is_compressed();
        let write_res = write_spill_payload(&spool, &payload);

        match write_res {
            Ok((offset, byte_len)) => {
                if let Ok(mut guard) = store.write() {
                    let _ = guard.apply_spilled_chunk(
                        ch,
                        chunk_idx,
                        expected_words,
                        offset,
                        byte_len,
                        compressed,
                    );
                }
                spilled_any = true;
            }
            Err(_) => {
                disk_limit_hit.store(true, Ordering::Relaxed);
                break;
            }
        }
    }

    spilled_any
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bitplane::BITPLANE_CHUNK_WORDS;

    #[test]
    fn inline_constant_chunks_use_zero_ram_across_multi_chunk_spans() {
        let chunk_words = BITPLANE_CHUNK_WORDS;
        let total_words = chunk_words * 2 + 128; // 2.001 chunks (~16.78M samples)
        let mut store = CaptureStore::with_default_channels(24_000_000, 4).unwrap();

        for w in 0..total_words {
            let ch2 = if w == chunk_words * 2 + 10 {
                0x00FF_00FF_00FF_00FFu64
            } else {
                0
            };
            let ch3 = if w >= chunk_words { u64::MAX } else { 0 };
            store.push_planar_block(&[0, u64::MAX, ch2, ch3], 64).unwrap();
        }

        // Ch0 (all 0), Ch1 (all 1), and Ch3 (ConstLow chunk0 + ConstHigh chunk1..2) allocate ZERO bytes!
        assert_eq!(store.channel_chunk_count(0).unwrap(), 3);
        assert!(matches!(store.channel_chunks(0).unwrap()[0], BitChunk::ConstLow(_)));
        assert!(matches!(store.channel_chunks(1).unwrap()[0], BitChunk::ConstHigh(_)));
        assert!(matches!(store.channel_chunks(3).unwrap()[0], BitChunk::ConstLow(_)));
        assert!(matches!(store.channel_chunks(3).unwrap()[1], BitChunk::ConstHigh(_)));
        // Only the tiny 128-word tail chunk of ch2 holds raw words (~1 KiB vs ~8.4 MiB logical!).
        assert!(store.raw_bytes() > 8 * 1024 * 1024);
        assert!(store.bitplane_ram_bytes() <= 4096);
        assert!(store.compression_ratio() > 900.0);

        store.build_pyramids();
        assert_eq!(store.quick_channel_summary(0).unwrap(), (0, 0, 0));
        assert_eq!(store.quick_channel_summary(1).unwrap(), (1, 1, 0));
        assert_eq!(store.quick_channel_summary(3).unwrap(), (0, 1, 1));
        assert_eq!(
            store.find_next_edge(3, 1).unwrap().map(|e| (e.sample, e.level)),
            Some(((chunk_words as u64) * 64, 1))
        );
        assert_eq!(
            store
                .find_prev_edge(3, store.sample_count() - 1)
                .unwrap()
                .map(|e| (e.sample, e.level)),
            Some(((chunk_words as u64) * 64, 1))
        );
    }

    #[test]
    fn compactor_compresses_lz4_builds_l0_spills_to_disk_and_cleans_up_on_drop() {
        let chunk_words = BITPLANE_CHUNK_WORDS;
        let total_words = chunk_words * 2 + 512; // 2 sealed chunks + 512-word active tail (~16.8M samples)
        let spool_dir = std::env::temp_dir().join("bus-badger-compactor-test");

        let shared = Arc::new(RwLock::new(
            CaptureStore::with_default_channels(24_000_000, 4).unwrap(),
        ));
        // Build an uncompacted reference copy of the exact same data for bit-exact comparison.
        let mut reference = CaptureStore::with_default_channels(24_000_000, 4).unwrap();

        let compactor = CaptureCompactor::spawn(
            Arc::clone(&shared),
            CompactorConfig {
                enable_compression: true,
                allow_disk_spool: true,
                spool_trigger_ram_bytes: 256 * 1024, // 256 KiB -> forces spilling of sealed chunks
                spool_target_ram_bytes: 64 * 1024,
                max_disk_spool_bytes: None,
                keep_recent_chunks: 1,
                spool_dir: Some(spool_dir),
            },
        );

        let mut prng = 0xD1B5_4A32_D192_ED03u64;
        for w in 0..total_words {
            // ch0: all LOW (ConstLow, 0 B)
            // ch1: all HIGH (ConstHigh, 0 B)
            // ch2: periodic 50% duty square wave (compresses massively with LZ4, spills compressed)
            // ch3: high-entropy PRNG noise (incompressible -> stays SealedRaw, then spills raw)
            prng ^= prng << 13;
            prng ^= prng >> 7;
            prng ^= prng << 17;
            let block = [0u64, u64::MAX, 0xAAAA_AAAA_AAAA_AAAAu64, prng];
            reference.push_planar_block(&block, 64).unwrap();
            {
                let mut g = shared.write().unwrap();
                g.push_planar_block(&block, 64).unwrap();
            }
            if w == chunk_words || w == chunk_words * 2 {
                compactor.notify();
            }
        }

        // Verify live read-only overview query works while compacted/spilled chunks exist.
        {
            let g = shared.read().unwrap();
            let live_bins = g.query_bins_readonly(2, 0, g.sample_count(), 64).unwrap();
            assert_eq!(live_bins.len(), 64);
            assert!(live_bins.iter().all(|b| b.min == 0 && b.max == 1));
        }

        compactor.finish();

        let mut store = {
            let mut g = shared.write().unwrap();
            let empty = CaptureStore::with_default_channels(1_000_000, 1).unwrap();
            std::mem::replace(&mut *g, empty)
        };

        let spool_path = store
            .spool_path()
            .expect("compactor should have created temporary disk spool")
            .to_path_buf();
        assert!(spool_path.exists());
        assert!(store.disk_bytes() > 0, "expected sealed chunks spilled to disk");
        assert!(
            store.ram_bytes() < store.raw_bytes() / 2,
            "expected live RAM ({}) << raw bytes ({})",
            store.ram_bytes(),
            store.raw_bytes()
        );
        // Ch2 chunk 0 (periodic square wave) should be Spilled + compressed (tiny disk bytes).
        assert!(matches!(
            store.channel_chunks(2).unwrap()[0],
            BitChunk::Spilled { compressed: true, byte_len, .. } if (byte_len as usize) < chunk_words * 8 / 4
        ));
        // Ch3 chunk 0 (high-entropy PRNG noise) should be Spilled + uncompressed (never expanded).
        assert!(matches!(
            store.channel_chunks(3).unwrap()[0],
            BitChunk::Spilled { compressed: false, byte_len, .. } if byte_len as usize == chunk_words * 8
        ));

        // Build pyramids on both stores (compacted store reuses precomputed L0 without hitting disk).
        store.build_pyramids();
        reference.build_pyramids();

        // Evict the LRU read cache completely to prove every query cleanly faults from disk/LZ4!
        store.clear_read_cache();

        for ch in 0..4 {
            assert_eq!(
                store.quick_channel_summary(ch).unwrap(),
                reference.quick_channel_summary(ch).unwrap(),
                "quick_channel_summary mismatch on ch={ch}"
            );
            let bins_comp = store.query_bins(ch, 0, store.sample_count(), 120).unwrap();
            let bins_ref = reference
                .query_bins(ch, 0, reference.sample_count(), 120)
                .unwrap();
            assert_eq!(bins_comp, bins_ref, "query_bins mismatch on ch={ch}");

            // Spot-check samples & edges across chunk 0 (spilled), chunk 1 (spilled/lz4), and tail.
            let boundary = (chunk_words as u64) * 64;
            for &probe in &[
                0u64,
                63,
                64,
                123_456,
                boundary - 1,
                boundary,
                boundary + 1,
                boundary * 2 - 1,
                boundary * 2,
                store.sample_count() - 1,
            ] {
                assert_eq!(
                    store.sample_at(ch, probe).unwrap(),
                    reference.sample_at(ch, probe).unwrap(),
                    "sample_at mismatch on ch={ch} sample={probe}"
                );
            }
            assert_eq!(
                store.edges_in_range(ch, boundary - 64, boundary + 64, None).unwrap(),
                reference
                    .edges_in_range(ch, boundary - 64, boundary + 64, None)
                    .unwrap(),
                "edges_in_range boundary mismatch on ch={ch}"
            );
            assert_eq!(
                store.find_next_edge(ch, boundary - 17).unwrap(),
                reference.find_next_edge(ch, boundary - 17).unwrap()
            );
            assert_eq!(
                store.find_prev_edge(ch, boundary + 17).unwrap(),
                reference.find_prev_edge(ch, boundary + 17).unwrap()
            );
        }

        // Dropping the CaptureStore must automatically delete the temporary spool file!
        drop(store);
        assert!(
            !spool_path.exists(),
            "temporary spool file must be deleted when CaptureStore is dropped"
        );
    }

    #[test]
    fn compactor_enforces_explicit_disk_spool_cap() {
        let chunk_words = BITPLANE_CHUNK_WORDS;
        let spool_dir = std::env::temp_dir().join("bus-badger-compactor-cap-test");
        let shared = Arc::new(RwLock::new(
            CaptureStore::with_default_channels(1_000_000, 1).unwrap(),
        ));
        let compactor = CaptureCompactor::spawn(
            Arc::clone(&shared),
            CompactorConfig {
                enable_compression: true,
                allow_disk_spool: true,
                spool_trigger_ram_bytes: 1024,
                spool_target_ram_bytes: 0,
                max_disk_spool_bytes: Some(128 * 1024), // smaller than 1 MiB incompressible chunk
                keep_recent_chunks: 1,
                spool_dir: Some(spool_dir),
            },
        );

        let mut prng = 0x1234_5678_9ABC_DEF0u64;
        for _ in 0..(chunk_words + 64) {
            prng ^= prng << 13;
            prng ^= prng >> 7;
            prng ^= prng << 17;
            shared.write().unwrap().push_planar_block(&[prng], 64).unwrap();
        }
        compactor.notify();
        // Run finish (drains sealed chunk + attempts spill -> trips 128 KiB disk cap cleanly).
        let disk_flag = Arc::clone(&compactor.disk_limit_hit);
        compactor.finish();
        assert!(disk_flag.load(Ordering::Relaxed));
        assert_eq!(shared.read().unwrap().disk_bytes(), 0);
    }
}
