import { drawClockTrace } from "./drawClockTrace";
import { drawUartTrace } from "./drawUartTrace";
import { isTauriRuntime, queryBinsSync } from "../../backend/api";
import {
  formatDuration,
  type CaptureTab,
  type DecodedFrame,
  type GlitchPulse,
  type HoverMeasurement,
  type ThemeMode,
} from "../../types/studio";
import {
  isPointEventFrame,
  layoutPointEventMarker,
  visibleFrameIndexRange,
  visibleGlitchIndexRange,
  type buildChannelGlitchIndex,
} from "../../utils/rangeIndex";
import { resolveSignalColorForTheme } from "../../utils/themeColors";
import type { OverscanBinsCache } from "../../utils/waveformCache";
import { timeGrid } from "./canvas";
import { drawCanStatus, drawCanSummaryErrorTicks, drawCanTraceFrame } from "./drawCanTrace";
import { fitCanSummary, fitSpiLabel, formatFrameByRadix } from "./frameLabels";
import { parseCanTrace } from "../../utils/canTrace";
import type { WaveformPalette } from "./palette";
import type { ChannelRow, DecoderRow, RenderRow } from "./rows";

export interface WaveformView {
  tab: CaptureTab;
  theme: ThemeMode;
  palette: WaveformPalette;
  rows: RenderRow[];
  canvasWidth: number;
  totalHeight: number;
  sampleToX: (sample: number) => number;
  /** Loaded from the backend; the browser preview computes its own. */
  binsCache: OverscanBinsCache | null;
  compactRows: boolean;
  showSampleDots: boolean;
  glitchIndex: ReturnType<typeof buildChannelGlitchIndex>;
  /** Longest frame of each analyzer, to find the frames in view. */
  analyzerMaxDurations: Map<string, number>;
  selectedFrameId: string | null;
  activeGlitchId: string | null;
  hoverHud: HoverMeasurement | null;
}

/** Where the badge of a glitch ended up. */
export interface DrawnGlitchBadge {
  glitch: GlitchPulse;
  x1: number;
  y1: number;
  x2: number;
  y2: number;
}

interface PointEvent {
  frame: DecodedFrame;
  prevPillIdx: number;
  nextPillIdx: number;
}

interface SpanPill {
  x1: number;
  x2: number;
  width: number;
}

/** Draw all rows. Returns the glitch badges, for finding the one under the pointer. */
export function drawWaveform(
  ctx: CanvasRenderingContext2D,
  view: WaveformView
): DrawnGlitchBadge[] {
  const { palette, canvasWidth, rows } = view;
  const { bgSurface, rowDiv, textMuted } = palette;
  const drawnBadges: DrawnGlitchBadge[] = [];

  drawBackground(ctx, view);

  for (const row of rows) {
    // Row separator
    ctx.strokeStyle = rowDiv;
    ctx.lineWidth = 1;
    ctx.beginPath();
    ctx.moveTo(0, row.y + row.height - 0.5);
    ctx.lineTo(canvasWidth, row.y + row.height - 0.5);
    ctx.stroke();

    if (row.kind === "group") {
      ctx.fillStyle = bgSurface;
      ctx.fillRect(0, row.y, canvasWidth, row.height - 1);
    } else if (row.kind === "channel") {
      drawTrace(ctx, view, row);
      drawGlitches(ctx, view, row, drawnBadges);
      drawHoveredPulse(ctx, view, row);
    } else {
      drawDecoderRow(ctx, view, row);
    }
  }

  drawLinesOnTop(ctx, view);

  // Subtle hint if all channels filtered out
  if (rows.length === 0) {
    ctx.fillStyle = textMuted;
    ctx.font = "500 13px 'IBM Plex Sans', sans-serif";
    ctx.textAlign = "center";
    ctx.fillText("No visible channels match the current filter.", canvasWidth / 2, 80);
    ctx.textAlign = "left";
  }
  return drawnBadges;
}

/** Everything behind the rows: time grid, selected frame and the span between the cursors. */
function drawBackground(
  ctx: CanvasRenderingContext2D,
  view: WaveformView
): void {
  const { tab, theme, palette, canvasWidth, totalHeight, sampleToX, selectedFrameId } = view;
  const { bgCanvas, gridCol } = palette;

  // Clear background
  ctx.fillStyle = bgCanvas;
  ctx.fillRect(0, 0, canvasWidth, totalHeight);

  // Subtle vertical time grid
  const { stepSamples, firstTick } = timeGrid(tab, canvasWidth);

  ctx.strokeStyle = gridCol;
  ctx.lineWidth = 1;
  for (let s = firstTick; s <= tab.viewport.endSample + stepSamples; s += stepSamples) {
    const x = Math.round(sampleToX(s)) + 0.5;
    if (x < 0 || x > canvasWidth) continue;
    ctx.beginPath();
    ctx.moveTo(x, 0);
    ctx.lineTo(x, totalHeight);
    ctx.stroke();
  }

  // Selected frame vertical correlation highlight band
  let selectedFrame: DecodedFrame | null = null;
  if (selectedFrameId) {
    for (const a of tab.analyzers) {
      const hit = a.frames.find((f) => f.id === selectedFrameId);
      if (hit) {
        selectedFrame = hit;
        break;
      }
    }
  }
  if (selectedFrame) {
    const sx1 = sampleToX(selectedFrame.startSample);
    const sx2 = Math.max(sx1 + 2, sampleToX(selectedFrame.endSample));
    ctx.fillStyle = theme === "dark" ? "rgba(20, 184, 166, 0.08)" : "rgba(13, 148, 136, 0.08)";
    ctx.fillRect(sx1, 0, sx2 - sx1, totalHeight);
  }

  // Cursor A-B shaded span band
  if (tab.cursorsEnabled) {
    const ax = sampleToX(tab.cursorA.sample);
    const bx = sampleToX(tab.cursorB.sample);
    const lo = Math.min(ax, bx);
    const hi = Math.max(ax, bx);
    ctx.fillStyle = theme === "dark" ? "rgba(255, 255, 255, 0.04)" : "rgba(24, 24, 27, 0.045)";
    ctx.fillRect(lo, 0, hi - lo, totalHeight);
  }
}

