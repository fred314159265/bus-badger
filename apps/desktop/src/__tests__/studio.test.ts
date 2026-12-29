import { describe, expect, it } from "vitest";
import {
  findNearestEdge,
  getMcpAllowLiveCapture,
  getRecentMcpActivity,
  inspectPulseAt,
  isMcpBridgeAvailable,
  isTauriRuntime,
  listDevices,
  loadSrBytes,
  onMcpActivity,
  parseFirmwareRequiredError,
  queryChannelActivity,
  setMcpAllowLiveCapture,
  triggerTestMcpActivity,
  runNativeDecoder,
  unpackBinsBatch,
  type SrLoadProgressEvent,
} from "../backend/api";
import {
  computeSyntheticStats,
  createDemoCapture,
  findSyntheticGlitches,
  inspectSyntheticPulseAt,
  querySyntheticBins,
  querySyntheticChannelActivity,
  runSyntheticNativeDecoder,
  runSyntheticScriptDecoder,
} from "../backend/browserFallback";
import { serializeSessionJson } from "../components/ExportModal";
import { formatFrameByRadix } from "../components/waveform/frameLabels";
import {
  buildLlmDecoderPrompt,
  RAW_GLITCH_DECODER_SOURCE,
  TMP102_HLA_SOURCE,
  W25Q_FLASH_HLA_SOURCE,
} from "../templates/jsTemplates";
import {
  formatBytes,
  formatDuration,
  formatFrequency,
  formatPresetDuration,
  formatRulerTick,
  formatSampleCount,
  formatSampleRate,
  formatTimeUs,
  type CaptureTab,
  type ChannelConfig,
  type DecodedFrame,
  type GlitchPulse,
  type HardwareAcquisitionSettings,
} from "../types/studio";
import {
  alignSampleCountDown,
  alignSampleCountUp,
  getSupportedChannelTiers,
  getSupportedSampleCounts,
  getSupportedSampleRates,
  sanitizeHardwareSettings,
  STREAM_DURATION_PRESETS_SEC,
  supportsContinuousStreaming,
} from "../utils/hardwareLimits";
import {
  computeActivityJumpViewport,
  computeChannelJumpButtons,
} from "../utils/activityNav";
import {
  formatAnalyzerChannelSummary,
  getDefaultDecoderOptions,
  getNativeRowLabels,
  pickDefaultDecoderChannels,
} from "../utils/decoderConfig";
import { compileFrameFilter } from "../utils/frameFilter";
import {
  buildChannelGlitchIndex,
  computeMaxFrameDuration,
  computePointEventBadgeSpan,
  isPointEventFrame,
  layoutPointEventMarker,
  visibleFrameIndexRange,
  visibleGlitchIndexRange,
} from "../utils/rangeIndex";
import { parseSrArchiveBytes } from "../utils/srParser";
import { buildSrArchiveBytes } from "../utils/srWriter";
import { computeWheelViewportAction } from "../utils/viewportWheel";
import { isOverscanCacheFresh, planOverscanWindow } from "../utils/waveformCache";
import { resolveSignalColorForTheme } from "../utils/themeColors";
import {
  buildGitHubIssueUrl,
  clearCrashRecoverySnapshot,
  CRASH_RECOVERY_KEY,
  formatEnvironmentMarkdown,
  GITHUB_ISSUES_BASE,
  isAllowedGitHubIssueUrl,
  readCrashRecoverySnapshot,
  readPersistedBool,
  readPersistedNumber,
  saveCrashRecoverySnapshot,
  writePersistedSetting,
} from "../utils/diagnostics";

function makeMinimalTab(overrides: Partial<CaptureTab> = {}): CaptureTab {
  return {
    id: "test-tab",
    title: "capture_test.sr",
    kind: "file",
    dirty: false,
    recordedSampleRate: 1_000_000,
    recordedSampleCount: 40_000,
    triggerSample: 4_000,
    memoryBytes: 80_000,
    hardware: {
      deviceId: "demo:default",
      deviceName: "Demo Simulator",
      channelTier: 8,
      sampleRateHz: 1_000_000,
      sampleCount: 40_000,
      continuous: false,
      vthVolts: 1.65,
      vthLabel: "3.3V CMOS",
      acqMode: "stream",
      runMode: "single",
      trigger: { enabled: false, preTriggerPercent: 10, stages: [] },
    },
    channels: [
      {
        index: 0,
        name: "UART_RX",
        color: "#38bdf8",
        visible: true,
        groupId: "grp-uart",
        initialLevel: 1,
        finalLevel: 1,
        edgeCount: 100,
        stuckLevel: null,
      },
      {
        index: 5,
        name: "I2C_SCL",
        color: "#fbbf24",
        visible: true,
        groupId: "grp-i2c",
        initialLevel: 1,
        finalLevel: 1,
        edgeCount: 60,
        stuckLevel: null,
      },
      {
        index: 6,
        name: "I2C_SDA",
        color: "#fbbf24",
        visible: true,
        groupId: "grp-i2c",
        initialLevel: 1,
        finalLevel: 1,
        edgeCount: 45,
        stuckLevel: null,
      },
    ],
    groups: [],
    analyzers: [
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
        filePath: "/bench/decoders/tmp102_hla.js",
        watching: true,
        frames: [],
        rowLabels: ["TMP102 [JS HLA]"],
      },
    ],
    glitches: [],
    glitchRule: { mode: "single_sample" },
    glitchScope: "non_clock",
    cursorsEnabled: true,
    snapEnabled: true,
    cursorA: { sample: 4000 },
    cursorB: { sample: 4500 },
    markers: [{ id: "m-1", label: "M1", sample: 4030, color: "#0ea5e9" }],
    viewport: { startSample: 3800, endSample: 5800 },
    zoomHistory: [],
    zoomFuture: [],
    ...overrides,
  };
}

describe("studio formatting utilities", () => {
  it("formats relative trigger timestamps across ns, us, ms, and s", () => {
    expect(formatTimeUs(4000, 1_000_000, 4000)).toBe("0 µs");
    expect(formatTimeUs(4001, 10_000_000, 4000)).toBe("+100.0 ns");
    expect(formatTimeUs(3995, 1_000_000, 4000)).toBe("-5.00 µs");
    expect(formatTimeUs(4050, 1_000_000, 4000)).toBe("+50.0 µs");
    expect(formatTimeUs(6500, 1_000_000, 4000)).toBe("+2.50 ms");
    expect(formatTimeUs(2_004_000, 1_000_000, 4000)).toBe("+2.000 s");
  });

  it("formats durations, frequencies, sample rates, counts, and byte sizes", () => {
    expect(formatDuration(1, 10_000_000)).toBe("100.0 ns");
    expect(formatDuration(-25, 1_000_000)).toBe("25.0 µs");
    expect(formatDuration(1500, 1_000_000)).toBe("1.50 ms");

    expect(formatFrequency(0)).toBe("—");
    expect(formatFrequency(Number.NaN)).toBe("—");
    expect(formatFrequency(440)).toBe("440.0 Hz");
    expect(formatFrequency(125_000)).toBe("125.00 kHz");
    expect(formatFrequency(24_000_000)).toBe("24.00 MHz");

    expect(formatSampleRate(500)).toBe("500 Hz");
    expect(formatSampleRate(250_000)).toBe("250 kHz");
    expect(formatSampleRate(1_500_000)).toBe("1.5 MHz");
    expect(formatSampleRate(100_000_000)).toBe("100 MHz");

    expect(formatSampleCount(512)).toBe("512");
    expect(formatSampleCount(40_000)).toBe("40k");
    expect(formatSampleCount(2_500_000)).toBe("2.5M");

    expect(formatBytes(512)).toBe("512 B");
    expect(formatBytes(8_192)).toBe("8 KB");
    expect(formatBytes(3 * 1024 * 1024)).toBe("3.0 MB");
  });
});

