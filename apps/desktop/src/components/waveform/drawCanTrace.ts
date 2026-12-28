import type { DecodedFrame, RadixFormat, ThemeMode } from "../../types/studio";
import {
  classifyCanField,
  formatCanFieldValue,
  type CanFieldCategory,
  type CanTrace,
  type CanTraceField,
} from "../../utils/canTrace";
import type { WaveformPalette } from "./palette";
import {
  bitSpacing, canStatus, fieldsFit, lowerBoundSample, MARKER_HEIGHT, MARKER_SPACING, VALUE_SPACING, VALUE_HEIGHT,
} from "./canLayout";

interface CanFieldStyle {
  fill: string;
  stroke: string;
  text: string;
}

function getFieldStyle(
  category: CanFieldCategory,
  field: CanTraceField,
  theme: ThemeMode,
  palette: WaveformPalette
): CanFieldStyle {
  const dark = theme === "dark";
  if (category === "error") {
    return {
      fill: dark ? "rgba(220, 74, 74, 0.28)" : "rgba(220, 38, 38, 0.16)",
      stroke: palette.errCol,
      text: palette.textPrimary,
    };
  }
  if (category === "ack") {
    const isNack = field.value === 1;
    if (isNack) {
      return {
        fill: dark ? "rgba(229, 160, 13, 0.24)" : "rgba(180, 83, 9, 0.16)",
        stroke: palette.warnCol,
        text: palette.textPrimary,
      };
    }
    return {
      fill: dark ? "rgba(34, 197, 94, 0.18)" : "rgba(21, 128, 61, 0.12)",
      stroke: dark ? "#4ade80" : "#15803d",
      text: palette.textPrimary,
    };
  }
  if (category === "arbitration") {
    return {
      fill: dark ? "rgba(56, 189, 248, 0.16)" : "rgba(2, 132, 199, 0.11)",
      stroke: dark ? "#38bdf8" : "#0284c7",
      text: palette.textPrimary,
    };
  }
  if (category === "control") {
    return {
      fill: dark ? "rgba(167, 139, 250, 0.16)" : "rgba(124, 58, 237, 0.10)",
      stroke: dark ? "#a78bfa" : "#7c3aed",
      text: palette.textPrimary,
    };
  }
  if (category === "integrity") {
    return {
      fill: dark ? "rgba(251, 191, 36, 0.15)" : "rgba(180, 83, 9, 0.10)",
      stroke: dark ? "#f59e0b" : "#b45309",
      text: palette.textPrimary,
    };
  }
  if (category === "data") {
    const idx = Number.parseInt(field.name.slice(1), 10);
    const odd = Number.isFinite(idx) && idx % 2 === 1;
    return {
      fill: dark
        ? odd
          ? "rgba(20, 184, 166, 0.18)"
          : "rgba(20, 184, 166, 0.11)"
        : odd
          ? "rgba(13, 148, 136, 0.15)"
          : "rgba(13, 148, 136, 0.08)",
      stroke: palette.accent,
      text: palette.textPrimary,
    };
  }
  // framing (SOF, EOF, delimiters)
  return {
    fill: palette.pillBg,
    stroke: palette.pillBorder,
    text: palette.textPrimary,
  };
}

function fieldLabelCandidates(
  field: CanTraceField,
  radix: RadixFormat,
  frameFields: Record<string, unknown>
): string[] {
  const valText = formatCanFieldValue(field, radix, frameFields);
  if (field.name === "ID") {
    return valText ? [`ID ${valText}`, valText, "ID", "I"] : ["ID", "I"];
  }
  if (field.name === "ID_EXT") {
    return valText ? [`EXT ${valText}`, valText, "EXT", "E"] : ["EXT", "E"];
  }
  if (/^D\d+$/.test(field.name)) {
    if (!valText) return [field.name];
    const labels = [`${field.name} ${valText}`, valText];
    if (radix === "hex") labels.push(valText.replace(/^0x/, ""));
    return [...labels, field.name];
  }
  if (field.name === "CRC") {
    return valText ? [`CRC ${valText}`, valText, "CRC", "C"] : ["CRC", "C"];
  }
  if (field.name === "DLC" || field.name === "SBC") {
    return valText ? [`${field.name} ${valText}`, field.name, valText] : [field.name, field.name[0]];
  }
  if (field.name === "ESI" && field.value === 1) return ["ESI=1", "ESI", "E"];
  if (field.name === "ACK") {
    const isNack = field.value === 1;
    return isNack ? ["NACK", "N"] : ["ACK", "A"];
  }
  if (field.name === "CRC delimiter") {
    return ["CRC delim", "CRCd", "d"];
  }
  if (field.name === "ACK delimiter") {
    return ["ACK delim", "ACKd", "d"];
  }
  if (field.name === "Parity") {
    return valText ? [`Par ${valText}`, "Par", "P"] : ["Par", "P"];
  }
  if (field.name.length <= 3) {
    return [field.name, field.name[0]];
  }
  return [field.name, field.name.slice(0, 3), field.name[0]];
}