function traceBounds(row: ChannelRow, compactRows: boolean) {
  const pad = compactRows ? 4 : 7;
  return {
    yHigh: Math.floor(row.y + pad) + 0.5,
    yLow: Math.floor(row.y + row.height - pad) + 0.5,
  };
}

/** Samples of a channel, summarized to about one bin per pixel. */
function loadBins(view: WaveformView, channel: number) {
  const { tab, canvasWidth, binsCache } = view;
  if (isTauriRuntime()) {
    const bins = binsCache?.sessionId === tab.id ? binsCache.byChannel[channel] : undefined;
    return binsCache && bins ? { qStart: binsCache.qStart, qEnd: binsCache.qEnd, bins } : null;
  }
  const visSampleSpan = Math.max(1, tab.viewport.endSample - tab.viewport.startSample);
  const qStart = Math.max(0, Math.floor(tab.viewport.startSample));
  const qEnd = Math.min(
    Math.max(1, tab.recordedSampleCount),
    Math.max(qStart + 1, Math.ceil(tab.viewport.endSample))
  );
  const span = Math.max(1, qEnd - qStart);
  const numBins =
    span <= 4096 && canvasWidth / visSampleSpan >= 0.45
      ? span
      : Math.max(120, Math.min(2048, canvasWidth));
  return { qStart, qEnd, bins: queryBinsSync(tab.id, channel, qStart, qEnd, numBins) };
}

