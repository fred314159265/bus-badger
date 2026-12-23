import { formatTimeUs, type DecodedFrame } from "../types/studio";

export type ExportableFrame = DecodedFrame & { analyzerName: string };

export function safeJsonStringify(val: unknown, space?: number): string {
  try {
    return JSON.stringify(val, null, space) ?? "[Unserializable]";
  } catch {
    return "[Unserializable]";
  }
}

/** Quote a CSV cell (RFC 4180) only when it needs it. */
export function csvCell(value: string | number): string {
  const text = String(value);
  return /[",\r\n]/.test(text) ? `"${text.replace(/"/g, '""')}"` : text;
}

/**
 * The original six columns keep their position so existing spreadsheets keep working;
 * the frame's end time, exact sample range and decoded fields follow them.
 */
export const FRAME_CSV_HEADER =
  "time_us,protocol,analyzer,type,label,severity,end_time_us,start_sample,end_sample,fields";

export function framesToCsv(
  frames: ExportableFrame[],
  sampleRate: number,
  triggerSample: number | null
): string {
  const lines = [FRAME_CSV_HEADER];
  for (const f of frames) {
    lines.push(
      [
        csvCell(formatTimeUs(f.startSample, sampleRate, triggerSample)),
        csvCell(f.protocol),
        csvCell(f.analyzerName),
        csvCell(f.frameType),
        csvCell(f.label),
        csvCell(f.severity),
        csvCell(formatTimeUs(f.endSample, sampleRate, triggerSample)),
        csvCell(f.startSample),
        csvCell(f.endSample),
        csvCell(safeJsonStringify(f.fields)),
      ].join(",")
    );
  }
  return lines.join("\n");
}

export function framesToJson(frames: ExportableFrame[]): string {
  return safeJsonStringify(frames, 2);
}
