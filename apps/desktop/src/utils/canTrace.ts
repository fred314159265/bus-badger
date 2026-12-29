import type { AnalyzerInstance, DecodedFrame, RadixFormat } from "../types/studio";
import { safeJsonStringify } from "./frameExport";

export interface CanTraceField {
  name: string;
  start_sample: number;
  end_sample: number;
  value?: number;
  issue?: string;
  error_sample?: number;
}

export interface CanTraceBits {
  samples: number[];
  values: string;
  kinds: string;
  phases: string;
}

export interface CanTrace {
  fields: CanTraceField[];
  bits?: CanTraceBits;
}

export type CanFieldCategory =
  | "framing"
  | "arbitration"
  | "control"
  | "data"
  | "integrity"
  | "ack"
  | "error";

export interface CanIssueItem {
  id: string;
  fieldName: string;
  message: string;
  startSample: number;
  endSample: number;
  focusSample: number;
  hasExactErrorSample: boolean;
  severity: "warning" | "error";
}

export interface CanBitSummary {
  total: number;
  dynamicStuff: number;
  fixedStuff: number;
  recoveredStuff: number;
  nominalBits: number;
  dataPhaseBits: number;
}

export interface CanAnalyzerBadge {
  label: string;
  tone: "neutral" | "accent" | "warn" | "error";
  title?: string;
}

const CAN_FRAME_TYPES = new Set([
  "can_frame",
  "can_fd_frame",
  "can_fd",
  "crc_error",
  "form_error",
  "stuff_error",
  "error_frame",
  "overload_frame",
  "truncated_frame",
]);

function isRecord(v: unknown): v is Record<string, unknown> {
  return typeof v === "object" && v !== null && !Array.isArray(v);
}

export function isCanFrame(frame: DecodedFrame): boolean {
  const proto = frame.protocol.toUpperCase();
  if (proto === "CAN" || proto === "CAN FD") return true;
  if (frame.fields.can_trace !== undefined || frame.fields.can_trace_omitted === true) return true;
  return proto.startsWith("CAN") && CAN_FRAME_TYPES.has(frame.frameType);
}

// Frame fields are immutable. Panning and zooming must not revalidate and
// copy hundreds of samples for each visible frame on every animation tick.
const parsedTraces = new WeakMap<object, CanTrace>();

export function parseCanTrace(fields: Record<string, unknown>): CanTrace | null {
  const raw = fields.can_trace;
  if (!isRecord(raw)) return null;
  const cached = parsedTraces.get(raw);
  if (cached) return cached;

  const parsedFields: CanTraceField[] = [];
  if (Array.isArray(raw.fields)) {
    for (const item of raw.fields) {
      if (!isRecord(item)) continue;
      if (
        typeof item.name !== "string" ||
        typeof item.start_sample !== "number" ||
        !Number.isFinite(item.start_sample) ||
        typeof item.end_sample !== "number" ||
        !Number.isFinite(item.end_sample)
      ) {
        continue;
      }
      const field: CanTraceField = {
        name: item.name,
        start_sample: item.start_sample,
        end_sample: Math.max(item.start_sample, item.end_sample),
      };
      if (typeof item.value === "number" && Number.isFinite(item.value)) {
        field.value = item.value;
      }
      if (typeof item.issue === "string" && item.issue.length > 0) {
        field.issue = item.issue;
      }
      if (typeof item.error_sample === "number" && Number.isFinite(item.error_sample)) {
        field.error_sample = item.error_sample;
      }
      parsedFields.push(field);
    }
  }

  let parsedBits: CanTraceBits | undefined;
  if (isRecord(raw.bits)) {
    const rawSamples = raw.bits.samples;
    const rawValues = raw.bits.values;
    const rawKinds = raw.bits.kinds;
    const rawPhases = raw.bits.phases;
    if (
      Array.isArray(rawSamples) &&
      typeof rawValues === "string" &&
      typeof rawKinds === "string" &&
      typeof rawPhases === "string"
    ) {
      const len = Math.min(
        rawSamples.length,
        rawValues.length,
        rawKinds.length,
        rawPhases.length
      );
      if (len > 0) {
        const samples: number[] = [];
        let valid = true;
        for (let i = 0; i < len; i++) {
          const s = rawSamples[i];
          if (typeof s !== "number" || !Number.isFinite(s)) {
            valid = false;
            break;
          }
          samples.push(s);
        }
        if (valid) {
          parsedBits = {
            samples,
            values: rawValues.slice(0, len),
            kinds: rawKinds.slice(0, len),
            phases: rawPhases.slice(0, len),
          };
        }
      }
    }
  }

  if (parsedFields.length === 0 && !parsedBits) return null;
  const trace = parsedBits ? { fields: parsedFields, bits: parsedBits } : { fields: parsedFields };
  parsedTraces.set(raw, trace);
  return trace;
}