function collectErrorSamples(frame: DecodedFrame, trace: CanTrace): number[] {
  const seen = new Set<number>();
  for (const field of trace.fields) {
    if (typeof field.error_sample === "number" && Number.isFinite(field.error_sample)) {
      seen.add(field.error_sample);
    }
  }
  const topErr = frame.fields.error_sample;
  if (typeof topErr === "number" && Number.isFinite(topErr)) {
    seen.add(topErr);
  }
  return [...seen];
}

function drawErrorSampleMarker(
  ctx: CanvasRenderingContext2D,
  x: number,
  rowY: number,
  rowH: number,
  errCol: string
): void {
  const alignedX = Math.round(x) + 0.5;
  const cy = rowY + rowH * 0.5;
  ctx.save();
  ctx.strokeStyle = errCol;
  ctx.lineWidth = 1.4;
  ctx.beginPath();
  ctx.moveTo(alignedX, rowY + 1);
  ctx.lineTo(alignedX, rowY + rowH - 1);
  ctx.stroke();

  const r = 3.2;
  ctx.lineWidth = 1.6;
  ctx.beginPath();
  ctx.moveTo(x - r, cy - r);
  ctx.lineTo(x + r, cy + r);
  ctx.moveTo(x + r, cy - r);
  ctx.lineTo(x - r, cy + r);
  ctx.stroke();
  ctx.restore();
}

/** Anchor the reason to the visible portion even while panning within a long frame. */
export function drawCanStatus(
  ctx: CanvasRenderingContext2D, frame: DecodedFrame, theme: ThemeMode,
  left: number, right: number, y: number, height: number
): void {
  const status = canStatus(frame);
  if (!status || right <= left) return;
  const dark = theme === "dark";
  const color = status.tone === "error" ? (dark ? "#ff8888" : "#b91c1c")
    : status.tone === "warning" ? (dark ? "#fbbf24" : "#92400e")
    : (dark ? "#7dd3fc" : "#0369a1");
  const width = right - left;
  ctx.save();
  ctx.fillStyle = color;
  if (!height) {
    // Keep faults visible when the user hides the separate label row.
    ctx.fillRect(left, y, width, 2);
    ctx.restore();
    return;
  }
  ctx.globalAlpha = 0.14;
  ctx.fillRect(left, y, width, height);
  ctx.globalAlpha = 1;
  ctx.fillRect(left, y, Math.min(3, width), height);
  ctx.font = "600 11px 'JetBrains Mono', monospace";
  ctx.textAlign = "center";
  const fallback = status.tone === "info" ? "i" : "!";
  const labels = [status.label, status.short, fallback];
  if (frame.fields.esi === true && status.tone !== "info") {
    labels.unshift(status.label + " · ESI=1");
  }
  const label = labels.find((s) => ctx.measureText(s).width <= width - 6);
  if (label) ctx.fillText(label, (left + right) / 2 + 1, y + 11);
  ctx.restore();
}

export interface DrawCanTraceOptions {
  ctx: CanvasRenderingContext2D;
  frame: DecodedFrame;
  trace: CanTrace;
  radix: RadixFormat;
  theme: ThemeMode;
  palette: WaveformPalette;
  rowY: number;
  rowHeight: number;
  bitHeight: number;
  canvasWidth: number;
  viewportStart: number;
  viewportEnd: number;
  sampleToX: (sample: number) => number;
  isSelected: boolean;
}