/** The signal itself. */
function drawTrace(
  ctx: CanvasRenderingContext2D,
  view: WaveformView,
  row: ChannelRow
): void {
  const { tab, theme, canvasWidth, sampleToX, compactRows, showSampleDots } = view;

  const ch = row.channel;
  const { yHigh, yLow } = traceBounds(row, compactRows);
  const binEntry = loadBins(view, ch.index);
  if (!binEntry || binEntry.bins.length === 0) return;
  const { qStart, qEnd, bins } = binEntry;
  const binSpan = Math.max(1, qEnd - qStart);
  const binCount = bins.length;
  const binX = (idx: number) => sampleToX(qStart + (binSpan * idx) / binCount);

  // Restrict iteration to the visible slice of the 3x overscan window
  const startIdx = Math.max(
    0,
    Math.floor(((tab.viewport.startSample - qStart) / binSpan) * binCount) - 1
  );
  const endIdx = Math.min(
    binCount,
    Math.ceil(((tab.viewport.endSample - qStart) / binSpan) * binCount) + 1
  );

  if (startIdx >= endIdx) return;

  // Very subtle grounding tint under HIGH states (coalesced per contiguous HIGH run
  // to avoid sub-pixel overlap seams and reduce draw calls).
  ctx.fillStyle = resolveSignalColorForTheme(ch.color, theme);
  ctx.globalAlpha = theme === "dark" ? 0.038 : 0.055;
  let fillRunX0: number | null = null;
  let fillRunX1 = 0;
  const flushFillRun = () => {
    if (fillRunX0 !== null) {
      const clampedX0 = Math.max(0, fillRunX0);
      const clampedX1 = Math.min(canvasWidth, fillRunX1);
      if (clampedX1 > clampedX0) {
        ctx.fillRect(clampedX0, yHigh, Math.max(0.75, clampedX1 - clampedX0), yLow - yHigh);
      }
      fillRunX0 = null;
    }
  };
  for (let i = startIdx; i < endIdx; i++) {
    const b = bins[i];
    if (b.max !== 1) {
      flushFillRun();
      continue;
    }
    const x0 = binX(i);
    const x1 = binX(i + 1);
    if (x1 < 0 || x0 > canvasWidth) {
      flushFillRun();
      continue;
    }
    if (b.hasTransition && b.edgeCount < 4) {
      const xm = (x0 + x1) * 0.5;
      if (b.first === 0 && b.last === 1) {
        flushFillRun();
        fillRunX0 = xm;
        fillRunX1 = x1;
      } else if (b.first === 1 && b.last === 0) {
        if (fillRunX0 === null) fillRunX0 = x0;
        fillRunX1 = xm;
        flushFillRun();
      } else {
        if (fillRunX0 === null) fillRunX0 = x0;
        fillRunX1 = x1;
      }
    } else {
      if (fillRunX0 === null) fillRunX0 = x0;
      fillRunX1 = x1;
    }
  }
  flushFillRun();
  ctx.globalAlpha = 1;

  // Crisp digital square-wave path (collapses consecutive flat bins into a single
  // horizontal segment so GPU path tessellation never creates uneven thickness artifacts).
  ctx.strokeStyle = resolveSignalColorForTheme(ch.color, theme);
  ctx.lineWidth = 1.5;
  ctx.beginPath();
  let prevY = bins[startIdx].first === 1 ? yHigh : yLow;
  let flatEndX: number | null = null;
  ctx.moveTo(binX(startIdx), prevY);

  const flushFlat = () => {
    if (flatEndX !== null) {
      ctx.lineTo(flatEndX, prevY);
      flatEndX = null;
    }
  };

  for (let i = startIdx; i < endIdx; i++) {
    const b = bins[i];
    const x0 = binX(i);
    const x1 = binX(i + 1);
    const yStart = b.first === 1 ? yHigh : yLow;
    const yEnd = b.last === 1 ? yHigh : yLow;

    if (b.hasTransition) {
      flushFlat();
      if (b.edgeCount >= 4) {
        // High-density toggling band
        ctx.stroke();
        ctx.fillStyle = resolveSignalColorForTheme(ch.color, theme);
        ctx.globalAlpha = theme === "dark" ? 0.36 : 0.32;
        ctx.fillRect(x0, yHigh, Math.max(1.2, x1 - x0), yLow - yHigh);
        ctx.globalAlpha = 1;
        ctx.beginPath();
        ctx.moveTo(x1, yEnd);
        prevY = yEnd;
      } else {
        const xm = (x0 + x1) * 0.5;
        if (yStart !== prevY) ctx.lineTo(x0, yStart);
        ctx.lineTo(xm, yStart);
        ctx.lineTo(xm, b.min === 0 && b.max === 1 ? (yStart === yHigh ? yLow : yHigh) : yEnd);
        ctx.lineTo(x1, yEnd);
        prevY = yEnd;
      }
    } else if (yStart === prevY && yEnd === prevY) {
      flatEndX = x1;
    } else {
      flushFlat();
      if (yStart !== prevY) ctx.lineTo(x0, yStart);
      ctx.lineTo(x1, yEnd);
      prevY = yEnd;
    }
  }
  flushFlat();
  ctx.stroke();

  const pxPerSample =
    canvasWidth / Math.max(1, tab.viewport.endSample - tab.viewport.startSample);
  // PulseView-style per-sample dots when zoomed in far enough that each
  // sample is several pixels wide and bins are exact 1:1 per-sample.
  if (showSampleDots && pxPerSample >= 6 && binCount === binSpan) {
    const dotAlpha = Math.min(1, (pxPerSample - 5) / 5);
    const dotRadius = pxPerSample >= 14 ? 2.5 : 2.0;
    ctx.fillStyle = resolveSignalColorForTheme(ch.color, theme);
    ctx.globalAlpha = dotAlpha;
    ctx.beginPath();
    for (let i = startIdx; i < endIdx; i++) {
      const sx = binX(i);
      if (sx < -dotRadius || sx > canvasWidth + dotRadius) continue;
      const sy = bins[i].first === 1 ? yHigh : yLow;
      ctx.moveTo(sx + dotRadius, sy);
      ctx.arc(sx, sy, dotRadius, 0, Math.PI * 2);
    }
    ctx.fill();
    ctx.globalAlpha = 1;
  }
}

