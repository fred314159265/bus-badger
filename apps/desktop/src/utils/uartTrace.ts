import type { AnalyzerInstance, DecodedFrame } from "../types/studio";

export interface UartBit {
  name: string;
  value: 0 | 1;
  sample: number;
  start_sample: number;
  end_sample: number;
  expected?: 0 | 1;
  issue?: string;
}

/** Saved sessions and script results may contain arbitrary JSON. */
export function uartBits(frame: DecodedFrame): UartBit[] {
  const trace = frame.fields.uart_trace as { bits?: unknown } | undefined;
  const bits = trace?.bits;
  if (!Array.isArray(bits) || bits.length > 13) return [];
  let start = frame.startSample;
  for (const b of bits) {
    if (!b || typeof b.name !== "string" || ![0, 1].includes(b.value)
      || !Number.isSafeInteger(b.sample) || !Number.isSafeInteger(b.end_sample)
      || b.start_sample !== start || b.sample < start || b.sample >= b.end_sample
      || b.end_sample > frame.endSample || (b.issue != null && typeof b.issue !== "string")
      || (b.expected != null && ![0, 1].includes(b.expected))) return [];
    start = b.end_sample;
  }
  return bits;
}

export function uartSettings(a: AnalyzerInstance): string {
  const { data_bits = 8, parity = "none", stop_bits = 1, baud, baud_rate, auto_baud } = a.options;
  const detected = auto_baud ? a.frames.find(f => typeof f.fields.baud_confidence === "number")?.fields : undefined;
  const rate = auto_baud ? (detected ? "Auto " + detected.baud + (detected.baud_ambiguous ? " ?" : "") : "Auto") : baud ?? baud_rate ?? 115200;
  return `${rate} ${data_bits}${String(parity)[0]?.toUpperCase()}${stop_bits}`;
}
