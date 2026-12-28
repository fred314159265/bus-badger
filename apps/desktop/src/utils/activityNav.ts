import type { ChannelActivityBounds, DecodedFrame } from "../types/studio";

export type ActivityDirection = "prev" | "next";

export interface ActivityJumpButtonSpec {
  channel: number;
  direction: ActivityDirection;
  targetSample: number;
  /** Sample distance from the reference edge (or viewport border if flat) to targetSample. */
  deltaSamples: number;
  /** X coordinate in canvas CSS pixels. */
  anchorX: number;
  /** When "left", CSS `left: anchorX`; when "right", button right-edge aligns at `anchorX`. */
  align: "left" | "right";
  /** True if pinned to viewport border rather than sitting directly next to a visible edge. */
  pinned: boolean;
  /** True when the user is currently hovering this channel row. */
  emphasized: boolean;
}

const EDGE_GAP_THRESHOLD_PX = 34;
const EDGE_OFFSET_PX = 6;
const BORDER_INSET_PX = 6;
const APPROX_PILL_WIDTH_PX = 26;
const ARRIVAL_MARGIN_RATIO = 0.1;

/** Match the inspector's whole-frame view, including context for point events. */
export function frameFitSpan(frame: DecodedFrame): number {
  return Math.max(120, Math.round((frame.endSample - frame.startSample) * 1.4));
}

/**
 * Compute the new viewport `[startSample, endSample]` when jumping to an off-screen
 * edge on a channel while strictly preserving the current zoom level (`span`).
 *
 * - Jumping `"next"` (right arrow) places the arriving edge 10% from the left edge
 *   so the new burst unfolds across the right 90% of the screen.
 * - Jumping `"prev"` (left arrow) places the arriving edge 10% from the right edge
 *   (90% from the left) so the preceding burst is framed across the left 90%.
 */
export function computeActivityJumpViewport(
  direction: ActivityDirection,
  targetSample: number,
  currentStart: number,
  currentEnd: number,
  recordedSampleCount: number
): { startSample: number; endSample: number } {
  const maxSample = Math.max(1, recordedSampleCount);
  const rawSpan = Math.max(1, currentEnd - currentStart);
  const span = Math.min(rawSpan, maxSample);

  let nextStart: number;
  let nextEnd: number;

  if (direction === "next") {
    nextStart = targetSample - span * ARRIVAL_MARGIN_RATIO;
    nextEnd = nextStart + span;
  } else {
    nextEnd = targetSample + span * ARRIVAL_MARGIN_RATIO;
    nextStart = nextEnd - span;
  }

  if (nextStart < 0) {
    nextStart = 0;
    nextEnd = Math.min(maxSample, span);
  }
  if (nextEnd > maxSample) {
    nextEnd = maxSample;
    nextStart = Math.max(0, maxSample - span);
  }

  return { startSample: nextStart, endSample: nextEnd };
}

/**
 * Compute edge-adjacent (or border-pinned) "Jump to Prev / Next Activity" buttons
 * for a single channel row.
 */
