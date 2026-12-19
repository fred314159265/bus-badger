import type { PackedBin } from "../backend/browserFallback";

export interface OverscanBinsCache {
  sessionId: string;
  channelsKey: string;
  qStart: number;
  qEnd: number;
  /** Number of bins per sample represented in the cached window (capped at 1.0 when 1:1). */
  binsPerSample: number;
  byChannel: Record<number, PackedBin[]>;
}

export interface OverscanWindowPlan {
  qStart: number;
  qEnd: number;
  numBins: number;
  binsPerSample: number;
}

/**
 * Plan a 3x-wide overscan sample window around the visible viewport so horizontal
 * panning stays locked at 60fps in lockstep with decoded protocol pills without
 * waiting on IPC round-trips for every drag frame.
 */
export function planOverscanWindow(params: {
  startSample: number;
  endSample: number;
  recordedSampleCount: number;
  canvasWidth: number;
}): OverscanWindowPlan {
  const total = Math.max(1, Math.floor(params.recordedSampleCount));
  const visSpan = Math.max(1, params.endSample - params.startSample);
  // 1x viewport padding on each side (3x total window), clamped to capture bounds
  const pad = visSpan;
  const qStart = Math.max(0, Math.floor(params.startSample - pad));
  const qEnd = Math.min(total, Math.max(qStart + 1, Math.ceil(params.endSample + pad)));
  const overscanSpan = Math.max(1, qEnd - qStart);

  // Target ~1 bin per visible CSS pixel, scaled proportionally to the overscan span,
  // capped at 4096 bins (and naturally capped at overscanSpan for 1:1 raw samples).
  const visBins = Math.max(120, Math.min(1800, Math.round(params.canvasWidth)));
  const scaledBins = Math.ceil((visBins * overscanSpan) / visSpan);
  const numBins = Math.max(1, Math.min(4096, overscanSpan, scaledBins));
  const binsPerSample = numBins / overscanSpan;

  return { qStart, qEnd, numBins, binsPerSample };
}

/**
 * Returns true if the currently cached overscan window still cleanly covers the
 * visible viewport with comfortable pan headroom and matching zoom resolution.
 */
export function isOverscanCacheFresh(
  cache: OverscanBinsCache | null,
  params: {
    sessionId: string;
    channelsKey: string;
    startSample: number;
    endSample: number;
    recordedSampleCount: number;
    canvasWidth: number;
  }
): boolean {
  if (!cache) return false;
  if (cache.sessionId !== params.sessionId) return false;
  if (cache.channelsKey !== params.channelsKey) return false;

  const total = Math.max(1, Math.floor(params.recordedSampleCount));
  const visSpan = Math.max(1, params.endSample - params.startSample);
  // Trigger proactive prefetch once the viewport gets within 25% of an unclamped overscan edge
  const margin = visSpan * 0.25;
  const needStart = Math.max(0, params.startSample - margin);
  const needEnd = Math.min(total, params.endSample + margin);

  if (cache.qStart > needStart + 0.5) return false;
  if (cache.qEnd < needEnd - 0.5) return false;

  // Check resolution match: if already at exact 1:1 per-sample resolution, any deeper zoom is still lossless!
  const desiredBps = Math.min(1, Math.max(120, params.canvasWidth) / visSpan);
  if (cache.binsPerSample >= 0.999 && desiredBps >= 0.5) {
    return true;
  }
  const ratio = cache.binsPerSample / Math.max(1e-9, desiredBps);
  return ratio >= 0.65 && ratio <= 1.65;
}
