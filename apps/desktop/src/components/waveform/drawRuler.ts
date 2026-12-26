import { formatRulerTick, type CaptureTab, type ThemeMode } from "../../types/studio";
import { resolveSignalColorForTheme } from "../../utils/themeColors";
import { timeGrid } from "./canvas";
import type { WaveformPalette } from "./palette";

export const RULER_HEIGHT = 44;
/** Markers and cursors are above this line, the time axis below. */
const LANE_SPLIT_Y = 20;

/** Where the label of a marker ended up. */
export interface DrawnMarker {
  id: string;
  x1: number;
  x2: number;
}

interface RulerView {
  tab: CaptureTab;
  theme: ThemeMode;
  palette: WaveformPalette;
  canvasWidth: number;
  sampleToX: (sample: number) => number;
}

/** Draw the time ruler. Returns the marker labels, for finding the one under the pointer. */
export function drawRuler(
  ctx: CanvasRenderingContext2D,
  { tab, theme, palette, canvasWidth, sampleToX }: RulerView
): DrawnMarker[] {
  const { bgSurface: bg, bgPanel, rowDiv, tickCol, textMuted, trigCol, curACol, curBCol } = palette;

  // Top annotation lane background + bottom timebase axis background
  ctx.fillStyle = bgPanel;
  ctx.fillRect(0, 0, canvasWidth, LANE_SPLIT_Y);
  ctx.fillStyle = bg;
  ctx.fillRect(0, LANE_SPLIT_Y, canvasWidth, RULER_HEIGHT - LANE_SPLIT_Y);

  // Subtle divider separating marker/cursor lane from timebase axis
  ctx.strokeStyle = rowDiv;
  ctx.lineWidth = 1;
  ctx.beginPath();
  ctx.moveTo(0, LANE_SPLIT_Y + 0.5);
  ctx.lineTo(canvasWidth, LANE_SPLIT_Y + 0.5);
  ctx.stroke();

  // Choose clean engineering tick step
  const { stepSec, stepSamples, firstTick } = timeGrid(tab, canvasWidth);

  ctx.font = "500 10px 'JetBrains Mono', monospace";
  ctx.fillStyle = textMuted;
  ctx.strokeStyle = tickCol;
  ctx.lineWidth = 1;

  for (let s = firstTick; s <= tab.viewport.endSample + stepSamples; s += stepSamples) {
    const x = Math.round(sampleToX(s)) + 0.5;
    if (x < -40 || x > canvasWidth + 40) continue;
    ctx.beginPath();
    ctx.moveTo(x, RULER_HEIGHT - 9);
    ctx.lineTo(x, RULER_HEIGHT);
    ctx.stroke();

    // Minor sub-ticks
    for (let m = 1; m < 5; m++) {
      const mx = Math.round(sampleToX(s + (stepSamples * m) / 5)) + 0.5;
      if (mx >= 0 && mx <= canvasWidth) {
        ctx.beginPath();
        ctx.moveTo(mx, RULER_HEIGHT - 4.5);
        ctx.lineTo(mx, RULER_HEIGHT);
        ctx.stroke();
      }
    }

    ctx.fillText(
      formatRulerTick(s, tab.recordedSampleRate, tab.triggerSample, stepSec),
      x + 4,
      RULER_HEIGHT - 10
    );
  }

  // Trigger T badge in top annotation lane + subtle stem to bottom edge
  if (tab.triggerSample !== null) {
    const tx = sampleToX(tab.triggerSample);
    if (tx >= -10 && tx <= canvasWidth + 10) {
      ctx.save();
      ctx.strokeStyle = trigCol;
      ctx.globalAlpha = 0.5;
      ctx.lineWidth = 1;
      ctx.beginPath();
      ctx.moveTo(Math.round(tx) + 0.5, 16);
      ctx.lineTo(Math.round(tx) + 0.5, RULER_HEIGHT);
      ctx.stroke();
      ctx.restore();

      ctx.fillStyle = trigCol;
      ctx.beginPath();
      ctx.roundRect(tx - 7, 3, 14, 14, 2);
      ctx.fill();
      ctx.fillStyle = "#141416";
      ctx.font = "700 9.5px 'JetBrains Mono', monospace";
      ctx.textAlign = "center";
      ctx.fillText("T", tx, 13.5);
      ctx.textAlign = "left";
    }
  }

  // Persistent M1/M2 markers in top annotation lane + subtle stem
  const drawnMarkers: DrawnMarker[] = [];
  for (const m of tab.markers) {
    const mx = sampleToX(m.sample);
    if (mx < -14 || mx > canvasWidth + 14) continue;
    ctx.save();
    ctx.strokeStyle = resolveSignalColorForTheme(m.color, theme);
    ctx.globalAlpha = 0.45;
    ctx.lineWidth = 1;
    ctx.beginPath();
    ctx.moveTo(Math.round(mx) + 0.5, 16);
    ctx.lineTo(Math.round(mx) + 0.5, RULER_HEIGHT);
    ctx.stroke();
    ctx.restore();

    ctx.fillStyle = resolveSignalColorForTheme(m.color, theme);
    ctx.font = "700 9px 'JetBrains Mono', monospace";
    const pillW = Math.max(22, Math.ceil(ctx.measureText(m.label).width) + 10);
    drawnMarkers.push({ id: m.id, x1: mx - pillW / 2, x2: mx + pillW / 2 });
    ctx.beginPath();
    ctx.roundRect(mx - pillW / 2, 3, pillW, 14, 2);
    ctx.fill();
    ctx.fillStyle = "#ffffff";
    ctx.textAlign = "center";
    ctx.fillText(m.label, mx, 13);
    ctx.textAlign = "left";
  }

  // Cursor A & B ruler tags in top annotation lane + crisp pointer stem down to waveform
  if (tab.cursorsEnabled) {
    const axRaw = sampleToX(tab.cursorA.sample);
    const bxRaw = sampleToX(tab.cursorB.sample);
    const near = Math.abs(axRaw - bxRaw) < 16;
    const drawTag = (sample: number, label: string, color: string, tagOffset = 0) => {
      const cx = sampleToX(sample);
      if (cx < -10 || cx > canvasWidth + 10) return;
      const tagCx = cx + tagOffset;
      ctx.save();
      ctx.strokeStyle = color;
      ctx.globalAlpha = 0.65;
      ctx.lineWidth = 1.2;
      ctx.beginPath();
      ctx.moveTo(Math.round(cx) + 0.5, 16);
      ctx.lineTo(Math.round(cx) + 0.5, RULER_HEIGHT);
      ctx.stroke();
      ctx.restore();

      ctx.fillStyle = color;
      ctx.beginPath();
      ctx.roundRect(tagCx - 7, 3, 14, 14, 2);
      ctx.fill();
      ctx.fillStyle = "#141416";
      ctx.font = "700 9.5px 'JetBrains Mono', monospace";
      ctx.textAlign = "center";
      ctx.fillText(label, tagCx, 13.5);
      ctx.textAlign = "left";
    };
    // When A and B nearly coincide, offset their tags apart so both stay visible/clickable.
    drawTag(tab.cursorA.sample, "A", curACol, near ? -14 : 0);
    drawTag(tab.cursorB.sample, "B", curBCol, near ? 14 : 0);
  }
  return drawnMarkers;
}
