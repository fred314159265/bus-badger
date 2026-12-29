import {
  findGlitches,
  loadSrBytes,
  loadSrFile,
  runBackendCapture,
  type BackendDeviceInfo,
  type CaptureSummaryResult,
  type SrLoadProgressEvent,
} from "../backend/api";
import { TMP102_HLA_SOURCE, W25Q_FLASH_HLA_SOURCE } from "../templates/jsTemplates";
import type {
  AnalyzerInstance,
  BusGroup,
  CaptureTab,
  ChannelConfig,
  GlitchPulse,
  GlitchRule,
  HardwareAcquisitionSettings,
} from "../types/studio";
import { getNativeRowLabels } from "../utils/decoderConfig";
import { sanitizeHardwareSettings } from "../utils/hardwareLimits";
import { parseSessionJson } from "../utils/sessionFile";
import { rerunAnalyzers } from "./analyzerRunner";
import { SIGNAL_PALETTE, emptyTriggerStage, syncChannelsToTier } from "./tabsStore";

// Builders for the three kinds of tab: a ready-to-capture hardware session, the
// built-in demo capture, and a capture loaded from a `.sr` archive.

// Wiring of the built-in demo capture (UART on D0, SPI on D1..D4, I2C on D5..D6, PWM above).
function demoGroupForChannel(index: number): { groupId: string | null; color: string } {
  if (index === 0) return { groupId: "grp-uart", color: "#38bdf8" };
  if (index >= 1 && index <= 4) return { groupId: "grp-spi", color: "#34d399" };
  if (index >= 5 && index <= 6) return { groupId: "grp-i2c", color: "#fbbf24" };
  return { groupId: "grp-pwm", color: "#f472b6" };
}

function demoGroups(channelCount: number): BusGroup[] {
  const base: BusGroup[] = [
    { id: "grp-uart", name: "UART0", color: "#38bdf8", collapsed: false },
    { id: "grp-spi", name: "SPI0", color: "#34d399", collapsed: false },
    { id: "grp-i2c", name: "I2C0", color: "#fbbf24", collapsed: false },
    { id: "grp-pwm", name: channelCount > 8 ? "PWM / GPIO" : "PWM", color: "#f472b6", collapsed: false },
  ];
  return base;
}

export function selectGlitchChannels(
  channels: ChannelConfig[],
  scope: "all" | "non_clock" | "selected"
): number[] {
  const visible = channels.filter((c) => c.visible);
  if (scope === "all") return visible.map((c) => c.index);
  if (scope === "selected") {
    const pwm = visible.filter((c) => c.index >= 7);
    return pwm.length > 0 ? pwm.map((c) => c.index) : visible.map((c) => c.index);
  }
  // non_clock: exclude CLK / SCL lines so fast clocks are never flagged
  return visible
    .filter((c) => !/clk|scl/i.test(c.name))
    .map((c) => c.index);
}

export function isDemoDeviceId(deviceId: string): boolean {
  return !deviceId || deviceId === "demo" || deviceId === "demo:default";
}

export function createReadyHardwareTab(params: {
  id: string;
  device: BackendDeviceInfo;
}): CaptureTab {
  const { id, device } = params;
  const maxCh = device.capabilities.max_channels >= 16 ? 16 : 8;
  // Prefer USB Stream mode by default so real-time live display + multi-second captures work immediately
  const streamPreset = device.capabilities.presets.find(
    (p) => p.mode === "stream" && p.max_channels >= maxCh
  );
  const defaultPreset =
    streamPreset ??
    device.capabilities.presets.find((p) => p.mode === "buffer") ??
    device.capabilities.presets[0];
  const acqMode =
    defaultPreset?.mode === "stream"
      ? "stream"
      : device.capabilities.supports_rle
        ? "buffer_rle"
        : "buffer";
  const sampleRateHz = defaultPreset?.supported_rates.includes(10_000_000)
    ? 10_000_000
    : defaultPreset?.supported_rates.includes(1_000_000)
      ? 1_000_000
      : (defaultPreset?.max_sample_rate ?? 1_000_000);
  const vthVolts = device.capabilities.voltage_threshold?.default_volts ?? 1.65;

  const rawHw: HardwareAcquisitionSettings = {
    deviceId: device.id,
    deviceName: device.model,
    channelTier: maxCh,
    sampleRateHz,
    sampleCount: Math.min(20_000_000, Math.max(200_000, sampleRateHz)),
    continuous: false,
    vthVolts,
    vthLabel: vthVolts === 1.65 ? "3.3V CMOS" : `${vthVolts}V`,
    acqMode,
    runMode: "single",
    trigger: {
      enabled: false,
      preTriggerPercent: 10,
      stages: [emptyTriggerStage()],
    },
  };
  const hardware = sanitizeHardwareSettings(rawHw, device);
  const channels = syncChannelsToTier([], hardware.channelTier, true);

  return {
    id,
    title: `${device.model} — Live`,
    kind: "live",
    dirty: false,
    recordedSampleRate: hardware.sampleRateHz,
    recordedSampleCount: 0,
    triggerSample: null,
    memoryBytes: 0,
    hardware,
    channels,
    groups: [],
    analyzers: [],
    glitches: [],
    glitchRule: { mode: "runt_ratio", ratio: 0.2 },
    glitchScope: "non_clock",
    cursorsEnabled: false,
    snapEnabled: true,
    cursorA: { sample: 0 },
    cursorB: { sample: 0 },
    markers: [],
    viewport: { startSample: 0, endSample: 1000 },
    zoomHistory: [],
    zoomFuture: [],
  };
}