describe("browser fallback waveform, glitch detection, and decoders", () => {
  it("preserves single-sample glitches in zoomed-out summary bins", () => {
    const sid = "vitest-bins";
    const cap = createDemoCapture(sid, 16, 1_000_000, 40_000);
    expect(cap.triggerSample).not.toBeNull();
    const trig = cap.triggerSample!;
    // D7 has 3 injected 1-sample high spikes during low phases (triggerSample + 142, +642, +1392)
    const spikeSample = trig + 142;
    // Query a wide window containing the low phase and the 1-sample spike using only 20 coarse bins
    const bins = querySyntheticBins(sid, 7, trig + 105, trig + 245, 20);
    expect(bins).toHaveLength(20);
    const glitchBins = bins.filter((b) => b.hasTransition && b.min === 0 && b.max === 1);
    expect(glitchBins.length).toBeGreaterThanOrEqual(1);

    const glitches = findSyntheticGlitches(sid, [7], { mode: "single_sample" });
    expect(glitches.some((g) => g.startSample === spikeSample && g.widthSamples === 1)).toBe(true);

    const stats = computeSyntheticStats(sid, 7);
    expect(stats.edgeCount).toBeGreaterThan(100);
    expect(stats.dutyCycle).toBeGreaterThan(0.35);
    expect(stats.dutyCycle).toBeLessThan(0.45);
  });

  it("decodes UART, SPI, and I2C deterministically and handles CAN/1-Wire fallback cleanly", () => {
    const sid = "vitest-native";
    createDemoCapture(sid, 16, 1_000_000, 40_000);

    const uart = runSyntheticNativeDecoder(sid, "an-uart", "uart", { rx: 0 }, { baud_rate: 115200 });
    const text = uart.frames
      .filter((f) => f.frameType === "data")
      .map((f) => String.fromCharCode(Number(f.fields.value)))
      .join("");
    expect(text).toBe("Hello Bus Badger!\r\n");

    const spi = runSyntheticNativeDecoder(
      sid,
      "an-spi",
      "spi",
      { clk: 1, mosi: 2, miso: 3, cs: 4 },
      { cpol: 0, cpha: 0 }
    );
    const spiTxs = spi.frames.filter((f) => f.frameType === "transaction");
    expect(spiTxs).toHaveLength(2);
    expect(spiTxs[0].fields.mosi_words).toEqual([0x9f, 0x00, 0x00, 0x00]);
    expect(spiTxs[0].fields.miso_words).toEqual([0xff, 0xef, 0x40, 0x18]);

    const i2c = runSyntheticNativeDecoder(sid, "an-i2c", "i2c", { scl: 5, sda: 6 }, {});
    const nacks = i2c.frames.filter((f) => f.frameType === "address" && f.fields.ack === false);
    expect(nacks).toHaveLength(1);
    expect(nacks[0].severity).toBe("warning");

    // CAN & 1-Wire return empty frames cleanly in non-Tauri browser preview mode
    const can = runSyntheticNativeDecoder(sid, "an-can", "can", { rx: 0 }, { bitrate: 500_000, sample_point: 75.0 });
    expect(can.frames).toEqual([]);
    const ow = runSyntheticNativeDecoder(sid, "an-ow", "onewire", { owr: 0 }, { speed: "standard" });
    expect(ow.frames).toEqual([]);
  });

  it("executes W25Q, TMP102, and raw glitch JS decoders and captures diagnostics on script error", () => {
    const sid = "vitest-js";
    createDemoCapture(sid, 16, 1_000_000, 40_000);

    const spi = runSyntheticNativeDecoder(
      sid,
      "an-spi",
      "spi",
      { clk: 1, mosi: 2, miso: 3, cs: 4 },
      { cpol: 0, cpha: 0 }
    );
    const tx = spi.frames.find(f => f.frameType === "transaction")!;
    const w25q = runSyntheticScriptDecoder({
      sessionId: sid,
      analyzerId: "an-w25q",
      source: W25Q_FLASH_HLA_SOURCE,
      channels: {},
      options: {},
      // A payload can start with 0x9F after clipping or splitting an assertion.
      upstreamFrames: [...spi.frames, ...[{continuation: true}, {alignment_unknown: true}]
        .map(flag => ({ ...tx, fields: { ...tx.fields, ...flag } }))],
    });
    expect(w25q.ok).toBe(true);
    expect(w25q.diagnostic).toBeNull();
    expect(w25q.frames).toHaveLength(1);
    expect(w25q.frames[0].label).toContain("0xEF4018");
    const other = runSyntheticScriptDecoder({
      sessionId: sid, analyzerId: "other-flash", source: W25Q_FLASH_HLA_SOURCE,
      channels: {}, options: {},
      upstreamFrames: [{ ...tx, fields: { ...tx.fields, miso_words: [0, 0xc2, 0x20, 0x15] } }],
    });
    expect(other.frames[0].fields.manufacturer).toBe("0xC2");
    expect(other.frames[0].label).toContain("0xC22015");
    expect(other.frames[0].label).not.toContain("W25Q");

    const i2c = runSyntheticNativeDecoder(sid, "an-i2c", "i2c", { scl: 5, sda: 6 }, {});
    const tmp102 = runSyntheticScriptDecoder({
      sessionId: sid,
      analyzerId: "an-tmp102",
      source: TMP102_HLA_SOURCE,
      channels: {},
      options: {},
      upstreamFrames: i2c.frames,
    });
    expect(tmp102.ok).toBe(true);
    expect(tmp102.frames.map((f) => f.label)).toEqual(["TMP102: 25.5 °C", "TMP102: 25.6 °C"]);
    const transaction = i2c.frames.slice(0, i2c.frames.findIndex(f => f.frameType === "stop") + 1);
    const [hi, lo] = transaction.filter(f => f.frameType === "data");
    const decodeTemp = (frames: DecodedFrame[]) => {
      const result = runSyntheticScriptDecoder({sessionId: sid, analyzerId: "tmp-guard",
        source: TMP102_HLA_SOURCE, channels: {}, options: {}, upstreamFrames: frames});
      expect(result.ok).toBe(true);
      return result.frames;
    };
    expect(decodeTemp(transaction.map(f => ({ ...f, fields: {...f.fields, ten_bit: true} })))).toHaveLength(0);
    for (const frameType of ["stop", "incomplete_byte", "repeated_start"]) {
      expect(decodeTemp(transaction.flatMap(f => f === hi ? [hi, {...hi, frameType}] : [f]))).toHaveLength(0);
    }
    for (const valid of [false, true]) {
      const pec = {...lo, fields: {...lo.fields, pec_ok: valid}};
      expect(decodeTemp(transaction.flatMap(f => f === lo ? [{...lo, fields:{...lo.fields, ack:true}}, pec] : [f])))
        .toHaveLength(valid ? 1 : 0);
      expect(decodeTemp(transaction.map(f => f === lo ? pec : f))).toHaveLength(0);
    }

    expect(tmp102.logs.some((l) => l.includes("WARN: NACK"))).toBe(true);

    const glitchScript = runSyntheticScriptDecoder({
      sessionId: sid,
      analyzerId: "an-glitch",
      source: RAW_GLITCH_DECODER_SOURCE,
      channels: { sig: 7 },
      options: { max_us: 2.0 },
      upstreamFrames: [],
    });
    expect(glitchScript.ok).toBe(true);
    expect(glitchScript.frames).toHaveLength(3);

    const missingMeta = runSyntheticScriptDecoder({
      sessionId: sid,
      analyzerId: "an-missing-meta",
      source: `export function decode(ctx) {}`,
      channels: {},
      options: {},
      upstreamFrames: [],
    });
    expect(missingMeta.ok).toBe(false);
    expect(missingMeta.diagnostic?.message).toContain("export const meta");

    const broken = runSyntheticScriptDecoder({
      sessionId: sid,
      analyzerId: "an-broken",
      source: `export const meta = { id: "broken", name: "Broken", kind: "hla" };\nexport function decode(ctx) { throw new Error("boom on frame"); }`,
      channels: {},
      options: {},
      upstreamFrames: [],
    });
    expect(broken.ok).toBe(false);
    expect(broken.diagnostic).not.toBeNull();
    expect(broken.diagnostic?.message).toContain("boom on frame");
  });
});

describe("session sidecar serialization and LLM prompt builder", () => {
  it("serializes PulseView-compatible bus-badger-session/v2 JSON with filePath & markers", () => {
    const tab = makeMinimalTab();
    const parsed = JSON.parse(serializeSessionJson(tab)) as Record<string, unknown>;
    // The sidecar was bumped to v2 (groups, viewport, trigger); every v1 key is unchanged.
    expect(parsed.schema).toBe("bus-badger-session/v2");
    expect(parsed.version).toBe(2);
    expect(parsed.sampleRate).toBe(1_000_000);
    expect(parsed.triggerSample).toBe(4_000);
    expect(parsed.cursors).toEqual({ a: 4000, b: 4500 });
    const analyzers = parsed.analyzers as Array<Record<string, unknown>>;
    expect(analyzers).toHaveLength(2);
    expect(analyzers[1].filePath).toBe("/bench/decoders/tmp102_hla.js");
  });

  it("builds scoped LLM decoder prompts for api_only, cursor_ab, and full modes", () => {
    const tab = makeMinimalTab({ cursorA: { sample: 4000 }, cursorB: { sample: 4200 } });
    const frames = [
      {
        id: "f1",
        analyzerId: "an-i2c",
        protocol: "I2C",
        layer: "ll" as const,
        startSample: 4050,
        endSample: 4120,
        frameType: "address",
        label: "0x48 R ACK",
        row: 0,
        severity: "normal" as const,
        fields: { address: 0x48 },
      },
      {
        id: "f2",
        analyzerId: "an-i2c",
        protocol: "I2C",
        layer: "ll" as const,
        startSample: 5100,
        endSample: 5200,
        frameType: "data",
        label: "0x99 ACK",
        row: 0,
        severity: "normal" as const,
        fields: { value: 0x99 },
      },
    ];

    const apiOnly = buildLlmDecoderPrompt({
      tab,
      source: TMP102_HLA_SOURCE,
      upstreamFrames: frames,
      logs: [],
      diagnostic: null,
      scope: "api_only",
    });
    expect(apiOnly).toContain("Bus Badger JS Decoder / HLA API Contract");
    expect(apiOnly).not.toContain("Active Capture Context");

    const cursorPrompt = buildLlmDecoderPrompt({
      tab,
      source: TMP102_HLA_SOURCE,
      upstreamFrames: frames,
      logs: ["@4050 ok"],
      diagnostic: { kind: "runtime", message: "bad shift", line: 12, column: 4 },
      scope: "cursor_ab",
    });
    expect(cursorPrompt).toContain("Cursor A–B [4000..4200]");
    expect(cursorPrompt).toContain("0x48 R ACK");
    expect(cursorPrompt).not.toContain("0x99 ACK");
    expect(cursorPrompt).toContain("Line 12:4");
    expect(cursorPrompt).toContain("bad shift");

    const fullPrompt = buildLlmDecoderPrompt({
      tab,
      source: TMP102_HLA_SOURCE,
      upstreamFrames: frames,
      logs: [],
      diagnostic: null,
      scope: "full",
    });
    expect(fullPrompt).toContain("Full Capture");
    expect(fullPrompt).toContain("0x48 R ACK");
    expect(fullPrompt).toContain("0x99 ACK");
  });
});

describe("non-Tauri backend API bridge guards", () => {
  it("gracefully falls back outside Tauri runtime for devices, MCP activity, and new decoders", async () => {
    expect(isTauriRuntime()).toBe(false);
    const devices = await listDevices();
    expect(devices.length).toBeGreaterThanOrEqual(1);
    expect(devices[0].driver_id).toBe("demo");

    const recent = await getRecentMcpActivity(10);
    expect(recent).toEqual([]);
    expect(isMcpBridgeAvailable()).toBe(false);
    expect(await getMcpAllowLiveCapture()).toBe(false);
    expect(await setMcpAllowLiveCapture(true)).toBe(true);
    expect(await setMcpAllowLiveCapture(false)).toBe(false);
    expect(await triggerTestMcpActivity()).toBe(false);
    const unlisten = await onMcpActivity(() => {});
    expect(typeof unlisten).toBe("function");
    unlisten();

    createDemoCapture("vitest-api", 8, 1_000_000, 10_000);
    const canRes = await runNativeDecoder(
      "vitest-api",
      "an-can",
      "can",
      { rx: 0 },
      { bitrate: 500_000, sample_point: 75.0 }
    );
    expect(canRes.frames).toEqual([]);
    const owRes = await runNativeDecoder(
      "vitest-api",
      "an-ow",
      "onewire",
      { owr: 0 },
      { speed: "standard" }
    );
    expect(owRes.frames).toEqual([]);
  });
});

describe("waveform wheel gesture resolver", () => {
  const base = {
    deltaX: 0,
    deltaY: 0,
    deltaMode: 0,
    shiftKey: false,
    altKey: false,
    ctrlKey: false,
    metaKey: false,
    localX: 500,
    canvasWidth: 1000,
    startSample: 10_000,
    endSample: 20_000,
    recordedSampleCount: 40_000,
  };

  it("zooms anchored at cursor and prevents default vertical scroll on plain wheel or Ctrl+Wheel", () => {
    const zoomIn = computeWheelViewportAction({ ...base, deltaY: -100, localX: 250 });
    expect(zoomIn.kind).toBe("zoom");
    expect(zoomIn.preventDefault).toBe(true);
    if (zoomIn.kind === "zoom") {
      expect(zoomIn.endSample - zoomIn.startSample).toBeLessThan(10_000);
      // Anchor sample at 25% of [10_000..20_000] = 12_500 must stay at 25% of new viewport
      const newAnchor = zoomIn.startSample + 0.25 * (zoomIn.endSample - zoomIn.startSample);
      expect(newAnchor).toBeCloseTo(12_500, 3);
    }

    const pinchOut = computeWheelViewportAction({ ...base, deltaY: 100, ctrlKey: true });
    expect(pinchOut.kind).toBe("zoom");
    expect(pinchOut.preventDefault).toBe(true);
    if (pinchOut.kind === "zoom") {
      expect(pinchOut.endSample - pinchOut.startSample).toBeGreaterThan(10_000);
    }
  });

  it("pans horizontally on Shift+Wheel or horizontal trackpad swipe while preserving span", () => {
    const shiftPan = computeWheelViewportAction({ ...base, deltaY: 100, shiftKey: true });
    expect(shiftPan.kind).toBe("pan");
    expect(shiftPan.preventDefault).toBe(true);
    if (shiftPan.kind === "pan") {
      expect(shiftPan.startSample).toBeGreaterThan(10_000);
      expect(shiftPan.endSample - shiftPan.startSample).toBeCloseTo(10_000, 3);
    }

    const trackpadPan = computeWheelViewportAction({ ...base, deltaX: -100, deltaY: 10 });
    expect(trackpadPan.kind).toBe("pan");
    expect(trackpadPan.preventDefault).toBe(true);
    if (trackpadPan.kind === "pan") {
      expect(trackpadPan.startSample).toBeLessThan(10_000);
      expect(trackpadPan.endSample - trackpadPan.startSample).toBeCloseTo(10_000, 3);
    }
  });

  it("passes Alt+Wheel through for vertical channel scrolling without zooming", () => {
    const scroll = computeWheelViewportAction({ ...base, deltaY: 120, altKey: true });
    expect(scroll).toEqual({ kind: "vertical_scroll", preventDefault: false });
  });
});

