use crate::error::{CoreError, Result};
use crate::memory::{disk_available_bytes, MIN_DISK_FREE_HEADROOM_BYTES};
use std::collections::{HashMap, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

static SPOOL_FILE_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Default directory for temporary capture spool files.
pub fn default_spool_dir() -> PathBuf {
    std::env::temp_dir().join("bus-badger-spool")
}

/// Best-effort startup cleanup for orphaned `spool-*.bin` files left behind after a crash
/// or hard power loss (skips files created by the current PID or modified within the last hour
/// unless their PID no longer matches and they are clearly stale).
pub fn cleanup_stale_spool_files() {
    let dir = default_spool_dir();
    let Ok(entries) = fs::read_dir(&dir) else {
        return;
    };
    let my_prefix = format!("spool-{}-", std::process::id());
    let now = SystemTime::now();
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.starts_with("spool-") || !name.ends_with(".bin") {
            continue;
        }
        if name.starts_with(&my_prefix) {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        // Remove orphaned files from other runs that are older than 1 hour, or on Windows
        // try removing directly (Windows refuses unlink on open handles held by another live instance).
        let is_old = meta
            .modified()
            .ok()
            .and_then(|m| now.duration_since(m).ok())
            .is_some_and(|age| age >= Duration::from_secs(3600));
        #[cfg(target_os = "windows")]
        {
            let _ = is_old;
            let _ = fs::remove_file(&path);
        }
        #[cfg(not(target_os = "windows"))]
        {
            if is_old {
                let _ = fs::remove_file(&path);
            }
        }
    }
}

/// Compress a slice of little-endian `u64` words with LZ4 block compression.
///
/// Returns `None` if the compressed output does not save at least 12.5% compared to raw bytes
/// (e.g. high-entropy noise), so callers keep incompressible chunks as raw words with zero
/// decompression overhead.
pub fn compress_words_lz4(words: &[u64]) -> Option<Vec<u8>> {
    if words.is_empty() {
        return None;
    }
    let raw_bytes = words_to_le_bytes(words);
    let compressed = lz4_flex::block::compress(&raw_bytes);
    let threshold = (raw_bytes.len() * 7) / 8;
    if compressed.len() <= threshold {
        Some(compressed)
    } else {
        None
    }
}

/// Decompress an LZ4 block back into `expected_words` little-endian `u64` words.
pub fn decompress_words_lz4(compressed: &[u8], expected_words: usize) -> Result<Vec<u64>> {
    let expected_bytes = expected_words
        .checked_mul(8)
        .ok_or_else(|| CoreError::InvalidConfig("decompressed chunk size overflow".into()))?;
    let raw = lz4_flex::block::decompress(compressed, expected_bytes).map_err(|e| {
        CoreError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("LZ4 chunk decompression failed: {e}"),
        ))
    })?;
    if raw.len() != expected_bytes {
        return Err(CoreError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "LZ4 chunk size mismatch: expected {expected_bytes} bytes, got {}",
                raw.len()
            ),
        )));
    }
    Ok(le_bytes_to_words(&raw))
}

/// Convert `u64` planar words into canonical little-endian bytes.
pub fn words_to_le_bytes(words: &[u64]) -> Vec<u8> {
    let mut out = Vec::with_capacity(words.len() * 8);
    for &w in words {
        out.extend_from_slice(&w.to_le_bytes());
    }
    out
}

/// Convert canonical little-endian bytes back into `u64` planar words.
pub fn le_bytes_to_words(bytes: &[u8]) -> Vec<u64> {
    let mut out = Vec::with_capacity(bytes.len() / 8);
    for chunk in bytes.chunks_exact(8) {
        out.push(u64::from_le_bytes(chunk.try_into().unwrap()));
    }
    out
}

struct SpoolWriterState {
    file: File,
    write_offset: u64,
    last_disk_check: Instant,
    disk_full: bool,
}

