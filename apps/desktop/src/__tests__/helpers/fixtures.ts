import type { AnalyzerInstance, CaptureTab, ChannelConfig, DecodedFrame } from "../../types/studio";

export function makeChannel(index: number, overrides: Partial<ChannelConfig> = {}): ChannelConfig {
  return {
    index,
    name: `D${index}`,
    color: "#38bdf8",
    visible: true,
    groupId: null,
    initialLevel: 0,
    finalLevel: 0,
    edgeCount: 10,
    stuckLevel: null,
    ...overrides,
  };
}

export function makeFrame(analyzerId: string, idx: number, label = `f${idx}`): DecodedFrame {
  return {
    id: `${analyzerId}-${idx}`,
    analyzerId,
    protocol: "TEST",
    layer: "ll",
    startSample: idx * 10,
    endSample: idx * 10 + 5,
    frameType: "data",
    label,
    row: 0,
    severity: "normal",
    fields: { value: idx },
  };
}

export function makeNative(
  id: string,
  decoderId = "i2c",
  overrides: Partial<AnalyzerInstance> = {}
): AnalyzerInstance {
  return {
    id,
    decoderId,
    name: id,
    kind: "native",
    enabled: true,
    expanded: true,
    radix: "hex",
    channels: { scl: 0, sda: 1 },
    options: {},
    frames: [],
    rowLabels: [id],
    ...overrides,
  };
}

export function makeScript(
  id: string,
  kind: "js_hla" | "js_protocol",
  parentId?: string,
  overrides: Partial<AnalyzerInstance> = {}
): AnalyzerInstance {
  return {
    id,
    decoderId: `${id}-script`,
    name: id,
    kind,
    parentId,
    enabled: true,
    expanded: true,
    radix: "hex",
    channels: {},
    options: {},
    source: `// source of ${id}`,
    fileName: `${id}.js`,
    watching: false,
    frames: [],
    rowLabels: [id],
    ...overrides,
  };
}

export function makeTab(overrides: Partial<CaptureTab> = {}): CaptureTab {
  return {
    id: "tab-1",
    title: "bench.sr",
    kind: "file",
    dirty: false,
    recordedSampleRate: 1_000_000,
    recordedSampleCount: 40_000,
    triggerSample: 4_000,
    memoryBytes: 80_000,
    hardware: {
      deviceId: "dslogic:1",
      deviceName: "DSLogic Plus",
      channelTier: 8,
      sampleRateHz: 1_000_000,
      sampleCount: 40_000,
      continuous: false,
      vthVolts: 1.65,
      vthLabel: "3.3V CMOS",
      acqMode: "stream",
      runMode: "single",
      trigger: {
        enabled: false,
        preTriggerPercent: 10,
        stages: [{ id: "S1", repeatCount: 1, conditions: {} }],
      },
    },
    channels: [0, 1, 2, 3].map((i) => makeChannel(i)),
    groups: [],
    analyzers: [],
    glitches: [],
    glitchRule: { mode: "single_sample" },
    glitchScope: "non_clock",
    cursorsEnabled: true,
    snapEnabled: true,
    cursorA: { sample: 4000 },
    cursorB: { sample: 4500 },
    markers: [],
    viewport: { startSample: 0, endSample: 40_000 },
    zoomHistory: [],
    zoomFuture: [],
    ...overrides,
  };
}