describe("hover pulse width measurement (HIGH and LOW pulses)", () => {
  it("measures both HIGH and LOW pulses accurately on PWM and reports period/frequency/duty", async () => {
    const sid = "vitest-pulse-inspect";
    const cap = createDemoCapture(sid, 16, 1_000_000, 40_000);
    const trig = cap.triggerSample ?? 0;
    // D7 is a 4 kHz (250 µs period), 40% duty PWM (100 µs HIGH, 150 µs LOW)
    // Pick a clean cycle well away from injected glitches (+142, +642, +1392)
    const edges = cap.edges[7];
    const cleanIdx = edges.findIndex(
      (e, idx) =>
        e.level === 1 &&
        e.sample > trig + 2000 &&
        idx + 2 < edges.length &&
        edges[idx + 1].sample - e.sample === 100 &&
        edges[idx + 2].sample - edges[idx + 1].sample === 150
    );
    expect(cleanIdx).toBeGreaterThanOrEqual(0);
    const eRise = edges[cleanIdx];
    const eFall = edges[cleanIdx + 1];
    const eNextRise = edges[cleanIdx + 2];

    // Hover inside HIGH pulse
    const hi = inspectSyntheticPulseAt(sid, 7, eRise.sample + 25);
    expect(hi).not.toBeNull();
    expect(hi?.level).toBe(1);
    expect(hi?.bounded).toBe(true);
    expect(hi?.startSample).toBe(eRise.sample);
    expect(hi?.endSample).toBe(eFall.sample);
    expect(hi?.widthSamples).toBe(100);
    expect(hi?.widthUs).toBeCloseTo(100, 4);
    expect(hi?.periodUs).toBeCloseTo(250, 4);
    expect(hi?.freqHz).toBeCloseTo(4000, 1);
    expect(hi?.dutyPercent).toBeCloseTo(40, 2);

    // Hover inside LOW pulse (via unified async API wrapper)
    const lo = await inspectPulseAt(sid, 7, eFall.sample + 40);
    expect(lo).not.toBeNull();
    expect(lo?.level).toBe(0);
    expect(lo?.bounded).toBe(true);
    expect(lo?.startSample).toBe(eFall.sample);
    expect(lo?.endSample).toBe(eNextRise.sample);
    expect(lo?.widthSamples).toBe(150);
    expect(lo?.widthUs).toBeCloseTo(150, 4);
    expect(lo?.periodUs).toBeCloseTo(250, 4);
    expect(lo?.dutyPercent).toBeCloseTo(60, 2);
  });

  it("reports unbounded edge widths and returns null for completely flat channels", () => {
    const sid = "vitest-pulse-bounds";
    const cap = createDemoCapture(sid, 16, 1_000_000, 40_000);
    // D0 (UART_RX) idles HIGH before its first start bit
    const firstEdge = cap.edges[0][0].sample;
    const leading = inspectSyntheticPulseAt(sid, 0, Math.max(0, firstEdge - 50));
    expect(leading).not.toBeNull();
    expect(leading?.bounded).toBe(false);
    expect(leading?.startSample).toBe(0);
    expect(leading?.endSample).toBe(firstEdge);
    expect(leading?.periodUs).toBeNull();

    // Find any flat channel (no edges) or verify behavior if present
    const flatIdx = cap.edges.findIndex((list) => list.length === 0);
    if (flatIdx >= 0) {
      expect(inspectSyntheticPulseAt(sid, flatIdx, 100)).toBeNull();
    }
  });
});

describe("edge-adjacent activity jump navigation (zoom-preserving)", () => {
  it("preserves exact zoom span when jumping to next or previous sparse burst", () => {
    // Zoomed in to a 200-sample window on burst 1; burst 2 is 1,000,000 samples (1 s) away
    const nextVp = computeActivityJumpViewport("next", 1_000_500, 100, 300, 5_000_000);
    expect(nextVp.endSample - nextVp.startSample).toBeCloseTo(200, 6);
    // Target lands 10% from the left edge so the new packet unfolds across the viewport
    expect(nextVp.startSample).toBeCloseTo(1_000_500 - 200 * 0.1, 6);

    // Jumping back (left button) preserves exact span and places target 10% from the right edge (90% from left)
    const prevVp = computeActivityJumpViewport("prev", 250, nextVp.startSample, nextVp.endSample, 5_000_000);
    expect(prevVp.endSample - prevVp.startSample).toBeCloseTo(200, 6);
    expect(prevVp.endSample).toBeCloseTo(250 + 200 * 0.1, 6);

    // Clamping near capture start or end still preserves the exact zoom span
    const clampStart = computeActivityJumpViewport("prev", 10, 10_000, 10_500, 50_000);
    expect(clampStart.startSample).toBe(0);
    expect(clampStart.endSample).toBe(500);

    const clampEnd = computeActivityJumpViewport("next", 49_990, 10_000, 10_500, 50_000);
    expect(clampEnd.endSample).toBe(50_000);
    expect(clampEnd.startSample).toBe(49_500);
  });

  it("places jump pills adjacent to visible edges when idle space exists and pins when flat or hovered", async () => {
    const sid = "vitest-activity-bounds";
    const cap = createDemoCapture(sid, 16, 1_000_000, 40_000);
    // SPI_CS (D4) has two distinct transactions separated by a long idle gap
    const csEdges = cap.edges[4];
    expect(csEdges.length).toBeGreaterThanOrEqual(4);
    const tx1End = csEdges[1].sample;
    const tx2Start = csEdges[2].sample;

    // Frame tx1 on the left ~30% of the viewport with wide idle space to its right
    const viewStart = Math.max(0, csEdges[0].sample - 40);
    const viewEnd = tx1End + Math.floor((tx2Start - tx1End) * 0.6);
    const boundsList = await queryChannelActivity(sid, [4], viewStart, viewEnd);
    expect(boundsList).toHaveLength(1);
    const b = boundsList[0];
    expect(b.firstVisibleEdge).toBe(csEdges[0].sample);
    expect(b.lastVisibleEdge).toBe(tx1End);
    expect(b.nextOffscreenEdge).toBe(tx2Start);

    // Even without hovering, a button appears directly to the right of tx1End
    const unhovered = computeChannelJumpButtons({
      bounds: b,
      startSample: viewStart,
      endSample: viewEnd,
      canvasWidth: 1000,
      isHovered: false,
    });
    const nextBtn = unhovered.find((btn) => btn.direction === "next");
    expect(nextBtn).toBeDefined();
    expect(nextBtn?.pinned).toBe(false);
    expect(nextBtn?.align).toBe("left");
    expect(nextBtn?.targetSample).toBe(tx2Start);
    expect(nextBtn?.deltaSamples).toBe(tx2Start - tx1End);

    // When parked in the completely flat idle gap between tx1 and tx2, both prev & next pin cleanly
    const flatStart = tx1End + 20;
    const flatEnd = tx2Start - 20;
    if (flatEnd > flatStart + 10) {
      const flatBounds = querySyntheticChannelActivity(sid, [4], flatStart, flatEnd)[0];
      expect(flatBounds.firstVisibleEdge).toBeNull();
      expect(flatBounds.prevOffscreenEdge).toBe(tx1End);
      expect(flatBounds.nextOffscreenEdge).toBe(tx2Start);

      const flatBtns = computeChannelJumpButtons({
        bounds: flatBounds,
        startSample: flatStart,
        endSample: flatEnd,
        canvasWidth: 1000,
        isHovered: true,
      });
      expect(flatBtns.map((x) => x.direction)).toEqual(["prev", "next"]);
      expect(flatBtns.every((x) => x.pinned)).toBe(true);
    }
  });
});

describe("protocol frame filter (wildcard & regex)", () => {
  it("supports plain substring, * and ? wildcards, full regex mode, and safe syntax errors", () => {
    const empty = compileFrameFilter("   ", false);
    expect(empty.mode).toBe("empty");
    expect(empty.error).toBeNull();
    expect(empty.test("anything")).toBe(true);

    const sub = compileFrameFilter("0x48", false);
    expect(sub.mode).toBe("substring");
    expect(sub.test("I2C 0x48 W NACK")).toBe(true);
    expect(sub.test("I2C 0x49 R ACK")).toBe(false);

    const wild = compileFrameFilter("0x4?*NACK", false);
    expect(wild.mode).toBe("wildcard");
    expect(wild.error).toBeNull();
    expect(wild.test("I2C0 address 0x48 W NACK")).toBe(true);
    expect(wild.test("I2C0 address 0x48 W ACK")).toBe(false);
    expect(wild.test("I2C0 address 0x4F R NACK")).toBe(true);

    // Regex metacharacters in wildcard mode must be escaped safely
    const escapedDots = compileFrameFilter("25.5*", false);
    expect(escapedDots.test("TMP102: 25.5 C")).toBe(true);
    expect(escapedDots.test("TMP102: 25X5 C")).toBe(false);

    // Full regex mode
    const rx = compileFrameFilter("0x4[89]\\s+[RW]\\s+(ACK|NACK)", true);
    expect(rx.mode).toBe("regex");
    expect(rx.error).toBeNull();
    expect(rx.test("I2C 0x48 W NACK")).toBe(true);
    expect(rx.test("I2C 0x49 R ACK")).toBe(true);
    expect(rx.test("I2C 0x50 W ACK")).toBe(false);

    // Invalid regex does not throw and surfaces a clean error message
    const bad = compileFrameFilter("[unclosed(", true);
    expect(bad.mode).toBe("regex");
    expect(bad.error).not.toBeNull();
    expect(bad.test("anything")).toBe(false);
  });
});

function buildStoredZip(files: { name: string; data: Uint8Array }[]): Uint8Array {
  const enc = new TextEncoder();
  const localParts: Uint8Array[] = [];
  const cdParts: Uint8Array[] = [];
  let offset = 0;

  for (const f of files) {
    const nameBytes = enc.encode(f.name);
    const lh = new Uint8Array(30 + nameBytes.length);
    const lhv = new DataView(lh.buffer);
    lhv.setUint32(0, 0x04034b50, true);
    lhv.setUint16(4, 20, true);
    lhv.setUint16(8, 0, true); // STORE
    lhv.setUint32(18, f.data.byteLength, true);
    lhv.setUint32(22, f.data.byteLength, true);
    lhv.setUint16(26, nameBytes.length, true);
    lh.set(nameBytes, 30);
    localParts.push(lh, f.data);

    const cd = new Uint8Array(46 + nameBytes.length);
    const cdv = new DataView(cd.buffer);
    cdv.setUint32(0, 0x02014b50, true);
    cdv.setUint16(4, 20, true);
    cdv.setUint16(6, 20, true);
    cdv.setUint16(10, 0, true); // STORE
    cdv.setUint32(20, f.data.byteLength, true);
    cdv.setUint32(24, f.data.byteLength, true);
    cdv.setUint16(28, nameBytes.length, true);
    cdv.setUint32(42, offset, true);
    cd.set(nameBytes, 46);
    cdParts.push(cd);

    offset += lh.byteLength + f.data.byteLength;
  }

  const cdStart = offset;
  let cdSize = 0;
  for (const c of cdParts) cdSize += c.byteLength;

  const eocd = new Uint8Array(22);
  const ev = new DataView(eocd.buffer);
  ev.setUint32(0, 0x06054b50, true);
  ev.setUint16(8, files.length, true);
  ev.setUint16(10, files.length, true);
  ev.setUint32(12, cdSize, true);
  ev.setUint32(16, cdStart, true);

  const out = new Uint8Array(offset + cdSize + 22);
  let pos = 0;
  for (const p of localParts) {
    out.set(p, pos);
    pos += p.byteLength;
  }
  for (const c of cdParts) {
    out.set(c, pos);
    pos += c.byteLength;
  }
  out.set(eocd, pos);
  return out;
}

