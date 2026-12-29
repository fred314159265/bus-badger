import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { getCurrentWebview } from "@tauri-apps/api/webview";
import type {
  ChannelActivityBounds,
  ChannelStatsSummary,
  DecodedFrame,
  GlitchPulse,
  GlitchRule,
  McpActivityEntry,
  PulseInspection,
  ScriptDiagnostic,
} from "../types/studio";
import { endedEarlyWarning } from "../utils/captureMessages";
import { isAllowedGitHubIssueUrl } from "../utils/diagnostics";
import {
  computeSyntheticStats,
  closeSyntheticSession,
  createDemoCapture,
  findSyntheticGlitches,
  inspectSyntheticPulseAt,
  loadSyntheticSrBytes,
  querySyntheticBins,
  querySyntheticChannelActivity,
  querySyntheticEdges,
  renameSyntheticChannel,
  runSyntheticNativeDecoder,
  runSyntheticScriptDecoder,
  type PackedBin,
  type RawEdge,
} from "./browserFallback";

export function isTauriRuntime(): boolean {
  return typeof window !== "undefined" && "__TAURI_INTERNALS__" in window;
}

export interface CaptureSummaryResult {
  sessionId: string;
  sampleRate: number;
  sampleCount: number;
  triggerSample: number | null;
  stopReason?: string | null;
  /** Non-fatal problems to show the user (file-load or driver warnings). */
  warnings?: string[];
  memoryBytes: number;
  diskBytes?: number;
  compressionRatio?: number;
  channels: {
    index: number;
    name: string;
    initialLevel: 0 | 1;
    finalLevel: 0 | 1;
    edgeCount: number;
    stuckLevel: 0 | 1 | null;
  }[];
}

export interface HostMemoryInfo {
  totalBytes: number;
  availableBytes: number;
  recommendedBudgetBytes: number;
  availableDiskBytes: number;
  recommendedDiskBudgetBytes: number;
}

export async function getHostMemoryInfo(): Promise<HostMemoryInfo> {
  if (isTauriRuntime()) {
    const raw = await invoke<{
      total_bytes: number;
      available_bytes: number;
      recommended_budget_bytes: number;
      available_disk_bytes?: number;
      recommended_disk_budget_bytes?: number;
    }>("get_host_memory_info");
    return {
      totalBytes: raw.total_bytes,
      availableBytes: raw.available_bytes,
      recommendedBudgetBytes: raw.recommended_budget_bytes,
      availableDiskBytes: raw.available_disk_bytes ?? 0,
      recommendedDiskBudgetBytes: raw.recommended_disk_budget_bytes ?? 0,
    };
  }
  const gib = 1024 * 1024 * 1024;
  return {
    totalBytes: 4 * gib,
    availableBytes: 2 * gib,
    recommendedBudgetBytes: 2 * gib,
    availableDiskBytes: 20 * gib,
    recommendedDiskBudgetBytes: 18 * gib,
  };
}

function unpackBins(bytes: Uint8Array): PackedBin[] {
  const count = Math.floor(bytes.length / 4);
  const out: PackedBin[] = new Array(count);
  for (let i = 0; i < count; i++) {
    const flags = bytes[i * 4];
    const edgeCount = bytes[i * 4 + 1] | (bytes[i * 4 + 2] << 8);
    out[i] = {
      min: (flags & 1) as 0 | 1,
      max: ((flags >> 1) & 1) as 0 | 1,
      first: ((flags >> 2) & 1) as 0 | 1,
      last: ((flags >> 3) & 1) as 0 | 1,
      hasTransition: ((flags >> 4) & 1) === 1,
      edgeCount,
    };
  }
  return out;
}

export interface BackendDeviceInfo {
  id: string;
  driver_id: string;
  vendor: string;
  model: string;
  serial?: string | null;
  usb_vid_pid?: string | null;
  capabilities: {
    max_channels: number;
    presets: {
      id: string;
      label: string;
      mode: "stream" | "buffer";
      max_channels: number;
      max_sample_rate: number;
      supported_rates: number[];
      hardware_memory_bits?: number | null;
      supports_continuous?: boolean;
      max_samples?: number | null;
    }[];
    voltage_threshold?: {
      min_volts: number;
      max_volts: number;
      step_volts: number;
      default_volts: number;
    } | null;
    supports_rle: boolean;
    supports_external_clock: boolean;
    supports_glitch_filter: boolean;
    triggers: {
      hardware_triggers: boolean;
      max_stages: number;
      supports_pre_trigger_ratio: boolean;
      /** The driver evaluates the trigger on the host while streaming (e.g. fx2lafw). */
      software_triggers?: boolean;
    };
  };
}

export async function listDevices(): Promise<BackendDeviceInfo[]> {
  if (isTauriRuntime()) {
    return invoke<BackendDeviceInfo[]>("list_devices");
  }
  return [
    {
      id: "demo:default",
      driver_id: "demo",
      vendor: "Bus Badger",
      model: "Synthetic Demo Analyzer (UART/SPI/I2C/PWM)",
      usb_vid_pid: null,
      capabilities: {
        max_channels: 16,
        presets: [
          {
            id: "stream_mixed",
            label: "Stream 1 MHz × 8–16 ch",
            mode: "stream",
            max_channels: 16,
            max_sample_rate: 100_000_000,
            supported_rates: [1_000_000, 10_000_000, 20_000_000, 50_000_000, 100_000_000],
          },
        ],
        voltage_threshold: {
          min_volts: 0.0,
          max_volts: 5.0,
          step_volts: 0.1,
          default_volts: 1.65,
        },
        supports_rle: true,
        supports_external_clock: false,
        supports_glitch_filter: true,
        // Mirrors the real demo driver: the simulator has no trigger engine.
        triggers: {
          hardware_triggers: false,
          max_stages: 0,
          supports_pre_trigger_ratio: false,
        },
      },
    },
  ];
}

export interface BackendTriggerStage {
  conditions: Record<number, "low" | "high" | "rising" | "falling" | "either_edge">;
  repeat_count: number;
}

export interface BackendTriggerSpec {
  stages: BackendTriggerStage[];
  pre_trigger_ratio: number;
}