export function computeChannelJumpButtons(params: {
  bounds: ChannelActivityBounds;
  startSample: number;
  endSample: number;
  canvasWidth: number;
  isHovered: boolean;
}): ActivityJumpButtonSpec[] {
  const { bounds, startSample, endSample, canvasWidth, isHovered } = params;
  const span = Math.max(1, endSample - startSample);
  if (canvasWidth < 160) return [];

  const toX = (sample: number) => ((sample - startSample) / span) * canvasWidth;
  let prevBtn: ActivityJumpButtonSpec | null = null;
  let nextBtn: ActivityJumpButtonSpec | null = null;

  // Previous activity button (to the left of the first visible edge, or pinned left)
  if (bounds.prevOffscreenEdge !== null) {
    if (bounds.firstVisibleEdge !== null) {
      const edgeX = toX(bounds.firstVisibleEdge);
      if (edgeX >= EDGE_GAP_THRESHOLD_PX) {
        const clampedAnchor = Math.max(
          BORDER_INSET_PX + APPROX_PILL_WIDTH_PX,
          Math.min(canvasWidth - BORDER_INSET_PX, edgeX - EDGE_OFFSET_PX)
        );
        prevBtn = {
          channel: bounds.channel,
          direction: "prev",
          targetSample: bounds.prevOffscreenEdge,
          deltaSamples: Math.max(1, bounds.firstVisibleEdge - bounds.prevOffscreenEdge),
          anchorX: clampedAnchor,
          align: "right",
          pinned: false,
          emphasized: isHovered,
        };
      } else if (isHovered) {
        prevBtn = {
          channel: bounds.channel,
          direction: "prev",
          targetSample: bounds.prevOffscreenEdge,
          deltaSamples: Math.max(1, bounds.firstVisibleEdge - bounds.prevOffscreenEdge),
          anchorX: BORDER_INSET_PX,
          align: "left",
          pinned: true,
          emphasized: true,
        };
      }
    } else {
      // Channel is flat across the current viewport — pin a subtle jump button at left edge
      prevBtn = {
        channel: bounds.channel,
        direction: "prev",
        targetSample: bounds.prevOffscreenEdge,
        deltaSamples: Math.max(1, Math.round(startSample) - bounds.prevOffscreenEdge),
        anchorX: BORDER_INSET_PX,
        align: "left",
        pinned: true,
        emphasized: isHovered,
      };
    }
  }

  // Next activity button (to the right of the last visible edge, or pinned right)
  if (bounds.nextOffscreenEdge !== null) {
    if (bounds.lastVisibleEdge !== null) {
      const edgeX = toX(bounds.lastVisibleEdge);
      const trailingSpace = canvasWidth - edgeX;
      if (trailingSpace >= EDGE_GAP_THRESHOLD_PX) {
        const clampedAnchor = Math.min(
          canvasWidth - BORDER_INSET_PX - APPROX_PILL_WIDTH_PX,
          Math.max(BORDER_INSET_PX, edgeX + EDGE_OFFSET_PX)
        );
        nextBtn = {
          channel: bounds.channel,
          direction: "next",
          targetSample: bounds.nextOffscreenEdge,
          deltaSamples: Math.max(1, bounds.nextOffscreenEdge - bounds.lastVisibleEdge),
          anchorX: clampedAnchor,
          align: "left",
          pinned: false,
          emphasized: isHovered,
        };
      } else if (isHovered) {
        nextBtn = {
          channel: bounds.channel,
          direction: "next",
          targetSample: bounds.nextOffscreenEdge,
          deltaSamples: Math.max(1, bounds.nextOffscreenEdge - bounds.lastVisibleEdge),
          anchorX: canvasWidth - BORDER_INSET_PX,
          align: "right",
          pinned: true,
          emphasized: true,
        };
      }
    } else {
      // Channel is flat across the current viewport — pin a subtle jump button at right edge
      nextBtn = {
        channel: bounds.channel,
        direction: "next",
        targetSample: bounds.nextOffscreenEdge,
        deltaSamples: Math.max(1, bounds.nextOffscreenEdge - Math.round(endSample)),
        anchorX: canvasWidth - BORDER_INSET_PX,
        align: "right",
        pinned: true,
        emphasized: isHovered,
      };
    }
  }

  // Avoid overlap if both buttons appear on the same row and collide
  if (prevBtn && nextBtn) {
    const prevRight =
      prevBtn.align === "right" ? prevBtn.anchorX : prevBtn.anchorX + APPROX_PILL_WIDTH_PX;
    const nextLeft =
      nextBtn.align === "left" ? nextBtn.anchorX : nextBtn.anchorX - APPROX_PILL_WIDTH_PX;
    if (prevRight + 8 > nextLeft) {
      // Pin both cleanly to opposite borders if there is room
      if (canvasWidth >= APPROX_PILL_WIDTH_PX * 2 + 24) {
        prevBtn = { ...prevBtn, anchorX: BORDER_INSET_PX, align: "left", pinned: true };
        nextBtn = {
          ...nextBtn,
          anchorX: canvasWidth - BORDER_INSET_PX,
          align: "right",
          pinned: true,
        };
      } else {
        // Ultra-narrow viewport: keep nextBtn only
        prevBtn = null;
      }
    }
  }

  const result: ActivityJumpButtonSpec[] = [];
  if (prevBtn) result.push(prevBtn);
  if (nextBtn) result.push(nextBtn);
  return result;
}
