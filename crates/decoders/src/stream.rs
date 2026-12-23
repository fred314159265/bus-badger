//! Streaming decode: frames are handed to a sink as they are decoded, with cancellation,
//! progress reporting and an optional frame cap.
//!
//! The entry points are [`crate::ProtocolDecoder::decode_stream`] and
//! [`crate::DecoderRegistry::decode_stream`]. The classic
//! [`crate::ProtocolDecoder::decode`] is the same decode collected into a `Vec`.

use crate::registry::{DecodeRequest, DecoderError, DecoderMeta, Result};
use bus_badger_core::{CaptureStore, CoreError, DecodedFrame};
use std::sync::atomic::{AtomicBool, Ordering};

/// What a [`FrameSink`] wants after receiving a frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SinkControl {
    /// Keep decoding.
    Continue,
    /// Stop decoding; the frame just delivered is the last one.
    Stop,
}

/// Receives decoded frames one at a time, in the same order `decode` returns them.
pub trait FrameSink {
    fn accept(&mut self, frame: DecodedFrame) -> SinkControl;
}

impl FrameSink for Vec<DecodedFrame> {
    fn accept(&mut self, frame: DecodedFrame) -> SinkControl {
        self.push(frame);
        SinkControl::Continue
    }
}

/// Adapts a closure into a [`FrameSink`]: `FnSink(|frame| { ...; SinkControl::Continue })`.
pub struct FnSink<F>(pub F);

impl<F: FnMut(DecodedFrame) -> SinkControl> FrameSink for FnSink<F> {
    fn accept(&mut self, frame: DecodedFrame) -> SinkControl {
        (self.0)(frame)
    }
}

/// A progress report from a running decode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DecodeProgress {
    /// The decoded range `[start_sample, end_sample)`.
    pub start_sample: u64,
    pub end_sample: u64,
    /// How far the decoder has got; everything before this sample has been decoded.
    pub position: u64,
    /// Frames delivered to the sink so far.
    pub frames_emitted: usize,
}

impl DecodeProgress {
    /// Progress through the range, from `0.0` to `1.0`.
    pub fn fraction(&self) -> f64 {
        let span = self.end_sample.saturating_sub(self.start_sample);
        if span == 0 {
            return 1.0;
        }
        (self.position.saturating_sub(self.start_sample) as f64 / span as f64).clamp(0.0, 1.0)
    }
}

/// Optional controls for a streaming decode. `DecodeControl::default()` decodes the whole
/// range without interruption, exactly like `decode`.
///
/// The sample range is not part of the controls: it is `DecodeRequest::start_sample` /
/// `end_sample` (see [`DecodeRequest::with_range`]), as for `decode`.
#[derive(Default)]
pub struct DecodeControl<'a> {
    cancel: Option<&'a AtomicBool>,
    progress: Option<&'a mut dyn FnMut(DecodeProgress)>,
    max_frames: Option<usize>,
}

impl<'a> DecodeControl<'a> {
    pub fn new() -> Self {
        Self::default()
    }

    /// Stop decoding once `flag` becomes `true`. The flag is checked at every bus event and
    /// before every frame, so no frame is delivered after it is set.
    pub fn with_cancel(mut self, flag: &'a AtomicBool) -> Self {
        self.cancel = Some(flag);
        self
    }

    /// Call `callback` as decoding advances: once at the start, then at most about 256 times
    /// over the range, and once at the end when the decode runs to completion.
    pub fn with_progress(mut self, callback: &'a mut dyn FnMut(DecodeProgress)) -> Self {
        self.progress = Some(callback);
        self
    }

    /// Deliver at most `max_frames` frames. If the decoder has more, it stops cleanly and
    /// the summary says [`StopReason::FrameLimit`].
    pub fn with_max_frames(mut self, max_frames: usize) -> Self {
        self.max_frames = Some(max_frames);
        self
    }
}

/// Why a streaming decode ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    /// The whole range was decoded.
    Completed,
    /// The frame cap was reached and at least one more frame was available.
    FrameLimit,
    /// The cancel flag was set.
    Cancelled,
    /// The sink returned [`SinkControl::Stop`].
    SinkStopped,
}