export async function runBackendCapture(params: {
  sessionId: string;
  device: string;
  channelCount: number;
  sampleRate: number;
  sampleCount: number;
  mode?: "stream" | "buffer";
  continuous?: boolean;
  memoryLimitBytes?: number;
  allowDiskSpool?: boolean;
  diskSpoolLimitBytes?: number;
  rleEnabled?: boolean;
  voltageThresholdV?: number;
  enabledChannels?: number[];
  trigger?: BackendTriggerSpec | null;
  /** How long to wait for the trigger; 0 waits until the capture is stopped. */
  triggerTimeoutMs?: number;
  /** Names this one acquisition in its progress events and for {@link stopCapture}. */
  captureId?: string;
}): Promise<CaptureSummaryResult> {
  if (isTauriRuntime()) {
    const info = await invoke<{
      session_id: string;
      sample_rate: number;
      sample_count: number;
      trigger_sample: number | null;
      stop_reason: string | null;
      memory_bytes: number;
      disk_bytes?: number;
      compression_ratio?: number;
      warnings?: string[];
      channels: {
        index: number;
        name: string;
        initial_level: 0 | 1;
        final_level: 0 | 1;
        edge_count: number;
        stuck_level: 0 | 1 | null;
      }[];
    }>("run_capture", {
      request: {
        session_id: params.sessionId,
        device: params.device,
        sample_rate: params.sampleRate,
        sample_count: params.sampleCount,
        mode: params.mode ?? "stream",
        continuous: params.continuous ?? false,
        memory_limit_bytes: params.memoryLimitBytes ?? null,
        allow_disk_spool: params.allowDiskSpool ?? null,
        disk_spool_limit_bytes: params.diskSpoolLimitBytes ?? null,
        rle_enabled: params.rleEnabled ?? false,
        voltage_threshold_v: params.voltageThresholdV ?? null,
        enabled_channels: params.enabledChannels ?? [],
        trigger: params.trigger ?? null,
        trigger_timeout_ms: params.triggerTimeoutMs ?? null,
        capture_id: params.captureId ?? null,
      },
    });
    return {
      sessionId: info.session_id,
      sampleRate: info.sample_rate,
      sampleCount: info.sample_count,
      triggerSample: info.trigger_sample ?? null,
      stopReason: info.stop_reason ?? null,
      warnings: info.warnings ?? [],
      memoryBytes: info.memory_bytes,
      diskBytes: info.disk_bytes ?? 0,
      compressionRatio: info.compression_ratio ?? 1.0,
      channels: info.channels.map((c) => ({
        index: c.index,
        name: c.name,
        initialLevel: c.initial_level,
        finalLevel: c.final_level,
        edgeCount: c.edge_count,
        stuckLevel: c.stuck_level,
      })),
    };
  }

  const cap = createDemoCapture(
    params.sessionId,
    params.channelCount === 16 ? 16 : 8,
    params.sampleRate,
    params.sampleCount
  );
  return {
    sessionId: cap.sessionId,
    sampleRate: cap.sampleRate,
    sampleCount: cap.sampleCount,
    triggerSample: cap.triggerSample,
    memoryBytes: Math.ceil(cap.sampleCount / 8) * cap.planes.length,
    channels: cap.channelNames.map((name, index) => {
      const edges = cap.edges[index];
      const init = (cap.planes[index][0] & 1) as 0 | 1;
      const fin =
        edges.length > 0 ? edges[edges.length - 1].level : init;
      return {
        index,
        name,
        initialLevel: init,
        finalLevel: fin,
        edgeCount: edges.length,
        stuckLevel: edges.length === 0 ? init : null,
      };
    }),
  };
}

/** What the backend answers when it has loaded a capture from a file. */
interface LoadedCaptureInfo {
  session_id: string;
  sample_rate: number;
  sample_count: number;
  trigger_sample: number | null;
  memory_bytes: number;
  disk_bytes?: number;
  compression_ratio?: number;
  stop_reason?: string | null;
  warnings?: string[];
  session_json: string | null;
  channels: {
    index: number;
    name: string;
    initial_level: 0 | 1;
    final_level: 0 | 1;
    edge_count: number;
    stuck_level: 0 | 1 | null;
  }[];
}

export type LoadedCapture = CaptureSummaryResult & { sessionJson?: string | null };

function toLoadedCapture(info: LoadedCaptureInfo): LoadedCapture {
  const endedEarly = endedEarlyWarning(info.stop_reason);
  return {
    sessionId: info.session_id,
    sampleRate: info.sample_rate,
    sampleCount: info.sample_count,
    triggerSample: info.trigger_sample ?? null,
    memoryBytes: info.memory_bytes,
    diskBytes: info.disk_bytes ?? 0,
    compressionRatio: info.compression_ratio ?? 1.0,
    stopReason: info.stop_reason ?? null,
    warnings: [...(endedEarly ? [endedEarly] : []), ...(info.warnings ?? [])],
    sessionJson: info.session_json,
    channels: info.channels.map((c) => ({
      index: c.index,
      name: c.name,
      initialLevel: c.initial_level,
      finalLevel: c.final_level,
      edgeCount: c.edge_count,
      stuckLevel: c.stuck_level,
    })),
  };
}

export async function loadSrFile(
  sessionId: string,
  path: string
): Promise<LoadedCapture> {
  if (!isTauriRuntime()) {
    throw new Error("Local path .sr loading requires the desktop Tauri runtime");
  }
  return toLoadedCapture(
    await invoke<LoadedCaptureInfo>("load_sr_file", { sessionId, path })
  );
}

export interface SrLoadProgressEvent {
  sessionId: string;
  phase: "opening" | "reading" | "decompressing" | "indexing" | "done";
  chunksDone: number;
  chunksTotal: number;
  percent: number;
}

export async function onSrLoadProgress(
  handler: (event: SrLoadProgressEvent) => void
): Promise<() => void> {
  if (!isTauriRuntime()) {
    return () => {};
  }
  const unlisten = await listen<{
    session_id: string;
    phase: string;
    chunks_done: number;
    chunks_total: number;
    percent: number;
  }>("sr-load-progress", (ev) => {
    const p = ev.payload;
    const phase =
      p.phase === "reading" ||
      p.phase === "decompressing" ||
      p.phase === "indexing" ||
      p.phase === "done"
        ? p.phase
        : "opening";
    handler({
      sessionId: p.session_id,
      phase,
      chunksDone: p.chunks_done,
      chunksTotal: p.chunks_total,
      percent: p.percent,
    });
  });
  return unlisten;
}