export function classifyCanField(field: CanTraceField): CanFieldCategory {
  if (field.name === "ACK") return "ack";
  if (field.issue) return "error";
  switch (field.name) {
    case "SOF":
    case "EOF":
    case "CRC delimiter":
    case "ACK delimiter":
      return "framing";
    case "ID":
    case "ID_EXT":
    case "RTR":
    case "SRR":
    case "RRS":
    case "IDE":
      return "arbitration";
    case "FDF":
    case "r0":
    case "r1":
    case "res":
    case "BRS":
    case "ESI":
    case "DLC":
      return "control";
    case "SBC":
    case "Parity":
    case "CRC":
      return "integrity";
    default:
      if (/^D\d+$/.test(field.name)) return "data";
      return "framing";
  }
}

export function formatCanByte(value: number, radix: RadixFormat, hexPrefix = false): string {
  const b = value & 0xff;
  if (radix === "dec") return String(b);
  if (radix === "bin") return b.toString(2).padStart(8, "0");
  if (radix === "ascii") {
    if (b >= 0x20 && b <= 0x7e) return `'${String.fromCharCode(b)}'`;
    if (b === 0x0d) return "\\r";
    if (b === 0x0a) return "\\n";
    return `0x${b.toString(16).toUpperCase().padStart(2, "0")}`;
  }
  const hex = b.toString(16).toUpperCase().padStart(2, "0");
  return hexPrefix ? `0x${hex}` : hex;
}

export function formatCanPayloadBytes(bytes: readonly number[], radix: RadixFormat): string {
  return bytes.map((b) => formatCanByte(b, radix, false)).join(" ");
}

export function formatCanCrcHex(value: number, crcBits?: number): string {
  const bits = crcBits === 17 || crcBits === 21 ? crcBits : 15;
  const digits = Math.max(1, Math.ceil(bits / 4));
  return `0x${(value >>> 0).toString(16).toUpperCase().padStart(digits, "0")}`;
}

export function formatCanFieldValue(
  field: CanTraceField,
  radix: RadixFormat,
  frameFields?: Record<string, unknown>
): string | null {
  if (field.value === undefined) return null;
  const val = field.value;
  if (field.name === "ID") {
    const pad = val > 0x7ff ? 8 : 3;
    return `0x${(val >>> 0).toString(16).toUpperCase().padStart(pad, "0")}`;
  }
  if (field.name === "ID_EXT") {
    return `0x${(val >>> 0).toString(16).toUpperCase().padStart(5, "0")}`;
  }
  if (field.name === "CRC") {
    const crcBits = typeof frameFields?.crc_bits === "number" ? frameFields.crc_bits : 15;
    return formatCanCrcHex(val, crcBits);
  }
  if (/^D\d+$/.test(field.name)) {
    return formatCanByte(val, radix, true);
  }
  if (field.name === "ACK") {
    return val === 0 ? "0 (ACK)" : "1 (NACK)";
  }
  if (field.name === "EOF") {
    return `0x${(val >>> 0).toString(16).toUpperCase().padStart(2, "0")}`;
  }
  return String(val);
}

export function summarizeCanTraceBits(bits: CanTraceBits): CanBitSummary {
  const total = bits.samples.length;
  let dynamicStuff = 0;
  let fixedStuff = 0;
  let recoveredStuff = 0;
  let nominalBits = 0;
  let dataPhaseBits = 0;
  for (let i = 0; i < total; i++) {
    const k = bits.kinds[i];
    if (k === "s") dynamicStuff++;
    else if (k === "f") fixedStuff++;
    else if (k === "r") recoveredStuff++;
    if (bits.phases[i] === "D") dataPhaseBits++;
    else nominalBits++;
  }
  return { total, dynamicStuff, fixedStuff, recoveredStuff, nominalBits, dataPhaseBits };
}

export function computeCanJumpTarget(
  startSample: number,
  endSample: number,
  errorSample?: number
): { sample: number; desiredSpan: number } {
  const fieldSpan = Math.max(1, endSample - startSample);
  if (typeof errorSample === "number" && Number.isFinite(errorSample)) {
    return {
      sample: errorSample,
      desiredSpan: Math.max(80, Math.min(480, Math.round(fieldSpan * 2.5))),
    };
  }
  return {
    sample: Math.round((startSample + endSample) / 2),
    desiredSpan: Math.max(120, Math.round(fieldSpan * 3.5)),
  };
}