/// The outcome of a streaming decode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodeSummary {
    /// Frames delivered to the sink.
    pub frames_emitted: usize,
    pub stop_reason: StopReason,
    /// The decoded range `[start_sample, end_sample)`, after clamping to the capture.
    pub start_sample: u64,
    pub end_sample: u64,
    /// How far decoding got: `end_sample` when completed, otherwise where it stopped.
    pub position: u64,
    /// The largest number of signal edges the decoder held in memory at any one time. This
    /// stays small however long the capture is.
    pub peak_buffered_edges: usize,
}

impl DecodeSummary {
    /// `true` when decoding stopped before the end of the range, so frames are missing.
    pub fn truncated(&self) -> bool {
        self.stop_reason != StopReason::Completed
    }
}

/// Why a decoder body stopped early.
pub(crate) enum Halt {
    /// Cap reached, cancelled, or the sink asked to stop. The reason is in the emitter.
    Stopped,
    Failed(DecoderError),
}

impl From<DecoderError> for Halt {
    fn from(err: DecoderError) -> Self {
        Halt::Failed(err)
    }
}

impl From<CoreError> for Halt {
    fn from(err: CoreError) -> Self {
        Halt::Failed(DecoderError::Core(err))
    }
}

/// Result type of decoder bodies: `?` works on decoder and core errors, and on the
/// emitter's "stop now" signal.
pub(crate) type Flow<T = ()> = std::result::Result<T, Halt>;

/// The decoder's side of a streaming decode: where frames go and where it checks in.
pub(crate) struct Emitter<'s, 'c> {
    sink: &'s mut dyn FrameSink,
    control: DecodeControl<'c>,
    start: u64,
    end: u64,
    emitted: usize,
    position: u64,
    progress_step: u64,
    next_progress_at: u64,
    stop: Option<StopReason>,
    peak_buffered_edges: usize,
}

impl<'s, 'c> Emitter<'s, 'c> {
    fn new(sink: &'s mut dyn FrameSink, control: DecodeControl<'c>, start: u64, end: u64) -> Self {
        Self {
            sink,
            control,
            start,
            end,
            emitted: 0,
            position: start,
            progress_step: ((end - start) / 256).max(1),
            next_progress_at: start,
            stop: None,
            peak_buffered_edges: 0,
        }
    }

    /// Deliver a frame. `Err(Halt::Stopped)` means the decoder must stop now.
    pub(crate) fn emit(&mut self, frame: DecodedFrame) -> Flow {
        if self.cancelled() {
            self.stop = Some(StopReason::Cancelled);
            return Err(Halt::Stopped);
        }
        if self.control.max_frames.is_some_and(|max| self.emitted >= max) {
            self.stop = Some(StopReason::FrameLimit);
            return Err(Halt::Stopped);
        }
        self.emitted += 1;
        if self.sink.accept(frame) == SinkControl::Stop {
            self.stop = Some(StopReason::SinkStopped);
            return Err(Halt::Stopped);
        }
        Ok(())
    }

    /// Check in from the decoder's main loop: `position` is the sample it has reached.
    /// Checks the cancel flag and reports progress.
    pub(crate) fn checkpoint(&mut self, position: u64) -> Flow {
        if self.cancelled() {
            self.stop = Some(StopReason::Cancelled);
            return Err(Halt::Stopped);
        }
        let position = position.clamp(self.position, self.end);
        self.position = position;
        if position >= self.next_progress_at {
            self.next_progress_at = position.saturating_add(self.progress_step);
            self.report_progress();
        }
        Ok(())
    }

    fn cancelled(&self) -> bool {
        self.control.cancel.is_some_and(|flag| flag.load(Ordering::Relaxed))
    }

    /// Record how many edges a decoder's cursors held at their peak.
    pub(crate) fn note_edge_buffer(&mut self, peak_buffered_edges: usize) {
        self.peak_buffered_edges = self.peak_buffered_edges.max(peak_buffered_edges);
    }