export async function loadSrBytes(
  sessionId: string,
  bytes: Uint8Array,
  onProgress?: (event: SrLoadProgressEvent) => void
): Promise<LoadedCapture> {
  if (isTauriRuntime()) {
    return toLoadedCapture(
    await invoke<LoadedCaptureInfo>("load_sr_bytes", { sessionId, bytes: Array.from(bytes) })
  );
  }

  const { capture, sessionJson } = await loadSyntheticSrBytes(sessionId, bytes, (p) => {
    onProgress?.({
      sessionId,
      phase: p.phase,
      chunksDone: p.chunksDone,
      chunksTotal: p.chunksTotal,
      percent: p.percent,
    });
  });
  return {
    sessionId: capture.sessionId,
    sampleRate: capture.sampleRate,
    sampleCount: capture.sampleCount,
    triggerSample: capture.triggerSample,
    memoryBytes: Math.ceil(capture.sampleCount / 8) * capture.planes.length,
    sessionJson,
    channels: capture.channelNames.map((name, index) => {
      const edges = capture.edges[index];
      const init = (capture.planes[index][0] & 1) as 0 | 1;
      const fin = edges.length > 0 ? edges[edges.length - 1].level : init;
      return {
        index,
        name,
        initialLevel: init,
        finalLevel: fin,
        edgeCount: edges.length,
        stuckLevel: edges.length === 0 ? init : null,
      };
    }),
  };
}

export async function renameChannelBackend(
  sessionId: string,
  channel: number,
  name: string
): Promise<void> {
  if (isTauriRuntime()) {
    await invoke("rename_channel", { sessionId, channel, name });
    return;
  }
  renameSyntheticChannel(sessionId, channel, name);
}

/**
 * Release everything a closed tab held in the backend: its capture buffers, cached
 * decoder output, any in-flight capture and its JS file watchers.
 */
export async function closeSession(sessionId: string): Promise<void> {
  if (isTauriRuntime()) {
    await invoke<boolean>("close_session", { sessionId });
    return;
  }
  closeSyntheticSession(sessionId);
}

export async function onNativeFileDrop(
  handler: (event: { kind: "enter" | "over" | "drop" | "leave"; paths: string[] }) => void
): Promise<() => void> {
  if (!isTauriRuntime()) {
    return () => {};
  }
  const unlisten = await getCurrentWebview().onDragDropEvent((ev) => {
    const payload = ev.payload;
    if (payload.type === "enter") {
      handler({ kind: "enter", paths: payload.paths });
    } else if (payload.type === "over") {
      handler({ kind: "over", paths: [] });
    } else if (payload.type === "drop") {
      handler({ kind: "drop", paths: payload.paths });
    } else {
      handler({ kind: "leave", paths: [] });
    }
  });
  return unlisten;
}

/** The backend refused to save over a file it could not load completely. */
export function isPartialSourceError(err: unknown): boolean {
  return String(err).includes("PARTIAL_SOURCE:");
}

/** The save was refused: `path` is a file that was saved from another open tab. */
export function isSharedTargetError(err: unknown): boolean {
  return String(err).includes("SHARED_TARGET:");
}

/** Refuses to replace any of `otherSavedPaths`, however `path` is spelled. */
export async function saveSrFile(
  sessionId: string,
  path: string,
  sessionJson?: string,
  otherSavedPaths: string[] = []
): Promise<void> {
  if (!isTauriRuntime()) return;
  await invoke("save_sr_file", {
    sessionId,
    path,
    sessionJson: sessionJson ?? null,
    otherSavedPaths,
  });
}

/** An unsaved capture of an earlier run that can be restored. */
export interface RecoverableCapture {
  id: string;
  title: string;
  savedAtMs: number;
  sampleRate: number;
  sampleCount: number;
}

/**
 * Keep the unsaved capture of a tab, in case the app does not get to save it. The backend
 * only writes the samples when they changed since the last call.
 */
export async function backUpCapture(
  sessionId: string,
  title: string,
  sessionJson: string
): Promise<void> {
  if (!isTauriRuntime()) return;
  await invoke("back_up_capture", { sessionId, title, sessionJson });
}

/** The capture was saved, or its tab closed on purpose. */
export async function deleteCaptureBackup(sessionId: string): Promise<void> {
  if (!isTauriRuntime()) return;
  await invoke("delete_capture_backup", { sessionId });
}

/** Call before any tab is open: backups of this process that nobody shows are listed too. */
export async function listRecoverableCaptures(): Promise<RecoverableCapture[]> {
  if (!isTauriRuntime()) return [];
  const found = await invoke<
    {
      id: string;
      title: string;
      saved_at_ms: number;
      sample_rate: number;
      sample_count: number;
    }[]
  >("list_recoverable_captures");
  return found.map((c) => ({
    id: c.id,
    title: c.title,
    savedAtMs: c.saved_at_ms,
    sampleRate: c.sample_rate,
    sampleCount: c.sample_count,
  }));
}

export async function restoreCapture(id: string, sessionId: string): Promise<LoadedCapture> {
  return toLoadedCapture(await invoke<LoadedCaptureInfo>("restore_capture", { id, sessionId }));
}

export async function discardRecoverableCapture(id: string): Promise<void> {
  await invoke("discard_recoverable_capture", { id });
}

export async function exportCaptureFile(
  sessionId: string,
  format: "vcd" | "csv",
  path: string
): Promise<void> {
  if (!isTauriRuntime()) return;
  await invoke("export_capture_file", { sessionId, format, path });
}

export async function queryBins(
  sessionId: string,
  channel: number,
  startSample: number,
  endSample: number,
  numBins: number
): Promise<PackedBin[]> {
  if (isTauriRuntime()) {
    const raw = await invoke<number[]>("query_waveform_bins", {
      sessionId,
      channel,
      startSample: Math.max(0, Math.floor(startSample)),
      endSample: Math.max(1, Math.ceil(endSample)),
      numBins,
    });
    return unpackBins(Uint8Array.from(raw));
  }
  return querySyntheticBins(sessionId, channel, startSample, endSample, numBins);
}

export function queryBinsSync(
  sessionId: string,
  channel: number,
  startSample: number,
  endSample: number,
  numBins: number
): PackedBin[] {
  return querySyntheticBins(sessionId, channel, startSample, endSample, numBins);
}

export function unpackBinsBatch(buffer: ArrayBuffer): Record<number, PackedBin[]> {
  const bytes = new Uint8Array(buffer);
  const view = new DataView(buffer);
  const out: Record<number, PackedBin[]> = {};
  if (bytes.byteLength < 4) return out;
  const chCount = view.getUint32(0, true);
  let offset = 4;
  for (let c = 0; c < chCount; c++) {
    if (offset + 8 > bytes.byteLength) break;
    const chIdx = view.getUint32(offset, true);
    const binCount = view.getUint32(offset + 4, true);
    offset += 8;
    const byteLen = binCount * 4;
    if (offset + byteLen > bytes.byteLength) break;
    out[chIdx] = unpackBins(bytes.subarray(offset, offset + byteLen));
    offset += byteLen;
  }
  return out;
}

