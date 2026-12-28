export type ThemeMode = "dark" | "light";

export type TriggerCondition = "X" | "0" | "1" | "R" | "F" | "E";

export interface TriggerStageConfig {
  id: string;
  repeatCount: number;
  conditions: Record<number, TriggerCondition>;
}

export interface TriggerPipelineConfig {
  enabled: boolean;
  preTriggerPercent: number;
  /** Give up when the trigger has not fired after this long; unset waits until Stop. */
  timeoutSeconds?: number;
  stages: TriggerStageConfig[];
}

export type CaptureRunMode = "single" | "repeat" | "immediate";
export type AcquisitionMode = "buffer_rle" | "buffer" | "stream";

export interface HardwareAcquisitionSettings {
  deviceId: string;
  deviceName: string;
  channelTier: number;
  sampleRateHz: number;
  sampleCount: number;
  continuous: boolean;
  vthVolts: number;
  vthLabel: string;
  acqMode: AcquisitionMode;
  runMode: CaptureRunMode;
  trigger: TriggerPipelineConfig;
}

export interface ChannelConfig {
  index: number;
  name: string;
  color: string;
  visible: boolean;
  groupId: string | null;
  initialLevel: 0 | 1;
  finalLevel: 0 | 1;
  edgeCount: number;
  stuckLevel: 0 | 1 | null;
}

export interface BusGroup {
  id: string;
  name: string;
  color: string;
  collapsed: boolean;
}

export type RadixFormat = "hex" | "ascii" | "dec" | "bin";

export interface DecodedFrame {
  id: string;
  analyzerId: string;
  protocol: string;
  layer: "ll" | "hla";
  startSample: number;
  endSample: number;
  frameType: string;
  label: string;
  row: number;
  severity: "normal" | "info" | "warning" | "error";
  fields: Record<string, unknown>;
}

export interface ScriptDiagnostic {
  kind: string;
  message: string;
  line: number | null;
  column: number | null;
}

export interface AnalyzerInstance {
  id: string;
  decoderId: string;
  name: string;
  kind: "native" | "js_protocol" | "js_hla";
  parentId?: string;
  enabled: boolean;
  expanded: boolean;
  radix: RadixFormat;
  /** Display preference only. Unset shows the row when there are statuses to label. */
  showCanStatusRow?: boolean;
  channels: Record<string, number>;
  options: Record<string, unknown>;
  source?: string;
  fileName?: string;
  filePath?: string;
  watching?: boolean;
  elapsedMs?: number;
  truncated?: boolean;
  logs?: string[];
  diagnostic?: ScriptDiagnostic | null;
  lastGoodFrames?: DecodedFrame[];
  frames: DecodedFrame[];
  rowLabels: string[];
}

export type GlitchRule =
  | { mode: "runt_ratio"; ratio: number }
  | { mode: "single_sample" }
  | { mode: "max_width_ns"; maxNs: number };

export interface GlitchPulse {
  id: string;
  channel: number;
  channelName: string;
  startSample: number;
  endSample: number;
  widthSamples: number;
  widthUs: number;
  level: 0 | 1;
}

export interface TimingMarker {
  id: string;
  label: string;
  sample: number;
  channel?: number;
  color: string;
}

export interface CursorBinding {
  sample: number;
  snappedChannel?: number;
  snappedEdge?: "R" | "F";
}

export interface ViewportState {
  startSample: number;
  endSample: number;
}

export interface CaptureTab {
  id: string;
  title: string;
  kind: "live" | "file" | "demo";
  filePath?: string;
  /**
   * `filePath` holds more than this app could load (analog channels, an unusable sample
   * rate, ...). Saving over it would destroy that, so Save asks for another file.
   */
  partiallyLoaded?: boolean;
  dirty: boolean;
  recordedSampleRate: number;
  recordedSampleCount: number;
  /**
   * Bumped whenever the samples behind this tab are replaced (capture started,
   * finished, or rolled back). View-side caches include it in their keys so they
   * can never show data from a different acquisition. Not saved in sessions.
   */
  dataRevision?: number;
  triggerSample: number | null;
  memoryBytes: number;
  diskBytes?: number;
  compressionRatio?: number;
  rleRatio?: number;
  hardware: HardwareAcquisitionSettings;
  channels: ChannelConfig[];
  groups: BusGroup[];
  analyzers: AnalyzerInstance[];
  glitches: GlitchPulse[];
  glitchRule: GlitchRule;
  glitchScope: "all" | "non_clock" | "selected";
  cursorsEnabled: boolean;
  snapEnabled: boolean;
  cursorA: CursorBinding;
  cursorB: CursorBinding;
  markers: TimingMarker[];
  viewport: ViewportState;
  zoomHistory: ViewportState[];
  zoomFuture: ViewportState[];
}

