import type { DecodedFrame, GlitchPulse } from "../types/studio";

export interface SampleIndexRange {
  startIdx: number;
  endIdx: number;
}

/**
 * Returns true if a decoded frame represents an instantaneous bus marker event
 * (like I2C START, REPEATED START, or STOP) whose sample span is typically 1 sample
 * and should be rendered as a fixed-minimum-width pill badge when zoomed in.
 */
export function isPointEventFrame(frame: DecodedFrame): boolean {
  return (
    frame.frameType === "start" ||
    frame.frameType === "repeated_start" ||
    frame.frameType === "stop"
  );
}

/**
 * Given a list of decoded frames ordered by `startSample` (ascending), returns an
 * inclusive-start / exclusive-end index window `[startIdx, endIdx)` containing every
 * frame that overlaps `[viewStart, viewEnd]`.
 *
 * Uses binary search to skip past frames that start after `viewEnd` and jumps near
 * `viewStart`, backtracking over any preceding frame whose `endSample` could extend
 * into the viewport (using a precomputed `maxDuration` hint or safe bound).
 */
export function computeMaxFrameDuration(frames: readonly DecodedFrame[]): number {
  let maxDur = 0;
  for (let i = 0; i < frames.length; i++) {
    const dur = frames[i].endSample - frames[i].startSample;
    if (dur > maxDur) maxDur = dur;
  }
  return maxDur;
}

export function visibleFrameIndexRange(
  frames: readonly DecodedFrame[],
  viewStart: number,
  viewEnd: number,
  maxDuration: number
): SampleIndexRange {
  const n = frames.length;
  if (n === 0 || viewEnd < viewStart) {
    return { startIdx: 0, endIdx: 0 };
  }

  // Lower bound on startSample >= viewStart - maxDuration (any earlier frame is guaranteed
  // to have endSample <= startSample + maxDuration < viewStart).
  const minStart = viewStart - Math.max(0, maxDuration);
  let lo = 0;
  let hi = n;
  while (lo < hi) {
    const mid = (lo + hi) >>> 1;
    if (frames[mid].startSample < minStart) lo = mid + 1;
    else hi = mid;
  }
  const startIdx = lo;

  // Upper bound on startSample <= viewEnd (first index with startSample > viewEnd).
  lo = startIdx;
  hi = n;
  while (lo < hi) {
    const mid = (lo + hi) >>> 1;
    if (frames[mid].startSample <= viewEnd) lo = mid + 1;
    else hi = mid;
  }
  return { startIdx, endIdx: lo };
}

/**
 * Group glitches by channel index (each bucket sorted by startSample ascending)
 * along with the maximum glitch width per channel for O(log N) viewport slicing.
 */
export interface ChannelGlitchIndex {
  byChannel: Map<number, { items: GlitchPulse[]; maxWidth: number }>;
}

export function buildChannelGlitchIndex(glitches: readonly GlitchPulse[]): ChannelGlitchIndex {
  const byChannel = new Map<number, { items: GlitchPulse[]; maxWidth: number }>();
  for (let i = 0; i < glitches.length; i++) {
    const g = glitches[i];
    let bucket = byChannel.get(g.channel);
    if (!bucket) {
      bucket = { items: [], maxWidth: 0 };
      byChannel.set(g.channel, bucket);
    }
    bucket.items.push(g);
    const w = g.endSample - g.startSample;
    if (w > bucket.maxWidth) bucket.maxWidth = w;
  }
  for (const bucket of byChannel.values()) {
    // Ensure monotonic startSample order for binary search
    let sorted = true;
    for (let i = 1; i < bucket.items.length; i++) {
      if (bucket.items[i].startSample < bucket.items[i - 1].startSample) {
        sorted = false;
        break;
      }
    }
    if (!sorted) {
      bucket.items.sort((a, b) => a.startSample - b.startSample);
    }
  }
  return { byChannel };
}

export function visibleGlitchIndexRange(
  items: readonly GlitchPulse[],
  maxWidth: number,
  viewStart: number,
  viewEnd: number
): SampleIndexRange {
  const n = items.length;
  if (n === 0 || viewEnd < viewStart) {
    return { startIdx: 0, endIdx: 0 };
  }
  const minStart = viewStart - Math.max(0, maxWidth);
  let lo = 0;
  let hi = n;
  while (lo < hi) {
    const mid = (lo + hi) >>> 1;
    if (items[mid].startSample < minStart) lo = mid + 1;
    else hi = mid;
  }
  const startIdx = lo;

  lo = startIdx;
  hi = n;
  while (lo < hi) {
    const mid = (lo + hi) >>> 1;
    if (items[mid].startSample <= viewEnd) lo = mid + 1;
    else hi = mid;
  }
  return { startIdx, endIdx: lo };
}

/**
 * Compute pixel-space badge geometry for point-event protocol frames (S, Sr, P)
 * so 1-sample markers render as crisp, legible badges instead of invisible 1px lines.
 */
export function computePointEventBadgeSpan(
  centerX: number,
  label: string
): { x1: number; x2: number; width: number } {
  const width = label.length >= 2 ? 22 : 18;
  const half = width * 0.5;
  return { x1: centerX - half, x2: centerX + half, width };
}