/**
 * Draw zoom-adaptive CAN field bands and deep sample/stuff/phase/error markers.
 * Returns `true` when field-band mode was drawn, or `false` when the frame is too
 * narrow on screen and should fall back to the standard summary pill.
 */
export function drawCanTraceFrame(opts: DrawCanTraceOptions): boolean {
  const {
    ctx,
    frame,
    trace,
    radix,
    theme,
    palette,
    rowY: laneY,
    rowHeight: laneHeight,
    bitHeight: reservedBits,
    canvasWidth,
    viewportStart,
    viewportEnd,
    sampleToX,
    isSelected,
  } = opts;

  if (trace.fields.length === 0) return false;

  const rawFrameX1 = sampleToX(frame.startSample);
  const rawFrameX2 = sampleToX(frame.endSample);
  const framePx = rawFrameX2 - rawFrameX1;
  if (!fieldsFit(trace, framePx, sampleToX)) {
    return false;
  }

  const dark = theme === "dark";
  const bits = trace.bits;
  const bitStartIdx = bits ? Math.max(0, lowerBoundSample(bits.samples, viewportStart) - 1) : 0;
  const bitEndIdx = bits ? Math.min(bits.samples.length, lowerBoundSample(bits.samples, viewportEnd) + 2) : 0;
  const spacingAt = (i: number) => bits ? bitSpacing(bits.samples, i, sampleToX, framePx) : 0;
  // Centre the painted content and selection outline in the fixed lane.
  // A marker-only view shouldn't leave an empty line inside the outline.
  let bitHeight = 0;
  if (bits && reservedBits) {
    for (let i = bitStartIdx; i < bitEndIdx; i++) {
      const sample = bits.samples[i];
      if (sample < viewportStart || sample > viewportEnd) continue;
      const spacing = spacingAt(i);
      if (spacing >= VALUE_SPACING) {
        bitHeight = VALUE_HEIGHT;
        break;
      }
      if (spacing >= MARKER_SPACING) bitHeight = MARKER_HEIGHT;
    }
  }
  const rowHeight = laneHeight - reservedBits + bitHeight;
  const rowY = laneY + (laneHeight - rowHeight) / 2;
  const drawBits = bitHeight > 0;
  const phaseBarH = 2;
  const bandTop = rowY + 2.5;
  const bandH = rowHeight - 5.5 - bitHeight;
  const midY = bandTop + bandH * 0.5;
  const maxChamfer = Math.min(3.5, bandH * 0.3);

  // Subtle top phase strip when bit trace is active: nominal ('N') vs data ('D')
  if (drawBits && bits) {
    const nominalCol = dark ? "rgba(148, 163, 184, 0.35)" : "rgba(100, 116, 139, 0.35)";
    const dataCol = dark ? "#38bdf8" : "#0284c7";
    // A sample is not the centre of a bit. BRS and the CRC delimiter
    // change rate at their sample points, shared by the adjoining runs.
    let px1 = Math.max(0, rawFrameX1);
    let runStart = bitStartIdx;
    while (runStart < bitEndIdx) {
      const phase = bits.phases[runStart];
      let runEnd = runStart + 1;
      while (runEnd < bitEndIdx && bits.phases[runEnd] === phase) {
        runEnd++;
      }
      const boundary = runEnd === bitEndIdx ? rawFrameX2 : sampleToX(bits.samples[runEnd - 1]);
      const px2 = Math.min(canvasWidth, rawFrameX2, boundary);
      if (px2 > px1) {
        ctx.fillStyle = phase === "D" ? dataCol : nominalCol;
        ctx.fillRect(px1, rowY + 0.5, px2 - px1, phaseBarH);
      }
      px1 = Math.max(px1, px2);
      runStart = runEnd;
    }
  }

  // Draw individual CAN field bands
  ctx.font = "500 11px 'JetBrains Mono', monospace";
  for (const field of trace.fields) {
    if (field.end_sample < viewportStart || field.start_sample > viewportEnd) continue;
    const rawX1 = sampleToX(field.start_sample);
    const rawX2 = sampleToX(field.end_sample);
    const fx1 = Math.max(-2, rawX1);
    const fx2 = Math.min(canvasWidth + 2, rawX2);
    const fw = fx2 - fx1;
    if (fw <= 0) continue;

    const category = classifyCanField(field);
    const style = getFieldStyle(category, field, theme, palette);

    if (fw < 1.5) {
      ctx.fillStyle = style.stroke;
      ctx.fillRect(fx1, bandTop, Math.max(1, fw), bandH);
      continue;
    }

    // Leave enough room for three-letter flags such as BRS at ~25 px.
    const c = Math.min(maxChamfer, fw * 0.08);
    ctx.beginPath();
    ctx.moveTo(fx1 + c, bandTop);
    ctx.lineTo(fx2 - c, bandTop);
    ctx.lineTo(fx2, midY);
    ctx.lineTo(fx2 - c, bandTop + bandH);
    ctx.lineTo(fx1 + c, bandTop + bandH);
    ctx.lineTo(fx1, midY);
    ctx.closePath();

    ctx.fillStyle = style.fill;
    ctx.fill();
    ctx.strokeStyle = style.stroke;
    ctx.lineWidth = category === "error" ? 1.4 : 1;
    ctx.stroke();

    const innerW = Math.max(0, fw - c * 2 - 2);
    if (innerW >= 7) {
      const candidates = fieldLabelCandidates(field, radix, frame.fields);
      let chosen: string | null = null;
      for (const cand of candidates) {
        if (ctx.measureText(cand).width <= innerW) {
          chosen = cand;
          break;
        }
      }
      if (chosen) {
        ctx.save();
        ctx.beginPath();
        ctx.rect(fx1 + c + 1, bandTop, innerW, bandH);
        ctx.clip();
        ctx.fillStyle = style.text;
        ctx.textAlign = "center";
        ctx.fillText(chosen, (fx1 + fx2) * 0.5, midY + 3.5);
        ctx.restore();
        ctx.textAlign = "left";
      }
    }
  }

  // Selected or recovered frame envelope cue
  const fxStart = Math.max(0, rawFrameX1);
  const fxEnd = Math.min(canvasWidth, rawFrameX2);
  if (fxEnd > fxStart) {
    if (frame.fields.recovered === true) {
      ctx.save();
      ctx.strokeStyle = palette.warnCol;
      ctx.lineWidth = 1.25;
      ctx.setLineDash([4, 3]);
      ctx.beginPath();
      ctx.moveTo(fxStart, bandTop + bandH + 0.5);
      ctx.lineTo(fxEnd, bandTop + bandH + 0.5);
      ctx.stroke();
      ctx.restore();
    }
    if (isSelected) {
      ctx.save();
      ctx.strokeStyle = palette.textPrimary;
      ctx.lineWidth = 1.5;
      ctx.strokeRect(fxStart + 0.5, rowY + 1, Math.max(1, fxEnd - fxStart - 1), rowHeight - 2.5);
      ctx.restore();
    }
  }

  // Deep bit sample-point & stuff-bit markers in bottom rail
  if (drawBits && bits) {
    const markerY = bandTop + bandH + 6;
    const labelY = rowY + rowHeight - 5;
    const nomCol = dark ? "#94a3b8" : "#475569";
    const dataCol = dark ? "#38bdf8" : "#0284c7";
    const dynStuffCol = dark ? "#fbbf24" : "#d97706";
    const fixedStuffCol = dark ? "#a78bfa" : "#7c3aed";
    const recStuffCol = dark ? "#f59e0b" : "#b45309";
    ctx.save();
    ctx.font = "600 12px 'JetBrains Mono', monospace";
    ctx.textAlign = "center";

    for (let i = bitStartIdx; i < bitEndIdx; i++) {
      const sx = sampleToX(bits.samples[i]);
      if (sx < -6 || sx > canvasWidth + 6) continue;
      const bitSpacingPx = spacingAt(i);
      if (bitSpacingPx < MARKER_SPACING) continue;
      const showBitLabels = bitHeight === VALUE_HEIGHT && bitSpacingPx >= VALUE_SPACING;
      const showDetailedStuffLabels = bitSpacingPx >= 19;
      const val = bits.values[i];
      const kind = bits.kinds[i];
      const phase = bits.phases[i];
      const phaseCol = phase === "D" ? dataCol : nomCol;
      const bitCol = kind === "s" ? dynStuffCol : kind === "f" ? fixedStuffCol : kind === "r" ? recStuffCol : phaseCol;

      // Subtle vertical sample tick into the band edge when spaced comfortably
      if (bitSpacingPx >= 10) {
        ctx.strokeStyle = bitCol;
        ctx.globalAlpha = kind === "." ? 0.32 : 0.65;
        ctx.lineWidth = 1;
        ctx.beginPath();
        ctx.moveTo(Math.round(sx) + 0.5, bandTop + bandH - 1);
        ctx.lineTo(Math.round(sx) + 0.5, markerY - 2);
        ctx.stroke();
        ctx.globalAlpha = 1;
      }

      if (kind === "s") {
        // Dynamic stuff bit: filled diamond
        const r = 2.6;
        ctx.fillStyle = dynStuffCol;
        ctx.beginPath();
        ctx.moveTo(sx, markerY - r);
        ctx.lineTo(sx + r, markerY);
        ctx.lineTo(sx, markerY + r);
        ctx.lineTo(sx - r, markerY);
        ctx.closePath();
        ctx.fill();
      } else if (kind === "f") {
        // Fixed stuff bit (CAN FD CRC): square marker
        const r = 2.2;
        ctx.fillStyle = fixedStuffCol;
        ctx.fillRect(sx - r, markerY - r, r * 2, r * 2);
      } else if (kind === "r") {
        // Recovered stuff bit: hollow ringed diamond
        const r = 2.9;
        ctx.fillStyle = palette.bgSurface;
        ctx.strokeStyle = recStuffCol;
        ctx.lineWidth = 1.3;
        ctx.beginPath();
        ctx.moveTo(sx, markerY - r);
        ctx.lineTo(sx + r, markerY);
        ctx.lineTo(sx, markerY + r);
        ctx.lineTo(sx - r, markerY);
        ctx.closePath();
        ctx.fill();
        ctx.stroke();
      } else {
        // Ordinary bit: filled dot for dominant '0', hollow ring for recessive '1'
        const r = 2.0;
        ctx.beginPath();
        ctx.arc(sx, markerY, r, 0, Math.PI * 2);
        if (val === "0") {
          ctx.fillStyle = phaseCol;
          ctx.fill();
        } else {
          ctx.fillStyle = palette.bgSurface;
          ctx.fill();
          ctx.strokeStyle = phaseCol;
          ctx.lineWidth = 1.2;
          ctx.stroke();
        }
      }

      if (showBitLabels) {
        const lbl = kind === "." ? val : showDetailedStuffLabels ? kind + val : kind.toUpperCase();
        ctx.fillStyle = bitCol;
        ctx.fillText(lbl, sx, labelY);
      }
    }
    ctx.restore();
  }

  // High-visibility error sample crosshairs drawn last so they are never occluded
  const errorSamples = collectErrorSamples(frame, trace);
  for (const errSa of errorSamples) {
    if (errSa < viewportStart || errSa > viewportEnd) continue;
    const ex = sampleToX(errSa);
    if (ex < -4 || ex > canvasWidth + 4) continue;
    drawErrorSampleMarker(ctx, ex, rowY, rowHeight - bitHeight, palette.errCol);
  }

  return true;
}

/** Draw subtle error sample ticks when a detailed CAN frame is zoomed out into summary pill mode. */
export function drawCanSummaryErrorTicks(
  ctx: CanvasRenderingContext2D,
  frame: DecodedFrame,
  trace: CanTrace,
  rowY: number,
  rowHeight: number,
  canvasWidth: number,
  viewportStart: number,
  viewportEnd: number,
  sampleToX: (sample: number) => number,
  errCol: string
): void {
  const errorSamples = collectErrorSamples(frame, trace);
  for (const errSa of errorSamples) {
    if (errSa < viewportStart || errSa > viewportEnd) continue;
    const ex = sampleToX(errSa);
    if (ex < -2 || ex > canvasWidth + 2) continue;
    ctx.fillStyle = errCol;
    ctx.fillRect(Math.round(ex) - 0.5, rowY + 2, 1.8, rowHeight - 4);
  }
}