    fn report_progress(&mut self) {
        let progress = DecodeProgress {
            start_sample: self.start,
            end_sample: self.end,
            position: self.position,
            frames_emitted: self.emitted,
        };
        if let Some(callback) = self.control.progress.as_mut() {
            callback(progress);
        }
    }

    fn finish(mut self, result: Flow) -> Result<DecodeSummary> {
        let stop_reason = match result {
            Ok(()) => {
                self.position = self.end;
                self.report_progress();
                StopReason::Completed
            }
            Err(Halt::Stopped) => self.stop.unwrap_or(StopReason::SinkStopped),
            Err(Halt::Failed(err)) => return Err(err),
        };
        Ok(DecodeSummary {
            frames_emitted: self.emitted,
            stop_reason,
            start_sample: self.start,
            end_sample: self.end,
            position: self.position,
            peak_buffered_edges: self.peak_buffered_edges,
        })
    }
}

/// Run a decoder body as a streaming decode.
///
/// Resolves the sample range, reports unknown option keys, and gives `body` the range and
/// the emitter. The body is not called for an empty range.
pub(crate) fn run<F>(
    meta: &DecoderMeta,
    capture: &CaptureStore,
    request: &DecodeRequest,
    sink: &mut dyn FrameSink,
    control: DecodeControl<'_>,
    body: F,
) -> Result<DecodeSummary>
where
    F: FnOnce(u64, u64, &mut Emitter<'_, '_>) -> Flow,
{
    let Some((start, end)) = request.sample_range(capture) else {
        let at = request.start_sample.unwrap_or(0);
        return Ok(DecodeSummary {
            frames_emitted: 0,
            stop_reason: StopReason::Completed,
            start_sample: at,
            end_sample: at,
            position: at,
            peak_buffered_edges: 0,
        });
    };
    let mut out = Emitter::new(sink, control, start, end);
    let result = (|| {
        out.checkpoint(start)?;
        for warning in request.unknown_option_frames(meta, capture) {
            out.emit(warning)?;
        }
        body(start, end, &mut out)
    })();
    out.finish(result)
}

/// Deliver already-decoded frames through the streaming interface. This is what
/// `decode_stream` does for a decoder that only implements `decode`: the controls work, but
/// the frames were all decoded up front.
pub(crate) fn replay(
    frames: Vec<DecodedFrame>,
    capture: &CaptureStore,
    request: &DecodeRequest,
    sink: &mut dyn FrameSink,
    control: DecodeControl<'_>,
) -> Result<DecodeSummary> {
    let (start, end) = request
        .sample_range(capture)
        .unwrap_or_else(|| (request.start_sample.unwrap_or(0), request.start_sample.unwrap_or(0)));
    let mut out = Emitter::new(sink, control, start, end);
    let result = (|| {
        out.checkpoint(start)?;
        for frame in frames {
            out.checkpoint(frame.start_sample)?;
            out.emit(frame)?;
        }
        Ok(())
    })();
    out.finish(result)
}

/// Test-only cross-check used while the original implementations still exist: the
/// streaming path must give the same frames, or the same error, as `result`.
#[cfg(test)]
pub(crate) fn assert_stream_matches<D: crate::registry::ProtocolDecoder + ?Sized>(
    decoder: &D,
    capture: &CaptureStore,
    request: &DecodeRequest,
    result: &Result<Vec<DecodedFrame>>,
) {
    let mut streamed = Vec::new();
    let summary = decoder.decode_stream(capture, request, &mut streamed, DecodeControl::default());
    match (result, summary) {
        (Ok(frames), Ok(summary)) => {
            assert_eq!(&streamed, frames, "streaming decode differs from the original decode");
            assert_eq!(summary.frames_emitted, frames.len());
            assert_eq!(summary.stop_reason, StopReason::Completed);
        }
        (Err(a), Err(b)) => assert_eq!(a.to_string(), b.to_string()),
        (a, b) => panic!("original decode gave {a:?}, streaming decode gave {b:?}"),
    }
}