function drawGlitches(
  ctx: CanvasRenderingContext2D,
  view: WaveformView,
  row: ChannelRow,
  drawnBadges: DrawnGlitchBadge[]
): void {
  const { tab, palette, canvasWidth, sampleToX, glitchIndex, activeGlitchId } = view;
  const { errCol } = palette;

  // Draw anchored glitch highlights & non-overlapping callout badges on this channel
  // (binary-searched to visible viewport + pixel-culled so 100k+ glitches stay at 60fps)
  const chGlitches = glitchIndex.byChannel.get(row.channel.index);
  if (!chGlitches || chGlitches.items.length === 0) return;
  const gRange = visibleGlitchIndexRange(
    chGlitches.items,
    chGlitches.maxWidth,
    tab.viewport.startSample,
    tab.viewport.endSample
  );
  let focusedGlitch: GlitchPulse | null = null;
  let lastHighlightX = -Infinity;
  let lastBadgeRightX = -Infinity;
  ctx.font = "600 9.5px 'JetBrains Mono', monospace";

  const drawBadge = (glitch: GlitchPulse, text: string, bx: number, tw: number) => {
    const by = row.y + 3;
    ctx.fillStyle = errCol;
    ctx.beginPath();
    ctx.roundRect(bx, by, tw, 15, 3);
    ctx.fill();
    ctx.fillStyle = "#ffffff";
    ctx.fillText(text, bx + 5, by + 10.5);
    drawnBadges.push({ glitch, x1: bx, y1: by, x2: bx + tw, y2: by + 15 });
  };

  // Reserve the focused glitch's badge interval FIRST so zoomed-out
  // neighbor badges never overprint it (e.g. "GLITCH 1.0 µs s").
  let focusedBadgeInterval: { x1: number; x2: number } | null = null;
  if (activeGlitchId) {
    for (let gi = gRange.startIdx; gi < gRange.endIdx; gi++) {
      const g = chGlitches.items[gi];
      if (g.id === activeGlitchId) {
        focusedGlitch = g;
        const fgx2 = Math.max(sampleToX(g.startSample) + 3, sampleToX(g.endSample));
        const fText = `GLITCH ${g.widthUs.toFixed(1)} µs`;
        const fTw = ctx.measureText(fText).width + 10;
        const fBx = Math.min(canvasWidth - fTw - 4, Math.max(4, fgx2 + 5));
        focusedBadgeInterval = { x1: fBx - 6, x2: fBx + fTw + 6 };
        break;
      }
    }
  }

  for (let gi = gRange.startIdx; gi < gRange.endIdx; gi++) {
    const g = chGlitches.items[gi];
    const gx1 = sampleToX(g.startSample);
    const gx2 = Math.max(gx1 + 3, sampleToX(g.endSample));
    if (gx2 < -20 || gx1 > canvasWidth + 20) continue;
    if (g.id === activeGlitchId) {
      continue;
    }

    if (gx1 - lastHighlightX >= 3) {
      ctx.fillStyle = "rgba(239, 68, 68, 0.22)";
      ctx.fillRect(gx1 - 2, row.y + 1, gx2 - gx1 + 4, row.height - 2);
      ctx.strokeStyle = errCol;
      ctx.lineWidth = 1.2;
      ctx.strokeRect(gx1 - 2, row.y + 1.5, gx2 - gx1 + 4, row.height - 3);
      lastHighlightX = gx1;
    }

    // Only draw callout badge when it won't pile on top of the previous badge
    // or intersect the reserved focused badge interval.
    const approxBx = Math.max(4, gx2 + 5);
    if (approxBx > lastBadgeRightX + 8) {
      const badgeText = `GLITCH ${g.widthUs.toFixed(1)} µs`;
      const tw = ctx.measureText(badgeText).width + 10;
      const bx = Math.min(canvasWidth - tw - 4, approxBx);
      const intersectsFocused =
        focusedBadgeInterval !== null &&
        bx < focusedBadgeInterval.x2 &&
        bx + tw > focusedBadgeInterval.x1;
      if (!intersectsFocused && bx > lastBadgeRightX + 6) {
        drawBadge(g, badgeText, bx, tw);
        lastBadgeRightX = bx + tw;
      }
    }
  }

  // Always render the focused glitch last/on top so it wins hit-tests.
  if (focusedGlitch) {
    const gx1 = sampleToX(focusedGlitch.startSample);
    const gx2 = Math.max(gx1 + 3, sampleToX(focusedGlitch.endSample));
    ctx.fillStyle = "rgba(239, 68, 68, 0.36)";
    ctx.fillRect(gx1 - 2, row.y + 1, gx2 - gx1 + 4, row.height - 2);
    ctx.strokeStyle = errCol;
    ctx.lineWidth = 1.8;
    ctx.strokeRect(gx1 - 2, row.y + 1.5, gx2 - gx1 + 4, row.height - 3);

    const badgeText = `GLITCH ${focusedGlitch.widthUs.toFixed(1)} µs`;
    const tw = ctx.measureText(badgeText).width + 10;
    const bx = Math.min(canvasWidth - tw - 4, Math.max(4, gx2 + 5));
    drawBadge(focusedGlitch, badgeText, bx, tw);
  }
}