describe("sigrok .sr archive loading and zoomed-in bin alignment", () => {
  it("preserves probe names from .sr metadata and defaults unnamed probes to D0, D1, ...", async () => {
    const enc = new TextEncoder();
    const metadata = [
      "[global]",
      "sigrok version=0.5.2",
      "",
      "[device 1]",
      "capturefile=logic-1",
      "total probes=4",
      "samplerate=2 MHz",
      "unitsize=1",
      "probe1=CAN_TX",
      "probe 2=CAN_RX",
      "probe4=CS_N",
      "",
    ].join("\n");

    // 8 samples: ch0 toggles 0,1,0,1...; ch3 stays HIGH
    const logic = new Uint8Array([0x08, 0x09, 0x08, 0x09, 0x0a, 0x0b, 0x08, 0x08]);
    const zipBytes = buildStoredZip([
      { name: "version", data: enc.encode("2") },
      { name: "metadata", data: enc.encode(metadata) },
      { name: "logic-1-1", data: logic },
    ]);

    const parsed = await parseSrArchiveBytes(zipBytes);
    expect(parsed.sampleRate).toBe(2_000_000);
    expect(parsed.sampleCount).toBe(8);
    expect(parsed.channelNames).toEqual(["CAN_TX", "CAN_RX", "D2", "CS_N"]);

    const summary = await loadSrBytes("vitest-sr-custom", zipBytes);
    expect(summary.sampleRate).toBe(2_000_000);
    expect(summary.sampleCount).toBe(8);
    expect(summary.channels.map((c) => c.name)).toEqual(["CAN_TX", "CAN_RX", "D2", "CS_N"]);
    expect(summary.channels[0].edgeCount).toBe(6);
    expect(summary.channels[3].stuckLevel).toBe(1);

    // Zoomed-in bins cap to exact sample span (1 bin per integer sample) for zero edge drift
    const zoomedBins = querySyntheticBins("vitest-sr-custom", 0, 1, 6, 800);
    expect(zoomedBins).toHaveLength(5);
    expect(zoomedBins.map((b) => b.first)).toEqual([1, 0, 1, 0, 1]);
  });
});

describe("3x overscan waveform pan cache & binary batch unpacking", () => {
  it("keeps panning cache fresh inside overscan window and triggers prefetch near margins or zoom changes", () => {
    const plan = planOverscanWindow({
      startSample: 10_000,
      endSample: 11_000,
      recordedSampleCount: 40_000,
      canvasWidth: 1000,
    });
    expect(plan.qStart).toBe(9_000);
    expect(plan.qEnd).toBe(12_000);
    expect(plan.numBins).toBe(3_000);
    expect(plan.binsPerSample).toBeCloseTo(1.0, 5);

    const cache = {
      sessionId: "tab-1",
      channelsKey: "40000:100:0,1",
      qStart: plan.qStart,
      qEnd: plan.qEnd,
      binsPerSample: plan.binsPerSample,
      byChannel: {},
    };

    // Panning 500 samples right still fits cleanly inside [9_000, 12_000] with >25% margin
    expect(
      isOverscanCacheFresh(cache, {
        sessionId: "tab-1",
        channelsKey: "40000:100:0,1",
        startSample: 10_500,
        endSample: 11_500,
        recordedSampleCount: 40_000,
        canvasWidth: 1000,
      })
    ).toBe(true);

    // Zooming even deeper at 1:1 resolution remains lossless and fresh without IPC
    expect(
      isOverscanCacheFresh(cache, {
        sessionId: "tab-1",
        channelsKey: "40000:100:0,1",
        startSample: 10_200,
        endSample: 10_400,
        recordedSampleCount: 40_000,
        canvasWidth: 1000,
      })
    ).toBe(true);

    // Panning close to the right overscan boundary triggers proactive background prefetch
    expect(
      isOverscanCacheFresh(cache, {
        sessionId: "tab-1",
        channelsKey: "40000:100:0,1",
        startSample: 10_900,
        endSample: 11_900,
        recordedSampleCount: 40_000,
        canvasWidth: 1000,
      })
    ).toBe(false);
  });

  it("unpacks little-endian binary batched bins across multiple channels", () => {
    // 2 channels: ch 0 (1 bin: high, 0 edges), ch 5 (1 bin: transition 0->1, 2 edges)
    const buf = new ArrayBuffer(4 + (8 + 4) + (8 + 4));
    const dv = new DataView(buf);
    const u8 = new Uint8Array(buf);
    dv.setUint32(0, 2, true);
    // ch 0
    dv.setUint32(4, 0, true);
    dv.setUint32(8, 1, true);
    u8[12] = 0b01111; // min=1, max=1, first=1, last=1, hasTransition=0
    u8[13] = 0;
    u8[14] = 0;
    // ch 5
    dv.setUint32(16, 5, true);
    dv.setUint32(20, 1, true);
    u8[24] = 0b11010; // min=0, max=1, first=0, last=1, hasTransition=1
    u8[25] = 2;
    u8[26] = 0;

    const decoded = unpackBinsBatch(buf);
    expect(Object.keys(decoded).map(Number)).toEqual([0, 5]);
    expect(decoded[0]).toEqual([
      { min: 1, max: 1, first: 1, last: 1, hasTransition: false, edgeCount: 0 },
    ]);
    expect(decoded[5]).toEqual([
      { min: 0, max: 1, first: 0, last: 1, hasTransition: true, edgeCount: 2 },
    ]);
  });

  it("invalidates coarse (<1 bin/sample) overscan caches when zooming in so waveform edges stay aligned with pulses", () => {
    // Simulate a coarse cache built at ~0.667 bins/sample (1.5 samples per bin)
    const coarseCache = {
      sessionId: "tab-zoom",
      channelsKey: "40000:100:0",
      qStart: 9_000,
      qEnd: 12_000,
      binsPerSample: 2 / 3,
      byChannel: {},
    };

    // When zoomed in to 100 samples across 1000 px (10 px/sample), a 0.667 bin/sample cache
    // would stretch each bin to 15 CSS px — must invalidate immediately!
    expect(
      isOverscanCacheFresh(coarseCache, {
        sessionId: "tab-zoom",
        channelsKey: "40000:100:0",
        startSample: 10_000,
        endSample: 10_100,
        recordedSampleCount: 40_000,
        canvasWidth: 1000,
      })
    ).toBe(false);

    // And the newly planned overscan window must upgrade to exact 1:1 per-sample bins
    const upgraded = planOverscanWindow({
      startSample: 10_000,
      endSample: 10_100,
      recordedSampleCount: 40_000,
      canvasWidth: 1000,
    });
    expect(upgraded.binsPerSample).toBe(1);
    expect(upgraded.numBins).toBe(upgraded.qEnd - upgraded.qStart);
  });
});

describe("decoder channel auto-selection and .sr load progress reporting", () => {
  const makeCh = (index: number, name: string, edgeCount: number): ChannelConfig => ({
    index,
    name,
    color: "#38bdf8",
    visible: true,
    groupId: null,
    initialLevel: 0,
    finalLevel: 0,
    edgeCount,
    stuckLevel: edgeCount === 0 ? 0 : null,
  });

  it("prefers explicit pin names (SCL/SDA) and falls back to active toggling channels on generic captures", () => {
    // Generic capture like run1.sr where only D0 and D1 toggle while D2..D7 are idle
    const genericChannels = [
      makeCh(0, "D0", 481_000),
      makeCh(1, "D1", 215_000),
      makeCh(2, "D2", 0),
      makeCh(3, "D3", 0),
      makeCh(4, "D4", 0),
      makeCh(5, "D5", 0),
    ];
    const genericI2c = pickDefaultDecoderChannels("i2c", genericChannels);
    expect(genericI2c).toEqual({ scl: 0, sda: 1 });

    // Named capture where I2C lives on D5/D6 while D0..D4 are also active
    const namedChannels = [
      makeCh(0, "UART_RX", 1200),
      makeCh(1, "SPI_CLK", 4000),
      makeCh(5, "I2C_SCL", 800),
      makeCh(6, "I2C_SDA", 650),
    ];
    const namedI2c = pickDefaultDecoderChannels("i2c", namedChannels);
    expect(namedI2c).toEqual({ scl: 5, sda: 6 });

    const summary = formatAnalyzerChannelSummary(
      {
        id: "an-i2c",
        decoderId: "i2c",
        name: "I2C0",
        kind: "native",
        enabled: true,
        expanded: true,
        radix: "hex",
        channels: namedI2c,
        options: {},
        frames: [],
        rowLabels: [],
      },
      namedChannels
    );
    expect(summary).toContain("SCL:D5");
    expect(summary).toContain("SDA:D6");
  });

  it("emits monotonic progress updates when loading a .sr archive", async () => {
    const enc = new TextEncoder();
    const metadata = [
      "[global]",
      "sigrok version=0.5.2",
      "",
      "[device 1]",
      "capturefile=logic-1",
      "total probes=2",
      "samplerate=1 MHz",
      "unitsize=1",
      "probe1=SCL",
      "probe2=SDA",
      "",
    ].join("\n");

    const zipBytes = buildStoredZip([
      { name: "version", data: enc.encode("2") },
      { name: "metadata", data: enc.encode(metadata) },
      { name: "logic-1-1", data: new Uint8Array([0x03, 0x01, 0x00, 0x02]) },
      { name: "logic-1-2", data: new Uint8Array([0x03, 0x01, 0x00, 0x03]) },
    ]);

    const events: SrLoadProgressEvent[] = [];
    const summary = await loadSrBytes("vitest-sr-progress", zipBytes, (ev) => {
      events.push(ev);
    });

    expect(summary.sampleCount).toBe(8);
    expect(events.length).toBeGreaterThanOrEqual(3);
    for (let i = 1; i < events.length; i++) {
      expect(events[i].percent).toBeGreaterThanOrEqual(events[i - 1].percent);
    }
    expect(events[events.length - 1].phase).toBe("done");
    expect(events[events.length - 1].percent).toBe(100);
  });
});