/**
 * Build a tab around the built-in demo capture (simulated UART/SPI/I2C/PWM signals)
 * with its starter decoder stack. Only ever created on an explicit "demo" action, or
 * as the default document of the browser-only preview.
 */
export async function createDemoTab(params: {
  id: string;
  title: string;
  channelCount: 8 | 16;
  sampleRate: number;
  sampleCount: number;
  mode?: "stream" | "buffer";
  rleEnabled?: boolean;
  voltageThresholdV?: number;
}): Promise<CaptureTab> {
  const cap = await runBackendCapture({
    sessionId: params.id,
    device: "demo:default",
    channelCount: params.channelCount,
    sampleRate: params.sampleRate,
    sampleCount: params.sampleCount,
    mode: params.mode,
    rleEnabled: params.rleEnabled,
    voltageThresholdV: params.voltageThresholdV,
  });

  const channels: ChannelConfig[] = cap.channels.map((c) => {
    const meta = demoGroupForChannel(c.index);
    return {
      index: c.index,
      name: c.name,
      color: meta.color,
      visible: c.index < 12, // Keep 12 active visible by default on 16ch; D12..D15 idle toggleable
      groupId: meta.groupId,
      initialLevel: c.initialLevel,
      finalLevel: c.finalLevel,
      edgeCount: c.edgeCount,
      stuckLevel: c.stuckLevel,
    };
  });

  // Starter stack matching the demo generator. The two HLAs are in-memory scripts:
  // nothing on disk is being watched, so `watching` stays false.
  const starter: AnalyzerInstance[] = [
    {
      id: "an-uart",
      decoderId: "uart",
      name: "UART0",
      kind: "native",
      enabled: true,
      expanded: true,
      radix: "ascii",
      channels: { rx: 0 },
      options: { baud: 115200 },
      frames: [],
      rowLabels: ["UART0 Bytes"],
    },
    {
      id: "an-spi",
      decoderId: "spi",
      name: "SPI0",
      kind: "native",
      enabled: true,
      expanded: true,
      radix: "hex",
      channels: { clk: 1, mosi: 2, miso: 3, cs: 4 },
      options: { cpol: 0, cpha: 0 },
      frames: [],
      rowLabels: ["SPI0 MOSI/MISO", "SPI0 Transactions"],
    },
    {
      id: "an-w25q",
      decoderId: "w25q-flash-hla",
      name: "W25Q Flash [HLA]",
      kind: "js_hla",
      parentId: "an-spi",
      enabled: true,
      expanded: true,
      radix: "hex",
      channels: {},
      options: {},
      source: W25Q_FLASH_HLA_SOURCE,
      fileName: "w25q_flash_hla.js",
      watching: false,
      frames: [],
      rowLabels: ["W25Q Flash [HLA]"],
    },
    {
      id: "an-i2c",
      decoderId: "i2c",
      name: "I2C0",
      kind: "native",
      enabled: true,
      expanded: true,
      radix: "hex",
      channels: { scl: 5, sda: 6 },
      options: {},
      frames: [],
      rowLabels: ["I2C0"],
    },
    {
      id: "an-tmp102",
      decoderId: "tmp102-hla",
      name: "TMP102 [JS HLA]",
      kind: "js_hla",
      parentId: "an-i2c",
      enabled: true,
      expanded: true,
      radix: "hex",
      channels: {},
      options: {},
      source: TMP102_HLA_SOURCE,
      fileName: "tmp102_hla.js",
      watching: false,
      frames: [],
      rowLabels: ["TMP102 [JS HLA]"],
    },
  ];
  const { analyzers } = await rerunAnalyzers(params.id, starter, { freshData: true });

  const glitchRule: GlitchRule = { mode: "runt_ratio", ratio: 0.2 };
  const glitchScope = "non_clock" as const;
  // The backend already holds the new capture, so a failed scan must not discard the tab.
  const glitches = await findGlitches(
    params.id,
    selectGlitchChannels(channels, glitchScope),
    glitchRule,
    cap.sampleRate
  ).catch(() => []);

  // Frame initial viewport tightly around the trigger + active protocol bursts
  const origin = cap.triggerSample ?? 0;
  const initStart = Math.max(0, origin - 160);
  const initEnd = Math.min(cap.sampleCount, origin + 1850);
  const curA = origin + 35;
  const curB = origin + 307;

  return {
    id: params.id,
    title: params.title,
    kind: "demo",
    dirty: false,
    recordedSampleRate: cap.sampleRate,
    recordedSampleCount: cap.sampleCount,
    triggerSample: cap.triggerSample,
    memoryBytes: cap.memoryBytes,
    rleRatio: undefined,
    hardware: {
      deviceId: "demo:default",
      deviceName: "Demo Simulator",
      channelTier: params.channelCount,
      sampleRateHz: cap.sampleRate,
      sampleCount: cap.sampleCount,
      continuous: false,
      vthVolts: 1.65,
      vthLabel: "3.3V CMOS",
      acqMode: "stream",
      runMode: "single",
      // The simulator has no trigger engine, so no trigger condition is pre-armed.
      trigger: {
        enabled: false,
        preTriggerPercent: 10,
        stages: [emptyTriggerStage()],
      },
    },
    channels,
    groups: demoGroups(params.channelCount),
    analyzers,
    glitches,
    glitchRule,
    glitchScope,
    cursorsEnabled: true,
    snapEnabled: true,
    cursorA: { sample: curA, snappedChannel: 4, snappedEdge: "F" },
    cursorB: { sample: curB, snappedChannel: 4, snappedEdge: "R" },
    markers: [
      { id: "m-1", label: "M1", sample: origin + 30, color: "#0ea5e9" },
      { id: "m-2", label: "M2", sample: origin + 640, color: "#10b981" },
    ],
    viewport: { startSample: initStart, endSample: initEnd },
    zoomHistory: [],
    zoomFuture: [],
  };
}