function drawHoveredPulse(
  ctx: CanvasRenderingContext2D,
  view: WaveformView,
  row: ChannelRow
): void {
  const { tab, theme, palette, canvasWidth, sampleToX, compactRows, hoverHud } = view;
  const { bgCanvas, textPrimary, accent } = palette;

  const { yHigh, yLow } = traceBounds(row, compactRows);
  // On-canvas pulse width measurement bracket when hovering a HIGH or LOW pulse
  if (!hoverHud || hoverHud.channel !== row.channel.index) return;
  const px1 = sampleToX(hoverHud.pulseStart);
  const px2 = sampleToX(hoverHud.pulseEnd);
  const vx1 = Math.max(0, px1);
  const vx2 = Math.min(canvasWidth, px2);
  const visW = vx2 - vx1;
  if (visW <= 0.5) return;
  const bracketY = Math.round((yHigh + yLow) * 0.5) + 0.5;
  const pulseCol = hoverHud.level === 1 ? resolveSignalColorForTheme(row.channel.color, theme) : accent;

  ctx.save();
  ctx.fillStyle = pulseCol;
  ctx.globalAlpha = theme === "dark" ? 0.14 : 0.12;
  ctx.fillRect(vx1, yHigh, Math.max(1.5, visW), yLow - yHigh);

  ctx.globalAlpha = 0.95;
  ctx.strokeStyle = pulseCol;
  ctx.lineWidth = 1.25;
  ctx.beginPath();
  ctx.moveTo(vx1, bracketY);
  ctx.lineTo(vx2, bracketY);
  if (px1 >= 0 && px1 <= canvasWidth) {
    ctx.moveTo(px1, yHigh + 1);
    ctx.lineTo(px1, yLow - 1);
  }
  if (px2 >= 0 && px2 <= canvasWidth) {
    ctx.moveTo(px2, yHigh + 1);
    ctx.lineTo(px2, yLow - 1);
  }
  ctx.stroke();

  // Inline width badge centered on the pulse when wide enough on screen
  const label = `${hoverHud.bounded ? "" : "≥"}${formatDuration(hoverHud.widthSamples, tab.recordedSampleRate)}`;
  ctx.font = "600 9.5px 'JetBrains Mono', monospace";
  const labelW = ctx.measureText(label).width + 10;
  if (visW >= labelW + 10) {
    const midX = (vx1 + vx2) * 0.5;
    const pillH = 14;
    const pillX = midX - labelW * 0.5;
    const pillY = bracketY - pillH * 0.5;
    ctx.fillStyle = bgCanvas;
    ctx.beginPath();
    ctx.roundRect(pillX, pillY, labelW, pillH, 3);
    ctx.fill();
    ctx.strokeStyle = pulseCol;
    ctx.lineWidth = 1;
    ctx.stroke();
    ctx.fillStyle = textPrimary;
    ctx.textAlign = "center";
    ctx.fillText(label, midX, pillY + 10);
    ctx.textAlign = "left";
  }
  ctx.restore();
}