describe("I2C point-event badges, ACK/NACK formatting, ruler precision, and O(log N) viewport slicing", () => {
  it("preserves ACK/NACK on I2C data frames across radices and identifies S/Sr/P point events", () => {
    const dataAck: DecodedFrame = {
      id: "i2c-1",
      analyzerId: "an-i2c",
      protocol: "I2C",
      layer: "ll",
      startSample: 100,
      endSample: 200,
      frameType: "data",
      label: "0xD5 ACK",
      row: 0,
      severity: "normal",
      fields: { value: 0xd5, hex: "0xD5", ack: true },
    };
    const dataNack: DecodedFrame = {
      ...dataAck,
      id: "i2c-2",
      label: "0x41 NACK",
      fields: { value: 0x41, hex: "0x41", ack: false },
    };
    expect(formatFrameByRadix(dataAck, "hex")).toBe("0xD5 ACK");
    expect(formatFrameByRadix(dataAck, "dec")).toBe("213 ACK");
    expect(formatFrameByRadix(dataAck, "bin")).toBe("11010101 ACK");
    expect(formatFrameByRadix(dataNack, "ascii")).toBe("'A' NACK");

    const startEv: DecodedFrame = {
      ...dataAck,
      id: "i2c-s",
      startSample: 90,
      endSample: 91,
      frameType: "start",
      label: "S",
      fields: {},
    };
    const repStartEv: DecodedFrame = { ...startEv, id: "i2c-sr", frameType: "repeated_start", label: "Sr" };
    const stopEv: DecodedFrame = { ...startEv, id: "i2c-p", frameType: "stop", label: "P" };
    expect(isPointEventFrame(startEv)).toBe(true);
    expect(isPointEventFrame(repStartEv)).toBe(true);
    expect(isPointEventFrame(stopEv)).toBe(true);
    expect(isPointEventFrame(dataAck)).toBe(false);

    expect(computePointEventBadgeSpan(120, "S").width).toBe(18);
    expect(computePointEventBadgeSpan(120, "Sr").width).toBe(22);
    expect(computePointEventBadgeSpan(120, "P").width).toBe(18);

    // 3-tier LOD for S / Sr / P markers:
    // 1) Zoomed in (adjacent pill >= 52px, open left idle space): full badge shifted cleanly left of address pill
    const zoomedInS = layoutPointEventMarker({
      centerX: 100,
      label: "S",
      frameType: "start",
      prevPillRightX: null,
      nextPillLeftX: 104,
      adjacentPillWidthPx: 90,
      lastMarkerRightX: -Infinity,
      nextEventCenterX: 300,
    });
    expect(zoomedInS.mode).toBe("badge");
    expect(zoomedInS.x2).toBeLessThanOrEqual(102); // never overlaps nextPillLeftX (104)

    // 2) Intermediate zoom (tight gap between 0xD5 ACK and 0x0B R ACK, or 36px data pill): slim color-coded bar
    const midZoomSr = layoutPointEventMarker({
      centerX: 202,
      label: "Sr",
      frameType: "repeated_start",
      prevPillRightX: 199,
      nextPillLeftX: 206,
      adjacentPillWidthPx: 38,
      lastMarkerRightX: -Infinity,
      nextEventCenterX: 400,
    });
    expect(midZoomSr.mode).toBe("slim");
    expect(midZoomSr.x1).toBeGreaterThanOrEqual(199);
    expect(midZoomSr.x2).toBeLessThanOrEqual(206);

    // 3) Zoomed far out (data pill < 18px): hidden completely so only clean data pills remain
    const zoomedOutP = layoutPointEventMarker({
      centerX: 300,
      label: "P",
      frameType: "stop",
      prevPillRightX: 298,
      nextPillLeftX: null,
      adjacentPillWidthPx: 12,
      lastMarkerRightX: -Infinity,
      nextEventCenterX: 330,
    });
    expect(zoomedOutP.mode).toBe("hidden");
  });

  it("binary-searches 50,000 decoded frames and 10,000 glitches to exact visible viewport slices", () => {
    const frames: DecodedFrame[] = [];
    for (let i = 0; i < 50_000; i++) {
      const start = i * 100;
      frames.push({
        id: `f-${i}`,
        analyzerId: "an-i2c",
        protocol: "I2C",
        layer: "ll",
        startSample: start,
        endSample: start + 80,
        frameType: i % 5 === 0 ? "start" : "data",
        label: i % 5 === 0 ? "S" : "0xAA ACK",
        row: 0,
        severity: "normal",
        fields: {},
      });
    }
    const maxDur = computeMaxFrameDuration(frames);
    expect(maxDur).toBe(80);

    const slice = visibleFrameIndexRange(frames, 2_500_050, 2_500_350, maxDur);
    // Frames 25000 (2500000..2500080), 25001 (..180), 25002 (..280), 25003 (..380) overlap [2500050, 2500350]
    const visible = frames.slice(slice.startIdx, slice.endIdx).filter(
      (f) => f.endSample >= 2_500_050 && f.startSample <= 2_500_350
    );
    expect(visible.map((f) => f.id)).toEqual(["f-25000", "f-25001", "f-25002", "f-25003"]);
    expect(slice.endIdx - slice.startIdx).toBeLessThanOrEqual(6);

    const glitches: GlitchPulse[] = [];
    for (let i = 0; i < 10_000; i++) {
      glitches.push({
        id: `g-${i}`,
        channel: i % 4,
        channelName: `D${i % 4}`,
        startSample: i * 50,
        endSample: i * 50 + 2,
        widthSamples: 2,
        widthUs: 0.2,
        level: 1,
      });
    }
    const idx = buildChannelGlitchIndex(glitches);
    const ch0 = idx.byChannel.get(0)!;
    expect(ch0.items).toHaveLength(2_500);
    const gRange = visibleGlitchIndexRange(ch0.items, ch0.maxWidth, 100_000, 100_500);
    const visibleG = ch0.items.slice(gRange.startIdx, gRange.endIdx);
    expect(visibleG.length).toBeGreaterThan(0);
    expect(visibleG.length).toBeLessThanOrEqual(5);
    expect(visibleG.every((g) => g.channel === 0 && g.endSample >= 100_000 && g.startSample <= 100_500)).toBe(true);
  });

  it("formats zoomed-in ruler ticks at large timestamps with distinguishable precision", () => {
    // 1 MHz capture at t = 54.2890 s and t = 54.2891 s with 100 us tick spacing
    const t0 = formatRulerTick(54_289_000, 1_000_000, 0, 100e-6);
    const t1 = formatRulerTick(54_289_100, 1_000_000, 0, 100e-6);
    expect(t0).toBe("+54.2890 s");
    expect(t1).toBe("+54.2891 s");
    expect(t0).not.toBe(t1);
  });
});

