import type {
  BusGroup,
  CaptureTab,
  RadixFormat,
  TimingMarker,
  TriggerCondition,
  TriggerPipelineConfig,
  TriggerStageConfig,
  ViewportState,
} from "../types/studio";

/**
 * `bus-badger-session.json` sidecar stored inside a `.sr` archive.
 *
 * v2 is a strict superset of v1: every v1 top-level key keeps its name and meaning
 * (`triggerSample`, `sampleCount`, `cursors`, `markers`, `analyzers`, `channels`), so
 * v1 readers — including the core crate's diagnostics slice sanitizer — keep working.
 * v2 adds `version`, `groups`, `channels[].groupId`, `viewport` and `trigger`, and
 * stores `analyzers[].filePath` relative to the capture file when it can.
 */
export const SESSION_SCHEMA_V1 = "bus-badger-session/v1";
export const SESSION_SCHEMA_V2 = "bus-badger-session/v2";

const FALLBACK_GROUP_COLOR = "#38bdf8";
const FALLBACK_MARKER_COLOR = "#0ea5e9";
const MAX_SAVED_TRIGGER_STAGES = 64;

export interface SavedSessionAnalyzer {
  id: string;
  decoderId: string;
  name: string;
  kind: "native" | "js_protocol" | "js_hla";
  parentId?: string;
  enabled: boolean;
  radix?: RadixFormat;
  showCanStatusRow?: boolean;
  channels: Record<string, number>;
  options: Record<string, unknown>;
  source?: string;
  fileName?: string;
  /** Absolute path (already resolved against the capture file for relative v2 paths). */
  filePath?: string;
}

export interface SavedSessionChannel {
  index: number;
  name?: string;
  color?: string;
  visible?: boolean;
  groupId: string | null;
}

export interface ParsedSession {
  version: 1 | 2;
  title?: string;
  triggerSample?: number | null;
  channels: SavedSessionChannel[];
  groups: BusGroup[];
  analyzers: SavedSessionAnalyzer[];
  markers: TimingMarker[];
  cursors: { a?: number; b?: number };
  viewport: ViewportState | null;
  trigger: TriggerPipelineConfig | null;
}

// ---------------------------------------------------------------------------
// Path helpers (POSIX and Windows, no Node `path` in the webview)
// ---------------------------------------------------------------------------

interface SplitPath {
  /** "/" for POSIX, "c:" for a drive, "//server/share" for UNC, "" for relative. */
  root: string;
  segments: string[];
}

function splitPath(p: string): SplitPath {
  const norm = p.replace(/\\/g, "/");
  let root = "";
  let rest = norm;
  const drive = /^([A-Za-z]):\//.exec(norm);
  const unc = /^\/\/([^/]+)\/([^/]+)/.exec(norm);
  if (drive) {
    root = `${drive[1].toLowerCase()}:`;
    rest = norm.slice(3);
  } else if (unc) {
    root = `//${unc[1].toLowerCase()}/${unc[2].toLowerCase()}`;
    rest = norm.slice(unc[0].length);
  } else if (norm.startsWith("/")) {
    root = "/";
    rest = norm.slice(1);
  }
  return { root, segments: rest.split("/").filter((s) => s.length > 0 && s !== ".") };
}

export function isAbsolutePath(p: string): boolean {
  return splitPath(p).root !== "";
}

/**
 * Express `filePath` relative to the directory containing `captureFilePath`
 * (forward slashes). Falls back to the unchanged absolute path when the two do
 * not share a drive/root and at least one directory, so a relative path never
 * has to climb through the filesystem root.
 */
export function toSessionRelativePath(filePath: string, captureFilePath?: string): string {
  if (!captureFilePath || !isAbsolutePath(filePath) || !isAbsolutePath(captureFilePath)) {
    return filePath;
  }
  const file = splitPath(filePath);
  const capture = splitPath(captureFilePath);
  if (file.root !== capture.root || file.segments.length === 0) return filePath;
  const baseDir = capture.segments.slice(0, -1);
  const fileDir = file.segments.slice(0, -1);
  let common = 0;
  while (
    common < baseDir.length &&
    common < fileDir.length &&
    baseDir[common] === fileDir[common]
  ) {
    common += 1;
  }
  if (common === 0) return filePath;
  const ups = baseDir.length - common;
  const rel = [...Array<string>(ups).fill(".."), ...file.segments.slice(common)];
  return rel.join("/");
}