/** One line of decoded frames, below the wires they were decoded from. */
function drawDecoderRow(
  ctx: CanvasRenderingContext2D,
  view: WaveformView,
  row: DecoderRow
): void {
  const {
    tab,
    theme,
    palette,
    canvasWidth,
    sampleToX,
    analyzerMaxDurations,
    selectedFrameId,
  } = view;
  const { bgSurface, textPrimary, accent, errCol, warnCol, pillBg, pillBorder, hlaBg } = palette;

  const { analyzer, rowIndex } = row;
  const isHla = analyzer.kind === "js_hla";
  ctx.fillStyle = bgSurface;
  ctx.fillRect(0, row.y, canvasWidth, row.height - 1);

  const maxDur = analyzerMaxDurations.get(analyzer.id) ?? 0;
  const { startIdx, endIdx } = visibleFrameIndexRange(
    analyzer.frames,
    tab.viewport.startSample,
    tab.viewport.endSample,
    maxDur
  );

  const spi = analyzer.decoderId === "spi";
  const swd = analyzer.decoderId === "swd";
  const clocked = analyzer.decoderId === "i2c" || spi || swd || analyzer.decoderId === "onewire";
  const isCan = analyzer.decoderId === "can";
  const statusHeight = row.can?.statusHeight ?? 0;
  const bitHeight = row.bitHeight ?? row.can?.bitHeight ?? 0;
  const bodyY = row.y + statusHeight;
  const bodyHeight = row.height - statusHeight;
  const pillH = bodyHeight - bitHeight - 5.5;
  const pillTop = bodyY + (clocked ? 0 : bitHeight / 2) + 2.5;
  const chm = Math.min(5, pillH * 0.35);

  // Two-pass / coalesced draw: render standard span pills first while recording their
  // pixel bounds, then lay out point-event markers (I2C S / Sr / P) with 3-tier zoom LOD:
  // full non-overlapping badge -> slim color-coded bar -> hidden when zoomed out.
  const spanPills: SpanPill[] = [];
  const pointEvents: PointEvent[] = [];
  let lastDenseNormalPx = -10;
  let lastDenseAlertPx = -10;

  for (let fi = startIdx; fi < endIdx; fi++) {
    const f = analyzer.frames[fi];
    if (f.row !== rowIndex) continue;
    if (f.endSample < tab.viewport.startSample || f.startSample > tab.viewport.endSample) {
      continue;
    }

    // Use the unclipped word span so panning and fetching a trace on demand
    // never change the layout. Bits occupy the reserved space only when legible.
    const rawX1 = sampleToX(f.startSample);
    const rawX2 = sampleToX(f.endSample);
    const x1 = Math.max(-2, rawX1);
    const x2 = Math.min(canvasWidth + 2, rawX2);
    const pw = x2 - x1;
    const i2cBits = f.fields.first_byte_ack === true ? 18 : 9;
    const swdBits = f.frameType === "data" ? 32 : f.frameType === "ack" ? 3 : 8;
    const wordBits = f.fields.bits ?? f.fields.word_size ?? (spi ? 8 : swd ? swdBits : i2cBits);
    const overview = clocked && bitHeight > 0 && rowIndex === 0 && typeof wordBits === "number" &&
      (!f.fields.clock_trace || rawX2 - rawX1 < (spi ? 9 : 5) * Math.max(1, wordBits - 1));
    const narrow = spi && pw < 36;
    // Introduce bevels gradually so zooming in never reduces the label space.
    const c = spi ? Math.min(chm, Math.max(0, pw - 36) / 3) : Math.min(chm, pw * (isCan ? 0.08 : 0.28));
    const innerW = Math.max(0, pw - c * 2 - 2);
    let spiLabels: string[] = [];
    if (spi && innerW >= 6) {
      ctx.font = pw < 16 ? "500 9px 'JetBrains Mono', monospace" : "500 10px 'JetBrains Mono', monospace";
      spiLabels = fitSpiLabel(f, analyzer.radix, label => ctx.measureText(label).width <= innerW, overview && bitHeight > 0);
    }
    const center = overview ? bodyY + (bodyHeight - 1) / 2 : pillTop + pillH / 2;
    const bar = narrow && !spiLabels.length;
    const height = bar ? 9 : spiLabels.length === 2 ? 32 : pillH;
    const top = center - height / 2;
    if (isPointEventFrame(f)) {
      pointEvents.push({
        frame: f,
        prevPillIdx: spanPills.length - 1,
        nextPillIdx: spanPills.length,
      });
      continue;
    }

    spanPills.push({ x1: rawX1, x2: rawX2, width: Math.max(0, rawX2 - rawX1) });

    if (pw < 1.5) {
      // Pixel-coalesce ultra-dense zoomed-out frames so 50k+ frames render at 60fps
      const pxCol = Math.floor(x1);
      const isAlert = f.severity === "warning" || f.severity === "error";
      if (isAlert) {
        if (pxCol - lastDenseAlertPx < 2) continue;
        lastDenseAlertPx = pxCol;
        ctx.fillStyle = f.severity === "error" ? errCol : warnCol;
        ctx.fillRect(x1, top, 1.8, height);
      } else {
        if (pxCol - lastDenseNormalPx < 2) continue;
        lastDenseNormalPx = pxCol;
        ctx.fillStyle = row.groupColor ? resolveSignalColorForTheme(row.groupColor, theme) : accent;
        ctx.fillRect(x1, top, 1.5, height);
      }
      continue;
    }

    const isSelected = f.id === selectedFrameId;
    if (analyzer.decoderId === "uart" && f.fields.uart_trace &&
        drawUartTrace(ctx, view, row, f, analyzer.radix, bitHeight)) continue;
    const canTrace = f.fields.can_trace !== undefined ? parseCanTrace(f.fields) : null;
    const drewTrace = canTrace && drawCanTraceFrame({
      ctx,
      frame: f,
      trace: canTrace,
      radix: analyzer.radix,
      theme,
      palette,
      rowY: bodyY,
      rowHeight: bodyHeight,
      bitHeight,
      canvasWidth,
      viewportStart: tab.viewport.startSample,
      viewportEnd: tab.viewport.endSample,
      sampleToX,
      isSelected,
    });
    if (statusHeight || (isCan && analyzer.showCanStatusRow === false)) {
      const statusY = statusHeight ? row.y : row.y + row.height - 3;
      drawCanStatus(ctx, f, theme, Math.max(0, x1), Math.min(canvasWidth, x2), statusY, statusHeight);
    }
    if (drewTrace) continue;

    const showBits = clocked && !overview && bitHeight && f.fields.clock_trace;
    const isDataNack = f.frameType === "data" && f.fields.ack === false && f.fields.rw !== "read";
    let fill = pillBg;
    let stroke = row.groupColor ? resolveSignalColorForTheme(row.groupColor, theme) : pillBorder;
    const textCol = textPrimary;

    if (isHla) {
      fill = hlaBg;
      stroke = accent;
    }
    if (clocked && f.severity === "info") stroke = accent;
    if (f.severity === "warning" || (isDataNack && f.severity !== "error")) {
      fill = theme === "dark" ? "rgba(229, 160, 13, 0.16)" : "rgba(180, 83, 9, 0.12)";
      stroke = warnCol;
    } else if (f.severity === "error") {
      fill = theme === "dark" ? "rgba(220, 74, 74, 0.2)" : "rgba(220, 38, 38, 0.12)";
      stroke = errCol;
    }

    ctx.beginPath();
    if (narrow) {
      ctx.roundRect(x1, top, pw, height, Math.min(3, pw / 2));
      if (bar) fill = stroke;
    } else {
      ctx.moveTo(x1 + c, top);
      ctx.lineTo(x2 - c, top);
      ctx.lineTo(x2, center);
      ctx.lineTo(x2 - c, top + height);
      ctx.lineTo(x1 + c, top + height);
      ctx.lineTo(x1, center);
      ctx.closePath();
    }

    ctx.fillStyle = fill;
    ctx.fill();
    ctx.strokeStyle = isSelected ? textPrimary : stroke;
    ctx.lineWidth = isSelected ? 1.8 : 1.1;
    ctx.stroke();

    if (spi) {
      ctx.fillStyle = textCol;
      ctx.textAlign = "center";
      for (const [i, label] of spiLabels.entries()) {
        const offset = spiLabels.length === 2 ? (i === 0 ? -7 : 7) : 0;
        ctx.fillText(label, (x1 + x2) / 2, center + offset + 3.5);
      }
      ctx.textAlign = "left";
    } else if (innerW >= 9) {
      const full = formatFrameByRadix(f, analyzer.radix);
      ctx.font = `${isHla ? "600" : "500"} 10px 'JetBrains Mono', monospace`;
      ctx.fillStyle = textCol;

      let textToDraw = full;
      if (isCan) {
        textToDraw = fitCanSummary(full, (label) => ctx.measureText(label).width <= innerW);
      } else if (analyzer.decoderId === "uart" && f.severity !== "normal") {
        const short = f.frameType === "break" ? "BREAK" : f.frameType === "truncated_frame"
          ? "CUT" : f.frameType === "parity_error" ? "PAR" : f.frameType === "framing_error" ? "STOP" : "!";
        const hex = typeof f.fields.hex === "string" ? " " + f.fields.hex : "";
        textToDraw = [short + hex, short, "!"].find(s => ctx.measureText(s).width <= innerW) ?? "";
      } else if (ctx.measureText(textToDraw).width > innerW) {
        // Try compact domain-aware label before falling back to ellipsis
        const compact = full
          .replace(/^'(.)'$/, "$1")
          .replace(/^W25Q Flash:\s*/i, "")
          .replace(/\s+ACK$/i, "✓")
          .replace(/\s+NACK$/i, (f.frameType === "data" && f.fields.rw === "read") || f.fields.special ? " N" : "!")
          .replace(/^0x([0-9A-F]{2})\s+/i, "$1 ");
        textToDraw = compact;
        if (ctx.measureText(textToDraw).width > innerW) {
          let end = textToDraw.length;
          while (end > 1 && ctx.measureText(textToDraw.slice(0, end) + "…").width > innerW) {
            end--;
          }
          textToDraw = end > 1 ? textToDraw.slice(0, end) + "…" : textToDraw.slice(0, 1);
        }
      }

      ctx.save();
      ctx.beginPath();
      ctx.rect(x1 + c + 1, top, innerW, pillH);
      ctx.clip();
      ctx.textAlign = "center";
      if (textToDraw) ctx.fillText(textToDraw, (x1 + x2) / 2, center + 3.5);
      ctx.restore();
      ctx.textAlign = "left";
    }

    if (showBits) drawClockTrace(ctx, view, f, top + pillH);
    if (clocked && (f.severity === "warning" || f.severity === "error") && (f.fields.issues || f.frameType === "transaction")) {
      ctx.fillStyle = f.severity === "error" ? errCol : warnCol;
      ctx.fillRect(x1 + c, top, pw - 2 * c, 2);
    }
    if (canTrace) {
      drawCanSummaryErrorTicks(
        ctx,
        f,
        canTrace,
        bodyY + bitHeight / 2,
        bodyHeight - bitHeight,
        canvasWidth,
        tab.viewport.startSample,
        tab.viewport.endSample,
        sampleToX,
        errCol
      );
    }
  }

  drawPointEvents(ctx, view, spanPills, pointEvents, pillTop, pillH);
}