export async function queryBinsBatch(
  sessionId: string,
  channels: number[],
  startSample: number,
  endSample: number,
  numBins: number
): Promise<Record<number, PackedBin[]>> {
  if (channels.length === 0) return {};
  const qStart = Math.max(0, Math.floor(startSample));
  const qEnd = Math.max(qStart + 1, Math.ceil(endSample));
  if (isTauriRuntime()) {
    const raw = await invoke<ArrayBuffer>("query_waveform_bins_batch", {
      sessionId,
      channels,
      startSample: qStart,
      endSample: qEnd,
      numBins,
    });
    return unpackBinsBatch(raw);
  }
  const out: Record<number, PackedBin[]> = {};
  for (const ch of channels) {
    out[ch] = querySyntheticBins(sessionId, ch, qStart, qEnd, numBins);
  }
  return out;
}

export async function queryEdges(
  sessionId: string,
  channel: number,
  startSample: number,
  endSample: number
): Promise<RawEdge[]> {
  if (isTauriRuntime()) {
    return invoke<RawEdge[]>("query_edges", {
      sessionId,
      channel,
      startSample: Math.max(0, Math.floor(startSample)),
      endSample: Math.max(1, Math.ceil(endSample)),
      maxEdges: 10_000,
    });
  }
  return querySyntheticEdges(sessionId, channel, startSample, endSample);
}

export function queryEdgesSync(
  sessionId: string,
  channel: number,
  startSample: number,
  endSample: number
): RawEdge[] {
  return querySyntheticEdges(sessionId, channel, startSample, endSample);
}

export interface NearestEdgeMatch {
  channel: number;
  sample: number;
  level: number;
}

export async function findNearestEdge(
  sessionId: string,
  channels: number[],
  sample: number,
  tolerance: number
): Promise<NearestEdgeMatch | null> {
  if (isTauriRuntime()) {
    if (channels.length === 0) return null;
    return invoke<NearestEdgeMatch | null>("find_nearest_edge", {
      sessionId,
      channels,
      sample: Math.max(0, Math.round(sample)),
      tolerance: Math.max(1, Math.round(tolerance)),
    });
  }
  let best: NearestEdgeMatch | null = null;
  for (const ch of channels) {
    const edges = querySyntheticEdges(
      sessionId,
      ch,
      Math.max(0, Math.floor(sample - tolerance)),
      Math.ceil(sample + tolerance)
    );
    for (const e of edges) {
      if (!best) {
        best = { channel: ch, sample: e.sample, level: e.level };
        continue;
      }
      const dist = Math.abs(e.sample - sample);
      const bestDist = Math.abs(best.sample - sample);
      if (dist < bestDist || (dist === bestDist && e.sample > best.sample)) {
        best = { channel: ch, sample: e.sample, level: e.level };
      }
    }
  }
  return best;
}

export async function inspectPulseAt(
  sessionId: string,
  channel: number,
  sample: number
): Promise<PulseInspection | null> {
  if (isTauriRuntime()) {
    const raw = await invoke<{
      channel: number;
      channel_name: string;
      level: 0 | 1;
      start_sample: number;
      end_sample: number;
      bounded: boolean;
      width_samples: number;
      width_us: number;
      period_us: number | null;
      freq_hz: number | null;
      duty_percent: number | null;
    } | null>("inspect_pulse_at", {
      sessionId,
      channel,
      sample: Math.max(0, Math.floor(sample)),
    });
    if (!raw) return null;
    return {
      channel: raw.channel,
      channelName: raw.channel_name,
      level: raw.level,
      startSample: raw.start_sample,
      endSample: raw.end_sample,
      bounded: raw.bounded,
      widthSamples: raw.width_samples,
      widthUs: raw.width_us,
      periodUs: raw.period_us,
      freqHz: raw.freq_hz,
      dutyPercent: raw.duty_percent,
    };
  }
  return inspectSyntheticPulseAt(sessionId, channel, sample);
}

export function inspectPulseAtSync(
  sessionId: string,
  channel: number,
  sample: number
): PulseInspection | null {
  return inspectSyntheticPulseAt(sessionId, channel, sample);
}

export async function queryChannelActivity(
  sessionId: string,
  channels: number[],
  startSample: number,
  endSample: number
): Promise<ChannelActivityBounds[]> {
  if (isTauriRuntime()) {
    const raw = await invoke<
      {
        channel: number;
        first_visible_edge: number | null;
        last_visible_edge: number | null;
        prev_offscreen_edge: number | null;
        next_offscreen_edge: number | null;
      }[]
    >("query_channel_activity", {
      sessionId,
      channels,
      startSample: Math.max(0, Math.floor(startSample)),
      endSample: Math.max(1, Math.ceil(endSample)),
    });
    return raw.map((item) => ({
      channel: item.channel,
      firstVisibleEdge: item.first_visible_edge,
      lastVisibleEdge: item.last_visible_edge,
      prevOffscreenEdge: item.prev_offscreen_edge,
      nextOffscreenEdge: item.next_offscreen_edge,
    }));
  }
  return querySyntheticChannelActivity(sessionId, channels, startSample, endSample);
}

export function queryChannelActivitySync(
  sessionId: string,
  channels: number[],
  startSample: number,
  endSample: number
): ChannelActivityBounds[] {
  return querySyntheticChannelActivity(sessionId, channels, startSample, endSample);
}

export async function findGlitches(
  sessionId: string,
  channels: number[],
  rule: GlitchRule,
  sampleRate: number
): Promise<GlitchPulse[]> {
  if (isTauriRuntime()) {
    const mode =
      rule.mode === "single_sample"
        ? { mode: "single_sample" }
        : rule.mode === "max_width_ns"
          ? {
              mode: "max_width_samples",
              max_samples: Math.max(1, Math.floor((rule.maxNs / 1e9) * sampleRate)),
            }
          : { mode: "runt_ratio", ratio: rule.ratio };
    const list = await invoke<
      {
        channel: number;
        channel_name: string;
        start_sample: number;
        end_sample: number;
        width_samples: number;
        width_us: number;
        level: 0 | 1;
      }[]
    >("find_glitches", { sessionId, channels, mode, maxResults: 200 });
    return list.map((g) => ({
      id: `g-${g.channel}-${g.start_sample}`,
      channel: g.channel,
      channelName: g.channel_name,
      startSample: g.start_sample,
      endSample: g.end_sample,
      widthSamples: g.width_samples,
      widthUs: g.width_us,
      level: g.level,
    }));
  }
  return findSyntheticGlitches(sessionId, channels, rule);
}

