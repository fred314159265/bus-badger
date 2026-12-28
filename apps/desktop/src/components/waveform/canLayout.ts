import type { AnalyzerInstance, DecodedFrame } from "../../types/studio";
import type { CanTrace } from "../../utils/canTrace";

export const MARKER_SPACING = 5;
export const VALUE_SPACING = 12;
export const VALUE_HEIGHT = 23;
export const MARKER_HEIGHT = 10;
const STATUS_HEIGHT = 15;
const MIN_FIELD_WIDTH = 72;

export interface CanLayout {
  bitHeight: number;
  statusHeight: number;
}

// A long FD frame can occupy the whole viewport with only a few pixels per
// byte. Use full wire spans (including stuffing), independent of pan position.
export function fieldsFit(trace: CanTrace, framePx: number, sampleToX: (sample: number) => number): boolean {
  if (framePx < MIN_FIELD_WIDTH) return false;
  let byteCount = 0;
  let bytesPx = 0;
  for (const field of trace.fields) {
    if (!/^D\d+$/.test(field.name)) continue;
    bytesPx += sampleToX(field.end_sample) - sampleToX(field.start_sample);
    byteCount++;
  }
  // Two hex digits plus bevels and padding. Remote and partial frames may have no data.
  return byteCount ? bytesPx >= byteCount * 26 : framePx >= 144;
}

export function lowerBoundSample(samples: readonly number[], target: number): number {
  let lo = 0;
  let hi = samples.length;
  while (lo < hi) {
    const mid = (lo + hi) >>> 1;
    if (samples[mid] < target) lo = mid + 1;
    else hi = mid;
  }
  return lo;
}

// Use both neighbours, including samples just outside the viewport. CAN FD
// can switch rates in the middle of the view.
export function bitSpacing(
  samples: readonly number[], i: number, sampleToX: (s: number) => number, framePx: number
): number {
  if (samples.length < 2) return framePx;
  const x = sampleToX(samples[i]);
  return Math.min(
    i > 0 ? x - sampleToX(samples[i - 1]) : Infinity,
    i + 1 < samples.length ? sampleToX(samples[i + 1]) - x : Infinity
  );
}

export type CanStatus = {
  tone: "error" | "warning" | "info";
  label: string;
  short: string;
};

export function canStatus(frame: DecodedFrame): CanStatus | null {
  const f = frame.fields;
  if (frame.severity === "error") {
    if (f.crc_ok === false) return { tone: "error", label: "! CRC ERROR", short: "! CRC" };
    if (f.fixed_stuff_ok === false) return { tone: "error", label: "! FIXED STUFF ERROR", short: "! FIXED STUFF" };
    if (f.stuff_count_parity_ok === false) return { tone: "error", label: "! STUFF COUNT PARITY", short: "! SBC PARITY" };
    if (f.stuff_count_ok === false) return { tone: "error", label: "! STUFF COUNT ERROR", short: "! STUFF COUNT" };
    switch (frame.frameType) {
      case "crc_error": return { tone: "error", label: "! CRC ERROR", short: "! CRC" };
      case "form_error": return { tone: "error", label: "! FORM ERROR", short: "! FORM" };
      case "stuff_error": return { tone: "error", label: "! STUFF ERROR", short: "! STUFF" };
      case "error_frame": return { tone: "error", label: "! ERROR FRAME", short: "! ERR" };
      default: return { tone: "error", label: "! FRAME ERROR", short: "! ERR" };
    }
  }
  if (f.recovered === true) return { tone: "warning", label: "RECOVERED", short: "REC" };
  if (f.ack === false) return { tone: "warning", label: "NO ACK", short: "NACK" };
  if (frame.frameType === "overload_frame") return { tone: "warning", label: "OVERLOAD", short: "OVL" };
  if (frame.frameType === "truncated_frame") return { tone: "warning", label: "INCOMPLETE", short: "PART" };
  if (f.supported === false) return { tone: "warning", label: "UNDECODED", short: "SKIP" };
  if (frame.severity === "warning") return { tone: "warning", label: "WARNING", short: "WARN" };
  // ESI describes the transmitter state. The frame can still be entirely valid.
  if (f.esi === true) return { tone: "info", label: "ESI=1 · ERROR PASSIVE", short: "ESI=1" };
  return null;
}

// The entire decoder shares one fixed height. Zoom, pan and the arrival of
// an on-demand trace must never move the channels below the decoder.
export function canLayout(analyzer: AnalyzerInstance): CanLayout {
  return {
    bitHeight: analyzer.options.detail === "bits" ? VALUE_HEIGHT : 0,
    statusHeight: analyzer.showCanStatusRow !== false && analyzer.frames.some(canStatus) ? STATUS_HEIGHT : 0,
  };
}