/// Temporary disk spool backing spilled sealed chunks of a single [`crate::CaptureStore`].
///
/// - Writes are serialized sequentially via `Mutex<SpoolWriterState>`.
/// - Reads are lock-free positioned reads (`seek_read` on Windows / `read_at` on Unix) so
///   concurrent viewport queries, decoders, and exports never contend on disk seeks.
/// - The temporary file is automatically deleted when the last `Arc<ChunkSpool>` is dropped.
pub struct ChunkSpool {
    path: PathBuf,
    writer: Mutex<SpoolWriterState>,
    reader: File,
    max_spool_bytes: Option<u64>,
    min_disk_free_bytes: u64,
    spilled_bytes: AtomicU64,
    spilled_chunks: AtomicU64,
}

impl std::fmt::Debug for ChunkSpool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChunkSpool")
            .field("path", &self.path)
            .field("spilled_bytes", &self.spilled_bytes.load(Ordering::Relaxed))
            .field("spilled_chunks", &self.spilled_chunks.load(Ordering::Relaxed))
            .finish()
    }
}

impl ChunkSpool {
    /// Create a new temporary spool file inside [`default_spool_dir`] with an optional explicit
    /// maximum spool file size in bytes.
    pub fn create(max_spool_bytes: Option<u64>) -> Result<Self> {
        Self::create_in(
            default_spool_dir(),
            max_spool_bytes,
            if max_spool_bytes.is_some() {
                0
            } else {
                MIN_DISK_FREE_HEADROOM_BYTES
            },
        )
    }

    /// Create a temporary spool file in a specific directory (useful for tests).
    pub fn create_in(
        dir: impl AsRef<Path>,
        max_spool_bytes: Option<u64>,
        min_disk_free_bytes: u64,
    ) -> Result<Self> {
        let dir = dir.as_ref();
        fs::create_dir_all(dir)?;
        let seq = SPOOL_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let path = dir.join(format!("spool-{}-{}-{}.bin", std::process::id(), seq, ts));

        let writer_file = OpenOptions::new()
            .create_new(true)
            .read(true)
            .write(true)
            .open(&path)?;
        let reader_file = writer_file.try_clone()?;

        Ok(Self {
            path,
            writer: Mutex::new(SpoolWriterState {
                file: writer_file,
                write_offset: 0,
                last_disk_check: Instant::now() - Duration::from_secs(10),
                disk_full: false,
            }),
            reader: reader_file,
            max_spool_bytes,
            min_disk_free_bytes,
            spilled_bytes: AtomicU64::new(0),
            spilled_chunks: AtomicU64::new(0),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn spilled_bytes(&self) -> u64 {
        self.spilled_bytes.load(Ordering::Relaxed)
    }

    pub fn spilled_chunks(&self) -> u64 {
        self.spilled_chunks.load(Ordering::Relaxed)
    }

    /// Append a chunk payload to the spool file, returning `(byte_offset, byte_len)`.
    ///
    /// Returns `Err(CoreError::OutOfMemory(...))` if the explicit spool cap or free disk headroom
    /// would be exceeded so callers can stop cleanly without filling the filesystem.
    pub fn append_chunk(&self, data: &[u8]) -> Result<(u64, u32)> {
        let len_u32 = u32::try_from(data.len()).map_err(|_| {
            CoreError::InvalidConfig(format!("spool chunk too large ({} bytes)", data.len()))
        })?;
        let mut st = self
            .writer
            .lock()
            .map_err(|_| CoreError::Io(std::io::Error::other("spool writer lock poisoned")))?;

        if st.disk_full {
            return Err(CoreError::OutOfMemory(
                "disk spool capacity limit reached".into(),
            ));
        }

        let next_total = st.write_offset.saturating_add(data.len() as u64);
        if let Some(cap) = self.max_spool_bytes {
            if next_total > cap {
                st.disk_full = true;
                return Err(CoreError::OutOfMemory(format!(
                    "disk spool cap reached ({cap} bytes)"
                )));
            }
        }

        if self.min_disk_free_bytes > 0
            && st.last_disk_check.elapsed() >= Duration::from_millis(500)
        {
            st.last_disk_check = Instant::now();
            if let Some(avail) = disk_available_bytes(&self.path) {
                if avail < self.min_disk_free_bytes.saturating_add(data.len() as u64) {
                    st.disk_full = true;
                    return Err(CoreError::OutOfMemory(format!(
                        "available disk space ({avail} B) below spool headroom ({} B)",
                        self.min_disk_free_bytes
                    )));
                }
            }
        }

        let offset = st.write_offset;
        st.file.write_all(data)?;
        st.write_offset = next_total;
        self.spilled_bytes
            .fetch_add(data.len() as u64, Ordering::Relaxed);
        self.spilled_chunks.fetch_add(1, Ordering::Relaxed);
        Ok((offset, len_u32))
    }

    /// Lock-free positioned read of an exact spilled chunk from disk.
    pub fn read_chunk(&self, offset: u64, byte_len: u32) -> Result<Vec<u8>> {
        let mut buf = vec![0u8; byte_len as usize];
        let mut done = 0usize;
        while done < buf.len() {
            let n = self.read_at_exact_step(&mut buf[done..], offset + done as u64)?;
            if n == 0 {
                return Err(CoreError::Io(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    format!(
                        "unexpected EOF reading spool chunk at offset {offset} ({done}/{} bytes)",
                        buf.len()
                    ),
                )));
            }
            done += n;
        }
        Ok(buf)
    }

    #[cfg(target_os = "windows")]
    fn read_at_exact_step(&self, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
        use std::os::windows::fs::FileExt;
        self.reader.seek_read(buf, offset)
    }

    #[cfg(unix)]
    fn read_at_exact_step(&self, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
        use std::os::unix::fs::FileExt;
        self.reader.read_at(buf, offset)
    }
}

impl Drop for ChunkSpool {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// Default maximum number of 1 MiB decompressed slabs kept hot in RAM per `CaptureStore` (64 MiB).
pub const DEFAULT_CHUNK_CACHE_SLOTS: usize = 64;

struct CacheInner {
    map: HashMap<(usize, usize), Arc<Vec<u64>>>,
    order: VecDeque<(usize, usize)>,
}

/// Thread-safe bounded LRU cache for decompressed / disk-faulted 1 MiB planar slabs.
pub struct ChunkReadCache {
    max_entries: usize,
    inner: Mutex<CacheInner>,
}

impl std::fmt::Debug for ChunkReadCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let count = self.inner.lock().map(|g| g.map.len()).unwrap_or(0);
        f.debug_struct("ChunkReadCache")
            .field("entries", &count)
            .field("max_entries", &self.max_entries)
            .finish()
    }
}

impl Default for ChunkReadCache {
    fn default() -> Self {
        Self::new(DEFAULT_CHUNK_CACHE_SLOTS)
    }
}

impl ChunkReadCache {
    pub fn new(max_entries: usize) -> Self {
        let cap = max_entries.max(1);
        Self {
            max_entries: cap,
            inner: Mutex::new(CacheInner {
                map: HashMap::with_capacity(cap),
                order: VecDeque::with_capacity(cap),
            }),
        }
    }