export interface McpActivityEntry {
  id: string;
  timestamp: string;
  tool: string;
  summary: string;
  elapsedMs: number;
  status: "ok" | "error";
  scriptId?: string;
  jumpSample?: number;
}

export type InspectorTab = "analyzers" | "device" | "timing" | "mcp" | "settings" | null;
export type WorkbenchTab = "frames" | "terminal" | "js_studio";
export type WorkbenchDock = "bottom" | "right";

export interface WorkbenchFilterState {
  frameSearch: string;
  regexMode: boolean;
  protoFilter: string;
  onlyErrors: boolean;
  onlyCursorsRange: boolean;
  termHex: boolean;
  termTimestamps: boolean;
  jsDebugTab: "console" | "output" | "input";
}

export const DEFAULT_WORKBENCH_FILTER_STATE: WorkbenchFilterState = {
  frameSearch: "",
  regexMode: false,
  protoFilter: "ALL",
  onlyErrors: false,
  onlyCursorsRange: false,
  termHex: false,
  termTimestamps: true,
  jsDebugTab: "console",
};

export interface PulseInspection {
  channel: number;
  channelName: string;
  level: 0 | 1;
  startSample: number;
  endSample: number;
  bounded: boolean;
  widthSamples: number;
  widthUs: number;
  periodUs: number | null;
  freqHz: number | null;
  dutyPercent: number | null;
}

export interface ChannelActivityBounds {
  channel: number;
  firstVisibleEdge: number | null;
  lastVisibleEdge: number | null;
  prevOffscreenEdge: number | null;
  nextOffscreenEdge: number | null;
}

export interface HoverMeasurement {
  channel: number;
  channelName: string;
  level: 0 | 1;
  bounded: boolean;
  sample: number;
  pulseStart: number;
  pulseEnd: number;
  widthSamples: number;
  widthUs: number;
  periodUs: number | null;
  freqHz: number | null;
  dutyPercent: number | null;
  clientX: number;
  clientY: number;
}

export interface ChannelStatsSummary {
  channel: number;
  name: string;
  edgeCount: number;
  dutyCycle: number;
  minPulseUs: number | null;
  maxPulseUs: number | null;
  estimatedFreqHz: number | null;
}

export function formatTimeUs(samples: number, sampleRate: number, triggerSample: number | null = 0): string {
  const origin = triggerSample ?? 0;
  const sec = (samples - origin) / sampleRate;
  const abs = Math.abs(sec);
  const sign = sec < 0 ? "-" : sec > 0 ? "+" : "";
  if (abs === 0) return "0 µs";
  if (abs < 1e-6) return `${sign}${(abs * 1e9).toFixed(1)} ns`;
  if (abs < 1e-3) return `${sign}${(abs * 1e6).toFixed(abs < 1e-5 ? 2 : 1)} µs`;
  if (abs < 1) return `${sign}${(abs * 1e3).toFixed(2)} ms`;
  return `${sign}${abs.toFixed(3)} s`;
}

/**
 * Format a ruler tick label with enough decimal places to distinguish adjacent ticks
 * separated by `stepSec` (e.g. zooming to 100 µs ticks around t = +54.289 s formats
 * `+54.2890 s`, `+54.2891 s` instead of repeating `+54.289 s`).
 */
export function formatRulerTick(
  samples: number,
  sampleRate: number,
  triggerSample: number | null,
  stepSec: number
): string {
  const origin = triggerSample ?? 0;
  const sec = (samples - origin) / sampleRate;
  const abs = Math.abs(sec);
  const sign = sec < 0 ? "-" : sec > 0 ? "+" : "";
  if (abs === 0) return "0 µs";

  const safeStep = Math.max(1e-12, Math.abs(stepSec));
  const decimalsForUnit = (unitScale: number, minDecimals: number) => {
    const stepInUnit = safeStep * unitScale;
    const needed = stepInUnit >= 1 ? 0 : Math.ceil(-Math.log10(stepInUnit) - 1e-9);
    return Math.min(6, Math.max(minDecimals, needed));
  };

  if (abs < 1e-6) {
    return `${sign}${(abs * 1e9).toFixed(decimalsForUnit(1e9, 1))} ns`;
  }
  if (abs < 1e-3) {
    return `${sign}${(abs * 1e6).toFixed(decimalsForUnit(1e6, abs < 1e-5 ? 2 : 1))} µs`;
  }
  if (abs < 1) {
    return `${sign}${(abs * 1e3).toFixed(decimalsForUnit(1e3, 2))} ms`;
  }
  return `${sign}${abs.toFixed(decimalsForUnit(1, 3))} s`;
}