function drawPointEvents(
  ctx: CanvasRenderingContext2D,
  view: WaveformView,
  spanPills: SpanPill[],
  pointEvents: PointEvent[],
  pillTop: number,
  pillH: number
): void {
  const { theme, palette, canvasWidth, sampleToX, selectedFrameId } = view;
  const { textPrimary } = palette;

  const midY = pillTop + pillH / 2;

  // Draw point-event markers (I2C START `S`, REPEATED START `Sr`, STOP `P`)
  // using 3-tier LOD: full non-overlapping badge -> slim color-coded bar -> hidden.
  if (pointEvents.length === 0) return;
  let lastMarkerRightX = -Infinity;
  ctx.font = "700 10px 'JetBrains Mono', monospace";

  for (let pi = 0; pi < pointEvents.length; pi++) {
    const { frame: f, prevPillIdx, nextPillIdx } = pointEvents[pi];
    const centerX = sampleToX((f.startSample + f.endSample) * 0.5);
    if (centerX < -18 || centerX > canvasWidth + 18) continue;

    const prevPill = prevPillIdx >= 0 ? spanPills[prevPillIdx] : null;
    const nextPill = nextPillIdx < spanPills.length ? spanPills[nextPillIdx] : null;
    const adjWidths: number[] = [];
    if (prevPill) adjWidths.push(prevPill.width);
    if (nextPill) adjWidths.push(nextPill.width);
    // Prefer the tighter adjacent pill width so badges scale cleanly with the nearest byte pill
    const adjacentPillWidthPx = adjWidths.length > 0 ? Math.min(...adjWidths) : null;

    const nextCenterX =
      pi + 1 < pointEvents.length
        ? sampleToX(
            (pointEvents[pi + 1].frame.startSample + pointEvents[pi + 1].frame.endSample) *
              0.5
          )
        : Infinity;

    const isSelected = f.id === selectedFrameId;
    const layout = layoutPointEventMarker({
      centerX,
      label: f.label,
      frameType: f.frameType,
      prevPillRightX: prevPill ? prevPill.x2 : null,
      nextPillLeftX: nextPill ? nextPill.x1 : null,
      adjacentPillWidthPx,
      lastMarkerRightX,
      nextEventCenterX: nextCenterX,
      isSelected,
    });

    if (layout.mode === "hidden") continue;

    const isStop = f.frameType === "stop";
    const isRepStart = f.frameType === "repeated_start";
    const strokeCol = isStop
      ? theme === "dark" ? "#fb7185" : "#e11d48"
      : isRepStart
        ? theme === "dark" ? "#38bdf8" : "#0284c7"
        : theme === "dark" ? "#34d399" : "#059669";
    const fillCol = isStop
      ? theme === "dark" ? "#2e1a1e" : "#ffe4e6"
      : isRepStart
        ? theme === "dark" ? "#192630" : "#e0f2fe"
        : theme === "dark" ? "#172923" : "#d1fae5";

    if (layout.mode === "slim") {
      // Intermediate zoom: crisp slim color-coded rounded marker bar in the seam
      ctx.beginPath();
      ctx.roundRect(layout.x1, pillTop + 1, layout.width, pillH - 2, 1.5);
      ctx.fillStyle = strokeCol;
      ctx.fill();
      if (isSelected) {
        ctx.strokeStyle = textPrimary;
        ctx.lineWidth = 1.2;
        ctx.stroke();
      }
      lastMarkerRightX = layout.x2;
      continue;
    }

    // Zoomed in: full readable pill badge positioned strictly outside adjacent pills
    ctx.beginPath();
    ctx.roundRect(layout.x1, pillTop, layout.width, pillH, 2);
    ctx.fillStyle = fillCol;
    ctx.fill();
    ctx.strokeStyle = isSelected ? textPrimary : strokeCol;
    ctx.lineWidth = isSelected ? 1.8 : 1.25;
    ctx.stroke();

    ctx.fillStyle = strokeCol;
    ctx.textAlign = "center";
    ctx.fillText(f.label, layout.centerX, midY + 3.5);
    ctx.textAlign = "left";
    lastMarkerRightX = layout.x2;
  }
}