export function collectCanIssues(
  frame: DecodedFrame,
  trace: CanTrace | null
): CanIssueItem[] {
  const issues: CanIssueItem[] = [];
  const coveredFields = new Set<string>();

  if (trace) {
    trace.fields.forEach((field, idx) => {
      if (!field.issue) return;
      coveredFields.add(field.name);
      const hasExact = typeof field.error_sample === "number" && Number.isFinite(field.error_sample);
      const focusSample = hasExact
        ? field.error_sample!
        : Math.round((field.start_sample + field.end_sample) / 2);
      issues.push({
        id: `trace-${idx}-${field.name}`,
        fieldName: field.name,
        message: field.issue,
        startSample: field.start_sample,
        endSample: field.end_sample,
        focusSample,
        hasExactErrorSample: hasExact,
        severity: frame.severity === "warning" ? "warning" : "error",
      });
    });
  }

  const f = frame.fields;
  const crcField = trace?.fields.find((x) => x.name === "CRC");
  if (f.crc_ok === false && !coveredFields.has("CRC")) {
    const crcBits = typeof f.crc_bits === "number" ? f.crc_bits : 15;
    const rx = typeof f.crc === "number" ? formatCanCrcHex(f.crc, crcBits) : "?";
    const exp = typeof f.crc_expected === "number" ? formatCanCrcHex(f.crc_expected, crcBits) : "?";
    const startSample = crcField ? crcField.start_sample : frame.startSample;
    const endSample = crcField ? crcField.end_sample : frame.endSample;
    issues.push({
      id: "top-crc",
      fieldName: "CRC",
      message: `CRC mismatch: received ${rx}, expected ${exp}`,
      startSample,
      endSample,
      focusSample: Math.round((startSample + endSample) / 2),
      hasExactErrorSample: false,
      severity: "error",
    });
  }

  if (f.stuff_count_ok === false && !coveredFields.has("SBC")) {
    const sbcField = trace?.fields.find((x) => x.name === "SBC");
    const startSample = sbcField ? sbcField.start_sample : frame.startSample;
    const endSample = sbcField ? sbcField.end_sample : frame.endSample;
    issues.push({
      id: "top-sbc",
      fieldName: "SBC",
      message: `Stuff bit count mismatch: received ${String(f.stuff_count ?? "?")}, expected ${String(f.stuff_count_expected ?? "?")}`,
      startSample,
      endSample,
      focusSample: Math.round((startSample + endSample) / 2),
      hasExactErrorSample: false,
      severity: "error",
    });
  }

  if (f.stuff_count_parity_ok === false && !coveredFields.has("Parity")) {
    const parField = trace?.fields.find((x) => x.name === "Parity");
    const startSample = parField ? parField.start_sample : frame.startSample;
    const endSample = parField ? parField.end_sample : frame.endSample;
    issues.push({
      id: "top-parity",
      fieldName: "Parity",
      message: "Stuff bit count parity error",
      startSample,
      endSample,
      focusSample: Math.round((startSample + endSample) / 2),
      hasExactErrorSample: false,
      severity: "error",
    });
  }

  if (f.fixed_stuff_ok === false && issues.length === 0) {
    issues.push({
      id: "top-fixed-stuff",
      fieldName: "CRC",
      message: "Fixed stuff bit violation in CAN FD CRC field",
      startSample: crcField ? crcField.start_sample : frame.startSample,
      endSample: crcField ? crcField.end_sample : frame.endSample,
      focusSample: Math.round(
        ((crcField ? crcField.start_sample : frame.startSample) +
          (crcField ? crcField.end_sample : frame.endSample)) /
          2
      ),
      hasExactErrorSample: false,
      severity: "error",
    });
  }

  if (f.form_ok === false && issues.length === 0) {
    issues.push({
      id: "top-form",
      fieldName: "Form",
      message: "Frame delimiter or EOF form error",
      startSample: frame.startSample,
      endSample: frame.endSample,
      focusSample: Math.round((frame.startSample + frame.endSample) / 2),
      hasExactErrorSample: false,
      severity: "error",
    });
  }

  if (f.ack === false && !coveredFields.has("ACK")) {
    const ackField = trace?.fields.find((x) => x.name === "ACK");
    const startSample = ackField ? ackField.start_sample : frame.startSample;
    const endSample = ackField ? ackField.end_sample : frame.endSample;
    issues.push({
      id: "top-ack",
      fieldName: "ACK",
      message: "No acknowledgement (recessive ACK slot)",
      startSample,
      endSample,
      focusSample: Math.round((startSample + endSample) / 2),
      hasExactErrorSample: false,
      severity: "warning",
    });
  }

  if (
    (frame.frameType === "stuff_error" ||
      frame.frameType === "error_frame" ||
      frame.frameType === "overload_frame" ||
      frame.frameType === "truncated_frame" ||
      frame.frameType === "can_fd") &&
    issues.length === 0
  ) {
    const errSa =
      typeof f.error_sample === "number" && Number.isFinite(f.error_sample)
        ? f.error_sample
        : undefined;
    const msg =
      frame.frameType === "truncated_frame"
        ? "Truncated frame (capture ended before EOF)"
        : frame.frameType === "stuff_error"
          ? "Bit stuffing violation"
          : typeof f.reason === "string"
            ? `${frame.label} (${f.reason})`
            : frame.label;
    issues.push({
      id: `top-${frame.frameType}`,
      fieldName:
        frame.frameType === "truncated_frame"
          ? "Truncated"
          : frame.frameType === "stuff_error"
            ? "Stuff"
            : frame.frameType === "error_frame"
              ? "Error Flag"
              : frame.frameType === "overload_frame"
                ? "Overload"
                : "Unsupported",
      message: msg,
      startSample: frame.startSample,
      endSample: frame.endSample,
      focusSample: errSa ?? Math.round((frame.startSample + frame.endSample) / 2),
      hasExactErrorSample: errSa !== undefined,
      severity: frame.severity === "warning" ? "warning" : "error",
    });
  }

  return issues;
}

