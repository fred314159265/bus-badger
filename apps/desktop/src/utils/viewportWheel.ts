export interface WheelInput {
  deltaX: number;
  deltaY: number;
  deltaMode: number;
  shiftKey: boolean;
  altKey: boolean;
  ctrlKey: boolean;
  metaKey: boolean;
  /** Cursor horizontal position relative to the waveform canvas (0..width). */
  localX: number;
  canvasWidth: number;
  startSample: number;
  endSample: number;
  recordedSampleCount: number;
}

export type WheelViewportAction =
  | { kind: "vertical_scroll"; preventDefault: false }
  | { kind: "noop"; preventDefault: boolean }
  | {
      kind: "pan" | "zoom";
      preventDefault: true;
      startSample: number;
      endSample: number;
      recordHistory: boolean;
    };

function normalizeWheelDelta(delta: number, deltaMode: number): number {
  if (deltaMode === 1) return delta * 16; // DOM_DELTA_LINE
  if (deltaMode === 2) return delta * 400; // DOM_DELTA_PAGE
  return delta;
}

function clampViewport(
  start: number,
  end: number,
  recordedSampleCount: number
): { startSample: number; endSample: number } {
  let ns = start;
  let ne = end;
  if (ns < 0) {
    ne -= ns;
    ns = 0;
  }
  if (ne > recordedSampleCount) {
    ns -= ne - recordedSampleCount;
    ne = recordedSampleCount;
  }
  return {
    startSample: Math.max(0, ns),
    endSample: Math.min(recordedSampleCount, ne),
  };
}

/**
 * Pure gesture resolver for wheel/trackpad interactions over the waveform canvas.
 *
 * - `Alt + Wheel`: pass through for vertical channel scrolling (`preventDefault: false`).
 * - `Shift + Wheel` or horizontal trackpad swipe (`|deltaX| > |deltaY|`): horizontal pan.
 * - Plain `Wheel` or `Ctrl/Meta + Wheel` (including trackpad pinch): zoom anchored at cursor X.
 */
export function computeWheelViewportAction(input: WheelInput): WheelViewportAction {
  // Alt + Wheel explicitly lets the user scroll vertically through channels while hovering the canvas.
  if (input.altKey && !input.ctrlKey && !input.metaKey) {
    return { kind: "vertical_scroll", preventDefault: false };
  }

  const dx = normalizeWheelDelta(input.deltaX, input.deltaMode);
  const dy = normalizeWheelDelta(input.deltaY, input.deltaMode);

  if (dx === 0 && dy === 0) {
    return { kind: "noop", preventDefault: true };
  }

  const oldSpan = Math.max(1, input.endSample - input.startSample);
  const isHorizontalPan =
    !input.ctrlKey &&
    !input.metaKey &&
    (input.shiftKey || (Math.abs(dx) > Math.abs(dy) && Math.abs(dx) > 0));

  if (isHorizontalPan) {
    const rawDelta = Math.abs(dx) > Math.abs(dy) ? dx : dy;
    // Scale proportionally to delta: ~100px mouse notch pans ~15% of current viewport span.
    const panFraction = Math.max(-0.5, Math.min(0.5, (rawDelta / 100) * 0.15));
    const panDelta = panFraction * oldSpan;
    const clamped = clampViewport(
      input.startSample + panDelta,
      input.endSample + panDelta,
      input.recordedSampleCount
    );
    return {
      kind: "pan",
      preventDefault: true,
      startSample: clamped.startSample,
      endSample: clamped.endSample,
      recordHistory: false,
    };
  }

  if (dy === 0) {
    return { kind: "noop", preventDefault: true };
  }

  const clampedX = Math.max(0, Math.min(input.canvasWidth, input.localX));
  const anchorRatio = clampedX / Math.max(1, input.canvasWidth);
  const anchorSample = input.startSample + anchorRatio * oldSpan;

  // Smooth exponential zoom: ~100px mouse notch -> ~1.27x, fine trackpad delta -> smooth micro-zoom.
  const clampedDy = Math.max(-300, Math.min(300, dy));
  const factor = Math.exp(clampedDy * 0.0024);
  const minSpan = Math.min(80, input.recordedSampleCount);
  const nextSpan = Math.max(minSpan, Math.min(input.recordedSampleCount, oldSpan * factor));
  const nextStart = anchorSample - anchorRatio * nextSpan;
  const clamped = clampViewport(nextStart, nextStart + nextSpan, input.recordedSampleCount);

  return {
    kind: "zoom",
    preventDefault: true,
    startSample: clamped.startSample,
    endSample: clamped.endSample,
    recordHistory: true,
  };
}
