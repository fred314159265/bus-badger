use crate::bitplane::{BitPlane, ResolvedChunk, BITPLANE_CHUNK_SHIFT, BITPLANE_CHUNK_WORDS};
use crate::error::{CoreError, Result};

/// Sequential reader yielding one 64-sample word per channel.
///
/// Each storage chunk is resolved once per channel instead of once per word, so LZ4 and spilled
/// chunks cost one cache lookup per 8M samples. A chunk that cannot be read is an error, never
/// zeros.
pub(crate) struct BlockReader<'a> {
    planes: &'a [BitPlane],
    chunk_idx: Option<usize>,
    chunks: Vec<ResolvedChunk<'a>>,
}

impl<'a> BlockReader<'a> {
    pub(crate) fn new(planes: &'a [BitPlane]) -> Self {
        Self {
            planes,
            chunk_idx: None,
            chunks: Vec::with_capacity(planes.len()),
        }
    }

    /// Copy word `word_idx` of every channel into `out` (one slot per channel).
    #[inline]
    pub(crate) fn read(&mut self, word_idx: usize, out: &mut [u64]) -> Result<()> {
        let chunk_idx = word_idx >> BITPLANE_CHUNK_SHIFT;
        if self.chunk_idx != Some(chunk_idx) {
            self.chunk_idx = None;
            self.chunks.clear();
            for plane in self.planes {
                self.chunks.push(plane.resolve_chunk(chunk_idx)?);
            }
            self.chunk_idx = Some(chunk_idx);
        }
        let off = word_idx & (BITPLANE_CHUNK_WORDS - 1);
        for (slot, chunk) in out.iter_mut().zip(&self.chunks) {
            *slot = chunk.get_word(off).ok_or_else(|| {
                CoreError::InvalidConfig(format!("bitplane word {word_idx} out of range"))
            })?;
        }
        Ok(())
    }
}