export async function getChannelStats(
  sessionId: string,
  channel: number
): Promise<ChannelStatsSummary> {
  if (!isTauriRuntime()) return computeSyntheticStats(sessionId, channel);
  const st = await invoke<{
    channel: number;
    name: string;
    edge_count: number;
    duty_cycle: number;
    min_pulse_us: number | null;
    max_pulse_us: number | null;
    estimated_freq_hz: number | null;
  }>("channel_stats", { sessionId, channel });
  return {
    channel: st.channel,
    name: st.name,
    edgeCount: st.edge_count,
    dutyCycle: st.duty_cycle,
    minPulseUs: st.min_pulse_us,
    maxPulseUs: st.max_pulse_us,
    estimatedFreqHz: st.estimated_freq_hz,
  };
}

export async function runNativeDecoder(
  sessionId: string,
  analyzerId: string,
  decoderId: string,
  channels: Record<string, number>,
  options: Record<string, unknown>
): Promise<{
  frames: DecodedFrame[];
  elapsedMs: number;
  truncated: boolean;
  stopReason: string | null;
  cancelled: boolean;
}> {
  if (isTauriRuntime()) {
    const res = await invoke<{
      frames: {
        start_sample: number;
        end_sample: number;
        frame_type: string;
        label: string;
        fields: Record<string, unknown>;
        row: number;
        severity: "normal" | "info" | "warning" | "error";
      }[];
      elapsed_ms: number;
      truncated?: boolean;
      stop_reason?: string | null;
      cancelled?: boolean;
    }>("run_native_decoder", { sessionId, analyzerId, decoderId, channels, options });
    return {
      elapsedMs: Number(res.elapsed_ms.toFixed(2)),
      truncated: Boolean(res.truncated),
      stopReason: res.stop_reason ?? null,
      cancelled: Boolean(res.cancelled),
      frames: res.frames.map((f, idx) => ({
        id: `${analyzerId}-${idx}`,
        analyzerId,
        protocol: decoderId.toUpperCase(),
        layer: "ll",
        startSample: f.start_sample,
        endSample: f.end_sample,
        frameType: f.frame_type,
        label: f.label,
        row: f.row,
        severity: f.severity,
        fields: f.fields,
      })),
    };
  }
  const fallback = runSyntheticNativeDecoder(sessionId, analyzerId, decoderId, channels, options);
  return { ...fallback, truncated: false, stopReason: null, cancelled: false };
}

export async function cancelDecode(sessionId: string, analyzerId?: string): Promise<number> {
  if (isTauriRuntime()) {
    return invoke<number>("cancel_decode", {
      sessionId,
      analyzerId: analyzerId ?? null,
    });
  }
  return 0;
}

/**
 * One analyzer in the parent chain of a stacked script, exactly as configured in the UI.
 * The desktop backend executes this chain itself (reusing frames it already decoded)
 * instead of receiving the parent's frames over IPC.
 */
export interface UpstreamAnalyzerSpec {
  analyzerId: string;
  kind: "native" | "script";
  /** Native decoder id (`kind: "native"`). */
  decoderId?: string;
  /** Script source (`kind: "script"`). */
  source?: string;
  channels: Record<string, number>;
  options: Record<string, unknown>;
  parent?: UpstreamAnalyzerSpec | null;
}

interface BackendUpstreamNode {
  analyzer_id: string;
  kind: "native" | "script";
  decoder_id: string | null;
  source: string | null;
  channels: Record<string, number>;
  options: Record<string, unknown>;
  parent: BackendUpstreamNode | null;
}

function toBackendUpstreamNode(spec: UpstreamAnalyzerSpec): BackendUpstreamNode {
  return {
    analyzer_id: spec.analyzerId,
    kind: spec.kind,
    decoder_id: spec.kind === "native" ? (spec.decoderId ?? null) : null,
    source: spec.kind === "script" ? (spec.source ?? "") : null,
    channels: spec.channels,
    options: spec.options,
    parent: spec.parent ? toBackendUpstreamNode(spec.parent) : null,
  };
}

export async function runScriptDecoder(params: {
  sessionId: string;
  analyzerId: string;
  source: string;
  channels: Record<string, number>;
  options: Record<string, unknown>;
  /** Parent chain chosen in the UI; `null` runs the script with no upstream frames. */
  parent: UpstreamAnalyzerSpec | null;
  /** The parent's already-decoded frames (used by the browser-only preview runtime). */
  upstreamFrames: DecodedFrame[];
}): Promise<{
  ok: boolean;
  frames: DecodedFrame[];
  logs: string[];
  elapsedMs: number;
  diagnostic: ScriptDiagnostic | null;
}> {
  if (isTauriRuntime()) {
    const res = await invoke<{
      ok: boolean;
      frames: {
        start_sample: number;
        end_sample: number;
        frame_type: string;
        label: string;
        fields: Record<string, unknown>;
        row: number;
        severity: "normal" | "info" | "warning" | "error";
      }[];
      logs: string[];
      elapsed_ms: number;
      diagnostic: ScriptDiagnostic | null;
    }>("run_script_decoder", {
      request: {
        session_id: params.sessionId,
        analyzer_id: params.analyzerId,
        source: params.source,
        channels: params.channels,
        options: params.options,
        parent: params.parent ? toBackendUpstreamNode(params.parent) : null,
      },
    });
    return {
      ok: res.ok,
      logs: res.logs,
      elapsedMs: Number(res.elapsed_ms.toFixed(2)),
      diagnostic: res.diagnostic,
      frames: res.frames.map((f, idx) => ({
        id: `${params.analyzerId}-js-${idx}`,
        analyzerId: params.analyzerId,
        protocol: "JS HLA",
        layer: "hla",
        startSample: f.start_sample,
        endSample: f.end_sample,
        frameType: f.frame_type,
        label: f.label,
        row: f.row,
        severity: f.severity,
        fields: f.fields,
      })),
    };
  }
  return runSyntheticScriptDecoder(params);
}

// Native file dialogs are opened by the backend so it can record which paths the user
// actually picked; the file commands below refuse every other path.

export type OpenFileKind = "sr" | "js" | "firmware";
export type SaveFileKind = "sr" | "vcd" | "csv" | "js" | "json" | "png" | "zip";

async function pickOpenPath(kind: OpenFileKind): Promise<string | null> {
  if (!isTauriRuntime()) return null;
  const selected = await invoke<string | null>("pick_open_path", { kind });
  return typeof selected === "string" ? selected : null;
}

export async function pickOpenSrPath(): Promise<string | null> {
  return pickOpenPath("sr");
}

export async function pickOpenJsPath(): Promise<string | null> {
  return pickOpenPath("js");
}

