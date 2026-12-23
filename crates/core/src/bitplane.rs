use crate::error::{CoreError, Result};
use crate::spool::{decompress_words_lz4, le_bytes_to_words, ChunkReadCache, ChunkSpool};
use std::sync::Arc;

/// Log2 of the number of `u64` words per chunk (`2^17 = 131_072` words = 1 MiB = 8,388,608 samples).
pub const BITPLANE_CHUNK_SHIFT: usize = 17;

/// Number of `u64` words in each full chunk (1 MiB, exact multiple of `PYRAMID_BASE_SAMPLES / 64 = 16`).
pub const BITPLANE_CHUNK_WORDS: usize = 1 << BITPLANE_CHUNK_SHIFT;

const BITPLANE_CHUNK_MASK: usize = BITPLANE_CHUNK_WORDS - 1;
const INITIAL_CHUNK_WORDS: usize = 64;

/// A single 1 MiB (max `BITPLANE_CHUNK_WORDS` words) storage tier within a [`BitPlane`].
#[derive(Debug, Clone)]
pub enum BitChunk {
    /// All `usize` words are `0` (0 heap bytes).
    ConstLow(usize),
    /// All `usize` words are `u64::MAX` (0 heap bytes).
    ConstHigh(usize),
    /// Active mutable tail chunk or uncompacted raw chunk.
    Raw(Vec<u64>),
    /// Sealed full chunk shared with the background compactor (or incompressible data kept raw).
    SealedRaw(Arc<Vec<u64>>),
    /// Sealed LZ4-compressed chunk resident in RAM.
    Lz4 { words: usize, compressed: Vec<u8> },
    /// Sealed chunk spilled to the temporary [`ChunkSpool`] file on disk.
    Spilled {
        words: usize,
        offset: u64,
        byte_len: u32,
        compressed: bool,
    },
}

impl BitChunk {
    #[inline]
    pub fn len_words(&self) -> usize {
        match self {
            Self::ConstLow(n) | Self::ConstHigh(n) => *n,
            Self::Raw(v) => v.len(),
            Self::SealedRaw(v) => v.len(),
            Self::Lz4 { words, .. } | Self::Spilled { words, .. } => *words,
        }
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len_words() == 0
    }

    /// Live payload RAM bytes occupied by this chunk (excluding Vec slack capacity).
    #[inline]
    pub fn ram_bytes(&self) -> u64 {
        match self {
            Self::ConstLow(_) | Self::ConstHigh(_) | Self::Spilled { .. } => 0,
            Self::Raw(v) => (v.len() as u64) * 8,
            Self::SealedRaw(v) => (v.len() as u64) * 8,
            Self::Lz4 { compressed, .. } => compressed.len() as u64,
        }
    }

    /// Reserved heap capacity bytes occupied by this chunk.
    #[inline]
    pub fn allocated_bytes(&self) -> u64 {
        match self {
            Self::ConstLow(_) | Self::ConstHigh(_) | Self::Spilled { .. } => 0,
            Self::Raw(v) => (v.capacity() as u64) * 8,
            Self::SealedRaw(v) => (v.capacity() as u64) * 8,
            Self::Lz4 { compressed, .. } => compressed.capacity() as u64,
        }
    }

    /// Disk bytes occupied by this chunk in the temporary spool file.
    #[inline]
    pub fn disk_bytes(&self) -> u64 {
        match self {
            Self::Spilled { byte_len, .. } => *byte_len as u64,
            _ => 0,
        }
    }

    /// Returns `Some(false)` for `ConstLow`, `Some(true)` for `ConstHigh`, `None` otherwise.
    #[inline]
    pub fn const_level(&self) -> Option<bool> {
        match self {
            Self::ConstLow(_) => Some(false),
            Self::ConstHigh(_) => Some(true),
            _ => None,
        }
    }

    /// Returns `true` if this chunk is an in-RAM sealed chunk eligible for spilling to disk.
    #[inline]
    pub fn is_spillable(&self) -> bool {
        matches!(self, Self::Lz4 { .. } | Self::SealedRaw(_))
    }
}

