import type { DecodedFrame, RadixFormat } from "../../types/studio";
import { uartBits } from "../../utils/uartTrace";
import type { WaveformView } from "./drawWaveform";
import { formatFrameByRadix } from "./frameLabels";
import type { DecoderRow } from "./rows";

/** Pick detail from the full word, so panning never changes its representation. */
export function drawUartTrace(
  ctx: CanvasRenderingContext2D, view: WaveformView, row: DecoderRow,
  frame: DecodedFrame, radix: RadixFormat, bitHeight: number
): boolean {
  const { sampleToX: x, canvasWidth, palette: p, theme } = view;
  const bits = uartBits(frame);
  if (!bits.length || x(bits[0].end_sample) - x(frame.startSample) < 11) return false;
  const top = row.y + 2;
  const height = row.height - bitHeight - 5;
  const mid = top + height / 2;
  const isData = (name: string) => /^D[0-8]$/.test(name);
  const parity = theme === "dark" ? "#c4a4ff" : "#7943bd";
  const control = theme === "dark" ? "#61c6fc" : "#0367a1";
  const selected = frame.id === view.selectedFrameId;
  const left = Math.max(0, x(frame.startSample));
  const right = Math.min(canvasWidth, x(frame.endSample));
  ctx.save();
  ctx.textAlign = "center";
  ctx.textBaseline = "middle";
  ctx.lineWidth = 1;
  ctx.font = "500 11px 'JetBrains Mono', monospace";
  for (let i = 0; i < bits.length; i++) {
    const bit = bits[i];
    const data = isData(bit.name);
    if (data && i && isData(bits[i - 1].name)) continue;
    let last = i;
    while (data && last + 1 < bits.length && isData(bits[last + 1].name)) last++;
    const a = Math.max(-2, x(bit.start_sample));
    const b = Math.min(canvasWidth + 2, x(bits[last].end_sample));
    if (b <= a) continue;
    const colour = bit.issue ? p.errCol : data ? p.accent : bit.name === "Parity" ? parity : control;
    const c = Math.min(4, (b - a) / 5);
    ctx.beginPath();
    ctx.moveTo(a, mid);
    ctx.lineTo(a + c, top);
    ctx.lineTo(b - c, top);
    ctx.lineTo(b, mid);
    ctx.lineTo(b - c, top + height);
    ctx.lineTo(a + c, top + height);
    ctx.closePath();
    ctx.fillStyle = ctx.strokeStyle = colour;
    ctx.globalAlpha = bit.issue ? 0.28 : 0.13;
    ctx.fill();
    ctx.globalAlpha = 1;
    ctx.stroke();
    const labels = data
      ? (frame.fields.value === undefined ? ["Partial"] : [formatFrameByRadix({ ...frame, frameType: "data" }, radix)])
      : [bit.name + " " + bit.value, bit.name, bit.issue ? "!" : bit.name === "Start" ? "ST" : bit.name === "Parity" ? "P" : "SP"];
    const label = labels.find((s) => ctx.measureText(s).width <= b - a - 2 * c);
    ctx.fillStyle = bit.issue ? p.errCol : p.textPrimary;
    if (label) ctx.fillText(label, (a + b) / 2, mid);
    if (bit.issue) {
      ctx.fillStyle = p.errCol;
      ctx.fillRect(x(bit.sample) - 1, top + height - 4, 2, 5);
    }
  }
  if (bitHeight) {
    const y = top + height + 5;
    for (const b of bits) {
      const px = x(b.sample);
      if (px < 0 || px >= canvasWidth) continue;
      const w = x(b.end_sample) - x(b.start_sample);
      const colour = b.issue ? p.errCol : isData(b.name) ? p.accent : b.name === "Parity" ? parity : control;
      ctx.strokeStyle = ctx.fillStyle = colour;
      ctx.beginPath();
      ctx.arc(px, y, 2, 0, 2 * Math.PI);
      if (b.value === 0) ctx.fill();
      else ctx.stroke();
      // Keep adjacent labels clear even when sampling near a bit boundary.
      if (w >= 13) {
        const label = w >= 37 && isData(b.name) ? b.name + " " + b.value : String(b.value);
        const half = ctx.measureText(label).width / 2 + 1;
        const center = Math.max(x(b.start_sample) + half, Math.min(px, x(b.end_sample) - half));
        ctx.fillText(label, center, y + 10);
      }
    }
  }
  if (selected) {
    ctx.strokeStyle = p.textPrimary;
    ctx.lineWidth = 1.5;
    ctx.strokeRect(left + 0.75, row.y + 1, Math.max(0, right - left - 1.5), row.height - 3);
  }
  if (frame.severity !== "normal") {
    ctx.fillStyle = frame.severity === "error" ? p.errCol : p.warnCol;
    ctx.fillRect(left, row.y + row.height - 3, right - left, 2);
  }
  ctx.restore();
  return true;
}