export async function pickOpenFirmwarePath(): Promise<string | null> {
  return pickOpenPath("firmware");
}

export async function pickSavePath(
  defaultName: string,
  kind: SaveFileKind
): Promise<string | null> {
  if (!isTauriRuntime()) return null;
  const selected = await invoke<string | null>("pick_save_path", { defaultName, kind });
  return typeof selected === "string" ? selected : null;
}

const PATH_NOT_ALLOWED_PREFIX = "PATH_NOT_ALLOWED:";

/** True when a file command refused a path because the user never picked it in a dialog. */
export function isPathNotAllowedError(err: unknown): boolean {
  const raw = err instanceof Error ? err.message : String(err);
  return raw.includes(PATH_NOT_ALLOWED_PREFIX);
}

export async function readTextFile(path: string): Promise<string> {
  if (!isTauriRuntime()) {
    throw new Error("Local file reading requires the desktop Tauri runtime");
  }
  return invoke<string>("read_text_file", { path });
}

export async function writeTextFile(path: string, contents: string): Promise<void> {
  if (!isTauriRuntime()) {
    throw new Error("Local file writing requires the desktop Tauri runtime");
  }
  await invoke("write_text_file", { path, contents });
}

export async function writeBinaryFile(path: string, bytes: Uint8Array): Promise<void> {
  if (!isTauriRuntime()) {
    throw new Error("Local file writing requires the desktop Tauri runtime");
  }
  await invoke("write_binary_file", { path, bytes: Array.from(bytes) });
}

export type SaveGeneratedFileResult =
  | { status: "saved"; path: string }
  | { status: "downloaded"; fileName: string }
  | { status: "cancelled" };

/**
 * Save content the app generated (PNG snapshot, frame table export, ...).
 * In the desktop app this goes through the native save dialog and a backend write —
 * `<a download>` is not reliable inside Tauri webviews. The browser-only preview
 * falls back to a normal download.
 */
export async function saveGeneratedFile(params: {
  defaultName: string;
  kind: SaveFileKind;
  mime: string;
  data: string | Uint8Array;
}): Promise<SaveGeneratedFileResult> {
  const { defaultName, kind, mime, data } = params;
  if (isTauriRuntime()) {
    const dest = await pickSavePath(defaultName, kind);
    if (!dest) return { status: "cancelled" };
    if (typeof data === "string") {
      await writeTextFile(dest, data);
    } else {
      await writeBinaryFile(dest, data);
    }
    return { status: "saved", path: dest };
  }
  const blob = new Blob([data as BlobPart], { type: mime });
  const url = URL.createObjectURL(blob);
  const a = document.createElement("a");
  a.href = url;
  a.download = defaultName;
  a.click();
  URL.revokeObjectURL(url);
  return { status: "downloaded", fileName: defaultName };
}

/** Watchers are scoped to the tab (`sessionId`) that owns the analyzer. */
export async function watchJsFile(
  sessionId: string,
  analyzerId: string,
  path: string
): Promise<string> {
  if (!isTauriRuntime()) {
    throw new Error("File watching requires the desktop Tauri runtime");
  }
  return invoke<string>("watch_js_file", { sessionId, analyzerId, path });
}

export async function unwatchJsFile(sessionId: string, analyzerId: string): Promise<void> {
  if (!isTauriRuntime()) return;
  await invoke("unwatch_js_file", { sessionId, analyzerId });
}

export async function onJsFileChanged(
  handler: (event: {
    sessionId: string;
    analyzerId: string;
    path: string;
    source: string;
  }) => void
): Promise<() => void> {
  if (!isTauriRuntime()) {
    return () => {};
  }
  const unlisten = await listen<{
    session_id: string;
    analyzer_id: string;
    path: string;
    source: string;
  }>("js-script-changed", (ev) => {
    handler({
      sessionId: ev.payload.session_id,
      analyzerId: ev.payload.analyzer_id,
      path: ev.payload.path,
      source: ev.payload.source,
    });
  });
  return unlisten;
}

interface RawMcpActivityEvent {
  id: string;
  timestamp: string;
  tool: string;
  summary: string;
  elapsed_ms: number;
  status: string;
  jump_sample?: number | null;
  script_id?: string | null;
}

function mapRawMcpActivity(ev: RawMcpActivityEvent): McpActivityEntry {
  return {
    id: ev.id,
    timestamp: ev.timestamp,
    tool: ev.tool,
    summary: ev.summary,
    elapsedMs: Number(ev.elapsed_ms.toFixed(2)),
    status: ev.status === "error" ? "error" : "ok",
    jumpSample: ev.jump_sample ?? undefined,
    scriptId: ev.script_id ?? undefined,
  };
}

export async function getRecentMcpActivity(limit = 50): Promise<McpActivityEntry[]> {
  if (!isTauriRuntime()) return [];
  const raw = await invoke<RawMcpActivityEvent[]>("get_recent_mcp_activity", { limit });
  return raw.map(mapRawMcpActivity);
}

export function isMcpBridgeAvailable(): boolean {
  return isTauriRuntime();
}

export async function getMcpAllowLiveCapture(): Promise<boolean> {
  if (!isTauriRuntime()) return false;
  return invoke<boolean>("get_mcp_allow_live_capture");
}

export async function setMcpAllowLiveCapture(allow: boolean): Promise<boolean> {
  if (!isTauriRuntime()) return allow;
  return invoke<boolean>("set_mcp_allow_live_capture", { allow });
}

export async function triggerTestMcpActivity(): Promise<boolean> {
  if (!isTauriRuntime()) return false;
  return invoke<boolean>("record_test_mcp_activity");
}

export async function onMcpActivity(
  handler: (entry: McpActivityEntry) => void
): Promise<() => void> {
  if (!isTauriRuntime()) {
    return () => {};
  }
  const unlisten = await listen<RawMcpActivityEvent>("mcp-activity", (ev) => {
    handler(mapRawMcpActivity(ev.payload));
  });
  return unlisten;
}

export interface CaptureProgressEvent {
  sessionId: string;
  captureId?: string;
  phase:
    | "arming"
    | "waiting_trigger"
    | "acquiring"
    | "streaming"
    | "downloading"
    | "finalizing"
    | "done";
  sampleRate: number;
  samplesCaptured: number;
  targetSamples: number;
  percent: number;
  continuous: boolean;
  memoryBytes: number;
  memoryLimitBytes: number;
  diskBytes: number;
  compressionRatio: number;
}

/** Stops only the named acquisition: a Stop delivered late must not end the next one. */
export async function stopCapture(sessionId: string, captureId: string): Promise<boolean> {
  if (!isTauriRuntime()) return false;
  return invoke<boolean>("stop_capture", { sessionId, captureId });
}