    /// Look up `(plane_id, chunk_idx)` or invoke `loader` outside the cache mutex to materialize it.
    pub fn get_or_load<F>(&self, key: (usize, usize), loader: F) -> Result<Arc<Vec<u64>>>
    where
        F: FnOnce() -> Result<Vec<u64>>,
    {
        if let Ok(mut guard) = self.inner.lock() {
            if let Some(hit) = guard.map.get(&key).cloned() {
                // Move to MRU back only if not already near the back to keep hot hits O(1).
                if guard.order.back() != Some(&key) {
                    if let Some(pos) = guard.order.iter().position(|k| *k == key) {
                        guard.order.remove(pos);
                    }
                    guard.order.push_back(key);
                }
                return Ok(hit);
            }
        }

        // Load/decompress completely outside the mutex so concurrent readers don't block.
        let loaded = Arc::new(loader()?);

        if let Ok(mut guard) = self.inner.lock() {
            if let Some(existing) = guard.map.get(&key).cloned() {
                return Ok(existing);
            }
            while guard.map.len() >= self.max_entries {
                if let Some(evict) = guard.order.pop_front() {
                    guard.map.remove(&evict);
                } else {
                    break;
                }
            }
            guard.map.insert(key, Arc::clone(&loaded));
            guard.order.push_back(key);
        }
        Ok(loaded)
    }