/// Payload extracted from a sealed RAM chunk so the background compactor can write it to disk
/// without holding the capture store lock.
#[derive(Debug, Clone)]
pub enum SpillPayload {
    Lz4 { words: usize, compressed: Vec<u8> },
    Raw { words: usize, data: Arc<Vec<u64>> },
}

impl SpillPayload {
    #[inline]
    pub fn words(&self) -> usize {
        match self {
            Self::Lz4 { words, .. } | Self::Raw { words, .. } => *words,
        }
    }

    #[inline]
    pub fn is_compressed(&self) -> bool {
        matches!(self, Self::Lz4 { .. })
    }
}

/// Read-only resolved view of one [`BitChunk`] for zero-copy hot loops.
#[derive(Debug)]
pub enum ResolvedChunk<'a> {
    Const { value: u64, len: usize },
    Borrowed(&'a [u64]),
    Cached(Arc<Vec<u64>>),
}

impl<'a> ResolvedChunk<'a> {
    #[inline]
    pub fn len_words(&self) -> usize {
        match self {
            Self::Const { len, .. } => *len,
            Self::Borrowed(s) => s.len(),
            Self::Cached(v) => v.len(),
        }
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len_words() == 0
    }

    #[inline]
    pub fn word_at(&self, off: usize) -> u64 {
        match self {
            Self::Const { value, len } => {
                debug_assert!(off < *len);
                *value
            }
            Self::Borrowed(s) => s[off],
            Self::Cached(v) => v[off],
        }
    }

    #[inline]
    pub fn get_word(&self, off: usize) -> Option<u64> {
        match self {
            Self::Const { value, len } => (off < *len).then_some(*value),
            Self::Borrowed(s) => s.get(off).copied(),
            Self::Cached(v) => v.get(off).copied(),
        }
    }

    #[inline]
    pub fn as_slice(&self) -> Option<&[u64]> {
        match self {
            Self::Const { .. } => None,
            Self::Borrowed(s) => Some(s),
            Self::Cached(v) => Some(v.as_slice()),
        }
    }

    #[inline]
    pub fn const_value(&self) -> Option<u64> {
        match self {
            Self::Const { value, .. } => Some(*value),
            _ => None,
        }
    }
}

/// Tiered chunked planar bit storage backed by fixed-size 1 MiB slabs.
///
/// Invariants:
/// - Every chunk before the last has `len_words() == BITPLANE_CHUNK_WORDS`.
/// - `total_words == chunks.iter().map(BitChunk::len_words).sum::<usize>()`.
///
/// Storage tiers:
/// 1. Inline constant collapse (`ConstLow` / `ConstHigh`): 0 heap bytes, O(1) queries.
/// 2. Active `Raw(Vec<u64>)` tail chunk using fallible `try_reserve_exact` (max 1 MiB).
/// 3. Background LZ4-compressed `Lz4` slabs (or `SealedRaw` when incompressible).
/// 4. Optional `Spilled` chunks on a temporary [`ChunkSpool`] file read via a bounded LRU cache.
#[derive(Debug)]
pub struct BitPlane {
    plane_id: usize,
    chunks: Vec<BitChunk>,
    total_words: usize,
    cache: Arc<ChunkReadCache>,
    spool: Option<Arc<ChunkSpool>>,
}

impl Default for BitPlane {
    fn default() -> Self {
        Self::new()
    }
}

impl Clone for BitPlane {
    fn clone(&self) -> Self {
        Self {
            plane_id: self.plane_id,
            chunks: self.chunks.clone(),
            total_words: self.total_words,
            // Give standalone clones a fresh cache so subsequent mutations cannot alias caches.
            cache: Arc::new(ChunkReadCache::default()),
            spool: self.spool.clone(),
        }
    }
}

impl BitPlane {
    pub fn new() -> Self {
        Self::with_shared_cache(0, Arc::new(ChunkReadCache::default()))
    }

    pub fn with_shared_cache(plane_id: usize, cache: Arc<ChunkReadCache>) -> Self {
        Self {
            plane_id,
            chunks: Vec::new(),
            total_words: 0,
            cache,
            spool: None,
        }
    }

    pub(crate) fn clone_with_cache(&self, cache: Arc<ChunkReadCache>) -> Self {
        Self {
            plane_id: self.plane_id,
            chunks: self.chunks.clone(),
            total_words: self.total_words,
            cache,
            spool: self.spool.clone(),
        }
    }