/** Tell the backend whether closing the app would lose something. */
export async function setUnsavedWork(unsaved: boolean | null): Promise<void> {
  if (isTauriRuntime()) await invoke("set_unsaved_work", { unsaved });
}

/** The quit confirmation is on its way to the user (see {@link onQuitRequested}). */
export async function acknowledgeQuitRequest(): Promise<void> {
  if (isTauriRuntime()) await invoke("acknowledge_quit_request");
}

export async function confirmQuit(openTabs: string[] | null): Promise<void> {
  if (isTauriRuntime()) await invoke("confirm_quit", { openTabs });
}

/** The user tried to close the app while the backend knew about unsaved work. */
export async function onQuitRequested(handler: () => void): Promise<() => void> {
  if (!isTauriRuntime()) return () => {};
  return listen("quit-requested", () => handler());
}

export async function onCaptureProgress(
  handler: (ev: CaptureProgressEvent) => void
): Promise<() => void> {
  if (!isTauriRuntime()) {
    return () => {};
  }
  const unlisten = await listen<{
    session_id: string;
    capture_id?: string | null;
    phase: CaptureProgressEvent["phase"];
    sample_rate: number;
    samples_captured: number;
    target_samples: number;
    percent: number;
    continuous?: boolean;
    memory_bytes?: number;
    memory_limit_bytes?: number;
    disk_bytes?: number;
    compression_ratio?: number;
  }>("capture-progress", (ev) => {
    handler({
      sessionId: ev.payload.session_id,
      captureId: ev.payload.capture_id ?? undefined,
      phase: ev.payload.phase,
      sampleRate: ev.payload.sample_rate,
      samplesCaptured: ev.payload.samples_captured,
      targetSamples: ev.payload.target_samples,
      percent: ev.payload.percent,
      continuous: Boolean(ev.payload.continuous),
      memoryBytes: ev.payload.memory_bytes ?? 0,
      memoryLimitBytes: ev.payload.memory_limit_bytes ?? 0,
      diskBytes: ev.payload.disk_bytes ?? 0,
      compressionRatio: ev.payload.compression_ratio ?? 1.0,
    });
  });
  return unlisten;
}

export function logFrontendEvent(
  source: string,
  message: string,
  level: "ERROR" | "WARN" | "INFO" = "ERROR"
): void {
  if (level === "ERROR") {
    console.error(`[${source}] ${message}`);
  } else if (level === "WARN") {
    console.warn(`[${source}] ${message}`);
  }
  if (!isTauriRuntime()) return;
  void invoke("log_frontend_event", { level, source, message }).catch(() => {});
}

export async function getDesktopLogPath(): Promise<string | null> {
  if (!isTauriRuntime()) return null;
  return invoke<string | null>("get_desktop_log_path");
}

export interface FirmwareRequiredPayload {
  driverId: string;
  model: string;
  filename: string;
  hint: string;
  installDir: string | null;
  releaseVersion: string;
  releaseUrl: string;
  license: string;
}

export interface Fx2FirmwareInstallResult {
  install_dir: string;
  installed_files: string[];
  source: string;
  version: string;
  sha256: string;
}

export interface Fx2FirmwareProfileStatus {
  vid_pid: string;
  model: string;
  filename: string;
  expects_firmware_upload: boolean;
  installed: boolean;
  resolved_path?: string | null;
}

export interface Fx2FirmwareStatus {
  install_dir: string | null;
  release_version: string;
  release_url: string;
  release_sha256: string;
  license: string;
  all_installed: boolean;
  profiles: Fx2FirmwareProfileStatus[];
}

const FIRMWARE_REQUIRED_PREFIX = "FIRMWARE_REQUIRED:";

export function parseFirmwareRequiredError(err: unknown): FirmwareRequiredPayload | null {
  const raw = err instanceof Error ? err.message : String(err);
  const idx = raw.indexOf(FIRMWARE_REQUIRED_PREFIX);
  if (idx === -1) return null;
  const jsonPart = raw.slice(idx + FIRMWARE_REQUIRED_PREFIX.length).trim();
  try {
    const parsed = JSON.parse(jsonPart) as Partial<FirmwareRequiredPayload>;
    if (
      typeof parsed.driverId === "string" &&
      typeof parsed.model === "string" &&
      typeof parsed.filename === "string"
    ) {
      return {
        driverId: parsed.driverId,
        model: parsed.model,
        filename: parsed.filename,
        hint: typeof parsed.hint === "string" ? parsed.hint : "",
        installDir: typeof parsed.installDir === "string" ? parsed.installDir : null,
        releaseVersion:
          typeof parsed.releaseVersion === "string" ? parsed.releaseVersion : "0.1.7",
        releaseUrl:
          typeof parsed.releaseUrl === "string"
            ? parsed.releaseUrl
            : "https://sigrok.org/download/binary/sigrok-firmware-fx2lafw/sigrok-firmware-fx2lafw-bin-0.1.7.tar.gz",
        license: typeof parsed.license === "string" ? parsed.license : "GPL-2.0-or-later",
      };
    }
  } catch {
    return null;
  }
  return null;
}

export async function getFx2FirmwareStatus(): Promise<Fx2FirmwareStatus | null> {
  if (!isTauriRuntime()) return null;
  return invoke<Fx2FirmwareStatus>("get_fx2_firmware_status");
}

export async function installFx2Firmware(): Promise<Fx2FirmwareInstallResult> {
  if (!isTauriRuntime()) {
    throw new Error("Firmware installation is only available in the desktop app.");
  }
  return invoke<Fx2FirmwareInstallResult>("install_fx2_firmware");
}

export async function importFx2FirmwareFile(
  path: string,
  targetFilename?: string | null
): Promise<Fx2FirmwareInstallResult> {
  if (!isTauriRuntime()) {
    throw new Error("Firmware import is only available in the desktop app.");
  }
  return invoke<Fx2FirmwareInstallResult>("import_fx2_firmware_file", {
    path,
    targetFilename: targetFilename ?? null,
  });
}

// ---------------------------------------------------------------------------
// Telemetry, crash reports & diagnostics bundle (v0.5.0 hardening Step 2A)
// ---------------------------------------------------------------------------

export type TelemetryDecision = "undecided" | "enabled" | "disabled";

export interface TelemetryStatus {
  decision: TelemetryDecision;
  effective_enabled: boolean;
  endpoint_configured: boolean;
  env_disabled: boolean;
  env_disabled_reason: string | null;
  events_sent_this_session: number;
  events_dropped_rate_limit: number;
}

