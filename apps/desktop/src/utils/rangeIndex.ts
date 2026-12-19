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

export type PointEventRenderMode = "badge" | "slim" | "hidden";

export interface PointEventLayoutInput {
  centerX: number;
  label: string;
  frameType: string;
  /** Right edge (px) of the immediately preceding span pill on this row, if any. */
  prevPillRightX: number | null;
  /** Left edge (px) of the immediately following span pill on this row, if any. */
  nextPillLeftX: number | null;
  /** Pixel width of the adjacent address/data pill (scales automatically with zoom & bus speed). */
  adjacentPillWidthPx: number | null;
  /** Right edge (px) of the previously drawn point-event marker on this row. */
  lastMarkerRightX: number;
  /** Center X (px) of the next point-event marker on this row, or Infinity. */
  nextEventCenterX: number;
  /** Keep selected markers visible at least as a slim bar. */
  isSelected?: boolean;
}

export interface PointEventLayoutResult {
  mode: PointEventRenderMode;
  x1: number;
  x2: number;
  width: number;
  centerX: number;
}

/** Minimum adjacent data/address pill width (px) required to show full S / Sr / P pill badges. */
const FULL_BADGE_MIN_ADJ_PILL_PX = 52;
/** Below this adjacent pill width (px), hide S / Sr / P markers so only clean data pills remain. */
const SLIM_BAR_MIN_ADJ_PILL_PX = 18;
const PILL_GAP_PAD_PX = 2;
const SLIM_BAR_WIDTH_PX = 2.5;

/**
 * 3-tier zoom- and bus-speed-adaptive layout for point-event protocol markers (I2C S / Sr / P):
 * 1. Zoomed in (`adjacentPillWidthPx >= 52px` and unobstructed pixel room): full rounded badge,
 *    clamped strictly outside adjacent address/data pills so it never overlaps pill text.
 * 2. Intermediate zoom (`18px <= adjacentPillWidthPx < 52px` or tight gap between pills):
 *    slim color-coded vertical bar tucked cleanly into the seam between pills.
 * 3. Zoomed far out (`adjacentPillWidthPx < 18px` or events packed tightly): hidden so only
 *    the data/address pills remain clean and readable.
 */
export function layoutPointEventMarker(input: PointEventLayoutInput): PointEventLayoutResult {
  const {
    centerX,
    label,
    prevPillRightX,
    nextPillLeftX,
    adjacentPillWidthPx,
    lastMarkerRightX,
    nextEventCenterX,
    isSelected = false,
  } = input;

  const badgeW = label.length >= 2 ? 22 : 18;
  const leftLimit = Math.max(
    lastMarkerRightX + PILL_GAP_PAD_PX,
    prevPillRightX !== null ? prevPillRightX + PILL_GAP_PAD_PX : -Infinity
  );
  const rightLimit =
    nextPillLeftX !== null ? nextPillLeftX - PILL_GAP_PAD_PX : Infinity;
  const availGap = rightLimit - leftLimit;

  // Hide completely when zoomed far out (data pills themselves are tiny) unless explicitly selected
  const tooZoomedOut =
    (adjacentPillWidthPx !== null && adjacentPillWidthPx < SLIM_BAR_MIN_ADJ_PILL_PX) ||
    (adjacentPillWidthPx === null && nextEventCenterX - centerX < 10);

  if (tooZoomedOut && !isSelected) {
    return { mode: "hidden", x1: centerX, x2: centerX, width: 0, centerX };
  }

  // Tier 1: Full legible pill badge when adjacent data pills are comfortably wide AND gap fits badge
  const adjAllowsBadge =
    adjacentPillWidthPx === null || adjacentPillWidthPx >= FULL_BADGE_MIN_ADJ_PILL_PX;
  const nextEventAllowsBadge = nextEventCenterX - centerX >= badgeW + 4;

  if (adjAllowsBadge && nextEventAllowsBadge && availGap >= badgeW) {
    let x1 = centerX - badgeW * 0.5;
    let x2 = x1 + badgeW;

    // Shift into open idle space (e.g. left of S before address pill, right of P after data pill)
    // while strictly staying inside [leftLimit, rightLimit] so pills NEVER overlap.
    if (x2 > rightLimit) {
      x2 = rightLimit;
      x1 = x2 - badgeW;
    }
    if (x1 < leftLimit) {
      x1 = leftLimit;
      x2 = x1 + badgeW;
    }

    // Keep badge reasonably anchored to its actual edge (within 16px) so it doesn't drift far away
    const badgeCenter = (x1 + x2) * 0.5;
    if (x1 >= leftLimit - 0.01 && x2 <= rightLimit + 0.01 && Math.abs(badgeCenter - centerX) <= 16) {
      return { mode: "badge", x1, x2, width: badgeW, centerX: badgeCenter };
    }
  }

  // Tier 2: Intermediate zoom — slim color-coded marker bar cleanly tucked into the seam
  const slimW = SLIM_BAR_WIDTH_PX;
  if (!isSelected && nextEventCenterX - centerX < 6) {
    return { mode: "hidden", x1: centerX, x2: centerX, width: 0, centerX };
  }

  let sx1 = centerX - slimW * 0.5;
  let sx2 = sx1 + slimW;
  const slimLeftLimit = Math.max(
    lastMarkerRightX + 1.5,
    prevPillRightX !== null ? prevPillRightX + 0.5 : -Infinity
  );
  const slimRightLimit =
    nextPillLeftX !== null ? nextPillLeftX - 0.5 : Infinity;

  if (slimRightLimit - slimLeftLimit >= slimW) {
    if (sx2 > slimRightLimit) {
      sx2 = slimRightLimit;
      sx1 = sx2 - slimW;
    }
    if (sx1 < slimLeftLimit) {
      sx1 = slimLeftLimit;
      sx2 = sx1 + slimW;
    }
    return { mode: "slim", x1: sx1, x2: sx2, width: slimW, centerX: (sx1 + sx2) * 0.5 };
  }

  // Tight seam (< 2.5px gap between consecutive pills): center a 2px bar cleanly right in the seam
  if (slimRightLimit - slimLeftLimit >= 0.5 || isSelected) {
    const seamCenter =
      Number.isFinite(slimLeftLimit) && Number.isFinite(slimRightLimit)
        ? (slimLeftLimit + slimRightLimit) * 0.5
        : centerX;
    return {
      mode: "slim",
      x1: seamCenter - 1,
      x2: seamCenter + 1,
      width: 2,
      centerX: seamCenter,
    };
  }

  return { mode: "hidden", x1: centerX, x2: centerX, width: 0, centerX };
}