    pub(crate) fn attach_spool(&mut self, spool: Arc<ChunkSpool>) {
        self.spool = Some(spool);
    }

    #[inline]
    pub fn len_words(&self) -> usize {
        self.total_words
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.total_words == 0
    }

    #[inline]
    pub fn num_chunks(&self) -> usize {
        self.chunks.len()
    }

    #[inline]
    pub fn chunks(&self) -> &[BitChunk] {
        &self.chunks
    }

    #[inline]
    pub fn chunk(&self, chunk_idx: usize) -> Option<&BitChunk> {
        self.chunks.get(chunk_idx)
    }

    /// Uncompressed planar payload size in bytes (`total_words * 8`).
    #[inline]
    pub fn raw_bytes(&self) -> u64 {
        (self.total_words as u64) * 8
    }

    /// Actual live RAM bytes occupied by this plane's chunks (0 for constant & spilled chunks).
    #[inline]
    pub fn ram_bytes(&self) -> u64 {
        self.chunks.iter().map(BitChunk::ram_bytes).sum()
    }

    /// Alias for [`Self::ram_bytes`] — live RAM bytes occupied across all chunks.
    #[inline]
    pub fn used_bytes(&self) -> u64 {
        self.ram_bytes()
    }

    /// Reserved heap capacity bytes occupied across all in-RAM chunks.
    pub fn allocated_bytes(&self) -> u64 {
        self.chunks.iter().map(BitChunk::allocated_bytes).sum()
    }

    /// Bytes spilled to disk for this plane.
    pub fn disk_bytes(&self) -> u64 {
        self.chunks.iter().map(BitChunk::disk_bytes).sum()
    }