/** Inverse of {@link toSessionRelativePath}: resolve a stored path against the capture file. */
export function resolveSessionPath(stored: string, captureFilePath?: string): string {
  if (isAbsolutePath(stored)) return stored;
  if (!captureFilePath || !isAbsolutePath(captureFilePath)) return stored;
  const capture = splitPath(captureFilePath);
  const out = capture.segments.slice(0, -1);
  for (const seg of splitPath(stored).segments) {
    if (seg === "..") {
      if (out.length > 0) out.pop();
    } else {
      out.push(seg);
    }
  }
  const windows = /^[a-z]:$/.test(capture.root) || capture.root.startsWith("//");
  if (!windows) return `/${out.join("/")}`;
  const sep = "\\";
  const root = capture.root.startsWith("//")
    ? capture.root.replace(/\//g, sep)
    : capture.root.toUpperCase();
  return `${root}${sep}${out.join(sep)}`;
}

// ---------------------------------------------------------------------------
// Serialize (always v2)
// ---------------------------------------------------------------------------

export function serializeSessionJson(
  tab: CaptureTab,
  opts: { captureFilePath?: string } = {}
): string {
  const captureFilePath = opts.captureFilePath ?? tab.filePath;
  const groupIds = new Set(tab.groups.map((g) => g.id));
  const payload = {
    schema: SESSION_SCHEMA_V2,
    version: 2,
    title: tab.title,
    sampleRate: tab.recordedSampleRate,
    sampleCount: tab.recordedSampleCount,
    triggerSample: tab.triggerSample,
    channels: tab.channels.map((c) => ({
      index: c.index,
      name: c.name,
      color: c.color,
      visible: c.visible,
      groupId: c.groupId !== null && groupIds.has(c.groupId) ? c.groupId : null,
    })),
    groups: tab.groups.map((g) => ({
      id: g.id,
      name: g.name,
      color: g.color,
      collapsed: g.collapsed,
    })),
    analyzers: tab.analyzers.map((a) => ({
      id: a.id,
      decoderId: a.decoderId,
      name: a.name,
      kind: a.kind,
      parentId: a.parentId,
      enabled: a.enabled,
      radix: a.radix,
      showCanStatusRow: a.showCanStatusRow,
      channels: a.channels,
      options: a.options,
      source: a.source,
      fileName: a.fileName,
      filePath:
        a.filePath !== undefined
          ? toSessionRelativePath(a.filePath, captureFilePath)
          : undefined,
    })),
    markers: tab.markers,
    cursors: { a: tab.cursorA.sample, b: tab.cursorB.sample },
    viewport: {
      startSample: tab.viewport.startSample,
      endSample: tab.viewport.endSample,
    },
    trigger: {
      enabled: tab.hardware.trigger.enabled,
      preTriggerPercent: tab.hardware.trigger.preTriggerPercent,
      timeoutSeconds: tab.hardware.trigger.timeoutSeconds,
      stages: tab.hardware.trigger.stages.map((st) => ({
        id: st.id,
        repeatCount: st.repeatCount,
        conditions: st.conditions,
      })),
    },
  };
  return JSON.stringify(payload, null, 2);
}

/**
 * Identifies the content of a tab that counts as "changes" once saved: what the sidecar
 * stores, minus view state and settings that never mark a tab dirty.
 */
export function savedContentKey(tab: CaptureTab): string {
  return serializeSessionJson({
    ...tab,
    title: "",
    filePath: undefined,
    viewport: { startSample: 0, endSample: 0 },
    cursorA: { sample: 0 },
    cursorB: { sample: 0 },
    groups: tab.groups.map((g) => ({ ...g, collapsed: false })),
    hardware: {
      ...tab.hardware,
      trigger: { enabled: false, preTriggerPercent: 0, stages: [] },
    },
  });
}

// ---------------------------------------------------------------------------
// Parse (v1 and v2). The sidecar comes from a file, so nothing in it is trusted.
// ---------------------------------------------------------------------------

function isRecord(v: unknown): v is Record<string, unknown> {
  return typeof v === "object" && v !== null && !Array.isArray(v);
}

function asString(v: unknown): string | undefined {
  return typeof v === "string" ? v : undefined;
}

function asFiniteNumber(v: unknown): number | undefined {
  return typeof v === "number" && Number.isFinite(v) ? v : undefined;
}

function asArray(v: unknown): unknown[] {
  return Array.isArray(v) ? v : [];
}

const RADIX_VALUES: readonly RadixFormat[] = ["hex", "ascii", "dec", "bin"];
const TRIGGER_CONDITIONS: readonly TriggerCondition[] = ["0", "1", "R", "F", "E"];

function parseChannelMap(v: unknown): Record<string, number> {
  const out: Record<string, number> = {};
  if (!isRecord(v)) return out;
  for (const [key, raw] of Object.entries(v)) {
    const n = asFiniteNumber(raw);
    if (n !== undefined && Number.isInteger(n) && n >= 0) out[key] = n;
  }
  return out;
}

function parseAnalyzers(v: unknown, captureFilePath?: string): SavedSessionAnalyzer[] {
  const out: SavedSessionAnalyzer[] = [];
  const seen = new Set<string>();
  for (const raw of asArray(v)) {
    if (!isRecord(raw)) continue;
    const id = asString(raw.id);
    const decoderId = asString(raw.decoderId);
    const kind = raw.kind;
    if (!id || !decoderId || seen.has(id)) continue;
    if (kind !== "native" && kind !== "js_protocol" && kind !== "js_hla") continue;
    seen.add(id);
    const radix = RADIX_VALUES.find((r) => r === raw.radix);
    const storedPath = asString(raw.filePath);
    out.push({
      id,
      decoderId,
      name: asString(raw.name) ?? decoderId,
      kind,
      parentId: asString(raw.parentId),
      enabled: typeof raw.enabled === "boolean" ? raw.enabled : true,
      radix,
      showCanStatusRow: decoderId === "can" && typeof raw.showCanStatusRow === "boolean"
        ? raw.showCanStatusRow : undefined,
      channels: parseChannelMap(raw.channels),
      options: isRecord(raw.options) ? raw.options : {},
      source: asString(raw.source),
      fileName: asString(raw.fileName),
      filePath:
        storedPath !== undefined ? resolveSessionPath(storedPath, captureFilePath) : undefined,
    });
  }
  return out;
}

function parseGroups(v: unknown): BusGroup[] {
  const out: BusGroup[] = [];
  const seen = new Set<string>();
  for (const raw of asArray(v)) {
    if (!isRecord(raw)) continue;
    const id = asString(raw.id);
    if (!id || seen.has(id)) continue;
    seen.add(id);
    out.push({
      id,
      name: asString(raw.name)?.trim() || id,
      color: asString(raw.color) ?? FALLBACK_GROUP_COLOR,
      collapsed: raw.collapsed === true,
    });
  }
  return out;
}

function parseChannels(v: unknown, groupIds: Set<string>): SavedSessionChannel[] {
  const out: SavedSessionChannel[] = [];
  for (const raw of asArray(v)) {
    if (!isRecord(raw)) continue;
    const index = asFiniteNumber(raw.index);
    if (index === undefined || !Number.isInteger(index) || index < 0) continue;
    const groupId = asString(raw.groupId);
    out.push({
      index,
      name: asString(raw.name),
      color: asString(raw.color),
      visible: typeof raw.visible === "boolean" ? raw.visible : undefined,
      groupId: groupId !== undefined && groupIds.has(groupId) ? groupId : null,
    });
  }
  return out;
}

function parseMarkers(v: unknown): TimingMarker[] {
  const out: TimingMarker[] = [];
  asArray(v).forEach((raw, idx) => {
    if (!isRecord(raw)) return;
    const sample = asFiniteNumber(raw.sample);
    if (sample === undefined) return;
    const channel = asFiniteNumber(raw.channel);
    out.push({
      id: asString(raw.id) ?? `m-restored-${idx}`,
      label: asString(raw.label) ?? `M${idx + 1}`,
      sample,
      color: asString(raw.color) ?? FALLBACK_MARKER_COLOR,
      ...(channel !== undefined ? { channel } : {}),
    });
  });
  return out;
}

function parseViewport(v: unknown): ViewportState | null {
  if (!isRecord(v)) return null;
  const startSample = asFiniteNumber(v.startSample);
  const endSample = asFiniteNumber(v.endSample);
  if (startSample === undefined || endSample === undefined || endSample <= startSample) {
    return null;
  }
  return { startSample, endSample };
}

function parseTrigger(v: unknown): TriggerPipelineConfig | null {
  if (!isRecord(v)) return null;
  const stages: TriggerStageConfig[] = [];
  for (const raw of asArray(v.stages).slice(0, MAX_SAVED_TRIGGER_STAGES)) {
    if (!isRecord(raw)) continue;
    const conditions: Record<number, TriggerCondition> = {};
    if (isRecord(raw.conditions)) {
      for (const [key, cond] of Object.entries(raw.conditions)) {
        const ch = Number(key);
        const match = TRIGGER_CONDITIONS.find((c) => c === cond);
        if (Number.isInteger(ch) && ch >= 0 && match) conditions[ch] = match;
      }
    }
    const repeat = asFiniteNumber(raw.repeatCount);
    stages.push({
      id: `S${stages.length + 1}`,
      repeatCount: repeat !== undefined && repeat >= 1 ? Math.floor(repeat) : 1,
      conditions,
    });
  }
  if (stages.length === 0) {
    stages.push({ id: "S1", repeatCount: 1, conditions: {} });
  }
  const pre = asFiniteNumber(v.preTriggerPercent);
  const timeout = asFiniteNumber(v.timeoutSeconds);
  return {
    enabled: v.enabled === true,
    preTriggerPercent: pre !== undefined ? Math.max(0, Math.min(90, pre)) : 10,
    ...(timeout !== undefined && timeout > 0 ? { timeoutSeconds: timeout } : {}),
    stages,
  };
}

/**
 * Parse a v1 or v2 sidecar. Returns `null` when the text is not a JSON object.
 * Unknown future schema strings are read best-effort with the v2 rules.
 */
export function parseSessionJson(
  text: string | null | undefined,
  opts: { captureFilePath?: string } = {}
): ParsedSession | null {
  if (!text) return null;
  let raw: unknown;
  try {
    raw = JSON.parse(text);
  } catch {
    return null;
  }
  if (!isRecord(raw)) return null;

  const schema = asString(raw.schema);
  const version: 1 | 2 =
    schema === undefined || schema === SESSION_SCHEMA_V1 ? (raw.version === 2 ? 2 : 1) : 2;

  const groups = version === 2 ? parseGroups(raw.groups) : [];
  const groupIds = new Set(groups.map((g) => g.id));
  const cursors = isRecord(raw.cursors) ? raw.cursors : {};
  const triggerSample =
    raw.triggerSample === null ? null : asFiniteNumber(raw.triggerSample);

  return {
    version,
    title: asString(raw.title),
    triggerSample,
    channels: parseChannels(raw.channels, groupIds),
    groups,
    analyzers: parseAnalyzers(raw.analyzers, opts.captureFilePath),
    markers: parseMarkers(raw.markers),
    cursors: { a: asFiniteNumber(cursors.a), b: asFiniteNumber(cursors.b) },
    viewport: version === 2 ? parseViewport(raw.viewport) : null,
    trigger: version === 2 ? parseTrigger(raw.trigger) : null,
  };
}