/** Serialize frame.fields for Protocol Frames search, excluding wire traces. */
export function serializeSearchableFrameFields(fields: Record<string, unknown>): string {
  if (!("can_trace" in fields) && !("uart_trace" in fields) && !("clock_trace" in fields)) {
    return safeJsonStringify(fields);
  }
  const rest: Record<string, unknown> = {};
  for (const [k, v] of Object.entries(fields)) {
    if (k === "can_trace" || k === "uart_trace" || k === "clock_trace") continue;
    rest[k] = v;
  }
  return safeJsonStringify(rest);
}

/** Compact summary badges for a CAN analyzer card in the right inspector. */
export function getCanAnalyzerBadges(analyzer: AnalyzerInstance): CanAnalyzerBadge[] {
  if (analyzer.decoderId !== "can") return [];
  const badges: CanAnalyzerBadge[] = [];
  const detail = String(analyzer.options.detail ?? "summary");
  const fdVariant = String(analyzer.options.fd_variant ?? "iso");
  const recovery = String(analyzer.options.recovery ?? "strict");

  if (detail === "fields") {
    badges.push({ label: "Fields", tone: "accent", title: "Field-level trace detail enabled" });
  } else if (detail === "bits") {
    badges.push({ label: "Bits", tone: "accent", title: "Field + bit sample trace enabled" });
  }

  if (fdVariant === "non_iso") {
    badges.push({ label: "Non-ISO", tone: "neutral", title: "Bosch Non-ISO CAN FD CRC mode" });
  }

  if (recovery === "adaptive") {
    badges.push({ label: "Adaptive", tone: "warn", title: "Adaptive single-frame retry recovery enabled" });
  }

  let recoveredCount = 0;
  let omittedCount = 0;
  let errorCount = 0;
  for (const frame of analyzer.frames) {
    if (frame.fields.recovered === true) recoveredCount++;
    if (frame.fields.can_trace_omitted === true) omittedCount++;
    if (frame.severity === "error") errorCount++;
  }

  if (recoveredCount > 0) {
    badges.push({
      label: `${recoveredCount} recovered`,
      tone: "warn",
      title: `${recoveredCount} frame(s) decoded via adaptive retry`,
    });
  }
  if (omittedCount > 0) {
    badges.push({
      label: "Trace cap",
      tone: "neutral",
      title: `${omittedCount} frame(s) beyond the 512-frame trace budget had can_trace omitted`,
    });
  }
  if (errorCount > 0) {
    badges.push({
      label: `${errorCount} err`,
      tone: "error",
      title: `${errorCount} CAN error frame(s) in range`,
    });
  }

  return badges;
}
