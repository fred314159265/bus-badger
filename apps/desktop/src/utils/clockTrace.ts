import type { DecodedFrame } from "../types/studio";

export type ClockBit = { sample: number; name: string; sda?: number; mosi?: number; miso?: number; value?: number; low_samples?: number; fall?: number };
export type ClockIssue = { sample: number; kind: string; code: string; message: string };

export function clockIssueSeverity(issue: ClockIssue) {
  if (issue.kind === "integrity") return "error";
  return ["capture", "filter", "observation"].includes(issue.kind) ? "info" : "warning";
}

export function clockBits(frame: DecodedFrame): ClockBit[] {
  const bits = (frame.fields.clock_trace as { bits?: unknown } | undefined)?.bits;
  if (!Array.isArray(bits) || bits.length > 32) return [];
  // SWD phases end on the last sampled edge. Other spans are half-open.
  const end = frame.endSample + (frame.protocol.toUpperCase() === "SWD" ? 1 : 0);
  let previous = frame.startSample - 1;
  for (const b of bits) {
    if (!b || !Number.isSafeInteger(b.sample) || b.sample <= previous || b.sample >= end ||
        typeof b.name !== "string" || b.name.length > 8 ||
        ![b.value, b.sda, b.mosi, b.miso].every(value => value === undefined || value === 0 || value === 1)) return [];
    previous = b.sample;
  }
  return bits;
}

export function clockIssues(frame: DecodedFrame): ClockIssue[] {
  const raw = frame.fields.issues;
  return Array.isArray(raw) ? raw.filter(i => i && Number.isSafeInteger(i.sample) && i.sample >= 0 &&
    typeof i.kind === "string" && typeof i.code === "string" && typeof i.message === "string") : [];
}

type ClockPulse = { sample: number; level: 0 | 1 };

export function clockPulses(frame: DecodedFrame): ClockPulse[] {
  const pulses = (frame.fields.clock_trace as { pulses?: unknown } | undefined)?.pulses;
  if (!Array.isArray(pulses) || pulses.length > 64) return [];
  return pulses.filter(p => p && Number.isSafeInteger(p.sample) && p.sample >= 0 &&
    (p.level === 0 || p.level === 1));
}

export function clockData(bit: ClockBit): string {
  if (bit.value !== undefined) return String(bit.value);
  if (bit.sda !== undefined) return String(bit.sda);
  return [bit.mosi, bit.miso].filter(v => v !== undefined).join("/");
}
