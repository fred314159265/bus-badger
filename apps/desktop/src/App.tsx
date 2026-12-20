import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import {
  exportCaptureFile,
  findGlitches,
  getRecentMcpActivity,
  isTauriRuntime,
  listDevices,
  loadSrBytes,
  loadSrFile,
  logFrontendEvent,
  onCaptureProgress,
  onJsFileChanged,
  onMcpActivity,
  onNativeFileDrop,
  onSrLoadProgress,
  pickOpenJsPath,
  pickOpenSrPath,
  pickSavePath,
  renameChannelBackend,
  runBackendCapture,
  runNativeDecoder,
  runScriptDecoder,
  saveSrFile,
  stopCapture,
  unwatchJsFile,
  watchJsFile,
  writeTextFile,
  type BackendDeviceInfo,
  type BackendTriggerSpec,
  type CaptureProgressEvent,
  type CaptureSummaryResult,
  type SrLoadProgressEvent,
} from "./backend/api";
import { BottomWorkbench } from "./components/BottomWorkbench";
import { ContextualBar } from "./components/ContextualBar";
import { ExportModal, serializeSessionJson } from "./components/ExportModal";
import { MinimapStrip } from "./components/MinimapStrip";
import { RightInspector } from "./components/RightInspector";
import {
  JS_STUDIO_CHANNEL,
  type JsStudioSyncSnapshot,
} from "./components/StandaloneJsStudio";
import { StatusBar } from "./components/StatusBar";
import { TopTabBar } from "./components/TopTabBar";
import { TriggerMatrixDrawer } from "./components/TriggerMatrixDrawer";
import { WaveformViewport } from "./components/WaveformViewport";
import {
  buildLlmDecoderPrompt,
  JS_TEMPLATES,
  TMP102_HLA_SOURCE,
  W25Q_FLASH_HLA_SOURCE,
} from "./templates/jsTemplates";
import {
  getDefaultDecoderOptions,
  normalizeNativeOptions,
  pickDefaultDecoderChannels,
} from "./utils/decoderConfig";
import { sanitizeHardwareSettings } from "./utils/hardwareLimits";
import type {
  AnalyzerInstance,
  BusGroup,
  CaptureRunMode,
  CaptureTab,
  ChannelConfig,
  DecodedFrame,
  GlitchPulse,
  GlitchRule,
  HardwareAcquisitionSettings,
  InspectorTab,
  McpActivityEntry,
  RadixFormat,
  ThemeMode,
  TriggerCondition,
  WorkbenchDock,
  WorkbenchTab,
} from "./types/studio";

const SIGNAL_PALETTE = [
  "#38bdf8", // UART sky
  "#34d399", // SPI emerald
  "#fbbf24", // I2C amber
  "#f472b6", // PWM/GPIO rose
  "#60a5fa",
  "#4ade80",
  "#22d3ee",
  "#fb923c",
];

const MARKER_PALETTE = ["#0ea5e9", "#10b981", "#f59e0b", "#6366f1"];

function groupForChannel(index: number): { groupId: string | null; color: string } {
  if (index === 0) return { groupId: "grp-uart", color: "#38bdf8" };
  if (index >= 1 && index <= 4) return { groupId: "grp-spi", color: "#34d399" };
  if (index >= 5 && index <= 6) return { groupId: "grp-i2c", color: "#fbbf24" };
  return { groupId: "grp-pwm", color: "#f472b6" };
}

function defaultGroups(channelCount: number): BusGroup[] {
  const base: BusGroup[] = [
    { id: "grp-uart", name: "UART0", color: "#38bdf8", collapsed: false },
    { id: "grp-spi", name: "SPI0", color: "#34d399", collapsed: false },
    { id: "grp-i2c", name: "I2C0", color: "#fbbf24", collapsed: false },
    { id: "grp-pwm", name: channelCount > 8 ? "PWM / GPIO" : "PWM", color: "#f472b6", collapsed: false },
  ];
  return base;
}

function buildCliCommand(tab: CaptureTab): string {
  const activeDecoders = tab.analyzers
    .filter((a) => a.enabled)
    .map((a) => {
      if (a.kind === "native") return `--decode ${a.decoderId}`;
      return `--script ${a.fileName ?? `${a.decoderId}.js`}`;
    })
    .join(" ");

  if (tab.kind === "file") {
    return `bus-badger decode ${tab.title} ${activeDecoders}`.trim();
  }
  const hw = tab.hardware;
  return `bus-badger capture --device ${hw.deviceId} --rate ${hw.sampleRateHz} --samples ${hw.sampleCount} --vth ${hw.vthVolts} ${activeDecoders}`.trim();
}

