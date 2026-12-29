import type { DecodedFrame } from "../../types/studio";
import { clockBits, clockData, clockIssues, clockIssueSeverity } from "../../utils/clockTrace";
import type { WaveformView } from "./drawWaveform";

export function drawClockTrace(ctx: CanvasRenderingContext2D, view: WaveformView, frame: DecodedFrame, top: number) {
  const bits = clockBits(frame);
  const issues = clockIssues(frame);
  const { sampleToX: x, canvasWidth, palette } = view;
  ctx.save();
  ctx.textAlign = "center";
  ctx.font = "500 11px 'JetBrains Mono', monospace";
  for (const [i, bit] of bits.entries()) {
    const px = x(bit.sample);
    if (px < 0 || px > canvasWidth) continue;
    const spacing = Math.min(i ? px - x(bits[i - 1].sample) : Infinity,
      i + 1 < bits.length ? x(bits[i + 1].sample) - px : Infinity);
    if (spacing < 5) continue;
    const ack = bit.name === "ACK" || bit.name === "NACK";
    const value = clockData(bit);
    const label = ack && spacing >= 32 ? bit.name : value;
    const flags = issues.filter(issue => issue.sample === bit.sample).map(clockIssueSeverity);
    ctx.fillStyle = flags.includes("error") ? palette.errCol : flags.includes("warning") ? palette.warnCol :
      ack || bit.name === "R/W" ? palette.textPrimary : palette.accent;
    const marker = spacing >= ctx.measureText(label).width + 4;
    ctx.beginPath();
    ctx.arc(px, top + (marker ? 4 : 10), 2, 0, Math.PI * 2);
    ctx.fill();
    if (marker) ctx.fillText(label, px, top + 18);
  }
  ctx.restore();
}