export function pathBasename(p: string): string {
  const parts = p.split(/[\\/]/);
  return parts[parts.length - 1] || p;
}

/**
 * Turn a loaded capture plus its optional `bus-badger-session.json` sidecar (v1 or v2)
 * into a tab: channel names/colours/groups, decoder stack, markers, cursors, viewport
 * and trigger configuration are restored, and the decoders re-run on the loaded data.
 */
export async function hydrateLoadedSrFromSummary(
  id: string,
  title: string,
  filePath: string | undefined,
  cap: CaptureSummaryResult & { sessionJson?: string | null }
): Promise<{ tab: CaptureTab; restoredSession: boolean; warnings: string[] }> {
  const saved = parseSessionJson(cap.sessionJson, { captureFilePath: filePath });
  const savedChannels = new Map((saved?.channels ?? []).map((c) => [c.index, c]));

  const channels: ChannelConfig[] = cap.channels.map((c) => {
    const ov = savedChannels.get(c.index);
    const trimmedSaved = ov?.name?.trim();
    const trimmedMeta = c.name?.trim();
    return {
      index: c.index,
      name: trimmedSaved || trimmedMeta || `D${c.index}`,
      color: ov?.color ?? SIGNAL_PALETTE[c.index % SIGNAL_PALETTE.length],
      visible: ov?.visible ?? true,
      groupId: ov?.groupId ?? null,
      initialLevel: c.initialLevel,
      finalLevel: c.finalLevel,
      edgeCount: c.edgeCount,
      stuckLevel: c.stuckLevel,
    };
  });

  const restored: AnalyzerInstance[] = (saved?.analyzers ?? []).map((a) =>
    a.kind === "native"
      ? {
          id: a.id,
          decoderId: a.decoderId,
          name: a.name,
          kind: "native",
          enabled: a.enabled,
          expanded: true,
          radix: a.radix ?? (a.decoderId === "uart" ? "ascii" : "hex"),
          showCanStatusRow: a.showCanStatusRow,
          channels: a.channels,
          options: a.options,
          frames: [],
          rowLabels: getNativeRowLabels(a.decoderId, a.name),
        }
      : {
          id: a.id,
          decoderId: a.decoderId,
          name: a.name,
          kind: a.kind,
          parentId: a.parentId,
          enabled: a.enabled,
          expanded: true,
          radix: a.radix ?? "hex",
          channels: a.channels,
          options: a.options,
          source: a.source ?? "",
          fileName: a.fileName,
          filePath: a.filePath,
          // A saved path is only a remembered location: nothing is watched until the
          // user re-opens the script through the file dialog.
          watching: false,
          logs: [],
          frames: [],
          rowLabels: [a.name],
        }
  );
  // One run path for every stack: parents first, each HLA on its configured parent chain.
  const { analyzers } = await rerunAnalyzers(id, restored, { freshData: true });

  const glitchRule: GlitchRule = { mode: "runt_ratio", ratio: 0.2 };
  const glitchScope = "non_clock" as const;
  // Populated asynchronously after the tab opens so huge captures render immediately
  const glitches: GlitchPulse[] = [];

  const span = Math.max(1, cap.sampleCount);
  const curA = Math.min(span, Math.max(0, saved?.cursors.a ?? Math.floor(span * 0.15)));
  const curB = Math.min(span, Math.max(0, saved?.cursors.b ?? Math.floor(span * 0.35)));
  const restoredTriggerSample: number | null =
    cap.triggerSample != null
      ? cap.triggerSample
      : typeof saved?.triggerSample === "number"
        ? Math.max(0, Math.min(cap.sampleCount, saved.triggerSample))
        : null;

  let viewport = { startSample: 0, endSample: span };
  if (saved?.viewport) {
    const start = Math.max(0, Math.min(span - 1, saved.viewport.startSample));
    const end = Math.max(start + 1, Math.min(span, saved.viewport.endSample));
    viewport = { startSample: start, endSample: end };
  }

  return {
    restoredSession: saved !== null,
    warnings: cap.warnings ?? [],
    tab: {
      id,
      title,
      kind: "file",
      filePath,
      partiallyLoaded: (cap.warnings ?? []).length > 0,
      dirty: false,
      recordedSampleRate: cap.sampleRate,
      recordedSampleCount: cap.sampleCount,
      triggerSample: restoredTriggerSample,
      memoryBytes: cap.memoryBytes,
      hardware: {
        deviceId: "file",
        deviceName: "Offline Archive",
        channelTier: channels.length > 8 ? 16 : 8,
        sampleRateHz: cap.sampleRate,
        sampleCount: cap.sampleCount,
        continuous: false,
        vthVolts: 1.65,
        vthLabel: "3.3V CMOS",
        acqMode: "stream",
        runMode: "single",
        trigger: saved?.trigger ?? {
          enabled: false,
          preTriggerPercent: 10,
          stages: [emptyTriggerStage()],
        },
      },
      channels,
      groups: saved?.groups ?? [],
      analyzers,
      glitches,
      glitchRule,
      glitchScope,
      cursorsEnabled: true,
      snapEnabled: true,
      cursorA: { sample: curA },
      cursorB: { sample: curB },
      markers: saved?.markers ?? [],
      viewport,
      zoomHistory: [],
      zoomFuture: [],
    },
  };
}

export async function hydrateLoadedSrTab(
  id: string,
  path: string
): Promise<{ tab: CaptureTab; restoredSession: boolean; warnings: string[] }> {
  const cap = await loadSrFile(id, path);
  return hydrateLoadedSrFromSummary(id, pathBasename(path), path, cap);
}

export async function hydrateLoadedSrBytes(
  id: string,
  fileName: string,
  bytes: Uint8Array,
  onProgress?: (ev: SrLoadProgressEvent) => void
): Promise<{ tab: CaptureTab; restoredSession: boolean; warnings: string[] }> {
  const cap = await loadSrBytes(id, bytes, onProgress);
  return hydrateLoadedSrFromSummary(id, fileName, undefined, cap);
}