function selectGlitchChannels(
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

function isDemoDeviceId(deviceId: string): boolean {
  return !deviceId || deviceId === "demo" || deviceId === "demo:default";
}

function toBackendTriggerSpec(
  trigger: CaptureTab["hardware"]["trigger"],
  runMode: CaptureRunMode,
  maxChannels: number
): BackendTriggerSpec | null {
  if (!trigger.enabled || runMode === "immediate") return null;
  const condMap: Record<string, "low" | "high" | "rising" | "falling" | "either_edge"> = {
    "0": "low",
    "1": "high",
    R: "rising",
    F: "falling",
    E: "either_edge",
  };
  const stages = trigger.stages
    .map((st) => {
      const conditions: Record<number, "low" | "high" | "rising" | "falling" | "either_edge"> = {};
      for (const [k, v] of Object.entries(st.conditions)) {
        const ch = Number(k);
        const mapped = condMap[v];
        if (mapped && ch >= 0 && ch < maxChannels) conditions[ch] = mapped;
      }
      return { conditions, repeat_count: Math.max(1, st.repeatCount || 1) };
    })
    .filter((st) => Object.keys(st.conditions).length > 0);
  if (stages.length === 0) return null;
  return {
    stages,
    pre_trigger_ratio: Math.max(0, Math.min(0.9, trigger.preTriggerPercent / 100)),
  };
}

function syncChannelsToTier(
  prevChannels: ChannelConfig[],
  tier: number,
  resetDemoNames = false
): ChannelConfig[] {
  const byIdx = new Map(prevChannels.map((c) => [c.index, c]));
  const total = Math.max(tier, prevChannels.length);
  const out: ChannelConfig[] = [];
  for (let idx = 0; idx < total; idx++) {
    const prev = resetDemoNames ? undefined : byIdx.get(idx);
    out.push({
      index: idx,
      name: prev?.name || `D${idx}`,
      color: prev?.color ?? SIGNAL_PALETTE[idx % SIGNAL_PALETTE.length],
      visible: idx < tier,
      groupId: resetDemoNames ? null : (prev?.groupId ?? null),
      initialLevel: prev?.initialLevel ?? 0,
      finalLevel: prev?.finalLevel ?? 0,
      edgeCount: prev?.edgeCount ?? 0,
      stuckLevel: prev?.stuckLevel ?? null,
    });
  }
  return out;
}

function createReadyHardwareTab(params: {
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
    vthVolts,
    vthLabel: vthVolts === 1.65 ? "3.3V CMOS" : `${vthVolts}V`,
    acqMode,
    runMode: "single",
    trigger: {
      enabled: false,
      preTriggerPercent: 10,
      stages: [{ id: "S1", logic: "AND", repeatCount: 1, conditions: {} }],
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
    triggerSample: 0,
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

async function hydrateCaptureTab(params: {
  id: string;
  title: string;
  kind: "live" | "file" | "demo";
  deviceId?: string;
  channelCount: 8 | 16;
  sampleRate: number;
  sampleCount: number;
  mode?: "stream" | "buffer";
  rleEnabled?: boolean;
  voltageThresholdV?: number;
}): Promise<CaptureTab> {
  const cap = await runBackendCapture({
    sessionId: params.id,
    device: params.deviceId ?? "demo:default",
    channelCount: params.channelCount,
    sampleRate: params.sampleRate,
    sampleCount: params.sampleCount,
    mode: params.mode,
    rleEnabled: params.rleEnabled,
    voltageThresholdV: params.voltageThresholdV,
  });

  const channels: ChannelConfig[] = cap.channels.map((c) => {
    const meta = groupForChannel(c.index);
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

  // Run native decoders (UART=D0, SPI=D1..D4, I2C=D5..D6) matching demo generator
  const uartRes = await runNativeDecoder(params.id, "an-uart", "uart", { rx: 0 }, { baud: 115200 });
  const spiRes = await runNativeDecoder(
    params.id,
    "an-spi",
    "spi",
    { clk: 1, mosi: 2, miso: 3, cs: 4 },
    { cpol: 0, cpha: 0 }
  );
  const i2cRes = await runNativeDecoder(params.id, "an-i2c", "i2c", { scl: 5, sda: 6 }, {});

  // Run starter JS HLAs (W25Q Flash on SPI, TMP102 on I2C)
  const w25qRes = await runScriptDecoder({
    sessionId: params.id,
    analyzerId: "an-w25q",
    source: W25Q_FLASH_HLA_SOURCE,
    channels: {},
    options: {},
    inputChannels: { clk: 1, mosi: 2, miso: 3, cs: 4 },
    inputOptions: { cpol: 0, cpha: 0 },
    upstreamFrames: spiRes.frames,
  });

  const tmpRes = await runScriptDecoder({
    sessionId: params.id,
    analyzerId: "an-tmp102",
    source: TMP102_HLA_SOURCE,
    channels: {},
    options: {},
    inputChannels: { scl: 5, sda: 6 },
    inputOptions: {},
    upstreamFrames: i2cRes.frames,
  });

  const analyzers: AnalyzerInstance[] = [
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
      elapsedMs: uartRes.elapsedMs,
      frames: uartRes.frames,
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
      elapsedMs: spiRes.elapsedMs,
      frames: spiRes.frames,
      rowLabels: ["SPI0 MOSI", "SPI0 MISO"],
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
      watching: true,
      elapsedMs: w25qRes.elapsedMs,
      logs: w25qRes.logs,
      diagnostic: w25qRes.diagnostic,
      lastGoodFrames: w25qRes.frames,
      frames: w25qRes.frames,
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
      elapsedMs: i2cRes.elapsedMs,
      frames: i2cRes.frames,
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
      watching: true,
      elapsedMs: tmpRes.elapsedMs,
      logs: tmpRes.logs,
      diagnostic: tmpRes.diagnostic,
      lastGoodFrames: tmpRes.frames,
      frames: tmpRes.frames,
      rowLabels: ["TMP102 [JS HLA]"],
    },
  ];

  const glitchRule: GlitchRule = { mode: "runt_ratio", ratio: 0.2 };
  const glitchScope = "non_clock" as const;
  const glitches = await findGlitches(
    params.id,
    selectGlitchChannels(channels, glitchScope),
    glitchRule,
    cap.sampleRate
  );

  // Frame initial viewport tightly around the trigger + active protocol bursts
  const initStart = Math.max(0, cap.triggerSample - 160);
  const initEnd = Math.min(cap.sampleCount, cap.triggerSample + 1850);
  const curA = cap.triggerSample + 35;
  const curB = cap.triggerSample + 310;

  return {
    id: params.id,
    title: params.title,
    kind: params.kind,
    dirty: false,
    recordedSampleRate: cap.sampleRate,
    recordedSampleCount: cap.sampleCount,
    triggerSample: cap.triggerSample,
    memoryBytes: cap.memoryBytes,
    rleRatio: undefined,
    hardware: {
      deviceId: params.deviceId ?? "demo:default",
      deviceName: "Demo Simulator",
      channelTier: params.channelCount,
      sampleRateHz: cap.sampleRate,
      sampleCount: cap.sampleCount,
      vthVolts: 1.65,
      vthLabel: "3.3V CMOS",
      acqMode: "stream",
      runMode: "single",
      trigger: {
        enabled: true,
        preTriggerPercent: 10,
        stages: [
          {
            id: "S1",
            logic: "AND",
            repeatCount: 1,
            conditions: { 4: "F" },
          },
        ],
      },
    },
    channels,
    groups: defaultGroups(params.channelCount),
    analyzers,
    glitches,
    glitchRule,
    glitchScope,
    cursorsEnabled: true,
    snapEnabled: true,
    cursorA: { sample: curA, snappedChannel: 4, snappedEdge: "F" },
    cursorB: { sample: curB, snappedChannel: 4, snappedEdge: "R" },
    markers: [
      { id: "m-1", label: "M1", sample: cap.triggerSample + 30, color: "#0ea5e9" },
      { id: "m-2", label: "M2", sample: cap.triggerSample + 640, color: "#10b981" },
    ],
    viewport: { startSample: initStart, endSample: initEnd },
    zoomHistory: [],
    zoomFuture: [],
  };
}

function pathBasename(p: string): string {
  const parts = p.split(/[\\/]/);
  return parts[parts.length - 1] || p;
}

interface SavedSessionPayload {
  schema?: string;
  title?: string;
  channels?: { index: number; name?: string; color?: string; visible?: boolean }[];
  analyzers?: {
    id: string;
    decoderId: string;
    name: string;
    kind: "native" | "js_protocol" | "js_hla";
    parentId?: string;
    enabled?: boolean;
    radix?: RadixFormat;
    channels?: Record<string, number>;
    options?: Record<string, unknown>;
    source?: string;
    fileName?: string;
    filePath?: string;
  }[];
  markers?: { id: string; label: string; sample: number; channel?: number; color: string }[];
  cursors?: { a?: number; b?: number };
}

async function hydrateLoadedSrFromSummary(
  id: string,
  title: string,
  filePath: string | undefined,
  cap: CaptureSummaryResult & { sessionJson?: string | null }
): Promise<{ tab: CaptureTab; restoredSession: boolean }> {
  let saved: SavedSessionPayload | null = null;
  if (cap.sessionJson) {
    try {
      saved = JSON.parse(cap.sessionJson) as SavedSessionPayload;
    } catch {
      saved = null;
    }
  }

  const savedChannels = new Map(
    (saved?.channels ?? []).map((c) => [c.index, c])
  );

  const channels: ChannelConfig[] = cap.channels.map((c) => {
    const ov = savedChannels.get(c.index);
    const trimmedSaved = ov?.name?.trim();
    const trimmedMeta = c.name?.trim();
    return {
      index: c.index,
      name: trimmedSaved || trimmedMeta || `D${c.index}`,
      color: ov?.color ?? SIGNAL_PALETTE[c.index % SIGNAL_PALETTE.length],
      visible: ov?.visible ?? true,
      groupId: null,
      initialLevel: c.initialLevel,
      finalLevel: c.finalLevel,
      edgeCount: c.edgeCount,
      stuckLevel: c.stuckLevel,
    };
  });

  const analyzers: AnalyzerInstance[] = [];
  if (saved?.analyzers && saved.analyzers.length > 0) {
    // 1. Run native decoders first so stacked HLAs receive upstream frames.
    const nativeFramesById = new Map<string, { frames: DecodedFrame[]; channels: Record<string, number>; options: Record<string, unknown> }>();
    for (const a of saved.analyzers) {
      if (a.kind !== "native") continue;
      const chMap = a.channels ?? {};
      const opts = a.options ?? {};
      try {
        const res = await runNativeDecoder(id, a.id, a.decoderId, chMap, opts);
        nativeFramesById.set(a.id, { frames: res.frames, channels: chMap, options: opts });
        analyzers.push({
          id: a.id,
          decoderId: a.decoderId,
          name: a.name,
          kind: "native",
          enabled: a.enabled ?? true,
          expanded: true,
          radix: a.radix ?? (a.decoderId === "uart" ? "ascii" : "hex"),
          channels: chMap,
          options: opts,
          elapsedMs: res.elapsedMs,
          frames: res.frames,
          rowLabels:
            a.decoderId === "spi"
              ? [`${a.name} MOSI`, `${a.name} MISO`]
              : [a.name],
        });
      } catch {
        // Keep decoder entry disabled if channel indices don't match this file.
      }
    }

    // 2. Run JS decoders / HLAs.
    for (const a of saved.analyzers) {
      if (a.kind === "native") continue;
      const parentInfo = a.parentId ? nativeFramesById.get(a.parentId) : undefined;
      const source = a.source ?? "";
      const res = await runScriptDecoder({
        sessionId: id,
        analyzerId: a.id,
        source,
        channels: a.channels ?? {},
        options: a.options ?? {},
        inputChannels: parentInfo?.channels ?? {},
        inputOptions: parentInfo?.options ?? {},
        upstreamFrames: parentInfo?.frames ?? [],
      });
      analyzers.push({
        id: a.id,
        decoderId: a.decoderId,
        name: a.name,
        kind: a.kind,
        parentId: a.parentId,
        enabled: a.enabled ?? true,
        expanded: true,
        radix: a.radix ?? "hex",
        channels: a.channels ?? {},
        options: a.options ?? {},
        source,
        fileName: a.fileName,
        filePath: a.filePath,
        watching: false,
        elapsedMs: res.elapsedMs,
        logs: res.logs,
        diagnostic: res.diagnostic,
        lastGoodFrames: res.frames,
        frames: res.frames,
        rowLabels: [a.name],
      });
    }
  }

  const glitchRule: GlitchRule = { mode: "runt_ratio", ratio: 0.2 };
  const glitchScope = "non_clock" as const;
  // Populated asynchronously after the tab opens so huge captures render immediately
  const glitches: GlitchPulse[] = [];

  const span = Math.max(1, cap.sampleCount);
  const curA = Math.min(span, Math.max(0, saved?.cursors?.a ?? Math.floor(span * 0.15)));
  const curB = Math.min(span, Math.max(0, saved?.cursors?.b ?? Math.floor(span * 0.35)));

  return {
    restoredSession: saved !== null,
    tab: {
      id,
      title,
      kind: "file",
      filePath,
      dirty: false,
      recordedSampleRate: cap.sampleRate,
      recordedSampleCount: cap.sampleCount,
      triggerSample: cap.triggerSample,
      memoryBytes: cap.memoryBytes,
      hardware: {
        deviceId: "file",
        deviceName: "Offline Archive",
        channelTier: channels.length > 8 ? 16 : 8,
        sampleRateHz: cap.sampleRate,
        sampleCount: cap.sampleCount,
        vthVolts: 1.65,
        vthLabel: "3.3V CMOS",
        acqMode: "stream",
        runMode: "single",
        trigger: {
          enabled: false,
          preTriggerPercent: 10,
          stages: [{ id: "S1", logic: "AND", repeatCount: 1, conditions: {} }],
        },
      },
      channels,
      groups: [],
      analyzers,
      glitches,
      glitchRule,
      glitchScope,
      cursorsEnabled: true,
      snapEnabled: true,
      cursorA: { sample: curA },
      cursorB: { sample: curB },
      markers: saved?.markers ?? [],
      viewport: { startSample: 0, endSample: Math.max(1, cap.sampleCount) },
      zoomHistory: [],
      zoomFuture: [],
    },
  };
}

async function hydrateLoadedSrTab(
  id: string,
  path: string
): Promise<{ tab: CaptureTab; restoredSession: boolean }> {
  const cap = await loadSrFile(id, path);
  return hydrateLoadedSrFromSummary(id, pathBasename(path), path, cap);
}

async function hydrateLoadedSrBytes(
  id: string,
  fileName: string,
  bytes: Uint8Array,
  onProgress?: (ev: SrLoadProgressEvent) => void
): Promise<{ tab: CaptureTab; restoredSession: boolean }> {
  const cap = await loadSrBytes(id, bytes, onProgress);
  return hydrateLoadedSrFromSummary(id, fileName, undefined, cap);
}

interface SrLoadingState {
  sessionId: string;
  fileName: string;
  phase: SrLoadProgressEvent["phase"];
  chunksDone: number;
  chunksTotal: number;
  percent: number;
}

export function App() {
  const initialParams = useMemo(() => new URLSearchParams(window.location.search), []);

  const [theme, setTheme] = useState<ThemeMode>(() =>
    initialParams.get("theme") === "light" ? "light" : "dark"
  );
  const [tabs, setTabs] = useState<CaptureTab[]>([]);
  const [activeTabId, setActiveTabId] = useState<string>("");
  const [gutterWidth, setGutterWidth] = useState<number>(216);
  const [channelFilter, setChannelFilter] = useState<string>("");
  const [compactRows, setCompactRows] = useState<boolean>(false);
  const [triggerDrawerOpen, setTriggerDrawerOpen] = useState<boolean>(false);
  const [isCapturing, setIsCapturing] = useState<boolean>(false);

  const [inspectorPanel, setInspectorPanel] = useState<InspectorTab>(() =>
    window.innerWidth >= 1100 ? "analyzers" : null
  );
  const [workbenchOpen, setWorkbenchOpen] = useState<boolean>(
    () => initialParams.has("workbench")
  );
  const [workbenchTab, setWorkbenchTab] = useState<WorkbenchTab>(() => {
    const w = initialParams.get("workbench");
    if (w === "js_studio" || w === "terminal" || w === "frames") return w;
    return "frames";
  });
  const [workbenchDock, setWorkbenchDock] = useState<WorkbenchDock>("bottom");
  const [workbenchHeight, setWorkbenchHeight] = useState<number>(() =>
    initialParams.get("workbench") === "js_studio" ? 290 : 218
  );

  const [selectedFrameId, setSelectedFrameId] = useState<string | null>(null);
  const [activeJsAnalyzerId, setActiveJsAnalyzerId] = useState<string | null>("an-tmp102");
  const [autoRunJs, setAutoRunJs] = useState<boolean>(true);
  const [activeGlitchIndex, setActiveGlitchIndex] = useState<number>(-1);
  const [exportOpen, setExportOpen] = useState<boolean>(false);
  const [dragOverFile, setDragOverFile] = useState<boolean>(false);
  const [toast, setToast] = useState<string | null>(null);
  const [availableDevices, setAvailableDevices] = useState<BackendDeviceInfo[]>([]);
  const [loadingSr, setLoadingSr] = useState<SrLoadingState | null>(null);
  const [captureProgress, setCaptureProgress] = useState<CaptureProgressEvent | null>(null);
  const [newlyAddedAnalyzerId, setNewlyAddedAnalyzerId] = useState<string | null>(null);
  const [decodingAnalyzerId, setDecodingAnalyzerId] = useState<string | null>(null);

  const [mcpTargetTabId, setMcpTargetTabId] = useState<string>("tab-live-1");
  const [mcpAllowLiveCapture, setMcpAllowLiveCapture] = useState<boolean>(false);
  const [mcpLog, setMcpLog] = useState<McpActivityEntry[]>([
    {
      id: "mcp-1",
      timestamp: "14:22:08",
      tool: "eval_js_decoder",
      summary: "Loaded tmp102_hla.js on I2C0 → 2 temperature frames (25.5 °C, 25.6 °C)",
      elapsedMs: 1.8,
      status: "ok",
      scriptId: "an-tmp102",
    },
    {
      id: "mcp-2",
      timestamp: "14:21:44",
      tool: "find_edges",
      summary: "Scanned D8 PWM_OUT → detected 3 runt pulses (1.0 µs)",
      elapsedMs: 0.6,
      status: "ok",
      jumpSample: 41000,
    },
  ]);

  const canvasRef = useRef<HTMLCanvasElement | null>(null);
  const captureTimerRef = useRef<number | null>(null);
  const repeatTimerRef = useRef<number | null>(null);
  const isCapturingRef = useRef<boolean>(false);
  const repeatActiveRef = useRef<boolean>(false);
  const forceRestartRef = useRef<boolean>(false);
  const jsDebounceRef = useRef<number | null>(null);
  const toastTimerRef = useRef<number | null>(null);
  const fileInputRef = useRef<HTMLInputElement | null>(null);
  const jsFileInputRef = useRef<HTMLInputElement | null>(null);
  const pendingJsAnalyzerIdRef = useRef<string | null>(null);
  const tabsRef = useRef<CaptureTab[]>(tabs);
  tabsRef.current = tabs;
  const captureActionsRef = useRef<{
    isCapturing: boolean;
    canCapture: boolean;
    start: () => void;
    stop: () => void;
  }>({
    isCapturing: false,
    canCapture: false,
    start: () => {},
    stop: () => {},
  });

  const notify = useCallback((msg: string) => {
    setToast(msg);
    if (/failed|error|timed out|overflow|invalid|unknown/i.test(msg)) {
      logFrontendEvent("ui.toast", msg, "ERROR");
    }
    if (toastTimerRef.current) window.clearTimeout(toastTimerRef.current);
    toastTimerRef.current = window.setTimeout(() => setToast(null), 2600);
  }, []);

  // Sync theme attribute to <html> BEFORE child canvas useEffects read CSS custom properties
  useLayoutEffect(() => {
    document.documentElement.setAttribute("data-theme", theme);
  }, [theme]);

  // Bootstrap initial tabs (Live 16ch DSLogic Plus + Offline 8ch demo_mixed.sr)
  useEffect(() => {
    let cancelled = false;
    (async () => {
      const liveTab = await hydrateCaptureTab({
        id: "tab-demo-1",
        title: "Demo — Mixed Bus",
        kind: "demo",
        deviceId: "demo:default",
        channelCount: 16,
        sampleRate: 1_000_000,
        sampleCount: 40_000,
      });
      const fileTab = await hydrateCaptureTab({
        id: "tab-file-1",
        title: "demo_mixed.sr",
        kind: "file",
        deviceId: "demo:default",
        channelCount: 8,
        sampleRate: 1_000_000,
        sampleCount: 40_000,
      });
      if (cancelled) return;
      setTabs([liveTab, fileTab]);
      setActiveTabId(initialParams.get("tab") === "file" ? fileTab.id : liveTab.id);
    })();
    return () => {
      cancelled = true;
    };
  }, [initialParams]);

  const activeTab = useMemo(
    () => tabs.find((t) => t.id === activeTabId) ?? tabs[0] ?? null,
    [tabs, activeTabId]
  );

  const updateActiveTab = useCallback(
    (updater: (prev: CaptureTab) => CaptureTab) => {
      setTabs((prev) =>
        prev.map((t) => (t.id === (activeTab?.id ?? "") ? updater(t) : t))
      );
    },
    [activeTab?.id]
  );

  const jumpToSample = useCallback(
    (sample: number, desiredSpan?: number) => {
      updateActiveTab((t) => {
        const curSpan = t.viewport.endSample - t.viewport.startSample;
        const span = Math.max(200, Math.min(t.recordedSampleCount, desiredSpan ?? curSpan));
        let start = sample - span / 2;
        let end = sample + span / 2;
        if (start < 0) {
          end -= start;
          start = 0;
        }
        if (end > t.recordedSampleCount) {
          start -= end - t.recordedSampleCount;
          end = t.recordedSampleCount;
        }
        return {
          ...t,
          zoomHistory: [...t.zoomHistory.slice(-24), t.viewport],
          zoomFuture: [],
          viewport: {
            startSample: Math.max(0, start),
            endSample: Math.min(t.recordedSampleCount, end),
          },
        };
      });
    },
    [updateActiveTab]
  );

  // Global keyboard shortcuts
  useEffect(() => {
    const onKeyDown = (e: KeyboardEvent) => {
      const target = e.target as HTMLElement | null;
      const inInput =
        target &&
        (target.tagName === "INPUT" ||
          target.tagName === "TEXTAREA" ||
          target.isContentEditable ||
          target.closest(".cm-editor"));

      if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "j") {
        e.preventDefault();
        setWorkbenchOpen((v) => !v);
        return;
      }
      if (inInput) return;

      // Space / F5 toggles Start / Stop capture on live & demo tabs
      if (
        (e.code === "Space" || e.key === " " || e.key === "F5") &&
        !e.ctrlKey &&
        !e.metaKey &&
        !e.altKey
      ) {
        if (captureActionsRef.current.canCapture) {
          e.preventDefault();
          if (captureActionsRef.current.isCapturing) {
            captureActionsRef.current.stop();
          } else {
            captureActionsRef.current.start();
          }
          return;
        }
      }

      if (e.key === "]") {
        e.preventDefault();
        setInspectorPanel((p) => (p ? null : "analyzers"));
      } else if (e.key.toLowerCase() === "f" && activeTab) {
        e.preventDefault();
        updateActiveTab((t) => ({
          ...t,
          zoomHistory: [...t.zoomHistory.slice(-24), t.viewport],
          zoomFuture: [],
          viewport: { startSample: 0, endSample: t.recordedSampleCount },
        }));
      } else if (e.key.toLowerCase() === "t" && activeTab) {
        e.preventDefault();
        jumpToSample(activeTab.triggerSample);
      } else if (e.key.toLowerCase() === "m" && activeTab) {
        e.preventDefault();
        updateActiveTab((t) => {
          const idx = t.markers.length + 1;
          return {
            ...t,
            dirty: true,
            markers: [
              ...t.markers,
              {
                id: `m-${Date.now()}`,
                label: `M${idx}`,
                sample: t.cursorA.sample,
                color: MARKER_PALETTE[(idx - 1) % MARKER_PALETTE.length],
              },
            ],
          };
        });
      } else if (e.altKey && e.key === "ArrowLeft") {
        e.preventDefault();
        updateActiveTab((t) => {
          if (t.zoomHistory.length === 0) return t;
          const prev = t.zoomHistory[t.zoomHistory.length - 1];
          return {
            ...t,
            zoomHistory: t.zoomHistory.slice(0, -1),
            zoomFuture: [t.viewport, ...t.zoomFuture.slice(0, 24)],
            viewport: prev,
          };
        });
      } else if (e.altKey && e.key === "ArrowRight") {
        e.preventDefault();
        updateActiveTab((t) => {
          if (t.zoomFuture.length === 0) return t;
          const next = t.zoomFuture[0];
          return {
            ...t,
            zoomHistory: [...t.zoomHistory.slice(-24), t.viewport],
            zoomFuture: t.zoomFuture.slice(1),
            viewport: next,
          };
        });
      } else if (e.key === "Escape") {
        setExportOpen(false);
        setTriggerDrawerOpen(false);
      }
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [activeTab, updateActiveTab, jumpToSample]);

  // Execute a JS analyzer against its upstream frames (or raw channels)
  const executeJsAnalyzer = useCallback(
    async (tabSnapshot: CaptureTab, analyzerId: string, overrideSource?: string) => {
      const target = tabSnapshot.analyzers.find((a) => a.id === analyzerId);
      if (!target) return;
      const parent = target.parentId
        ? tabSnapshot.analyzers.find((a) => a.id === target.parentId)
        : undefined;
      const source = overrideSource ?? target.source ?? "";

      const res = await runScriptDecoder({
        sessionId: tabSnapshot.id,
        analyzerId: target.id,
        source,
        channels: target.channels,
        options: target.options,
        inputChannels: parent?.channels ?? {},
        inputOptions: parent?.options ?? {},
        upstreamFrames: parent?.frames ?? [],
      });

      setTabs((prev) =>
        prev.map((t) => {
          if (t.id !== tabSnapshot.id) return t;
          return {
            ...t,
            dirty: true,
            analyzers: t.analyzers.map((a) => {
              if (a.id !== analyzerId) return a;
              return {
                ...a,
                source,
                elapsedMs: res.elapsedMs,
                logs: res.logs,
                diagnostic: res.diagnostic,
                frames: res.ok ? res.frames : a.lastGoodFrames ?? a.frames,
                lastGoodFrames: res.ok ? res.frames : a.lastGoodFrames,
              };
            }),
          };
        })
      );
    },
    []
  );

  const handleUpdateJsSource = useCallback(
    (analyzerId: string, source: string) => {
      if (!activeTab) return;
      updateActiveTab((t) => ({
        ...t,
        dirty: true,
        analyzers: t.analyzers.map((a) =>
          a.id === analyzerId ? { ...a, source } : a
        ),
      }));
      if (autoRunJs) {
        if (jsDebounceRef.current) window.clearTimeout(jsDebounceRef.current);
        jsDebounceRef.current = window.setTimeout(() => {
          void executeJsAnalyzer(activeTab, analyzerId, source);
        }, 250);
      }
    },
    [activeTab, autoRunJs, executeJsAnalyzer, updateActiveTab]
  );

  const handleLoadJsTemplate = useCallback(
    (tplId: string) => {
      if (!activeTab) return;
      const tpl = JS_TEMPLATES.find((x) => x.id === tplId);
      const targetId =
        activeJsAnalyzerId ??
        activeTab.analyzers.find((a) => a.kind !== "native")?.id;
      if (!tpl || !targetId) return;
      void executeJsAnalyzer(activeTab, targetId, tpl.source);
      notify(`Loaded template: ${tpl.name}`);
    },
    [activeTab, activeJsAnalyzerId, executeJsAnalyzer, notify]
  );

  const scheduleBackgroundGlitchScan = useCallback((tab: CaptureTab) => {
    const chs = selectGlitchChannels(tab.channels, tab.glitchScope);
    if (chs.length === 0) return;
    void findGlitches(tab.id, chs, tab.glitchRule, tab.recordedSampleRate)
      .then((glitches) => {
        setTabs((prev) =>
          prev.map((t) => (t.id === tab.id ? { ...t, glitches } : t))
        );
      })
      .catch(() => {
        // Non-fatal: tab remains usable even if background glitch scan fails.
      });
  }, []);

  // Subscribe to Tauri .sr archive decompression & pyramid indexing progress events
  useEffect(() => {
    if (!isTauriRuntime()) return;
    let disposed = false;
    let unlisten: (() => void) | null = null;
    onSrLoadProgress((ev) => {
      if (disposed) return;
      setLoadingSr((prev) => {
        if (!prev || prev.sessionId !== ev.sessionId) return prev;
        return {
          ...prev,
          phase: ev.phase,
          chunksDone: ev.chunksDone,
          chunksTotal: ev.chunksTotal,
          percent: Math.max(prev.percent, ev.percent),
        };
      });
    })
      .then((fn) => {
        if (disposed) fn();
        else unlisten = fn;
      })
      .catch(() => {});
    return () => {
      disposed = true;
      if (unlisten) unlisten();
    };
  }, []);

  const openSrFromPath = useCallback(
    async (path: string) => {
      const fileName = pathBasename(path);
      const id = `tab-file-${Date.now()}-${Math.random().toString(36).slice(2, 6)}`;
      setLoadingSr({
        sessionId: id,
        fileName,
        phase: "opening",
        chunksDone: 0,
        chunksTotal: 0,
        percent: 2,
      });
      try {
        const { tab, restoredSession } = await hydrateLoadedSrTab(id, path);
        setTabs((prev) => [...prev, tab]);
        setActiveTabId(tab.id);
        notify(
          restoredSession
            ? `Opened ${tab.title} (restored bus-badger-session.json)`
            : `Opened ${tab.title} (${tab.recordedSampleCount.toLocaleString()} samples, ${tab.channels.length} ch)`
        );
        scheduleBackgroundGlitchScan(tab);
      } catch (err) {
        notify(`Open .sr failed: ${String(err)}`);
      } finally {
        setLoadingSr((prev) => (prev?.sessionId === id ? null : prev));
      }
    },
    [notify, scheduleBackgroundGlitchScan]
  );

  const handleOpenSrFileObject = useCallback(
    async (file: File) => {
      const id = `tab-file-${Date.now()}-${Math.random().toString(36).slice(2, 6)}`;
      setLoadingSr({
        sessionId: id,
        fileName: file.name,
        phase: "opening",
        chunksDone: 0,
        chunksTotal: 0,
        percent: 2,
      });
      try {
        const bytes = new Uint8Array(await file.arrayBuffer());
        const { tab, restoredSession } = await hydrateLoadedSrBytes(id, file.name, bytes, (ev) => {
          setLoadingSr((prev) =>
            prev && prev.sessionId === id
              ? {
                  ...prev,
                  phase: ev.phase,
                  chunksDone: ev.chunksDone,
                  chunksTotal: ev.chunksTotal,
                  percent: Math.max(prev.percent, ev.percent),
                }
              : prev
          );
        });
        setTabs((prev) => [...prev, tab]);
        setActiveTabId(tab.id);
        notify(
          restoredSession
            ? `Opened ${tab.title} (restored bus-badger-session.json)`
            : `Opened ${tab.title} (${tab.recordedSampleCount.toLocaleString()} samples, ${tab.channels.length} ch)`
        );
        scheduleBackgroundGlitchScan(tab);
      } catch (err) {
        notify(`Open ${file.name} failed: ${String(err)}`);
      } finally {
        setLoadingSr((prev) => (prev?.sessionId === id ? null : prev));
      }
    },
    [notify, scheduleBackgroundGlitchScan]
  );

  const handleOpenSrFile = useCallback(async () => {
    if (!isTauriRuntime()) {
      fileInputRef.current?.click();
      return;
    }
    try {
      const path = await pickOpenSrPath();
      if (!path) return;
      await openSrFromPath(path);
    } catch (err) {
      notify(`Open .sr failed: ${String(err)}`);
    }
  }, [notify, openSrFromPath]);

  // Support native OS drag-and-drop of .sr archives in Tauri desktop runtime
  useEffect(() => {
    if (!isTauriRuntime()) return;
    let disposed = false;
    let unlisten: (() => void) | null = null;
    onNativeFileDrop((ev) => {
      if (disposed) return;
      if (ev.kind === "enter" || ev.kind === "over") {
        setDragOverFile(true);
      } else if (ev.kind === "leave") {
        setDragOverFile(false);
      } else if (ev.kind === "drop") {
        setDragOverFile(false);
        const srPaths = ev.paths.filter((p) => p.toLowerCase().endsWith(".sr"));
        for (const p of srPaths) {
          void openSrFromPath(p);
        }
        if (ev.paths.length > 0 && srPaths.length === 0) {
          notify("Drop a .sr capture archive to open it in a new tab");
        }
      }
    })
      .then((fn) => {
        if (disposed) fn();
        else unlisten = fn;
      })
      .catch(() => {});
    return () => {
      disposed = true;
      if (unlisten) unlisten();
    };
  }, [notify, openSrFromPath]);

  // Global Ctrl+O shortcut to open a .sr file
  useEffect(() => {
    const onOpenKey = (e: KeyboardEvent) => {
      if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "o") {
        e.preventDefault();
        void handleOpenSrFile();
      }
    };
    window.addEventListener("keydown", onOpenKey);
    return () => window.removeEventListener("keydown", onOpenKey);
  }, [handleOpenSrFile]);

  const handleSaveSrFile = useCallback(async () => {
    if (!activeTab) return;
    const sessionJson = serializeSessionJson(activeTab);
    if (!isTauriRuntime()) {
      const blob = new Blob([sessionJson], { type: "application/json" });
      const url = URL.createObjectURL(blob);
      const a = document.createElement("a");
      a.href = url;
      a.download = `${activeTab.title.replace(/[^a-z0-9_-]/gi, "_")}.bus-badger-session.json`;
      a.click();
      URL.revokeObjectURL(url);
      updateActiveTab((t) => ({ ...t, dirty: false }));
      notify("Exported session JSON (full .sr ZIP saving runs in the Tauri desktop app)");
      return;
    }
    try {
      const defaultName = activeTab.title.endsWith(".sr")
        ? activeTab.title
        : `${activeTab.title.replace(/[^a-z0-9_-]/gi, "_")}.sr`;
      const targetPath =
        activeTab.filePath ?? (await pickSavePath(defaultName, "sr"));
      if (!targetPath) return;
      await saveSrFile(activeTab.id, targetPath, sessionJson);
      updateActiveTab((t) => ({
        ...t,
        filePath: targetPath,
        title: t.kind === "file" ? pathBasename(targetPath) : t.title,
        dirty: false,
      }));
      notify(`Saved ${pathBasename(targetPath)} with embedded bus-badger-session.json`);
    } catch (err) {
      notify(`Save .sr failed: ${String(err)}`);
    }
  }, [activeTab, notify, updateActiveTab]);

  const handleExportCapture = useCallback(
    async (format: "vcd" | "csv") => {
      if (!activeTab) return;
      const defaultName = `${activeTab.title.replace(/[^a-z0-9_-]/gi, "_")}.${format}`;
      if (!isTauriRuntime()) {
        notify(`Full-capture .${format} disk export requires the Tauri desktop app`);
        return;
      }
      try {
        const dest = await pickSavePath(defaultName, format);
        if (!dest) return;
        await exportCaptureFile(activeTab.id, format, dest);
        notify(`Exported ${format.toUpperCase()} to ${pathBasename(dest)}`);
      } catch (err) {
        notify(`Export .${format} failed: ${String(err)}`);
      }
    },
    [activeTab, notify]
  );

  const handleOpenWatchJsFile = useCallback(
    async (analyzerId: string) => {
      if (!activeTab) return;
      if (!isTauriRuntime()) {
        pendingJsAnalyzerIdRef.current = analyzerId;
        jsFileInputRef.current?.click();
        return;
      }
      try {
        const path = await pickOpenJsPath();
        if (!path) return;
        const source = await watchJsFile(analyzerId, path);
        const fileName = pathBasename(path);
        const updatedTab: CaptureTab = {
          ...activeTab,
          dirty: true,
          analyzers: activeTab.analyzers.map((a) =>
            a.id === analyzerId
              ? { ...a, filePath: path, fileName, watching: true, source }
              : a
          ),
        };
        setTabs((prev) => prev.map((t) => (t.id === activeTab.id ? updatedTab : t)));
        await executeJsAnalyzer(updatedTab, analyzerId, source);
        notify(`Watching ${fileName} — external IDE saves will live-reload`);
      } catch (err) {
        notify(`Open/watch .js failed: ${String(err)}`);
      }
    },
    [activeTab, executeJsAnalyzer, notify]
  );

  const handleUnwatchJsFile = useCallback(
    async (analyzerId: string) => {
      await unwatchJsFile(analyzerId);
      updateActiveTab((t) => ({
        ...t,
        analyzers: t.analyzers.map((a) =>
          a.id === analyzerId ? { ...a, watching: false } : a
        ),
      }));
      notify("Stopped watching external .js file");
    },
    [notify, updateActiveTab]
  );

  const handleSaveJsFile = useCallback(
    async (analyzerId: string) => {
      if (!activeTab) return;
      const target = activeTab.analyzers.find((a) => a.id === analyzerId);
      if (!target) return;
      const source = target.source ?? "";
      const defaultName = target.fileName ?? `${target.decoderId}.js`;

      if (!isTauriRuntime()) {
        const blob = new Blob([source], { type: "text/javascript" });
        const url = URL.createObjectURL(blob);
        const a = document.createElement("a");
        a.href = url;
        a.download = defaultName;
        a.click();
        URL.revokeObjectURL(url);
        notify(`Downloaded ${defaultName}`);
        return;
      }

      try {
        const dest = target.filePath ?? (await pickSavePath(defaultName, "js"));
        if (!dest) return;
        await writeTextFile(dest, source);
        const fileName = pathBasename(dest);
        if (!target.watching || target.filePath !== dest) {
          await watchJsFile(analyzerId, dest);
        }
        updateActiveTab((t) => ({
          ...t,
          analyzers: t.analyzers.map((a) =>
            a.id === analyzerId
              ? { ...a, filePath: dest, fileName, watching: true }
              : a
          ),
        }));
        notify(`Saved & watching ${fileName}`);
      } catch (err) {
        notify(`Save .js failed: ${String(err)}`);
      }
    },
    [activeTab, notify, updateActiveTab]
  );

  // Subscribe to Tauri external JS file watcher hot-reload events
  useEffect(() => {
    let disposed = false;
    let unlisten: (() => void) | null = null;
    onJsFileChanged(({ analyzerId, path, source }) => {
      if (disposed) return;
      const ownerTab = tabsRef.current.find((t) =>
        t.analyzers.some((a) => a.id === analyzerId)
      );
      if (!ownerTab) return;
      const existing = ownerTab.analyzers.find((a) => a.id === analyzerId);
      if (!existing || existing.source === source) return;
      const fileName = pathBasename(path);
      const patchedTab: CaptureTab = {
        ...ownerTab,
        analyzers: ownerTab.analyzers.map((a) =>
          a.id === analyzerId
            ? { ...a, filePath: path, fileName, watching: true, source }
            : a
        ),
      };
      setTabs((prev) => prev.map((t) => (t.id === ownerTab.id ? patchedTab : t)));
      void executeJsAnalyzer(patchedTab, analyzerId, source);
      notify(`Hot-reloaded ${fileName} from disk`);
    })
      .then((fn) => {
        if (disposed) fn();
        else unlisten = fn;
      })
      .catch(() => {});
    return () => {
      disposed = true;
      if (unlisten) unlisten();
    };
  }, [executeJsAnalyzer, notify]);

  // Stream live MCP-to-Desktop activity events from bus-badger-mcp into the MCP Control Center
  useEffect(() => {
    if (!isTauriRuntime()) return;
    let disposed = false;
    let unlisten: (() => void) | null = null;

    getRecentMcpActivity(50)
      .then((recent) => {
        if (disposed || recent.length === 0) return;
        setMcpLog((prev) => {
          const seen = new Set<string>();
          const merged: McpActivityEntry[] = [];
          for (const item of [...recent, ...prev]) {
            if (!seen.has(item.id)) {
              seen.add(item.id);
              merged.push(item);
            }
          }
          return merged.slice(0, 50);
        });
      })
      .catch(() => {});

    onMcpActivity((entry) => {
      if (disposed) return;
      setMcpLog((prev) => {
        if (prev.some((x) => x.id === entry.id)) return prev;
        return [entry, ...prev].slice(0, 50);
      });
    })
      .then((fn) => {
        if (disposed) fn();
        else unlisten = fn;
      })
      .catch(() => {});

    return () => {
      disposed = true;
      if (unlisten) unlisten();
    };
  }, []);

  const handlePopOutJsStudio = useCallback(() => {
    const url = `${window.location.origin}${window.location.pathname}?standalone=js_studio`;
    const popup = window.open(
      url,
      "bus-badger-js-studio",
      "width=1120,height=720,menubar=no,toolbar=no,location=no"
    );
    if (popup) {
      setWorkbenchOpen(false);
      notify("Opened JS Studio in a separate synced window");
    } else {
      notify("Pop-up blocked — allow pop-ups to open JS Studio in a separate window");
    }
  }, [notify]);

  const buildJsStudioSnapshot = useCallback((): JsStudioSyncSnapshot | null => {
    if (!activeTab) return null;
    const jsAnalyzers = activeTab.analyzers.filter((a) => a.kind !== "native");
    const current =
      jsAnalyzers.find((a) => a.id === activeJsAnalyzerId) ?? jsAnalyzers[0];
    const parent = current?.parentId
      ? activeTab.analyzers.find((a) => a.id === current.parentId)
      : undefined;
    return {
      tabId: activeTab.id,
      tabTitle: activeTab.title,
      theme,
      sampleRate: activeTab.recordedSampleRate,
      triggerSample: activeTab.triggerSample,
      autoRunJs,
      activeJsId: current?.id ?? "",
      scripts: jsAnalyzers.map((a) => ({
        id: a.id,
        name: a.name,
        fileName: a.fileName ?? `${a.decoderId}.js`,
        source: a.source ?? "",
        elapsedMs: a.elapsedMs ?? 0,
        logs: a.logs ?? [],
        frames: a.frames,
        diagnostic: a.diagnostic ?? null,
      })),
      upstreamFrames: parent?.frames ?? [],
    };
  }, [activeTab, activeJsAnalyzerId, autoRunJs, theme]);

  // Bidirectional BroadcastChannel sync with popped-out JS Studio window
  useEffect(() => {
    if (typeof BroadcastChannel === "undefined") return;
    const bc = new BroadcastChannel(JS_STUDIO_CHANNEL);
    const snap = buildJsStudioSnapshot();
    if (snap) {
      bc.postMessage({ type: "state_sync", snapshot: snap });
    }
    bc.onmessage = (ev) => {
      const msg = ev.data as Record<string, unknown> | undefined;
      if (!msg || typeof msg.type !== "string") return;
      if (msg.type === "state_request") {
        const latest = buildJsStudioSnapshot();
        if (latest) bc.postMessage({ type: "state_sync", snapshot: latest });
      } else if (
        msg.type === "update_source" &&
        typeof msg.analyzerId === "string" &&
        typeof msg.source === "string"
      ) {
        handleUpdateJsSource(msg.analyzerId, msg.source);
      } else if (
        msg.type === "run_script" &&
        typeof msg.analyzerId === "string" &&
        activeTab
      ) {
        void executeJsAnalyzer(activeTab, msg.analyzerId);
      } else if (msg.type === "select_js" && typeof msg.analyzerId === "string") {
        setActiveJsAnalyzerId(msg.analyzerId);
      } else if (msg.type === "toggle_autorun") {
        setAutoRunJs((v) => !v);
      } else if (
        msg.type === "load_template" &&
        typeof msg.templateId === "string"
      ) {
        handleLoadJsTemplate(msg.templateId);
      } else if (msg.type === "jump_sample" && typeof msg.sample === "number") {
        jumpToSample(msg.sample, 8000);
      } else if (msg.type === "toggle_theme") {
        setTheme((t) => (t === "dark" ? "light" : "dark"));
      } else if (msg.type === "copy_llm_prompt" && activeTab) {
        const scope =
          msg.scope === "full" || msg.scope === "api_only"
            ? msg.scope
            : "cursor_ab";
        const jsList = activeTab.analyzers.filter((a) => a.kind !== "native");
        const activeJs =
          jsList.find((a) => a.id === activeJsAnalyzerId) ?? jsList[0];
        if (activeJs) {
          const parent = activeJs.parentId
            ? activeTab.analyzers.find((a) => a.id === activeJs.parentId)
            : undefined;
          const prompt = buildLlmDecoderPrompt({
            tab: activeTab,
            source: activeJs.source ?? "",
            upstreamFrames: parent?.frames ?? [],
            logs: activeJs.logs ?? [],
            diagnostic: activeJs.diagnostic ?? null,
            scope,
          });
          navigator.clipboard?.writeText(prompt).catch(() => {});
          notify(`Copied LLM decoder prompt (${scope}) to clipboard`);
        }
      }
    };
    return () => bc.close();
  }, [
    activeTab,
    activeJsAnalyzerId,
    buildJsStudioSnapshot,
    executeJsAnalyzer,
    handleLoadJsTemplate,
    handleUpdateJsSource,
    jumpToSample,
    notify,
  ]);

  const handleRescanDevices = useCallback(async () => {
    try {
      const found = await listDevices();
      setAvailableDevices(found);
      notify(`Found ${found.length} analyzer device(s)`);
    } catch (err) {
      notify(`USB scan error: ${String(err)}`);
    }
  }, [notify]);

  // Subscribe to real-time hardware capture progress so waveforms stream onto the canvas live
  useEffect(() => {
    let disposed = false;
    let unlisten: (() => void) | null = null;
    onCaptureProgress((ev) => {
      if (disposed) return;
      if (ev.phase === "done") {
        setCaptureProgress(null);
        return;
      }
      setCaptureProgress(ev);
      if (
        (ev.phase === "streaming" || ev.phase === "downloading") &&
        ev.samplesCaptured > 0
      ) {
        setTabs((prev) =>
          prev.map((t) => {
            if (t.id !== ev.sessionId) return t;
            const chCount = Math.max(1, t.hardware.channelTier);
            return {
              ...t,
              recordedSampleRate: ev.sampleRate || t.recordedSampleRate,
              recordedSampleCount: ev.samplesCaptured,
              memoryBytes: Math.ceil(ev.samplesCaptured / 8) * chCount,
              viewport: { startSample: 0, endSample: Math.max(1, ev.samplesCaptured) },
            };
          })
        );
      }
    })
      .then((fn) => {
        if (disposed) fn();
        else unlisten = fn;
      })
      .catch(() => {});
    return () => {
      disposed = true;
      if (unlisten) unlisten();
    };
  }, []);

  useEffect(() => {
    listDevices()
      .then((found) => {
        setAvailableDevices(found);
        const hw = found.find((d) => d.driver_id !== "demo");
        if (hw) {
          notify(`Hardware detected: ${hw.model} — select it from the device menu to capture`);
        }
      })
      .catch(() => {});
  }, [notify]);

  const handleSelectDevice = useCallback(
    (dev: BackendDeviceInfo) => {
      updateActiveTab((t) => {
        const isReal = dev.driver_id !== "demo";
        const maxCh = dev.capabilities.max_channels >= 16 ? 16 : 8;
        const streamPreset = isReal
          ? dev.capabilities.presets.find((p) => p.mode === "stream" && p.max_channels >= maxCh)
          : null;
        const defaultPreset =
          streamPreset ??
          (isReal ? dev.capabilities.presets.find((p) => p.mode === "buffer") : null) ??
          dev.capabilities.presets[0];
        const nextVth =
          dev.capabilities.voltage_threshold?.default_volts ?? t.hardware.vthVolts;
        const nextAcqMode =
          defaultPreset?.mode === "stream"
            ? "stream"
            : defaultPreset?.mode === "buffer"
              ? dev.capabilities.supports_rle
                ? "buffer_rle"
                : "buffer"
              : "stream";
        const nextRate = defaultPreset?.supported_rates.includes(t.hardware.sampleRateHz)
          ? t.hardware.sampleRateHz
          : defaultPreset?.supported_rates.includes(10_000_000)
            ? 10_000_000
            : defaultPreset?.supported_rates.includes(1_000_000)
              ? 1_000_000
              : (defaultPreset?.max_sample_rate ?? 1_000_000);
        const switchingFromDemo = isReal && isDemoDeviceId(t.hardware.deviceId);
        const sanitizedHw = sanitizeHardwareSettings(
          {
            ...t.hardware,
            deviceId: dev.id,
            deviceName: isReal ? dev.model : "Demo Simulator",
            channelTier: maxCh,
            acqMode: nextAcqMode,
            sampleRateHz: nextRate,
            sampleCount: switchingFromDemo
              ? Math.min(20_000_000, Math.max(200_000, nextRate))
              : t.hardware.sampleCount,
            vthVolts: nextVth,
            vthLabel: nextVth === 1.65 ? "3.3V CMOS" : `${nextVth}V`,
            // Turn off demo's default SPI_CS# trigger when switching to real hardware so first capture succeeds immediately
            trigger: switchingFromDemo
              ? {
                  ...t.hardware.trigger,
                  enabled: false,
                  stages: [{ id: "S1", logic: "AND", repeatCount: 1, conditions: {} }],
                }
              : t.hardware.trigger,
          },
          dev
        );
        return {
          ...t,
          kind: isReal ? "live" : "demo",
          title: isReal ? `${dev.model} — Live` : "Demo — Mixed Bus",
          channels: isReal
            ? syncChannelsToTier(t.channels, sanitizedHw.channelTier, switchingFromDemo)
            : t.channels,
          groups: switchingFromDemo ? [] : t.groups,
          analyzers: switchingFromDemo ? [] : t.analyzers,
          hardware: sanitizedHw,
        };
      });
      notify(`Selected ${dev.model} (${dev.driver_id})`);
    },
    [notify, updateActiveTab]
  );

  // Handlers
  const handleStartCapture = (mode?: CaptureRunMode) => {
    const currentTab = tabsRef.current.find((t) => t.id === activeTabId) ?? activeTab;
    if (!currentTab) return;
    if (isCapturingRef.current) return;
    const runMode = mode ?? currentTab.hardware.runMode;
    const targetTab = currentTab;
    const isRealHw = !isDemoDeviceId(targetTab.hardware.deviceId);
    isCapturingRef.current = true;
    repeatActiveRef.current = runMode === "repeat";
    forceRestartRef.current = false;
    setIsCapturing(true);
    if (captureTimerRef.current) window.clearTimeout(captureTimerRef.current);
    if (repeatTimerRef.current) {
      window.clearTimeout(repeatTimerRef.current);
      repeatTimerRef.current = null;
    }

    if (isRealHw) {
      const matchedDevice =
        availableDevices.find((d) => d.id === targetTab.hardware.deviceId) ?? null;
      const hw = sanitizeHardwareSettings(targetTab.hardware, matchedDevice);

      // Real physical USB hardware capture — prepare channels to match selected tier & stream live
      setCaptureProgress({
        sessionId: targetTab.id,
        phase: "arming",
        sampleRate: hw.sampleRateHz,
        samplesCaptured: 0,
        targetSamples: hw.sampleCount,
        percent: 0,
      });
      const wasDemoTab = targetTab.groups.length > 0 && targetTab.channels[0]?.name === "UART_RX";
      setTabs((prev) =>
        prev.map((t) =>
          t.id === targetTab.id
            ? {
                ...t,
                hardware: hw,
                channels: syncChannelsToTier(t.channels, hw.channelTier, wasDemoTab),
                groups: wasDemoTab ? [] : t.groups,
                analyzers: wasDemoTab ? [] : t.analyzers,
                glitches: [],
              }
            : t
        )
      );

      void (async () => {
        let shouldRepeat = false;
        try {
          const enabledChannels = Array.from({ length: hw.channelTier }, (_, idx) => idx);
          const triggerSpec = toBackendTriggerSpec(hw.trigger, runMode, hw.channelTier);
          const cap = await runBackendCapture({
            sessionId: targetTab.id,
            device: hw.deviceId,
            channelCount: hw.channelTier,
            sampleRate: hw.sampleRateHz,
            sampleCount: hw.sampleCount,
            mode: hw.acqMode === "stream" ? "stream" : "buffer",
            rleEnabled: hw.acqMode === "buffer_rle",
            voltageThresholdV: hw.vthVolts,
            enabledChannels,
            trigger: triggerSpec,
          });

          // Preserve user channel renames/colors; show all channels in the selected tier (e.g. all 16 when 16ch selected).
          const prevByIdx = new Map(targetTab.channels.map((c) => [c.index, c]));
          const channels: ChannelConfig[] = cap.channels.map((c) => {
            const prev = wasDemoTab ? undefined : prevByIdx.get(c.index);
            return {
              index: c.index,
              name: prev?.name || c.name || `D${c.index}`,
              color: prev?.color ?? SIGNAL_PALETTE[c.index % SIGNAL_PALETTE.length],
              visible: c.index < hw.channelTier,
              groupId: null,
              initialLevel: c.initialLevel,
              finalLevel: c.finalLevel,
              edgeCount: c.edgeCount,
              stuckLevel: c.stuckLevel,
            };
          });

          // Re-run user's active decoders on the freshly captured hardware data (drop starter demo decoders if switching from demo)
          const baseAnalyzers = wasDemoTab ? [] : targetTab.analyzers;
          const nativeResults = new Map<string, { frames: DecodedFrame[]; elapsedMs: number }>();
          for (const a of baseAnalyzers) {
            if (a.kind !== "native" || !a.enabled) continue;
            try {
              const res = await runNativeDecoder(
                targetTab.id,
                a.id,
                a.decoderId,
                a.channels,
                normalizeNativeOptions(a.decoderId, a.options)
              );
              nativeResults.set(a.id, res);
            } catch {
              nativeResults.set(a.id, { frames: [], elapsedMs: 0 });
            }
          }
          const updatedAnalyzers: AnalyzerInstance[] = [];
          for (const a of baseAnalyzers) {
            if (a.kind === "native") {
              const res = nativeResults.get(a.id);
              updatedAnalyzers.push(
                res ? { ...a, frames: res.frames, elapsedMs: res.elapsedMs } : a
              );
            } else if (a.enabled && a.source) {
              const parent = a.parentId
                ? updatedAnalyzers.find((p) => p.id === a.parentId)
                : undefined;
              const jsRes = await runScriptDecoder({
                sessionId: targetTab.id,
                analyzerId: a.id,
                source: a.source,
                channels: a.channels,
                options: a.options,
                inputChannels: parent?.channels ?? {},
                inputOptions: parent?.options ?? {},
                upstreamFrames: parent?.frames ?? [],
              });
              updatedAnalyzers.push({
                ...a,
                elapsedMs: jsRes.elapsedMs,
                logs: jsRes.logs,
                diagnostic: jsRes.diagnostic,
                frames: jsRes.ok ? jsRes.frames : [],
                lastGoodFrames: jsRes.ok ? jsRes.frames : a.lastGoodFrames,
              });
            } else {
              updatedAnalyzers.push(a);
            }
          }

          const totalEdges = channels.reduce((acc, c) => acc + c.edgeCount, 0);
          const nextTab: CaptureTab = {
            ...targetTab,
            hardware: hw,
            kind: "live",
            dirty: true,
            recordedSampleRate: cap.sampleRate,
            recordedSampleCount: cap.sampleCount,
            triggerSample: cap.triggerSample,
            memoryBytes: cap.memoryBytes,
            channels,
            groups: [],
            analyzers: updatedAnalyzers,
            glitches: [],
            viewport: { startSample: 0, endSample: Math.max(1, cap.sampleCount) },
            zoomHistory: [],
            zoomFuture: [],
          };

          setTabs((prev) => prev.map((t) => (t.id === targetTab.id ? nextTab : t)));
          scheduleBackgroundGlitchScan(nextTab);
          shouldRepeat = repeatActiveRef.current;
          notify(
            `Captured ${cap.sampleCount.toLocaleString()} Sa @ ${(cap.sampleRate / 1e6).toFixed(2)} MHz on ${hw.deviceName} (${totalEdges.toLocaleString()} edges)`
          );
        } catch (err) {
          const msg = String(err);
          repeatActiveRef.current = false;
          if (/Capture cancelled by user/i.test(msg)) {
            if (!forceRestartRef.current) {
              notify("Capture stopped");
            }
          } else {
            notify(`Hardware capture failed: ${msg}`);
          }
        } finally {
          const doForceRestart = forceRestartRef.current;
          forceRestartRef.current = false;
          isCapturingRef.current = false;
          setCaptureProgress(null);
          setIsCapturing(false);
          if (doForceRestart) {
            repeatTimerRef.current = window.setTimeout(() => {
              repeatTimerRef.current = null;
              handleStartCapture("immediate");
            }, 30);
          } else if (shouldRepeat && repeatActiveRef.current) {
            repeatTimerRef.current = window.setTimeout(() => {
              repeatTimerRef.current = null;
              if (repeatActiveRef.current) handleStartCapture("repeat");
            }, 180);
          }
        }
      })();
      return;
    }

    // Built-in Demo Simulator capture
    const delay = runMode === "immediate" ? 120 : 280;
    captureTimerRef.current = window.setTimeout(async () => {
      try {
        const fresh = await hydrateCaptureTab({
          id: targetTab.id,
          title: targetTab.title,
          kind: "demo",
          deviceId: "demo:default",
          channelCount: targetTab.hardware.channelTier <= 8 ? 8 : 16,
          sampleRate: targetTab.hardware.sampleRateHz,
          sampleCount: Math.min(300_000, targetTab.hardware.sampleCount),
          mode: targetTab.hardware.acqMode === "stream" ? "stream" : "buffer",
          rleEnabled: targetTab.hardware.acqMode === "buffer_rle",
          voltageThresholdV: targetTab.hardware.vthVolts,
        });
        setTabs((prev) =>
          prev.map((t) =>
            t.id === targetTab.id
              ? {
                  ...fresh,
                  hardware: t.hardware,
                  recordedSampleRate: fresh.recordedSampleRate,
                  recordedSampleCount: fresh.recordedSampleCount,
                }
              : t
          )
        );
        notify(
          `Captured ${fresh.recordedSampleCount.toLocaleString()} samples on ${targetTab.hardware.deviceName}`
        );
      } catch (err) {
        notify(`Capture failed: ${String(err)}`);
      } finally {
        isCapturingRef.current = false;
        setIsCapturing(false);
      }
    }, delay);
  };

  const handleStopCapture = () => {
    repeatActiveRef.current = false;
    forceRestartRef.current = false;
    if (captureTimerRef.current) window.clearTimeout(captureTimerRef.current);
    if (repeatTimerRef.current) {
      window.clearTimeout(repeatTimerRef.current);
      repeatTimerRef.current = null;
    }
    if (activeTab && !isDemoDeviceId(activeTab.hardware.deviceId)) {
      void stopCapture(activeTab.id);
      notify("Stopping hardware capture…");
      return;
    }
    isCapturingRef.current = false;
    setCaptureProgress(null);
    setIsCapturing(false);
    notify("Capture stopped");
  };

  const handleForceTrigger = () => {
    if (!activeTab) return;
    if (isCapturingRef.current && !isDemoDeviceId(activeTab.hardware.deviceId)) {
      // Cleanly abort the armed trigger wait and restart immediately once USB releases.
      repeatActiveRef.current = false;
      forceRestartRef.current = true;
      void stopCapture(activeTab.id);
      notify("Forcing immediate capture…");
      return;
    }
    handleStartCapture("immediate");
  };

  captureActionsRef.current = {
    isCapturing,
    canCapture: Boolean(activeTab && activeTab.kind !== "file"),
    start: () => handleStartCapture(),
    stop: handleStopCapture,
  };

  const handleNewTab = async (kind: "live" | "demo" | "file", customTitle?: string) => {
    const id = `tab-${kind}-${Date.now()}`;
    if (kind === "live") {
      // Refresh USB devices so newly plugged hardware is picked up automatically
      let devices = availableDevices;
      try {
        devices = await listDevices();
        setAvailableDevices(devices);
      } catch {
        // use cached list
      }
      const realHw = devices.find((d) => d.driver_id !== "demo");
      if (realHw) {
        const hwTab = createReadyHardwareTab({ id, device: realHw });
        if (customTitle) hwTab.title = customTitle;
        setTabs((prev) => [...prev, hwTab]);
        setActiveTabId(hwTab.id);
        notify(`Opened live session for ${realHw.model} — press Single to capture`);
        return;
      }
      notify("No USB logic analyzer detected — opened Demo Simulator tab");
    }

    const next = await hydrateCaptureTab({
      id,
      title:
        customTitle ??
        (kind === "file" ? `capture_${tabs.length + 1}.sr` : `Demo Capture ${tabs.length + 1}`),
      kind: kind === "file" ? "file" : "demo",
      deviceId: "demo:default",
      channelCount: 8,
      sampleRate: 1_000_000,
      sampleCount: 40_000,
    });
    setTabs((prev) => [...prev, next]);
    setActiveTabId(next.id);
    notify(`Opened ${next.title}`);
  };

  const handleCloseTab = (id: string) => {
    if (tabs.length <= 1) {
      notify("At least one capture tab must remain open");
      return;
    }
    setTabs((prev) => {
      const next = prev.filter((t) => t.id !== id);
      if (activeTabId === id && next.length > 0) {
        setActiveTabId(next[0].id);
      }
      return next;
    });
  };

  const handleUpdateGlitchConfig = async (
    rule: GlitchRule,
    scope: "all" | "non_clock" | "selected"
  ) => {
    if (!activeTab) return;
    const chs = selectGlitchChannels(activeTab.channels, scope);
    const list = await findGlitches(activeTab.id, chs, rule, activeTab.recordedSampleRate);
    updateActiveTab((t) => ({
      ...t,
      glitchRule: rule,
      glitchScope: scope,
      glitches: list,
    }));
    setActiveGlitchIndex(list.length > 0 ? 0 : -1);
    notify(`Glitch scan found ${list.length} pulse(s)`);
  };

  const handleStepGlitch = (dir: -1 | 1) => {
    if (!activeTab || activeTab.glitches.length === 0) return;
    const nextIdx =
      activeGlitchIndex < 0
        ? 0
        : (activeGlitchIndex + dir + activeTab.glitches.length) % activeTab.glitches.length;
    setActiveGlitchIndex(nextIdx);
    const g = activeTab.glitches[nextIdx];
    jumpToSample(g.startSample, Math.max(1200, g.widthSamples * 28));
    notify(`Glitch ${nextIdx + 1}/${activeTab.glitches.length}: ${g.channelName} (${g.widthUs.toFixed(2)} µs)`);
  };

  const handleSelectFrame = (frame: DecodedFrame) => {
    setSelectedFrameId(frame.id);
    if (!activeTab) return;
    const mid = (frame.startSample + frame.endSample) / 2;
    if (mid < activeTab.viewport.startSample || mid > activeTab.viewport.endSample) {
      const frameSpan = Math.max(2000, (frame.endSample - frame.startSample) * 6);
      jumpToSample(mid, frameSpan);
    }
  };

  const handleAddAnalyzer = async (
    kind: "uart" | "spi" | "i2c" | "can" | "onewire" | "js_hla" | "js_protocol"
  ) => {
    if (!activeTab) return;
    if (kind === "js_hla" || kind === "js_protocol") {
      const tpl =
        kind === "js_hla"
          ? JS_TEMPLATES.find((x) => x.id === "uart-lines-hla")!
          : JS_TEMPLATES.find((x) => x.id === "glitch-detector")!;
      const newId = `an-js-${Date.now()}`;
      const parent =
        kind === "js_hla"
          ? activeTab.analyzers.find((a) => a.decoderId === tpl.inputDecoder)
          : undefined;
      const newAn: AnalyzerInstance = {
        id: newId,
        decoderId: tpl.id,
        name: tpl.name,
        kind,
        parentId: parent?.id,
        enabled: true,
        expanded: true,
        radix: "hex",
        channels: kind === "js_protocol" ? { sig: 7 } : {},
        options: kind === "js_protocol" ? { max_us: 2.0 } : {},
        source: tpl.source,
        fileName: tpl.fileName,
        watching: true,
        frames: [],
        logs: [],
        rowLabels: [tpl.name],
      };
      const updated: CaptureTab = {
        ...activeTab,
        dirty: true,
        analyzers: [...activeTab.analyzers, newAn],
      };
      setTabs((prev) => prev.map((t) => (t.id === activeTab.id ? updated : t)));
      setActiveJsAnalyzerId(newId);
      setWorkbenchOpen(true);
      setWorkbenchTab("js_studio");
      await executeJsAnalyzer(updated, newId, tpl.source);
      notify(`Added ${tpl.name} and opened in JS Studio`);
      return;
    }

    const newId = `an-${kind}-${Date.now()}`;
    const channels = pickDefaultDecoderChannels(kind, activeTab.channels);
    const options = getDefaultDecoderOptions(kind);
    const labelMap: Record<"uart" | "spi" | "i2c" | "can" | "onewire", string> = {
      uart: "UART",
      spi: "SPI",
      i2c: "I2C",
      can: "CAN",
      onewire: "1-Wire",
    };
    const tabId = activeTab.id;
    const newAn: AnalyzerInstance = {
      id: newId,
      decoderId: kind,
      name: `${labelMap[kind]} (${activeTab.analyzers.length + 1})`,
      kind: "native",
      enabled: true,
      expanded: true,
      radix: kind === "uart" ? "ascii" : "hex",
      channels,
      options,
      elapsedMs: 0,
      frames: [],
      rowLabels:
        kind === "spi"
          ? ["SPI MOSI", "SPI MISO"]
          : [labelMap[kind]],
    };
    setTabs((prev) =>
      prev.map((t) =>
        t.id === tabId
          ? { ...t, dirty: true, analyzers: [...t.analyzers, newAn] }
          : t
      )
    );
    setInspectorPanel("analyzers");
    setNewlyAddedAnalyzerId(newId);
    setDecodingAnalyzerId(newId);

    try {
      const res = await runNativeDecoder(tabId, newId, kind, channels, options);
      setTabs((prev) =>
        prev.map((t) =>
          t.id === tabId
            ? {
                ...t,
                analyzers: t.analyzers.map((a) =>
                  a.id === newId
                    ? { ...a, frames: res.frames, elapsedMs: res.elapsedMs }
                    : a
                ),
              }
            : t
        )
      );
      notify(
        `Added ${labelMap[kind]} decoder (${res.frames.length.toLocaleString()} frames) — adjust pins in right panel`
      );
    } catch (err) {
      notify(`${labelMap[kind]} decode error: ${String(err)}`);
    } finally {
      setDecodingAnalyzerId((cur) => (cur === newId ? null : cur));
    }
  };

  const handleUpdateAnalyzerConfig = async (
    id: string,
    nextChannels: Record<string, number>,
    rawNextOptions: Record<string, unknown>
  ) => {
    if (!activeTab) return;
    const target = activeTab.analyzers.find((a) => a.id === id);
    if (!target || target.kind !== "native") return;

    const tabId = activeTab.id;
    const nextOptions = normalizeNativeOptions(target.decoderId, rawNextOptions);
    const childHlas = activeTab.analyzers.filter((c) => c.parentId === id && c.kind !== "native");

    // Optimistically reflect pin & option changes immediately in the config UI
    setTabs((prev) =>
      prev.map((t) =>
        t.id === tabId
          ? {
              ...t,
              dirty: true,
              analyzers: t.analyzers.map((a) =>
                a.id === id ? { ...a, channels: nextChannels, options: nextOptions } : a
              ),
            }
          : t
      )
    );
    setDecodingAnalyzerId(id);

    try {
      const res = await runNativeDecoder(
        tabId,
        target.id,
        target.decoderId,
        nextChannels,
        nextOptions
      );
      setTabs((prev) =>
        prev.map((t) =>
          t.id === tabId
            ? {
                ...t,
                analyzers: t.analyzers.map((a) =>
                  a.id === id
                    ? {
                        ...a,
                        channels: nextChannels,
                        options: nextOptions,
                        frames: res.frames,
                        elapsedMs: res.elapsedMs,
                      }
                    : a
                ),
              }
            : t
        )
      );

      // Re-run any stacked child JS HLAs with the updated upstream frames
      for (const child of childHlas) {
        const hlaRes = await runScriptDecoder({
          sessionId: tabId,
          analyzerId: child.id,
          source: child.source ?? "",
          channels: child.channels,
          options: child.options,
          inputChannels: nextChannels,
          inputOptions: nextOptions,
          upstreamFrames: res.frames,
        });
        setTabs((prev) =>
          prev.map((t) =>
            t.id === tabId
              ? {
                  ...t,
                  analyzers: t.analyzers.map((a) =>
                    a.id === child.id
                      ? {
                          ...a,
                          elapsedMs: hlaRes.elapsedMs,
                          logs: hlaRes.logs,
                          diagnostic: hlaRes.diagnostic,
                          frames: hlaRes.ok ? hlaRes.frames : a.lastGoodFrames ?? a.frames,
                          lastGoodFrames: hlaRes.ok ? hlaRes.frames : a.lastGoodFrames,
                        }
                      : a
                  ),
                }
              : t
          )
        );
      }
    } catch (err) {
      notify(`Decoder config error: ${String(err)}`);
    } finally {
      setDecodingAnalyzerId((cur) => (cur === id ? null : cur));
    }
  };

  if (!activeTab) {
    return (
      <div
        className="app-shell"
        style={{ alignItems: "center", justifyContent: "center", fontSize: 13, color: "var(--text-secondary)" }}
      >
        Initializing Bus Badger logic analyzer engine…
      </div>
    );
  }

  const cliCommand = buildCliCommand(activeTab);

  return (
    <div
      className="app-shell"
      onDragOver={(e) => {
        e.preventDefault();
        setDragOverFile(true);
      }}
      onDragLeave={() => setDragOverFile(false)}
      onDrop={(e) => {
        e.preventDefault();
        setDragOverFile(false);
        const file = e.dataTransfer.files?.[0];
        if (file) {
          if (file.name.toLowerCase().endsWith(".sr")) {
            void handleOpenSrFileObject(file);
          } else {
            notify(`Unsupported drop file ${file.name} — drop a .sr capture archive`);
          }
        }
      }}
    >
      {/* Hidden local file picker for browser fallback Open .sr */}
      <input
        ref={fileInputRef}
        type="file"
        accept=".sr"
        style={{ display: "none" }}
        onChange={(e) => {
          const file = e.target.files?.[0];
          if (file) void handleOpenSrFileObject(file);
          e.target.value = "";
        }}
      />

      {/* Hidden local JS script picker for browser fallback */}
      <input
        ref={jsFileInputRef}
        type="file"
        accept=".js,.mjs"
        style={{ display: "none" }}
        onChange={(e) => {
          const file = e.target.files?.[0];
          const analyzerId = pendingJsAnalyzerIdRef.current;
          if (file && analyzerId && activeTab) {
            void file.text().then((source) => {
              const updatedTab: CaptureTab = {
                ...activeTab,
                dirty: true,
                analyzers: activeTab.analyzers.map((a) =>
                  a.id === analyzerId
                    ? { ...a, fileName: file.name, source }
                    : a
                ),
              };
              setTabs((prev) =>
                prev.map((t) => (t.id === activeTab.id ? updatedTab : t))
              );
              void executeJsAnalyzer(updatedTab, analyzerId, source);
              notify(`Loaded ${file.name} into JS Studio`);
            });
          }
          e.target.value = "";
        }}
      />

      {/* ROW 1: Top Document Tab & Utility Bar */}
      <TopTabBar
        tabs={tabs}
        activeTabId={activeTab.id}
        theme={theme}
        onSelectTab={setActiveTabId}
        onCloseTab={handleCloseTab}
        onNewLiveTab={() => void handleNewTab("live")}
        onNewDemoTab={() => void handleNewTab("demo")}
        onOpenSrFile={() => void handleOpenSrFile()}
        onOpenExport={() => setExportOpen(true)}
        onToggleTheme={() =>
          setTheme((prev) => {
            const next = prev === "dark" ? "light" : "dark";
            document.documentElement.setAttribute("data-theme", next);
            return next;
          })
        }
      />

      {/* .sr Archive Load Progress Bar + Floating Status Card */}
      {loadingSr && (
        <>
          <div
            className="sr-load-bar"
            role="progressbar"
            aria-label={`Loading ${loadingSr.fileName}`}
            aria-valuemin={0}
            aria-valuemax={100}
            aria-valuenow={Math.round(loadingSr.percent)}
          >
            <div
              className="sr-load-bar-fill"
              style={{ width: `${Math.max(2, Math.min(100, loadingSr.percent))}%` }}
            />
          </div>
          <div className="sr-load-card" role="status" aria-live="polite">
            <span className="sr-load-spinner" aria-hidden="true" />
            <div className="sr-load-card-body">
              <div className="sr-load-card-title">
                <span>Loading {loadingSr.fileName}</span>
                <span className="mono">{Math.round(loadingSr.percent)}%</span>
              </div>
              <div className="sr-load-card-sub">
                {loadingSr.phase === "opening"
                  ? "Opening capture archive…"
                  : loadingSr.phase === "reading"
                    ? "Reading archive metadata…"
                    : loadingSr.phase === "decompressing"
                      ? loadingSr.chunksTotal > 0
                        ? `Decompressing chunks (${loadingSr.chunksDone} / ${loadingSr.chunksTotal})…`
                        : "Decompressing capture chunks…"
                      : loadingSr.phase === "indexing"
                        ? "Building waveform index…"
                        : "Finalizing capture…"}
              </div>
              <div className="sr-load-card-track">
                <div
                  className="sr-load-card-fill"
                  style={{ width: `${Math.max(2, Math.min(100, loadingSr.percent))}%` }}
                />
              </div>
            </div>
          </div>
        </>
      )}

      {/* ROW 2: Tab-Scoped Contextual Hardware / Offline Archive Bar */}
      <ContextualBar
        tab={activeTab}
        availableDevices={availableDevices}
        isCapturing={isCapturing}
        captureProgress={captureProgress}
        triggerDrawerOpen={triggerDrawerOpen}
        onToggleTriggerDrawer={() => setTriggerDrawerOpen((v) => !v)}
        onSelectDevice={handleSelectDevice}
        onRescanDevices={handleRescanDevices}
        onUpdateHardware={(patch: Partial<HardwareAcquisitionSettings>) =>
          updateActiveTab((t) => {
            const dev =
              availableDevices.find((d) => d.id === t.hardware.deviceId) ??
              availableDevices.find((d) => d.driver_id === "demo") ??
              null;
            const merged = { ...t.hardware, ...patch };
            const nextHw = sanitizeHardwareSettings(merged, dev, {
              prevRateHz:
                patch.sampleRateHz !== undefined ? t.hardware.sampleRateHz : undefined,
            });
            const nextChannels =
              nextHw.channelTier !== t.hardware.channelTier
                ? syncChannelsToTier(t.channels, nextHw.channelTier, false)
                : t.channels;
            return {
              ...t,
              hardware: nextHw,
              channels: nextChannels,
            };
          })
        }
        onToggleTriggerEnabled={() =>
          updateActiveTab((t) => ({
            ...t,
            hardware: {
              ...t.hardware,
              trigger: { ...t.hardware.trigger, enabled: !t.hardware.trigger.enabled },
            },
          }))
        }
        onClearTrigger={() =>
          updateActiveTab((t) => ({
            ...t,
            hardware: {
              ...t.hardware,
              trigger: {
                ...t.hardware.trigger,
                enabled: false,
                stages: [{ id: "S1", logic: "AND", repeatCount: 1, conditions: {} }],
              },
            },
          }))
        }
        onStartCapture={handleStartCapture}
        onStopCapture={handleStopCapture}
        onForceTrigger={handleForceTrigger}
        onSaveSr={() => void handleSaveSrFile()}
        onOpenSr={() => void handleOpenSrFile()}
        onReCaptureLive={() => void handleNewTab("live")}
      />

      {/* Expandable 16-Stage Hardware Trigger Matrix Drawer */}
      {triggerDrawerOpen && activeTab.kind !== "file" && (
        <TriggerMatrixDrawer
          channels={activeTab.channels.slice(0, activeTab.hardware.channelTier)}
          trigger={activeTab.hardware.trigger}
          onChange={(nextTrig) =>
            updateActiveTab((t) => ({
              ...t,
              hardware: { ...t.hardware, trigger: nextTrig },
            }))
          }
          onClose={() => setTriggerDrawerOpen(false)}
        />
      )}

      {/* MAIN WORKSPACE BODY */}
      <div className="workspace-body">
        <div className="center-column">
          {/* ROW 3: Minimap & Channel Control Strip */}
          <MinimapStrip
            tab={activeTab}
            theme={theme}
            gutterWidth={gutterWidth}
            channelFilter={channelFilter}
            compactRows={compactRows}
            activeGlitchIndex={activeGlitchIndex}
            onChannelFilterChange={setChannelFilter}
            onToggleCompactRows={() => setCompactRows((v) => !v)}
            onToggleChannelVisible={(chIdx) =>
              updateActiveTab((t) => ({
                ...t,
                dirty: true,
                channels: t.channels.map((c) =>
                  c.index === chIdx ? { ...c, visible: !c.visible } : c
                ),
              }))
            }
            onShowAllChannels={() =>
              updateActiveTab((t) => ({
                ...t,
                channels: t.channels.map((c) => ({ ...c, visible: true })),
              }))
            }
            onHideIdleChannels={() =>
              updateActiveTab((t) => ({
                ...t,
                channels: t.channels.map((c) => ({ ...c, visible: c.edgeCount > 0 })),
              }))
            }
            onViewportChange={(start, end, record) =>
              updateActiveTab((t) => ({
                ...t,
                zoomHistory: record ? [...t.zoomHistory.slice(-24), t.viewport] : t.zoomHistory,
                zoomFuture: record ? [] : t.zoomFuture,
                viewport: { startSample: start, endSample: end },
              }))
            }
            onJumpToTrigger={() => jumpToSample(activeTab.triggerSample)}
            onZoomFit={() =>
              updateActiveTab((t) => ({
                ...t,
                zoomHistory: [...t.zoomHistory.slice(-24), t.viewport],
                zoomFuture: [],
                viewport: { startSample: 0, endSample: t.recordedSampleCount },
              }))
            }
            onZoomOneToOne={() => {
              const mid = (activeTab.viewport.startSample + activeTab.viewport.endSample) / 2;
              jumpToSample(mid, 1200);
            }}
            onToggleCursors={() =>
              updateActiveTab((t) => ({ ...t, cursorsEnabled: !t.cursorsEnabled }))
            }
            onToggleSnap={() =>
              updateActiveTab((t) => ({ ...t, snapEnabled: !t.snapEnabled }))
            }
            onStepGlitch={handleStepGlitch}
            onUpdateGlitchConfig={handleUpdateGlitchConfig}
          />

          {/* CENTER WAVEFORM + STACKED DECODER CANVAS */}
          <WaveformViewport
            tab={activeTab}
            theme={theme}
            gutterWidth={gutterWidth}
            compactRows={compactRows}
            channelFilter={channelFilter}
            selectedFrameId={selectedFrameId}
            activeGlitchId={
              activeGlitchIndex >= 0 ? activeTab.glitches[activeGlitchIndex]?.id ?? null : null
            }
            canvasRef={canvasRef}
            onGutterWidthChange={setGutterWidth}
            onViewportChange={(start, end, record) =>
              updateActiveTab((t) => ({
                ...t,
                zoomHistory: record ? [...t.zoomHistory.slice(-24), t.viewport] : t.zoomHistory,
                zoomFuture: record ? [] : t.zoomFuture,
                viewport: { startSample: start, endSample: end },
              }))
            }
            onMoveCursor={(which, sample, snappedChannel, snappedEdge) =>
              updateActiveTab((t) => ({
                ...t,
                [which === "A" ? "cursorA" : "cursorB"]: {
                  sample,
                  snappedChannel,
                  snappedEdge,
                },
              }))
            }
            onToggleGroupCollapsed={(gid) =>
              updateActiveTab((t) => ({
                ...t,
                groups: t.groups.map((g) =>
                  g.id === gid ? { ...g, collapsed: !g.collapsed } : g
                ),
              }))
            }
            onRenameChannel={(chIdx, nextName) => {
              void renameChannelBackend(activeTab.id, chIdx, nextName);
              updateActiveTab((t) => ({
                ...t,
                dirty: true,
                channels: t.channels.map((c) =>
                  c.index === chIdx ? { ...c, name: nextName } : c
                ),
              }));
            }}
            onCycleChannelColor={(chIdx) =>
              updateActiveTab((t) => ({
                ...t,
                dirty: true,
                channels: t.channels.map((c) => {
                  if (c.index !== chIdx) return c;
                  const next =
                    SIGNAL_PALETTE[(SIGNAL_PALETTE.indexOf(c.color) + 1) % SIGNAL_PALETTE.length];
                  return { ...c, color: next };
                }),
              }))
            }
            onCycleChannelTrigger={(chIdx) => {
              const order: TriggerCondition[] = ["X", "R", "F", "1", "0", "E"];
              updateActiveTab((t) => {
                const s0 = t.hardware.trigger.stages[0] ?? {
                  id: "S1",
                  logic: "AND" as const,
                  repeatCount: 1,
                  conditions: {},
                };
                const cur = s0.conditions[chIdx] ?? "X";
                const next = order[(order.indexOf(cur) + 1) % order.length];
                const nextConds = { ...s0.conditions };
                if (next === "X") delete nextConds[chIdx];
                else nextConds[chIdx] = next;
                const stages = [{ ...s0, conditions: nextConds }, ...t.hardware.trigger.stages.slice(1)];
                return {
                  ...t,
                  hardware: {
                    ...t.hardware,
                    trigger: { ...t.hardware.trigger, enabled: true, stages },
                  },
                };
              });
            }}
            onCycleAnalyzerRadix={(analyzerId) => {
              const order: RadixFormat[] = ["hex", "ascii", "dec", "bin"];
              updateActiveTab((t) => ({
                ...t,
                dirty: true,
                analyzers: t.analyzers.map((a) =>
                  a.id === analyzerId
                    ? { ...a, radix: order[(order.indexOf(a.radix) + 1) % order.length] }
                    : a
                ),
              }));
            }}
            onSelectFrame={handleSelectFrame}
            onZoomToCursors={() => {
              const lo = Math.min(activeTab.cursorA.sample, activeTab.cursorB.sample);
              const hi = Math.max(activeTab.cursorA.sample, activeTab.cursorB.sample);
              const pad = Math.max(100, (hi - lo) * 0.12);
              updateActiveTab((t) => ({
                ...t,
                zoomHistory: [...t.zoomHistory.slice(-24), t.viewport],
                zoomFuture: [],
                viewport: {
                  startSample: Math.max(0, lo - pad),
                  endSample: Math.min(t.recordedSampleCount, hi + pad),
                },
              }));
            }}
            onAddMarkerAtCursorA={() =>
              updateActiveTab((t) => {
                const idx = t.markers.length + 1;
                return {
                  ...t,
                  dirty: true,
                  markers: [
                    ...t.markers,
                    {
                      id: `m-${Date.now()}`,
                      label: `M${idx}`,
                      sample: t.cursorA.sample,
                      color: MARKER_PALETTE[(idx - 1) % MARKER_PALETTE.length],
                    },
                  ],
                };
              })
            }
            onJumpToSample={(sa) => jumpToSample(sa)}
            onEditJsAnalyzer={(id) => {
              setActiveJsAnalyzerId(id);
              setWorkbenchOpen(true);
              setWorkbenchTab("js_studio");
            }}
          />

          {/* BOTTOM-DOCKED WORKBENCH */}
          {workbenchOpen && workbenchDock === "bottom" && (
            <BottomWorkbench
              tab={activeTab}
              theme={theme}
              activeTab={workbenchTab}
              dock={workbenchDock}
              height={workbenchHeight}
              selectedFrameId={selectedFrameId}
              activeJsAnalyzerId={activeJsAnalyzerId}
              autoRunJs={autoRunJs}
              onSelectTab={setWorkbenchTab}
              onChangeDock={setWorkbenchDock}
              onPopOutJsStudio={handlePopOutJsStudio}
              onClose={() => setWorkbenchOpen(false)}
              onResizeHeight={setWorkbenchHeight}
              onSelectFrame={handleSelectFrame}
              onSelectJsAnalyzer={setActiveJsAnalyzerId}
              onUpdateJsSource={handleUpdateJsSource}
              onRunJsAnalyzer={(id) => void executeJsAnalyzer(activeTab, id)}
              onToggleAutoRunJs={() => setAutoRunJs((v) => !v)}
              onLoadJsTemplate={handleLoadJsTemplate}
              onOpenWatchJsFile={(id) => void handleOpenWatchJsFile(id)}
              onUnwatchJsFile={(id) => void handleUnwatchJsFile(id)}
              onSaveJsFile={(id) => void handleSaveJsFile(id)}
              onJumpToSample={(sa) => jumpToSample(sa, 8000)}
              onNotify={notify}
            />
          )}
        </div>

        {/* RIGHT-DOCKED WORKBENCH (for ultrawide JS Studio) */}
        {workbenchOpen && workbenchDock === "right" && (
          <BottomWorkbench
            tab={activeTab}
            theme={theme}
            activeTab={workbenchTab}
            dock={workbenchDock}
            height={workbenchHeight}
            selectedFrameId={selectedFrameId}
            activeJsAnalyzerId={activeJsAnalyzerId}
            autoRunJs={autoRunJs}
            onSelectTab={setWorkbenchTab}
            onChangeDock={setWorkbenchDock}
            onPopOutJsStudio={handlePopOutJsStudio}
            onClose={() => setWorkbenchOpen(false)}
            onResizeHeight={setWorkbenchHeight}
            onSelectFrame={handleSelectFrame}
            onSelectJsAnalyzer={setActiveJsAnalyzerId}
            onUpdateJsSource={handleUpdateJsSource}
            onRunJsAnalyzer={(id) => void executeJsAnalyzer(activeTab, id)}
            onToggleAutoRunJs={() => setAutoRunJs((v) => !v)}
            onLoadJsTemplate={handleLoadJsTemplate}
            onOpenWatchJsFile={(id) => void handleOpenWatchJsFile(id)}
            onUnwatchJsFile={(id) => void handleUnwatchJsFile(id)}
            onSaveJsFile={(id) => void handleSaveJsFile(id)}
            onJumpToSample={(sa) => jumpToSample(sa, 8000)}
            onNotify={notify}
          />
        )}

        {/* RIGHT COLLAPSIBLE INSPECTOR + CANONICAL 4-ICON RAIL (+ 1 SETTINGS) */}
        <RightInspector
          tab={activeTab}
          tabs={tabs}
          theme={theme}
          activePanel={inspectorPanel}
          mcpTargetTabId={mcpTargetTabId}
          mcpAllowLiveCapture={mcpAllowLiveCapture}
          mcpLog={mcpLog}
          availableDevices={availableDevices}
          compactRows={compactRows}
          autoRunJs={autoRunJs}
          newlyAddedAnalyzerId={newlyAddedAnalyzerId}
          decodingAnalyzerId={decodingAnalyzerId}
          onSelectPanel={setInspectorPanel}
          onSelectDevice={handleSelectDevice}
          onRescanDevices={handleRescanDevices}
          onToggleAnalyzerEnabled={(id) =>
            updateActiveTab((t) => ({
              ...t,
              dirty: true,
              analyzers: t.analyzers.map((a) =>
                a.id === id ? { ...a, enabled: !a.enabled } : a
              ),
            }))
          }
          onUpdateAnalyzerConfig={handleUpdateAnalyzerConfig}
          onAddAnalyzer={handleAddAnalyzer}
          onDeleteAnalyzer={(id) => {
            void unwatchJsFile(id);
            updateActiveTab((t) => ({
              ...t,
              dirty: true,
              analyzers: t.analyzers.filter((a) => a.id !== id),
            }));
          }}
          onEditJsAnalyzer={(id) => {
            setActiveJsAnalyzerId(id);
            setWorkbenchOpen(true);
            setWorkbenchTab("js_studio");
          }}
          onOpenTriggerDrawer={() => setTriggerDrawerOpen(true)}
          onAddMarkerAtCursorA={() =>
            updateActiveTab((t) => {
              const idx = t.markers.length + 1;
              return {
                ...t,
                dirty: true,
                markers: [
                  ...t.markers,
                  {
                    id: `m-${Date.now()}`,
                    label: `M${idx}`,
                    sample: t.cursorA.sample,
                    color: MARKER_PALETTE[(idx - 1) % MARKER_PALETTE.length],
                  },
                ],
              };
            })
          }
          onRemoveMarker={(id) =>
            updateActiveTab((t) => ({
              ...t,
              dirty: true,
              markers: t.markers.filter((m) => m.id !== id),
            }))
          }
          onJumpToSample={(sa) => jumpToSample(sa, 8000)}
          onChangeMcpTargetTab={setMcpTargetTabId}
          onToggleMcpLiveCapture={() => {
            setMcpAllowLiveCapture((v) => !v);
            notify(
              !mcpAllowLiveCapture
                ? "Enabled live hardware capture over MCP"
                : "Locked MCP to read-only analysis (safe default)"
            );
          }}
          onSimulateMcpCall={() => {
            const now = new Date().toTimeString().slice(0, 8);
            const entry: McpActivityEntry = {
              id: `mcp-${Date.now()}`,
              timestamp: now,
              tool: "decode",
              summary: `Decoded ${activeTab.analyzers.filter((a) => a.enabled).length} active analyzers on ${activeTab.title}`,
              elapsedMs: 1.4,
              status: "ok",
              scriptId: activeJsAnalyzerId ?? undefined,
            };
            setMcpLog((prev) => [entry, ...prev.slice(0, 14)]);
            notify("Recorded live MCP tool call");
          }}
          onToggleTheme={() => setTheme((t) => (t === "dark" ? "light" : "dark"))}
          onToggleCompactRows={() => setCompactRows((v) => !v)}
          onToggleAutoRunJs={() => setAutoRunJs((v) => !v)}
          onNotify={notify}
        />
      </div>

      {/* DEDICATED 26PX BOTTOM INSTRUMENT STATUS BAR */}
      <StatusBar
        tab={activeTab}
        workbenchOpen={workbenchOpen}
        workbenchTab={workbenchTab}
        mcpConnected={true}
        onToggleWorkbenchTab={(target) => {
          if (workbenchOpen && workbenchTab === target) {
            setWorkbenchOpen(false);
          } else {
            setWorkbenchOpen(true);
            setWorkbenchTab(target);
          }
        }}
        onCopyCli={() => {
          navigator.clipboard?.writeText(cliCommand).catch(() => {});
          notify(`Copied CLI: ${cliCommand}`);
        }}
        onOpenMcpPanel={() => setInspectorPanel((p) => (p === "mcp" ? null : "mcp"))}
      />

      {/* EXPORT & SHARE MODAL */}
      {exportOpen && (
        <ExportModal
          tab={activeTab}
          canvasRef={canvasRef}
          cliCommand={cliCommand}
          onSaveSr={handleSaveSrFile}
          onExportCapture={handleExportCapture}
          onClose={() => setExportOpen(false)}
          onNotify={notify}
        />
      )}

      {/* DRAG-AND-DROP .SR OVERLAY */}
      {dragOverFile && (
        <div
          className="modal-backdrop"
          style={{ pointerEvents: "none", border: "2px dashed var(--accent)" }}
        >
          <div className="modal-panel" style={{ width: 340, padding: 24, textAlign: "center" }}>
            <strong style={{ fontSize: 14 }}>Drop .sr or .vcd Capture to Open</strong>
            <span style={{ fontSize: 12, color: "var(--text-secondary)", marginTop: 6 }}>
              Opens in a new read-only archive tab with embedded session support.
            </span>
          </div>
        </div>
      )}

      {/* TOAST FEEDBACK */}
      {toast && (
        <div className="toast-banner" role="status">
          <span className="status-dot ok" />
          <span>{toast}</span>
        </div>
      )}
    </div>
  );
}