    /// Resolve a chunk for reading (zero-copy for Const/Raw/SealedRaw, LRU-cached for Lz4/Spilled).
    pub fn resolve_chunk(&self, chunk_idx: usize) -> Result<ResolvedChunk<'_>> {
        let chunk = self.chunks.get(chunk_idx).ok_or_else(|| {
            CoreError::InvalidConfig(format!(
                "bitplane chunk index {chunk_idx} out of range (len {})",
                self.chunks.len()
            ))
        })?;
        match chunk {
            BitChunk::ConstLow(n) => Ok(ResolvedChunk::Const { value: 0, len: *n }),
            BitChunk::ConstHigh(n) => Ok(ResolvedChunk::Const {
                value: u64::MAX,
                len: *n,
            }),
            BitChunk::Raw(v) => Ok(ResolvedChunk::Borrowed(v.as_slice())),
            BitChunk::SealedRaw(v) => Ok(ResolvedChunk::Borrowed(v.as_slice())),
            BitChunk::Lz4 { words, compressed } => {
                let expected = *words;
                let arc = self.cache.get_or_load((self.plane_id, chunk_idx), || {
                    decompress_words_lz4(compressed, expected)
                })?;
                Ok(ResolvedChunk::Cached(arc))
            }
            BitChunk::Spilled {
                words,
                offset,
                byte_len,
                compressed,
            } => {
                let expected = *words;
                let off = *offset;
                let len = *byte_len;
                let is_comp = *compressed;
                let spool = self.spool.as_ref().ok_or_else(|| {
                    CoreError::Io(std::io::Error::new(
                        std::io::ErrorKind::NotFound,
                        "spilled chunk referenced without an attached ChunkSpool",
                    ))
                })?;
                let arc = self.cache.get_or_load((self.plane_id, chunk_idx), || {
                    let bytes = spool.read_chunk(off, len)?;
                    if is_comp {
                        decompress_words_lz4(&bytes, expected)
                    } else {
                        let expected_bytes = expected.saturating_mul(8);
                        if bytes.len() != expected_bytes {
                            return Err(CoreError::Io(std::io::Error::new(
                                std::io::ErrorKind::InvalidData,
                                format!(
                                    "spilled raw chunk length mismatch: expected {expected_bytes}, got {}",
                                    bytes.len()
                                ),
                            )));
                        }
                        Ok(le_bytes_to_words(&bytes))
                    }
                })?;
                Ok(ResolvedChunk::Cached(arc))
            }
        }
    }

    #[inline]
    pub fn get_word(&self, word_idx: usize) -> Option<u64> {
        let chunk_idx = word_idx >> BITPLANE_CHUNK_SHIFT;
        let off = word_idx & BITPLANE_CHUNK_MASK;
        let chunk = self.chunks.get(chunk_idx)?;
        match chunk {
            BitChunk::ConstLow(n) => (off < *n).then_some(0),
            BitChunk::ConstHigh(n) => (off < *n).then_some(u64::MAX),
            BitChunk::Raw(v) => v.get(off).copied(),
            BitChunk::SealedRaw(v) => v.get(off).copied(),
            BitChunk::Lz4 { .. } | BitChunk::Spilled { .. } => self
                .resolve_chunk(chunk_idx)
                .ok()
                .and_then(|r| r.get_word(off)),
        }
    }

    /// Like [`Self::get_word`], but a chunk that cannot be read back is an error instead of `None`.
    #[inline]
    pub fn try_get_word(&self, word_idx: usize) -> Result<Option<u64>> {
        let chunk_idx = word_idx >> BITPLANE_CHUNK_SHIFT;
        let off = word_idx & BITPLANE_CHUNK_MASK;
        match self.chunks.get(chunk_idx) {
            None => Ok(None),
            Some(BitChunk::Raw(v)) => Ok(v.get(off).copied()),
            Some(_) => Ok(self.resolve_chunk(chunk_idx)?.get_word(off)),
        }
    }

    /// Read a word, treating unreadable chunks as zero. Only for rendering and previews; use
    /// [`Self::try_get_word`] wherever the value ends up in a result or a file.
    #[inline]
    pub fn word_at(&self, word_idx: usize) -> u64 {
        self.get_word(word_idx).unwrap_or(0)
    }

    #[inline]
    pub fn bit_at(&self, sample: u64) -> u8 {
        let word_idx = (sample / 64) as usize;
        let bit_off = (sample % 64) as u32;
        self.get_word(word_idx)
            .map_or(0, |w| ((w >> bit_off) & 1) as u8)
    }

    /// Ensure `chunks[chunk_idx]` is a mutable `BitChunk::Raw(Vec<u64>)`, invalidating any cached
    /// read copy of that chunk.
    fn materialize_chunk_mut(&mut self, chunk_idx: usize, min_cap: usize) -> Result<&mut Vec<u64>> {
        if chunk_idx >= self.chunks.len() {
            return Err(CoreError::InvalidConfig(format!(
                "bitplane chunk index {chunk_idx} out of range (len {})",
                self.chunks.len()
            )));
        }
        let is_raw = matches!(self.chunks[chunk_idx], BitChunk::Raw(_));
        if !is_raw {
            let mut vec = match &self.chunks[chunk_idx] {
                BitChunk::ConstLow(n) => {
                    let cap = (*n).max(min_cap).min(BITPLANE_CHUNK_WORDS);
                    let mut v = Vec::new();
                    v.try_reserve_exact(cap).map_err(|e| {
                        CoreError::OutOfMemory(format!(
                            "failed to materialize ConstLow chunk to {cap} words: {e}"
                        ))
                    })?;
                    v.resize(*n, 0);
                    v
                }
                BitChunk::ConstHigh(n) => {
                    let cap = (*n).max(min_cap).min(BITPLANE_CHUNK_WORDS);
                    let mut v = Vec::new();
                    v.try_reserve_exact(cap).map_err(|e| {
                        CoreError::OutOfMemory(format!(
                            "failed to materialize ConstHigh chunk to {cap} words: {e}"
                        ))
                    })?;
                    v.resize(*n, u64::MAX);
                    v
                }
                BitChunk::SealedRaw(arc) => {
                    let cap = arc.len().max(min_cap).min(BITPLANE_CHUNK_WORDS);
                    let mut v = Vec::new();
                    v.try_reserve_exact(cap).map_err(|e| {
                        CoreError::OutOfMemory(format!(
                            "failed to clone SealedRaw chunk to {cap} words: {e}"
                        ))
                    })?;
                    v.extend_from_slice(arc);
                    v
                }
                BitChunk::Lz4 { .. } | BitChunk::Spilled { .. } => {
                    let resolved = self.resolve_chunk(chunk_idx)?;
                    let slice = resolved.as_slice().unwrap_or(&[]);
                    let cap = slice.len().max(min_cap).min(BITPLANE_CHUNK_WORDS);
                    let mut v = Vec::new();
                    v.try_reserve_exact(cap).map_err(|e| {
                        CoreError::OutOfMemory(format!(
                            "failed to materialize compressed chunk to {cap} words: {e}"
                        ))
                    })?;
                    v.extend_from_slice(slice);
                    v
                }
                BitChunk::Raw(_) => unreachable!(),
            };
            if vec.capacity() < min_cap.min(BITPLANE_CHUNK_WORDS) {
                let target = min_cap.min(BITPLANE_CHUNK_WORDS);
                vec.try_reserve_exact(target - vec.capacity()).map_err(|e| {
                    CoreError::OutOfMemory(format!(
                        "failed to grow materialized chunk to {target} words: {e}"
                    ))
                })?;
            }
            self.chunks[chunk_idx] = BitChunk::Raw(vec);
            self.cache.invalidate((self.plane_id, chunk_idx));
        }

        match &mut self.chunks[chunk_idx] {
            BitChunk::Raw(v) => Ok(v),
            _ => unreachable!(),
        }
    }

    #[inline]
    pub fn try_word_mut(&mut self, word_idx: usize) -> Result<&mut u64> {
        let chunk_idx = word_idx >> BITPLANE_CHUNK_SHIFT;
        let off = word_idx & BITPLANE_CHUNK_MASK;
        let vec = self.materialize_chunk_mut(chunk_idx, off + 1)?;
        let len = vec.len();
        vec.get_mut(off).ok_or_else(|| {
            CoreError::InvalidConfig(format!(
                "word index {word_idx} out of bounds for chunk {chunk_idx} (len {len})"
            ))
        })
    }

    #[inline]
    pub fn word_mut(&mut self, word_idx: usize) -> &mut u64 {
        self.try_word_mut(word_idx)
            .expect("failed to materialize bitplane chunk for mutation")
    }

    /// Set a single bit in an already-allocated word without materializing if the chunk is already
    /// constant at the target level.
    #[inline]
    pub fn try_set_bit(&mut self, word_idx: usize, bit_off: u32, high: bool) -> Result<()> {
        let chunk_idx = word_idx >> BITPLANE_CHUNK_SHIFT;
        if let Some(chunk) = self.chunks.get(chunk_idx) {
            if chunk.const_level() == Some(high) {
                return Ok(());
            }
        }
        let word = self.try_word_mut(word_idx)?;
        if high {
            *word |= 1u64 << bit_off;
        } else {
            *word &= !(1u64 << bit_off);
        }
        Ok(())
    }

    /// Apply a masked fill to a word without materializing if the chunk is already constant at `high`.
    #[inline]
    pub fn try_mask_word(&mut self, word_idx: usize, mask: u64, high: bool) -> Result<()> {
        let chunk_idx = word_idx >> BITPLANE_CHUNK_SHIFT;
        if let Some(chunk) = self.chunks.get(chunk_idx) {
            if chunk.const_level() == Some(high) {
                return Ok(());
            }
        }
        let word = self.try_word_mut(word_idx)?;
        if high {
            *word |= mask;
        } else {
            *word &= !mask;
        }
        Ok(())
    }

    /// Replace an entire existing chunk with a constant chunk (0 heap bytes).
    pub fn set_whole_chunk_const(&mut self, chunk_idx: usize, high: bool) {
        if let Some(chunk) = self.chunks.get_mut(chunk_idx) {
            let len = chunk.len_words();
            *chunk = if high {
                BitChunk::ConstHigh(len)
            } else {
                BitChunk::ConstLow(len)
            };
            self.cache.invalidate((self.plane_id, chunk_idx));
        }
    }

    /// Fallibly append a single 64-sample word with inline constant-chunk folding and bounded
    /// 1 MiB slab allocation.
    #[inline]
    pub fn try_push_word(&mut self, word: u64) -> Result<()> {
        let num_chunks = self.chunks.len();
        if num_chunks > 0 {
            let last_idx = num_chunks - 1;
            let last_len = self.chunks[last_idx].len_words();
            if last_len < BITPLANE_CHUNK_WORDS {
                match &mut self.chunks[last_idx] {
                    BitChunk::ConstLow(n) if word == 0 => {
                        *n += 1;
                        self.total_words += 1;
                        return Ok(());
                    }
                    BitChunk::ConstHigh(n) if word == u64::MAX => {
                        *n += 1;
                        self.total_words += 1;
                        return Ok(());
                    }
                    BitChunk::Raw(v) => {
                        if v.len() == v.capacity() {
                            let next_cap = if num_chunks == 1 {
                                (v.capacity().max(INITIAL_CHUNK_WORDS) * 2)
                                    .min(BITPLANE_CHUNK_WORDS)
                            } else {
                                BITPLANE_CHUNK_WORDS
                            };
                            let add = next_cap.saturating_sub(v.capacity());
                            v.try_reserve_exact(add).map_err(|e| {
                                CoreError::OutOfMemory(format!(
                                    "failed to grow bitplane chunk to {next_cap} words: {e}"
                                ))
                            })?;
                        }
                        v.push(word);
                        self.total_words += 1;
                        return Ok(());
                    }
                    _ => {
                        // Diverged from ConstLow/ConstHigh or appending to a sealed partial tail.
                        let next_cap = if num_chunks == 1 {
                            (last_len + 1)
                                .max(INITIAL_CHUNK_WORDS)
                                .next_power_of_two()
                                .min(BITPLANE_CHUNK_WORDS)
                        } else {
                            BITPLANE_CHUNK_WORDS
                        };
                        let v = self.materialize_chunk_mut(last_idx, next_cap)?;
                        if v.len() == v.capacity() {
                            v.try_reserve_exact(1).map_err(|e| {
                                CoreError::OutOfMemory(format!(
                                    "failed to grow materialized bitplane chunk: {e}"
                                ))
                            })?;
                        }
                        v.push(word);
                        self.total_words += 1;
                        return Ok(());
                    }
                }
            }
        }

        // Start a new chunk: constant words cost 0 heap bytes until a transition occurs.
        if word == 0 {
            self.chunks.push(BitChunk::ConstLow(1));
            self.total_words += 1;
            return Ok(());
        }
        if word == u64::MAX {
            self.chunks.push(BitChunk::ConstHigh(1));
            self.total_words += 1;
            return Ok(());
        }

        let cap = if num_chunks == 0 {
            INITIAL_CHUNK_WORDS
        } else {
            BITPLANE_CHUNK_WORDS
        };
        let mut chunk = Vec::new();
        chunk.try_reserve_exact(cap).map_err(|e| {
            CoreError::OutOfMemory(format!(
                "failed to allocate {cap}-word bitplane chunk: {e}"
            ))
        })?;
        chunk.push(word);
        self.chunks.push(BitChunk::Raw(chunk));
        self.total_words += 1;
        Ok(())
    }

    /// Reserve space in chunk 0 (only if chunk 0 is already a `Raw` slab; constant chunks need no
    /// upfront heap allocation).
    pub fn try_reserve_words(&mut self, additional_words: usize) -> Result<()> {
        if additional_words == 0 {
            return Ok(());
        }
        if self.chunks.len() == 1 {
            if let BitChunk::Raw(chunk) = &mut self.chunks[0] {
                let target_cap = chunk
                    .len()
                    .saturating_add(additional_words)
                    .min(BITPLANE_CHUNK_WORDS);
                if target_cap > chunk.capacity() {
                    chunk
                        .try_reserve_exact(target_cap - chunk.capacity())
                        .map_err(|e| {
                            CoreError::OutOfMemory(format!(
                                "failed to reserve bitplane chunk to {target_cap} words: {e}"
                            ))
                        })?;
                }
            }
        }
        Ok(())
    }

    /// Fallibly grow the plane with zero-initialized words until `len_words() >= needed_words`.
    /// Constant-zero chunks use `ConstLow` (0 heap bytes).
    pub fn try_resize_zero(&mut self, needed_words: usize) -> Result<()> {
        if needed_words <= self.total_words {
            return Ok(());
        }
        let mut remaining = needed_words - self.total_words;
        while remaining > 0 {
            let num_chunks = self.chunks.len();
            if num_chunks > 0 {
                let last_idx = num_chunks - 1;
                let last_len = self.chunks[last_idx].len_words();
                if last_len < BITPLANE_CHUNK_WORDS {
                    let room = BITPLANE_CHUNK_WORDS - last_len;
                    let take = remaining.min(room);
                    match &mut self.chunks[last_idx] {
                        BitChunk::ConstLow(n) => {
                            *n += take;
                            self.total_words += take;
                            remaining -= take;
                            continue;
                        }
                        BitChunk::Raw(v) => {
                            let target_len = v.len() + take;
                            if target_len > v.capacity() {
                                let target_cap = if num_chunks == 1
                                    && target_len < BITPLANE_CHUNK_WORDS
                                {
                                    target_len
                                        .max(INITIAL_CHUNK_WORDS)
                                        .next_power_of_two()
                                        .min(BITPLANE_CHUNK_WORDS)
                                } else {
                                    target_len
                                };
                                v.try_reserve_exact(target_cap - v.capacity()).map_err(|e| {
                                    CoreError::OutOfMemory(format!(
                                        "failed to resize bitplane chunk to {target_cap} words: {e}"
                                    ))
                                })?;
                            }
                            v.resize(target_len, 0);
                            self.total_words += take;
                            remaining -= take;
                            continue;
                        }
                        _ => {
                            let target_len = last_len + take;
                            let target_cap =
                                if num_chunks == 1 && target_len < BITPLANE_CHUNK_WORDS {
                                    target_len
                                        .max(INITIAL_CHUNK_WORDS)
                                        .next_power_of_two()
                                        .min(BITPLANE_CHUNK_WORDS)
                                } else {
                                    target_len
                                };
                            let v = self.materialize_chunk_mut(last_idx, target_cap)?;
                            v.resize(target_len, 0);
                            self.total_words += take;
                            remaining -= take;
                            continue;
                        }
                    }
                }
            }

            let take = remaining.min(BITPLANE_CHUNK_WORDS);
            self.chunks.push(BitChunk::ConstLow(take));
            self.total_words += take;
            remaining -= take;
        }
        Ok(())
    }

    /// Roll back trailing words so `len_words() == new_total_words.min(self.total_words)`.
    pub fn truncate_words(&mut self, new_total_words: usize) {
        if new_total_words >= self.total_words {
            return;
        }
        if new_total_words == 0 {
            for idx in 0..self.chunks.len() {
                self.cache.invalidate((self.plane_id, idx));
            }
            self.chunks.clear();
            self.total_words = 0;
            return;
        }
        let full_chunks = new_total_words >> BITPLANE_CHUNK_SHIFT;
        let rem = new_total_words & BITPLANE_CHUNK_MASK;
        let keep_chunks = if rem == 0 {
            full_chunks
        } else {
            full_chunks + 1
        };
        for idx in keep_chunks..self.chunks.len() {
            self.cache.invalidate((self.plane_id, idx));
        }
        self.chunks.truncate(keep_chunks);
        if rem > 0 {
            let last_idx = keep_chunks - 1;
            match &mut self.chunks[last_idx] {
                BitChunk::ConstLow(n) | BitChunk::ConstHigh(n) => *n = rem,
                BitChunk::Raw(v) => v.truncate(rem),
                _ => {
                    if let Ok(v) = self.materialize_chunk_mut(last_idx, rem) {
                        v.truncate(rem);
                    }
                }
            }
        }
        self.total_words = new_total_words;
    }

    /// Flatten all chunks into a single contiguous `Vec<u64>`, failing if any chunk is unreadable.
    pub fn try_to_vec(&self) -> Result<Vec<u64>> {
        let mut out = Vec::with_capacity(self.total_words);
        for idx in 0..self.chunks.len() {
            match self.resolve_chunk(idx)? {
                ResolvedChunk::Const { value, len } => out.resize(out.len() + len, value),
                ResolvedChunk::Borrowed(s) => out.extend_from_slice(s),
                ResolvedChunk::Cached(v) => out.extend_from_slice(&v),
            }
        }
        Ok(out)
    }

    /// Infallible variant of [`Self::try_to_vec`]: unreadable chunks become zeros (keeping later
    /// words at their index).
    pub fn to_vec(&self) -> Vec<u64> {
        self.try_to_vec()
            .unwrap_or_else(|_| (0..self.total_words).map(|i| self.word_at(i)).collect())
    }

    // -------------------------------------------------------------------------
    // Compaction & Spooling Hooks (used by CaptureCompactor)
    // -------------------------------------------------------------------------

    /// Find the earliest full sealed `Raw` chunk (`idx < max_sealed_chunks` with all
    /// `BITPLANE_CHUNK_WORDS` words complete) and promote it in-place to `SealedRaw(Arc<Vec<u64>>)`
    /// with zero copy, returning `(chunk_idx, Arc)` so the caller can compress and summarize it
    /// completely outside any lock.
    pub fn seal_next_raw_chunk(&mut self, max_sealed_chunks: usize) -> Option<(usize, Arc<Vec<u64>>)> {
        let len = self.chunks.len().min(max_sealed_chunks);
        for (idx, slot) in self.chunks.iter_mut().enumerate().take(len) {
            let is_sealed_raw = matches!(slot, BitChunk::Raw(v) if v.len() == BITPLANE_CHUNK_WORDS);
            if is_sealed_raw {
                let raw_vec = match std::mem::replace(slot, BitChunk::ConstLow(0)) {
                    BitChunk::Raw(v) => v,
                    _ => unreachable!(),
                };
                let arc = Arc::new(raw_vec);
                *slot = BitChunk::SealedRaw(Arc::clone(&arc));
                return Some((idx, arc));
            }
        }
        None
    }

    /// Install a compacted chunk (`ConstLow`, `ConstHigh`, `Lz4`, or keep `SealedRaw`) produced
    /// by the background compactor. No-ops safely if the chunk was concurrently modified/truncated.
    pub fn apply_compacted_chunk(
        &mut self,
        chunk_idx: usize,
        expected_words: usize,
        replacement: BitChunk,
    ) -> bool {
        let Some(slot) = self.chunks.get_mut(chunk_idx) else {
            return false;
        };
        if !matches!(slot, BitChunk::SealedRaw(v) if v.len() == expected_words) {
            return false;
        }
        if replacement.len_words() != expected_words {
            return false;
        }
        *slot = replacement;
        self.cache.invalidate((self.plane_id, chunk_idx));
        true
    }

    /// Inspect the oldest sealed in-RAM chunk (`Lz4` or `SealedRaw`) that is eligible to be
    /// spilled to disk, cloning its payload handle for lock-free disk I/O.
    ///
    /// Keeps the last `keep_recent_chunks` chunks resident in RAM for fast live-tail inspection.
    pub fn oldest_spill_candidate(
        &self,
        keep_recent_chunks: usize,
    ) -> Option<(usize, SpillPayload)> {
        let limit = self.chunks.len().saturating_sub(keep_recent_chunks);
        for (idx, chunk) in self.chunks.iter().enumerate().take(limit) {
            match chunk {
                BitChunk::Lz4 { words, compressed } => {
                    return Some((
                        idx,
                        SpillPayload::Lz4 {
                            words: *words,
                            compressed: compressed.clone(),
                        },
                    ));
                }
                BitChunk::SealedRaw(arc) => {
                    return Some((
                        idx,
                        SpillPayload::Raw {
                            words: arc.len(),
                            data: Arc::clone(arc),
                        },
                    ));
                }
                _ => {}
            }
        }
        None
    }

    /// Replace a sealed in-RAM chunk with its `Spilled` disk descriptor after the background
    /// compactor finished writing its bytes to [`ChunkSpool`].
    pub fn apply_spilled_chunk(
        &mut self,
        chunk_idx: usize,
        expected_words: usize,
        offset: u64,
        byte_len: u32,
        compressed: bool,
    ) -> bool {
        let Some(slot) = self.chunks.get_mut(chunk_idx) else {
            return false;
        };
        let valid = match slot {
            BitChunk::Lz4 { words, .. } => *words == expected_words && compressed,
            BitChunk::SealedRaw(v) => v.len() == expected_words && !compressed,
            _ => false,
        };
        if !valid {
            return false;
        }
        *slot = BitChunk::Spilled {
            words: expected_words,
            offset,
            byte_len,
            compressed,
        };
        self.cache.invalidate((self.plane_id, chunk_idx));
        true
    }
}