describe("hardwareLimits — DSLogic operating envelope constraints", () => {
  const u2Basic = {
    id: "dslogic:2a0e:0029:usb-addr12",
    driver_id: "dslogic",
    vendor: "DreamSourceLab",
    model: "DSLogic U2Basic (Rev 1 (Spartan-6))",
    capabilities: {
      max_channels: 16,
      presets: [
        {
          id: "stream_20m_16ch",
          label: "Stream 16ch (Max 20 MHz)",
          mode: "stream" as const,
          max_channels: 16,
          max_sample_rate: 20_000_000,
          supported_rates: [50_000, 100_000, 1_000_000, 10_000_000, 20_000_000],
        },
        {
          id: "stream_25m_12ch",
          label: "Stream 12ch (Max 25 MHz)",
          mode: "stream" as const,
          max_channels: 12,
          max_sample_rate: 25_000_000,
          supported_rates: [50_000, 100_000, 1_000_000, 10_000_000, 20_000_000, 25_000_000],
        },
        {
          id: "stream_50m_6ch",
          label: "Stream 6ch (Max 50 MHz)",
          mode: "stream" as const,
          max_channels: 6,
          max_sample_rate: 50_000_000,
          supported_rates: [50_000, 100_000, 1_000_000, 10_000_000, 20_000_000, 25_000_000, 50_000_000],
        },
        {
          id: "stream_100m_3ch",
          label: "Stream 3ch (Max 100 MHz)",
          mode: "stream" as const,
          max_channels: 3,
          max_sample_rate: 100_000_000,
          supported_rates: [50_000, 100_000, 1_000_000, 10_000_000, 20_000_000, 25_000_000, 50_000_000, 100_000_000],
        },
        {
          id: "buffer_100m_16ch",
          label: "Buffer 16ch (Max 100 MHz)",
          mode: "buffer" as const,
          max_channels: 16,
          max_sample_rate: 100_000_000,
          supported_rates: [50_000, 100_000, 1_000_000, 10_000_000, 20_000_000, 25_000_000, 50_000_000, 100_000_000],
          hardware_memory_bits: 67_108_864,
        },
      ],
      voltage_threshold: { min_volts: 0, max_volts: 5, step_volts: 0.1, default_volts: 1.0 },
      supports_rle: true,
      supports_external_clock: true,
      supports_glitch_filter: true,
      triggers: { hardware_triggers: true, max_stages: 16, supports_pre_trigger_ratio: true },
    },
  };

  const baseHw: HardwareAcquisitionSettings = {
    deviceId: u2Basic.id,
    deviceName: u2Basic.model,
    channelTier: 16,
    sampleRateHz: 10_000_000,
    sampleCount: 10_000_384,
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
  };

  it("exposes mode-specific channel tiers and rate ceilings for DSLogic U2Basic", () => {
    const streamTiers = getSupportedChannelTiers(u2Basic, "stream");
    expect(streamTiers.map((t) => [t.tier, t.maxSampleRate])).toEqual([
      [16, 20_000_000],
      [12, 25_000_000],
      [8, 25_000_000],
      [6, 50_000_000],
      [4, 50_000_000],
      [3, 100_000_000],
    ]);

    const bufTiers = getSupportedChannelTiers(u2Basic, "buffer");
    expect(bufTiers.map((t) => [t.tier, t.maxSampleRate, t.maxRawBufferSamples])).toEqual([
      [16, 100_000_000, 4_194_304],
      [8, 100_000_000, 8_388_608],
      [4, 100_000_000, 16_777_216],
    ]);
  });

  it("clamps rate and SDRAM sample depth automatically on tier/mode/rate changes", () => {
    // Switching 4ch@50MHz Stream -> 16ch Stream must clamp rate to 20 MHz
    const s1 = sanitizeHardwareSettings(
      { ...baseHw, acqMode: "stream", channelTier: 16, sampleRateHz: 50_000_000 },
      u2Basic
    );
    expect(s1.sampleRateHz).toBe(20_000_000);

    // Switching 16ch@10MHz Stream (10M Sa) -> Buffer Raw must clamp sampleCount to 64Mbit/16 = 4,194,304
    const s2 = sanitizeHardwareSettings(
      { ...baseHw, acqMode: "buffer", channelTier: 16, sampleRateHz: 10_000_000, sampleCount: 10_000_384 },
      u2Basic
    );
    expect(s2.sampleCount).toBe(4_194_304);

    // Switching 4ch Buffer Raw (16M Sa) -> 16ch Buffer Raw clamps to 4,194,304
    const s3 = sanitizeHardwareSettings(
      { ...baseHw, acqMode: "buffer", channelTier: 16, sampleRateHz: 100_000_000, sampleCount: 16_777_216 },
      u2Basic
    );
    expect(s3.sampleCount).toBe(4_194_304);

    // Changing sample rate from 10 MHz (1s = 10M Sa) down to 50 kHz preserves 1s duration (~50k Sa)
    const s4 = sanitizeHardwareSettings(
      { ...baseHw, acqMode: "stream", channelTier: 16, sampleRateHz: 50_000, sampleCount: 10_000_384 },
      u2Basic,
      { prevRateHz: 10_000_000 }
    );
    expect(s4.sampleCount).toBe(50_176);

    // Every advertised rate and sampleCount for Buffer Raw stays within hardware SDRAM
    const rates = getSupportedSampleRates(u2Basic, "buffer", 16);
    expect(rates[rates.length - 1]).toBe(100_000_000);
    const counts = getSupportedSampleCounts(u2Basic, "buffer", 16, 100_000_000);
    expect(counts[counts.length - 1]).toBe(4_194_304);
  });

  it("aligns sample counts above 2^31 without int32 overflow (30 s @ 100 MHz)", () => {
    // Bitwise alignment `(n + 1023) & ~1023` turned 3.0 B into a negative int32,
    // which then passed the `aligned > ceiling` filter and was offered in the UI.
    expect(alignSampleCountUp(3_000_000_000)).toBe(3_000_000_512);
    expect(alignSampleCountDown(3_000_000_000)).toBe(2_999_999_488);

    const counts = getSupportedSampleCounts(null, "stream", 16, 100_000_000);
    expect(counts.every((c) => c > 0 && c <= 200_000_000)).toBe(true);
    expect(counts[counts.length - 1]).toBe(100_000_768);
  });

  it("constrains fx2lafw 8ch devices to Stream mode, 20 kHz..24 MHz, and <= 8 channels", () => {
    const fx2 = {
      id: "fx2lafw:0925:3881:usb-addr15",
      driver_id: "fx2lafw",
      vendor: "Saleae / Generic FX2LP",
      model: "Logic 8ch (fx2lafw)",
      capabilities: {
        max_channels: 8,
        presets: [
          {
            id: "stream_24m_8ch",
            label: "Stream 24 MHz × 8 ch",
            mode: "stream" as const,
            max_channels: 8,
            max_sample_rate: 24_000_000,
            supported_rates: [
              20_000, 25_000, 50_000, 100_000, 1_000_000, 12_000_000, 16_000_000, 24_000_000,
            ],
          },
        ],
        voltage_threshold: null,
        supports_rle: false,
        supports_external_clock: false,
        supports_glitch_filter: false,
        triggers: { hardware_triggers: false, max_stages: 16, supports_pre_trigger_ratio: true },
      },
    };

    const rates = getSupportedSampleRates(fx2, "stream", 8);
    expect(rates[0]).toBe(20_000);
    expect(rates[1]).toBe(25_000);
    expect(rates[rates.length - 1]).toBe(24_000_000);

    const sanitized = sanitizeHardwareSettings(
      { ...baseHw, acqMode: "buffer", channelTier: 16, sampleRateHz: 100_000_000 },
      fx2
    );
    expect(sanitized.acqMode).toBe("stream");
    expect(sanitized.channelTier).toBe(8);
    expect(sanitized.sampleRateHz).toBe(24_000_000);
  });

  it("offers logarithmic presets up to 30 min and continuous mode for streaming-capable hardware", () => {
    const gib = 1024 * 1024 * 1024;
    const fx2Stream = {
      id: "fx2lafw:0925:3881:usb-addr15",
      driver_id: "fx2lafw",
      vendor: "Saleae / Generic FX2LP",
      model: "Logic 8ch (fx2lafw)",
      capabilities: {
        max_channels: 8,
        presets: [
          {
            id: "stream_24m_8ch",
            label: "Stream 24 MHz × 8 ch",
            mode: "stream" as const,
            max_channels: 8,
            max_sample_rate: 24_000_000,
            supported_rates: [100_000, 1_000_000, 12_000_000, 24_000_000],
            supports_continuous: true,
            max_samples: null,
          },
        ],
        voltage_threshold: null,
        supports_rle: false,
        supports_external_clock: false,
        supports_glitch_filter: false,
        triggers: { hardware_triggers: false, max_stages: 16, supports_pre_trigger_ratio: true },
      },
    };
    const u2WithContinuous = {
      ...u2Basic,
      capabilities: {
        ...u2Basic.capabilities,
        presets: u2Basic.capabilities.presets.map((p) =>
          p.mode === "stream"
            ? { ...p, supports_continuous: true, max_samples: 68_719_475_712 }
            : { ...p, supports_continuous: false }
        ),
      },
    };
    const demoDev = {
      ...fx2Stream,
      id: "demo:default",
      driver_id: "demo",
      capabilities: {
        ...fx2Stream.capabilities,
        presets: [{ ...fx2Stream.capabilities.presets[0], supports_continuous: false }],
      },
    };

    expect(supportsContinuousStreaming(fx2Stream, "stream", 8)).toBe(true);
    expect(supportsContinuousStreaming(u2WithContinuous, "stream", 16)).toBe(true);
    expect(supportsContinuousStreaming(u2WithContinuous, "buffer", 16)).toBe(false);
    expect(supportsContinuousStreaming(demoDev, "stream", 8)).toBe(false);

    // At 1 MHz × 8ch (1 MB/s), 30 min = 1.8 GB fits easily inside an 8 GB RAM budget.
    const counts1M = getSupportedSampleCounts(fx2Stream, "stream", 8, 1_000_000, 8 * gib);
    expect(counts1M).toHaveLength(STREAM_DURATION_PRESETS_SEC.length);
    expect(counts1M[counts1M.length - 1]).toBe(alignSampleCountUp(1800 * 1_000_000));

    // At 24 MHz × 8ch (24 MB/s), 30 min = 43.2 GB is capped by 8 GB budget (~300s) but fits 64 GB
    // combined RAM + disk spool budget while DSLogic stays bounded by its hardware max_samples.
    const counts24M_8GB = getSupportedSampleCounts(fx2Stream, "stream", 8, 24_000_000, 8 * gib);
    expect(counts24M_8GB[counts24M_8GB.length - 1]).toBe(alignSampleCountUp(300 * 24_000_000));
    const counts24M_64GB = getSupportedSampleCounts(fx2Stream, "stream", 8, 24_000_000, 64 * gib);
    expect(counts24M_64GB[counts24M_64GB.length - 1]).toBe(alignSampleCountUp(1800 * 24_000_000));
    const dsLogic100M_256GB = getSupportedSampleCounts(u2WithContinuous, "stream", 3, 100_000_000, 256 * gib);
    expect(dsLogic100M_256GB[dsLogic100M_256GB.length - 1]).toBeLessThanOrEqual(68_719_475_712);

    // sanitizeHardwareSettings preserves continuous across rate changes on stream hardware,
    // and clears it when switching to Buffer or Demo.
    const keptContinuous = sanitizeHardwareSettings(
      { ...baseHw, deviceId: u2WithContinuous.id, acqMode: "stream", channelTier: 16, sampleRateHz: 1_000_000, continuous: true },
      u2WithContinuous,
      { prevRateHz: 10_000_000, hostMemoryBudgetBytes: 8 * gib }
    );
    expect(keptContinuous.continuous).toBe(true);

    const clearedBuffer = sanitizeHardwareSettings(
      { ...baseHw, deviceId: u2WithContinuous.id, acqMode: "buffer", channelTier: 16, continuous: true },
      u2WithContinuous
    );
    expect(clearedBuffer.continuous).toBe(false);

    const clearedDemo = sanitizeHardwareSettings(
      { ...baseHw, deviceId: demoDev.id, acqMode: "stream", channelTier: 8, continuous: true },
      demoDev
    );
    expect(clearedDemo.continuous).toBe(false);

    // Formatting for long durations, preset labels, G-scale sample counts, and GB sizes.
    expect(formatDuration(90_000_000, 1_000_000)).toBe("1m 30.0s");
    expect(formatDuration(3_725_000_000, 1_000_000)).toBe("1h 02m 05s");
    expect(formatPresetDuration(1_800_000_000, 1_000_000)).toBe("30 min");
    expect(formatPresetDuration(10_000_000, 1_000_000)).toBe("10 s");
    expect(formatPresetDuration(2_000, 1_000_000)).toBe("2 ms");
    expect(formatPresetDuration(41_984, 1_000_000)).toBe("42 ms");
    expect(formatSampleCount(1_800_000_000)).toBe("1.80G");
    expect(formatSampleCount(2_000_000_000)).toBe("2G");
    expect(formatBytes(2.5 * gib)).toBe("2.50 GB");
  });
});

describe("Round-2 regression: SPI radix, ctx.emit validation, .sr ZIP round-trip", () => {
  const spiFrame = (overrides: Partial<DecodedFrame>): DecodedFrame => ({
    id: "spi-1",
    analyzerId: "an-spi",
    protocol: "SPI",
    layer: "ll",
    startSample: 100,
    endSample: 200,
    frameType: "mosi_word",
    label: "MOSI 0x9F",
    row: 0,
    severity: "normal",
    fields: { value: 0x9f, dir: "MOSI" },
    ...overrides,
  });

  it("formats SPI mosi_word/miso_word frames across hex/ascii/dec/bin", () => {
    const mosi = spiFrame({});
    expect(formatFrameByRadix(mosi, "hex")).toBe("0x9F");
    expect(formatFrameByRadix(mosi, "dec")).toBe("159");
    expect(formatFrameByRadix(mosi, "bin")).toBe("10011111");
    expect(formatFrameByRadix(mosi, "ascii")).toBe("0x9F");

    const miso = spiFrame({
      id: "spi-2",
      frameType: "miso_word",
      label: "MISO 0xEF",
      fields: { value: 0xef, dir: "MISO" },
    });
    expect(formatFrameByRadix(miso, "hex")).toBe("0xEF");
    expect(formatFrameByRadix(miso, "dec")).toBe("239");
    expect(formatFrameByRadix(miso, "bin")).toBe("11101111");

    const asciiMosi = spiFrame({ fields: { mosi: 0x41 } });
    expect(formatFrameByRadix(asciiMosi, "ascii")).toBe("'A'");
    expect(formatFrameByRadix(asciiMosi, "hex")).toBe("0x41");
  });

  it("rejects circular/BigInt fields and invalid emit ranges with a clean diagnostic", () => {
    const sid = "vitest-r2-emit";
    createDemoCapture(sid, 8, 1_000_000, 4_000);
    const run = (body: string) =>
      runSyntheticScriptDecoder({
        sessionId: sid,
        analyzerId: `an-r2-${body.length}-${Math.random()}`,
        source: `export const meta = { id: "t${body.length}", name: "T", kind: "protocol" };\nexport function decode(ctx) { ${body} }`,
        channels: { sig: 7 },
        options: {},
        upstreamFrames: [],
      });

    const circular = run(
      `const f = {}; f.self = f; ctx.emit({ start: 0, end: 1, type: "x", fields: f });`
    );
    expect(circular.ok).toBe(false);
    expect(circular.diagnostic?.message).toContain("JSON-serializable");

    const bigInt = run(`ctx.emit({ start: 0, end: 1, type: "x", fields: { v: 10n } });`);
    expect(bigInt.ok).toBe(false);
    expect(bigInt.diagnostic?.message).toContain("JSON-serializable");

    const nanStart = run(`ctx.emit({ start: NaN, end: 10, type: "x" });`);
    expect(nanStart.ok).toBe(false);
    expect(nanStart.diagnostic?.message).toContain("finite start/end");

    const inverted = run(`ctx.emit({ start: 10, end: 5, type: "x" });`);
    expect(inverted.ok).toBe(false);
    expect(inverted.diagnostic?.message).toContain("0 <= start <= end");
  });

  it("round-trips buildSrArchiveBytes -> parseSrArchiveBytes with embedded session sidecar", async () => {
    const sampleCount = 16;
    const planes = [new Uint32Array(1), new Uint32Array(1), new Uint32Array(1)];
    // ch0: alternating 0,1,0,1... => bits at odd samples
    planes[0][0] = 0xaaaa;
    // ch1: first 4 samples high
    planes[1][0] = 0x000f;
    // ch2: stuck high
    planes[2][0] = 0xffff;
    const sessionJson = JSON.stringify({ schema: "bus-badger-session/v1", title: "rt.sr" });

    const bytes = buildSrArchiveBytes({
      sampleRate: 2_000_000,
      sampleCount,
      channelNames: ["SCL", "SDA", "CS_N"],
      planes,
      sessionJson,
    });
    const parsed = await parseSrArchiveBytes(bytes);
    expect(parsed.sampleRate).toBe(2_000_000);
    expect(parsed.sampleCount).toBe(sampleCount);
    expect(parsed.channelNames).toEqual(["SCL", "SDA", "CS_N"]);
    expect(parsed.sessionJson).toBe(sessionJson);
    expect(parsed.planes[0][0]).toBe(0xaaaa);
    expect(parsed.planes[1][0]).toBe(0x000f);
    expect(parsed.planes[2][0]).toBe(0xffff);

    const summary = await loadSrBytes("vitest-sr-roundtrip", bytes);
    expect(summary.channels[0].edgeCount).toBe(15);
    expect(summary.channels[2].edgeCount).toBe(0);
    expect(summary.channels[2].stuckLevel).toBe(1);
  });

  it("throws a descriptive error for corrupt deflate entry data", async () => {
    const bytes = buildSrArchiveBytes({
      sampleRate: 1_000_000,
      sampleCount: 8,
      channelNames: ["D0"],
      planes: [new Uint32Array(1)],
    });
    const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
    // Second local header is `metadata` at offset 30+7+1=38; patch its method to deflate (8)
    // and overwrite its data with 0xFF bytes (reserved deflate BTYPE) so inflate fails.
    expect(view.getUint32(38, true)).toBe(0x04034b50);
    view.setUint16(38 + 8, 8, true);
    const metaDataStart = 38 + 30 + "metadata".length;
    for (let i = 0; i < 16; i++) bytes[metaDataStart + i] = 0xff;
    // Patch the matching central-directory method too (second CD record).
    let seen = 0;
    for (let i = 0; i + 4 <= bytes.byteLength; i++) {
      if (view.getUint32(i, true) === 0x02014b50) {
        seen++;
        if (seen === 2) {
          view.setUint16(i + 10, 8, true);
          break;
        }
      }
    }
    await expect(parseSrArchiveBytes(bytes)).rejects.toThrowError(/corrupt deflate data/);
  });
});