    pub fn invalidate(&self, key: (usize, usize)) {
        if let Ok(mut guard) = self.inner.lock() {
            if guard.map.remove(&key).is_some() {
                if let Some(pos) = guard.order.iter().position(|k| *k == key) {
                    guard.order.remove(pos);
                }
            }
        }
    }

    pub fn clear(&self) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.map.clear();
            guard.order.clear();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lz4_roundtrips_sparse_and_clock_words_and_skips_incompressible_noise() {
        // Repeating 50% duty square wave compresses dramatically.
        let clock_words = vec![0xAAAA_AAAA_AAAA_AAAAu64; 4096];
        let comp = compress_words_lz4(&clock_words).expect("periodic clock should compress well");
        assert!(comp.len() < clock_words.len() * 8 / 10);
        let decomp = decompress_words_lz4(&comp, clock_words.len()).unwrap();
        assert_eq!(decomp, clock_words);

        // Pseudo-random high-entropy data should decline compression (return None).
        let mut x = 0x9E37_79B9_7F4A_7C15u64;
        let noise: Vec<u64> = (0..4096)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x
            })
            .collect();
        assert!(compress_words_lz4(&noise).is_none());
    }

    #[test]
    fn chunk_spool_appends_reads_concurrently_enforces_cap_and_deletes_on_drop() {
        let dir = std::env::temp_dir().join("bus-badger-spool-unit-test");
        let spool = Arc::new(ChunkSpool::create_in(&dir, Some(4096), 0).unwrap());
        let spool_path = spool.path().to_path_buf();
        assert!(spool_path.exists());

        let a = vec![0x11u8; 1024];
        let b = vec![0x22u8; 2048];
        let (off_a, len_a) = spool.append_chunk(&a).unwrap();
        let (off_b, len_b) = spool.append_chunk(&b).unwrap();
        assert_eq!((off_a, len_a), (0, 1024));
        assert_eq!((off_b, len_b), (1024, 2048));
        assert_eq!(spool.spilled_bytes(), 3072);
        assert_eq!(spool.spilled_chunks(), 2);

        // Exceeding cap (3072 + 2048 > 4096) returns OutOfMemory cleanly.
        assert!(matches!(
            spool.append_chunk(&vec![0x33u8; 2048]),
            Err(CoreError::OutOfMemory(_))
        ));

        // Concurrent positioned reads from multiple threads.
        std::thread::scope(|s| {
            for _ in 0..4 {
                let sp = Arc::clone(&spool);
                s.spawn(move || {
                    for _ in 0..16 {
                        assert_eq!(sp.read_chunk(off_a, len_a).unwrap(), vec![0x11u8; 1024]);
                        assert_eq!(sp.read_chunk(off_b, len_b).unwrap(), vec![0x22u8; 2048]);
                    }
                });
            }
        });

        drop(spool);
        assert!(
            !spool_path.exists(),
            "temporary spool file must be removed when ChunkSpool drops"
        );
    }

    #[test]
    fn chunk_read_cache_evicts_lru_entries() {
        let cache = ChunkReadCache::new(2);
        let calls = AtomicU64::new(0);
        let load = |val: u64| {
            calls.fetch_add(1, Ordering::Relaxed);
            Ok(vec![val; 4])
        };

        assert_eq!(cache.get_or_load((0, 0), || load(10)).unwrap()[0], 10);
        assert_eq!(cache.get_or_load((0, 1), || load(20)).unwrap()[0], 20);
        // Touch (0, 0) so (0, 1) becomes LRU.
        assert_eq!(cache.get_or_load((0, 0), || load(99)).unwrap()[0], 10);
        assert_eq!(calls.load(Ordering::Relaxed), 2);
        // Inserting (0, 2) evicts (0, 1), keeping (0, 0).
        assert_eq!(cache.get_or_load((0, 2), || load(30)).unwrap()[0], 30);
        assert_eq!(cache.get_or_load((0, 0), || load(99)).unwrap()[0], 10);
        assert_eq!(calls.load(Ordering::Relaxed), 3);
        // (0, 1) reloads cleanly.
        assert_eq!(cache.get_or_load((0, 1), || load(21)).unwrap()[0], 21);
        assert_eq!(calls.load(Ordering::Relaxed), 4);
    }
}