/** Trigger, markers and cursors. */
function drawLinesOnTop(
  ctx: CanvasRenderingContext2D,
  view: WaveformView
): void {
  const { tab, theme, palette, canvasWidth, totalHeight, sampleToX, rows } = view;
  const { bgCanvas, trigCol, curACol, curBCol } = palette;

  // Trigger vertical dashed line
  if (tab.triggerSample !== null) {
    const tx = sampleToX(tab.triggerSample);
    if (tx >= 0 && tx <= canvasWidth) {
      const txAligned = Math.round(tx) + 0.5;
      ctx.save();
      ctx.strokeStyle = trigCol;
      ctx.lineWidth = 1.25;
      ctx.setLineDash([5, 4]);
      ctx.beginPath();
      ctx.moveTo(txAligned, 0);
      ctx.lineTo(txAligned, totalHeight);
      ctx.stroke();
      ctx.restore();
    }
  }

  // Persistent markers M1 / M2 vertical lines
  for (const m of tab.markers) {
    const mx = sampleToX(m.sample);
    if (mx < 0 || mx > canvasWidth) continue;
    const mxAligned = Math.round(mx) + 0.5;
    ctx.save();
    ctx.strokeStyle = resolveSignalColorForTheme(m.color, theme);
    ctx.lineWidth = 1.2;
    ctx.setLineDash([3, 3]);
    ctx.beginPath();
    ctx.moveTo(mxAligned, 0);
    ctx.lineTo(mxAligned, totalHeight);
    ctx.stroke();
    ctx.restore();
  }

  // Dual A / B Non-Trace-Hue Cursors with edge-snap dots
  if (tab.cursorsEnabled) {
    const drawCursor = (
      binding: CaptureTab["cursorA"],
      color: string
    ) => {
      const cx = sampleToX(binding.sample);
      if (cx < -2 || cx > canvasWidth + 2) return;
      ctx.strokeStyle = color;
      ctx.lineWidth = 1.5;
      ctx.beginPath();
      ctx.moveTo(Math.round(cx) + 0.5, 0);
      ctx.lineTo(Math.round(cx) + 0.5, totalHeight);
      ctx.stroke();

      // Highlight snapped edge target ring
      if (binding.snappedChannel !== undefined) {
        const r = rows.find(
          (rr) => rr.kind === "channel" && rr.channel.index === binding.snappedChannel
        );
        if (r) {
          const cy = r.y + r.height / 2;
          ctx.fillStyle = color;
          ctx.beginPath();
          ctx.arc(cx, cy, 3.8, 0, Math.PI * 2);
          ctx.fill();
          ctx.strokeStyle = bgCanvas;
          ctx.lineWidth = 1.2;
          ctx.stroke();
        }
      }
    };
    drawCursor(tab.cursorA, curACol);
    drawCursor(tab.cursorB, curBCol);
  }
}