describe("light-theme signal/marker colors meet WCAG AA contrast", () => {
  const SIGNAL_PALETTE = ["#38bdf8", "#34d399", "#fbbf24", "#f472b6", "#60a5fa", "#4ade80", "#22d3ee", "#fb923c"];
  const MARKER_PALETTE = ["#0ea5e9", "#10b981", "#f59e0b", "#6366f1"];

  function relativeLuminance(hex: string): number {
    const channel = (start: number) => {
      const v = parseInt(hex.slice(start, start + 2), 16) / 255;
      return v <= 0.03928 ? v / 12.92 : Math.pow((v + 0.055) / 1.055, 2.4);
    };
    return 0.2126 * channel(1) + 0.7152 * channel(3) + 0.0722 * channel(5);
  }

  function contrastRatio(a: string, b: string): number {
    const la = relativeLuminance(a);
    const lb = relativeLuminance(b);
    return (Math.max(la, lb) + 0.05) / (Math.min(la, lb) + 0.05);
  }

  it("resolves every SIGNAL_PALETTE and MARKER_PALETTE entry to >= 4.5 contrast on #ffffff and #eaecef in light theme", () => {
    for (const hex of [...SIGNAL_PALETTE, ...MARKER_PALETTE]) {
      const resolved = resolveSignalColorForTheme(hex, "light");
      expect(contrastRatio(resolved, "#ffffff"), `${hex} -> ${resolved} vs #ffffff`).toBeGreaterThanOrEqual(4.5);
      expect(contrastRatio(resolved, "#eaecef"), `${hex} -> ${resolved} vs #eaecef`).toBeGreaterThanOrEqual(4.5);
    }
  });
});

describe("FX2LP firmware-required error parsing", () => {
  it("parses structured FIRMWARE_REQUIRED backend payloads", () => {
    const payload = {
      driverId: "fx2lafw",
      model: "Logic 8ch (fx2lafw)",
      filename: "fx2lafw-saleae-logic.fw",
      hint: "Run `bus-badger-cli firmware install`",
      installDir: "/Users/test/Library/Application Support/bus-badger/firmware",
      releaseVersion: "0.1.7",
      releaseUrl: "https://sigrok.org/download/binary/sigrok-firmware-fx2lafw/sigrok-firmware-fx2lafw-bin-0.1.7.tar.gz",
      license: "GPL-2.0-or-later",
    };
    const parsed = parseFirmwareRequiredError(`FIRMWARE_REQUIRED:${JSON.stringify(payload)}`);
    expect(parsed).toEqual(payload);

    // Also works when wrapped in an Error instance
    const fromErr = parseFirmwareRequiredError(new Error(`FIRMWARE_REQUIRED:${JSON.stringify(payload)}`));
    expect(fromErr?.filename).toBe("fx2lafw-saleae-logic.fw");
  });

  it("returns null for normal hardware errors or malformed payloads", () => {
    expect(parseFirmwareRequiredError("hardware I/O error: timeout")).toBeNull();
    expect(parseFirmwareRequiredError("FIRMWARE_REQUIRED:{not valid json")).toBeNull();
    expect(parseFirmwareRequiredError("FIRMWARE_REQUIRED:{\"driverId\":\"fx2lafw\"}")).toBeNull();
  });
});

describe("nullable trigger origin, nearest-edge snapping, and session serialization", () => {
  it("anchors time at sample 0 with no negative times when triggerSample is null", () => {
    expect(formatTimeUs(0, 1_000_000, null)).toBe("0 µs");
    expect(formatTimeUs(500, 1_000_000, null)).toBe("+500.0 µs");
    expect(formatRulerTick(0, 1_000_000, null, 1e-3)).toBe("0 µs");
    expect(formatRulerTick(2_000, 1_000_000, null, 1e-3)).toBe("+2.00 ms");
    // Explicit numeric trigger still produces pre-trigger negative timestamps
    expect(formatTimeUs(0, 1_000_000, 5_000)).toBe("-5.00 ms");
  });

  it("serializes null triggerSample cleanly for untriggered captures", () => {
    const tab = makeMinimalTab({ triggerSample: null });
    const parsed = JSON.parse(serializeSessionJson(tab));
    expect(parsed.triggerSample).toBeNull();
  });

  it("findNearestEdge snaps to closest edge across single or multiple channels", async () => {
    const sid = "vitest-nearest-edge";
    const cap = createDemoCapture(sid, 16, 1_000_000, 40_000);
    const ch7Edges = cap.edges[7];
    expect(ch7Edges.length).toBeGreaterThan(2);
    const target = ch7Edges[Math.floor(ch7Edges.length / 2)];

    // Empty channel list -> null
    expect(await findNearestEdge(sid, [], target.sample, 20)).toBeNull();

    // Exact hit on single channel
    const exact = await findNearestEdge(sid, [7], target.sample, 10);
    expect(exact).toEqual({ channel: 7, sample: target.sample, level: target.level });

    // Slightly offset within tolerance snaps to the exact edge
    const nearby = await findNearestEdge(sid, [7], target.sample - 3, 10);
    expect(nearby).toEqual({ channel: 7, sample: target.sample, level: target.level });

    // Multi-channel search still finds the exact edge when present on one of the channels
    const multi = await findNearestEdge(sid, [0, 7, 15], target.sample, 5);
    expect(multi).not.toBeNull();
    expect(multi!.sample).toBe(target.sample);
  });
});