export interface CrashReport {
  schema: string;
  id: string;
  timestamp_ms: number;
  app: string;
  version: string;
  os: string;
  arch: string;
  kind: string;
  source: string;
  message: string;
  backtrace: string | null;
  context: Record<string, string>;
  telemetry_sent: boolean;
}

export interface ExportDiagnosticsRequest {
  dest_path: string;
  session_id?: string | null;
  slice_start?: number | null;
  slice_end?: number | null;
  session_json?: string | null;
  include_js_source: boolean;
}

export interface DiagnosticBundleResult {
  path: string;
  size_bytes: number;
  entries: string[];
  crash_count: number;
  included_log: boolean;
  included_reproducer: boolean;
}

const TELEMETRY_DECISION_KEY = "bus-badger-telemetry-decision";

function browserTelemetryStatus(decision: TelemetryDecision): TelemetryStatus {
  return {
    decision,
    effective_enabled: false,
    endpoint_configured: false,
    env_disabled: false,
    env_disabled_reason: null,
    events_sent_this_session: 0,
    events_dropped_rate_limit: 0,
  };
}

function readBrowserTelemetryDecision(): TelemetryDecision {
  try {
    if (typeof window === "undefined") return "undecided";
    const raw = window.localStorage.getItem(TELEMETRY_DECISION_KEY);
    if (raw === "enabled" || raw === "disabled" || raw === "undecided") return raw;
    return "undecided";
  } catch {
    return "undecided";
  }
}

export async function getTelemetryStatus(): Promise<TelemetryStatus> {
  if (isTauriRuntime()) {
    return invoke<TelemetryStatus>("get_telemetry_status");
  }
  return browserTelemetryStatus(readBrowserTelemetryDecision());
}

export async function setTelemetryDecision(
  decision: "enabled" | "disabled"
): Promise<TelemetryStatus> {
  if (isTauriRuntime()) {
    return invoke<TelemetryStatus>("set_telemetry_decision", { decision });
  }
  try {
    if (typeof window !== "undefined") {
      window.localStorage.setItem(TELEMETRY_DECISION_KEY, decision);
    }
  } catch {
    // storage unavailable — status still reflects the in-memory choice
  }
  return browserTelemetryStatus(decision);
}

export async function previewTelemetrySample(): Promise<string> {
  if (isTauriRuntime()) {
    return invoke<string>("preview_telemetry_sample");
  }
  return JSON.stringify(
    {
      event_id: "00000000000000000000000000000000",
      platform: "rust",
      level: "error",
      release: "bus-badger@0.7.0",
      environment: "production",
      tags: {
        os: "windows",
        arch: "x86_64",
        version: "0.7.0",
      },
      exception: {
        values: [
          {
            type: "Error",
            value: "Example scrubbed error message",
            stacktrace: {
              frames: [
                { filename: "app.js", function: "exampleDecoder", lineno: 1 },
              ],
            },
          },
        ],
      },
      breadcrumbs: {
        values: [
          {
            timestamp: 0,
            category: "diagnostics",
            message: "Captured a scrubbed diagnostic event (sample payload)",
            level: "info",
          },
        ],
      },
    },
    null,
    2
  );
}

export async function listPendingCrashReports(): Promise<CrashReport[]> {
  if (isTauriRuntime()) {
    return invoke<CrashReport[]>("list_pending_crash_reports");
  }
  return [];
}

export async function dismissCrashReport(id: string): Promise<boolean> {
  if (isTauriRuntime()) {
    return invoke<boolean>("dismiss_crash_report", { id });
  }
  return false;
}

export async function reportFrontendCrash(
  kind: string,
  source: string,
  message: string,
  backtrace?: string | null
): Promise<CrashReport | null> {
  if (!isTauriRuntime()) {
    console.error(`[${source}] ${message}`, backtrace ?? "");
    return null;
  }
  try {
    return await invoke<CrashReport>("report_frontend_crash", {
      kind,
      source,
      message,
      backtrace: backtrace ?? null,
    });
  } catch {
    // Never let crash reporting crash the error boundary recursively.
    return null;
  }
}

export async function sendCrashReportTelemetry(id: string): Promise<boolean> {
  if (isTauriRuntime()) {
    return invoke<boolean>("send_crash_report_telemetry", { id });
  }
  return false;
}

export async function getSanitizedDoctorSummary(): Promise<Record<string, unknown>> {
  if (isTauriRuntime()) {
    return invoke<Record<string, unknown>>("get_sanitized_doctor_summary");
  }
  return {
    ok: true,
    os: "browser",
    arch: "web",
    version: "0.7.0",
    detected_devices: [],
    native_decoders: ["uart", "spi", "i2c", "can", "onewire", "i2s", "swd"],
    usb_hint: "Browser preview mode — USB hardware requires the desktop app.",
  };
}

export async function pickSaveDiagnosticsZipPath(
  defaultName: string
): Promise<string | null> {
  return pickSavePath(defaultName, "zip");
}

export async function exportDiagnosticsBundle(
  req: ExportDiagnosticsRequest
): Promise<DiagnosticBundleResult> {
  if (!isTauriRuntime()) {
    throw new Error(
      "Diagnostics bundle export requires the desktop app (browser preview mode)."
    );
  }
  return invoke<DiagnosticBundleResult>("export_diagnostics_bundle", { req });
}

export async function openGitHubIssueUrl(url: string): Promise<void> {
  if (!isAllowedGitHubIssueUrl(url)) {
    throw new Error(
      "Refusing to open URL: only https://github.com/fred314159265/bus-badger/issues links are allowed."
    );
  }
  if (isTauriRuntime()) {
    await invoke<void>("open_github_issue_url", { url });
    return;
  }
  window.open(url, "_blank", "noopener,noreferrer");
}



export function inspectCanFrame(
  sessionId: string,
  channels: Record<string, number>,
  options: Record<string, unknown>,
  start: number,
  end: number
): Promise<Record<string, unknown> | null> {
  return invoke("inspect_can_frame", { sessionId, channels, options, start, end });
}

export function inspectUartFrame(
  sessionId: string,
  channel: number,
  options: Record<string, unknown>,
  start: number,
  end: number
): Promise<Record<string, unknown> | null> {
  return invoke("inspect_uart_frame", { sessionId, channel, options, start, end });
}

export function inspectClockFrame(
  sessionId: string, decoder: string, channels: Record<string, number>,
  options: Record<string, unknown>, range: [number, number, number]
): Promise<Record<string, unknown> | null> {
  return invoke("inspect_clock_frame", { sessionId, decoder, channels, options, range });
}