export function formatDuration(deltaSamples: number, sampleRate: number): string {
  const sec = Math.abs(deltaSamples) / sampleRate;
  if (sec < 1e-6) return `${(sec * 1e9).toFixed(1)} ns`;
  if (sec < 1e-3) return `${(sec * 1e6).toFixed(sec < 1e-5 ? 2 : 1)} µs`;
  if (sec < 1) return `${(sec * 1e3).toFixed(2)} ms`;
  if (sec < 60) return `${sec.toFixed(3)} s`;
  if (sec < 3600) {
    const m = Math.floor(sec / 60);
    const rem = sec - m * 60;
    return `${m}m ${rem < 10 ? "0" : ""}${rem.toFixed(1)}s`;
  }
  const h = Math.floor(sec / 3600);
  const m = Math.floor((sec - h * 3600) / 60);
  const rem = sec - h * 3600 - m * 60;
  return `${h}h ${String(m).padStart(2, "0")}m ${rem < 10 ? "0" : ""}${Math.floor(rem)}s`;
}

export function formatPresetDuration(samples: number, sampleRate: number): string {
  const sec = Math.abs(samples) / Math.max(1, sampleRate);
  const cleanNumber = (v: number, digits = 1): string => {
    const rounded = Math.round(v);
    if (Math.abs(v - rounded) < 0.02 * Math.max(1, rounded)) return String(rounded);
    const fixed = v.toFixed(digits);
    return fixed.replace(/\.0+$/, "");
  };

  if (sec < 1e-6) return `${cleanNumber(sec * 1e9)} ns`;
  if (sec < 1e-3) return `${cleanNumber(sec * 1e6)} µs`;
  if (sec < 1) return `${cleanNumber(sec * 1e3)} ms`;
  if (sec < 60) {
    const rounded = Math.round(sec);
    if (Math.abs(sec - rounded) <= Math.max(0.05, rounded * 0.02)) {
      return `${rounded} s`;
    }
    return `${sec.toFixed(sec < 10 ? 2 : 1)} s`;
  }
  if (sec < 3600) {
    const mins = sec / 60;
    const roundedMins = Math.round(mins);
    if (Math.abs(mins - roundedMins) <= Math.max(0.02, roundedMins * 0.015)) {
      return `${roundedMins} min`;
    }
    const m = Math.floor(sec / 60);
    const rem = Math.round(sec - m * 60);
    return `${m}m ${String(rem).padStart(2, "0")}s`;
  }
  const h = Math.floor(sec / 3600);
  const m = Math.round((sec - h * 3600) / 60);
  return m === 0 ? `${h} h` : `${h}h ${String(m).padStart(2, "0")}m`;
}

export function formatFrequency(hz: number): string {
  if (!Number.isFinite(hz) || hz <= 0) return "—";
  if (hz >= 1e6) return `${(hz / 1e6).toFixed(2)} MHz`;
  if (hz >= 1e3) return `${(hz / 1e3).toFixed(2)} kHz`;
  return `${hz.toFixed(1)} Hz`;
}

export function formatSampleRate(hz: number): string {
  if (hz >= 1e6) {
    const m = hz / 1e6;
    return `${Number.isInteger(m) ? m : m.toFixed(1)} MHz`;
  }
  if (hz >= 1e3) {
    const k = hz / 1e3;
    return `${Number.isInteger(k) ? k : k.toFixed(1)} kHz`;
  }
  return `${hz} Hz`;
}

export function formatSampleCount(n: number): string {
  if (n >= 1_000_000_000) {
    const g = n / 1_000_000_000;
    return `${Math.abs(g - Math.round(g)) < 0.005 ? Math.round(g) : g.toFixed(g >= 10 ? 1 : 2)}G`;
  }
  if (n >= 1_000_000) return `${(n / 1_000_000).toFixed(n % 1_000_000 === 0 ? 0 : 1)}M`;
  if (n >= 1_000) return `${(n / 1_000).toFixed(n % 1_000 === 0 ? 0 : 1)}k`;
  return `${n}`;
}

export function formatBytes(bytes: number): string {
  if (bytes >= 1024 * 1024 * 1024) return `${(bytes / (1024 * 1024 * 1024)).toFixed(2)} GB`;
  if (bytes >= 1024 * 1024) return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
  if (bytes >= 1024) return `${(bytes / 1024).toFixed(0)} KB`;
  return `${bytes} B`;
}