describe("diagnostics utils — persisted settings, GitHub URLs, env markdown, crash recovery", () => {
  function installMockStorage(
    initial: Record<string, string> = {}
  ): { restore: () => void; map: Map<string, string> } {
    const map = new Map<string, string>(Object.entries(initial));
    const storage = {
      getItem: (k: string) => (map.has(k) ? (map.get(k) as string) : null),
      setItem: (k: string, v: string) => {
        map.set(k, String(v));
      },
      removeItem: (k: string) => {
        map.delete(k);
      },
      clear: () => map.clear(),
      key: (i: number) => Array.from(map.keys())[i] ?? null,
      get length() {
        return map.size;
      },
    };
    const g = globalThis as unknown as { window?: unknown };
    const prev = g.window;
    g.window = { localStorage: storage };
    return {
      map,
      restore: () => {
        if (prev === undefined) delete g.window;
        else g.window = prev;
      },
    };
  }

  it("reads persisted bools/numbers with valid values, clamping, and fallbacks", () => {
    const mock = installMockStorage({
      "bb-true": "true",
      "bb-false": "false",
      "bb-invalid": "yes",
      "bb-num": "216",
      "bb-high": "9999",
      "bb-low": "-5",
      "bb-nan": "abc",
    });
    try {
      expect(readPersistedBool("bb-true", false)).toBe(true);
      expect(readPersistedBool("bb-false", true)).toBe(false);
      expect(readPersistedBool("bb-invalid", true)).toBe(true);
      expect(readPersistedBool("bb-missing", false)).toBe(false);

      expect(readPersistedNumber("bb-num", 100, 140, 420)).toBe(216);
      expect(readPersistedNumber("bb-high", 216, 140, 420)).toBe(420);
      expect(readPersistedNumber("bb-low", 216, 140, 420)).toBe(140);
      expect(readPersistedNumber("bb-nan", 216, 140, 420)).toBe(216);
      expect(readPersistedNumber("bb-missing", 216, 140, 420)).toBe(216);

      writePersistedSetting("bb-new", true);
      expect(readPersistedBool("bb-new", false)).toBe(true);
      writePersistedSetting("bb-newnum", 300);
      expect(readPersistedNumber("bb-newnum", 216, 140, 420)).toBe(300);
      writePersistedSetting("bb-str", "hello");
      expect(mock.map.get("bb-str")).toBe("hello");
    } finally {
      mock.restore();
    }
  });

  it("falls back safely when window/storage is undefined (Node Vitest)", () => {
    const g = globalThis as unknown as { window?: unknown };
    const prev = g.window;
    delete g.window;
    try {
      expect(readPersistedBool("anything", true)).toBe(true);
      expect(readPersistedNumber("anything", 216, 140, 420)).toBe(216);
      expect(() => writePersistedSetting("anything", true)).not.toThrow();
      expect(readCrashRecoverySnapshot()).toEqual([]);
      expect(() => clearCrashRecoverySnapshot()).not.toThrow();
    } finally {
      if (prev !== undefined) g.window = prev;
    }
  });

  it("validates GitHub issue URLs strictly and builds encoded, truncated URLs", () => {
    expect(isAllowedGitHubIssueUrl(GITHUB_ISSUES_BASE)).toBe(true);
    expect(
      isAllowedGitHubIssueUrl(`${GITHUB_ISSUES_BASE}/new?template=desktop-crash.yml`)
    ).toBe(true);
    expect(isAllowedGitHubIssueUrl("https://evil.example.com/fake")).toBe(false);
    expect(
      isAllowedGitHubIssueUrl(
        "https://github.com/fred314159265/bus-badger/issues.evil.com/new"
      )
    ).toBe(false);
    expect(
      isAllowedGitHubIssueUrl("http://github.com/fred314159265/bus-badger/issues/new")
    ).toBe(false);
    expect(
      isAllowedGitHubIssueUrl(`${GITHUB_ISSUES_BASE}/new?title=a b`)
    ).toBe(false);
    expect(
      isAllowedGitHubIssueUrl(`${GITHUB_ISSUES_BASE}/new?title=a\nb`)
    ).toBe(false);
    expect(
      isAllowedGitHubIssueUrl(`${GITHUB_ISSUES_BASE}/${"x".repeat(5000)}`)
    ).toBe(false);

    const url = buildGitHubIssueUrl({
      template: "desktop-crash.yml",
      title: "Crash: a&b ? #frag ümlaut",
      version: "0.5.0",
      environment: "windows / x86_64",
      summary: "line1\nline2 & more",
      steps: "1. do thing",
    });
    expect(isAllowedGitHubIssueUrl(url)).toBe(true);
    const parsed = new URL(url);
    expect(parsed.searchParams.get("template")).toBe("desktop-crash.yml");
    expect(parsed.searchParams.get("title")).toBe("Crash: a&b ? #frag ümlaut");
    expect(parsed.searchParams.get("version")).toBe("0.5.0");
    expect(parsed.searchParams.get("summary")).toBe("line1\nline2 & more");

    const huge = buildGitHubIssueUrl({
      template: "hardware-usb.yml",
      title: "USB issue",
      summary: "s".repeat(20_000),
      steps: "t".repeat(20_000),
      environment: "e".repeat(5_000),
    });
    expect(huge.length).toBeLessThanOrEqual(3800);
    expect(huge.length).toBeLessThanOrEqual(4096);
    expect(isAllowedGitHubIssueUrl(huge)).toBe(true);
  });

  it("formats environment markdown without serials, summarizing devices/decoders/firmware", () => {
    const md = formatEnvironmentMarkdown({
      version: "0.5.0",
      os: "windows",
      arch: "x86_64",
      native_decoders: ["uart", "spi", "i2c"],
      detected_devices: [
        {
          model: "DSLogic U2Basic",
          usb_vid_pid: "2a0e:0029",
          serial: "SECRET-SERIAL-123",
        },
        { model: "Logic 8ch (fx2lafw)", vid_pid: "0925:3881", serial: "OTHERSECRET" },
      ],
      fx2lafw_profiles: [{ installed: true }, { installed: false }, { installed: true }],
      dslogic_bitstreams: [
        { available: true },
        { available: true },
        { available: false },
      ],
    });
    expect(md).toContain("0.5.0");
    expect(md).toContain("windows / x86_64");
    expect(md).toContain("uart");
    expect(md).toContain("DSLogic U2Basic");
    expect(md).toContain("2a0e:0029");
    expect(md).toContain("0925:3881");
    expect(md).not.toContain("SECRET-SERIAL-123");
    expect(md).not.toContain("OTHERSECRET");
    expect(md).toContain("2/3");
  });

  it("round-trips, caps, and clears the crash recovery snapshot", () => {
    const mock = installMockStorage();
    try {
      const scripts = [
        {
          tabTitle: "demo.sr",
          analyzerName: "TMP102 [JS HLA]",
          kind: "js_hla",
          fileName: "tmp102.js",
          source: "export const meta = {};",
        },
        { tabTitle: "demo.sr", analyzerName: "Custom", kind: "js_protocol", source: "// x" },
      ];
      saveCrashRecoverySnapshot(scripts);
      expect(readCrashRecoverySnapshot()).toEqual(scripts);

      // Cap at 12 scripts
      const many = Array.from({ length: 20 }, (_, i) => ({
        tabTitle: "t.sr",
        analyzerName: `A${i}`,
        kind: "js_protocol",
        source: `// ${i}`,
      }));
      saveCrashRecoverySnapshot(many);
      expect(readCrashRecoverySnapshot()).toHaveLength(12);

      // Cap total JSON at 128 KiB
      saveCrashRecoverySnapshot([
        { tabTitle: "t", analyzerName: "Big", kind: "js_hla", source: "x".repeat(300_000) },
      ]);
      const stored = mock.map.get(CRASH_RECOVERY_KEY) ?? "";
      expect(new TextEncoder().encode(stored).length).toBeLessThanOrEqual(128 * 1024);
      expect(readCrashRecoverySnapshot()[0].source.length).toBeLessThan(300_000);

      // Empty save removes the key
      saveCrashRecoverySnapshot([]);
      expect(mock.map.has(CRASH_RECOVERY_KEY)).toBe(false);
      expect(readCrashRecoverySnapshot()).toEqual([]);

      // Invalid JSON / invalid entries are rejected safely
      mock.map.set(CRASH_RECOVERY_KEY, "{not json");
      expect(readCrashRecoverySnapshot()).toEqual([]);
      mock.map.set(
        CRASH_RECOVERY_KEY,
        JSON.stringify([
          { tabTitle: "t", analyzerName: "Ok", kind: "js_hla", source: "// ok" },
          { tabTitle: 42, source: "// bad" },
          "nope",
        ])
      );
      const salvaged = readCrashRecoverySnapshot();
      expect(salvaged).toHaveLength(1);
      expect(salvaged[0].analyzerName).toBe("Ok");

      clearCrashRecoverySnapshot();
      expect(mock.map.has(CRASH_RECOVERY_KEY)).toBe(false);
      expect(readCrashRecoverySnapshot()).toEqual([]);
    } finally {
      mock.restore();
    }
  });
});

describe("I2S, SWD, CAN FD, and I2C filter decoder schemas and radix formatting", () => {
  it("provides default channels, options, and row labels for new decoders and options", () => {
    const channels: ChannelConfig[] = [
      {
        index: 0,
        name: "I2S_BCLK",
        color: "#fff",
        visible: true,
        groupId: null,
        initialLevel: 0,
        finalLevel: 0,
        edgeCount: 100,
        stuckLevel: null,
      },
      {
        index: 1,
        name: "LRCLK",
        color: "#fff",
        visible: true,
        groupId: null,
        initialLevel: 0,
        finalLevel: 0,
        edgeCount: 10,
        stuckLevel: null,
      },
      {
        index: 2,
        name: "SDIN",
        color: "#fff",
        visible: true,
        groupId: null,
        initialLevel: 0,
        finalLevel: 0,
        edgeCount: 50,
        stuckLevel: null,
      },
      {
        index: 3,
        name: "SWCLK",
        color: "#fff",
        visible: true,
        groupId: null,
        initialLevel: 0,
        finalLevel: 0,
        edgeCount: 80,
        stuckLevel: null,
      },
      {
        index: 4,
        name: "SWDIO",
        color: "#fff",
        visible: true,
        groupId: null,
        initialLevel: 0,
        finalLevel: 0,
        edgeCount: 40,
        stuckLevel: null,
      },
    ];

    expect(pickDefaultDecoderChannels("i2s", channels)).toEqual({ sck: 0, ws: 1, sd: 2 });
    expect(pickDefaultDecoderChannels("swd", channels)).toEqual({ swclk: 3, swdio: 4 });
    expect(getDefaultDecoderOptions("i2s")).toEqual({
      format: "i2s",
      word_size: 0,
      bit_order: "msb",
      ws_left: "low",
      sample_edge: "rising",
    });
    expect(getDefaultDecoderOptions("swd")).toEqual({
      turnaround: 1,
      overrun_detection: "auto",
      strict_start: false,
      no_reply_data: false,
      target_sample: "falling",
      detail: "summary",
      trace_start_sample: 0,
    });
    expect(getDefaultDecoderOptions("can")).toEqual({
      bitrate: 500_000,
      sample_point: 75.0,
      data_bitrate: 2_000_000,
      data_sample_point: 75.0,
      invert: false,
      detail: "summary",
      fd_variant: "iso",
      recovery: "strict",
    });
    expect(getDefaultDecoderOptions("i2c")).toMatchObject({ glitch_filter_ns: 0, detail: "summary", pec: false, transactions: false });
    expect(getNativeRowLabels("i2s", "I2S")).toEqual(["I2S Left", "I2S Right"]);
    expect(getNativeRowLabels("swd", "SWD")).toEqual(["SWD Phases", "SWD Transactions"]);

    // Browser preview returns empty frames cleanly for I2S and SWD.
    createDemoCapture("vitest-new-decoders", 8, 1_000_000, 10_000);
    expect(
      runSyntheticNativeDecoder("vitest-new-decoders", "an-i2s", "i2s", { sck: 0, ws: 1, sd: 2 }, {})
        .frames
    ).toEqual([]);
    expect(
      runSyntheticNativeDecoder("vitest-new-decoders", "an-swd", "swd", { swclk: 3, swdio: 4 }, {})
        .frames
    ).toEqual([]);
  });

  it("formats SWD 32-bit data and I2S audio words across radices without losing status suffixes", () => {
    const swdOk: DecodedFrame = {
      id: "swd-1",
      analyzerId: "an-swd",
      protocol: "SWD",
      layer: "ll",
      startSample: 10,
      endSample: 50,
      frameType: "data",
      label: "0x00001234",
      row: 0,
      severity: "normal",
      fields: { value: 0x1234, parity_ok: true, ignored: false },
    };
    expect(formatFrameByRadix(swdOk, "hex")).toBe("0x00001234");
    expect(formatFrameByRadix(swdOk, "dec")).toBe("4660");
    expect(formatFrameByRadix(swdOk, "bin")).toBe((0x1234).toString(2).padStart(32, "0"));

    const swdErr: DecodedFrame = {
      ...swdOk,
      label: "0x00001234 (PARITY ERR)",
      severity: "error",
      fields: { value: 0x1234, parity_ok: false, ignored: false },
    };
    expect(formatFrameByRadix(swdErr, "hex")).toBe("0x00001234 (PARITY ERR)");
    expect(formatFrameByRadix(swdErr, "dec")).toBe("4660 (PARITY ERR)");

    const swdIgnored: DecodedFrame = {
      ...swdOk,
      label: "0x00001234 (ignored)",
      fields: { value: 0x1234, parity_ok: true, ignored: true },
    };
    expect(formatFrameByRadix(swdIgnored, "hex")).toBe("0x00001234 (ignored)");

    const i2sLeft: DecodedFrame = {
      id: "i2s-1",
      analyzerId: "an-i2s",
      protocol: "I2S",
      layer: "ll",
      startSample: 0,
      endSample: 100,
      frameType: "left",
      label: "L: 0xFB2E",
      row: 0,
      severity: "normal",
      fields: { value: 0xfb2e, signed: -1234, bits: 16 },
    };
    expect(formatFrameByRadix(i2sLeft, "hex")).toBe("L: 0xFB2E");
    expect(formatFrameByRadix(i2sLeft, "dec")).toBe("L: -1234");
    expect(formatFrameByRadix(i2sLeft, "bin")).toBe(`L: ${(0xfb2e).toString(2).padStart(16, "0")}`);

    const i2s64: DecodedFrame = {
      ...i2sLeft,
      frameType: "right",
      label: "R: 0x0123456789ABCDEF",
      row: 1,
      fields: { value: 0x0123456789abcde0, signed: 0, bits: 64 },
    };
    expect(formatFrameByRadix(i2s64, "hex")).toBe("R: 0x0123456789ABCDEF");
  });
});





it("marks only the SPI window already active at the start of a preview capture", async () => {
  const sid = "vitest-spi-clipped";
  await loadSrBytes(sid, buildSrArchiveBytes({
    sampleRate: 2_000_000, sampleCount: 40,
    channelNames: ["CLK", "MOSI", "CS"],
    planes: [new Uint32Array([0xaaaaaaaa, 0xaa]), new Uint32Array([0xffffffff, 0xff]),
      new Uint32Array([0x000f0000, 0xf0])],
  }));
  const { frames } = runSyntheticNativeDecoder(sid, "spi", "spi", {clk:0,mosi:1,cs:2}, {});
  for (const type of ["transaction", "transfer"]) {
    const matches = frames.filter(f => f.frameType === type);
    expect(matches).toHaveLength(2);
    expect(matches[0]).toMatchObject({severity:"info",fields:{alignment_unknown:true}});
    expect(matches[1]).toMatchObject({severity:"normal"});
    expect(matches[1].fields.alignment_unknown).toBeUndefined();
  }
});
