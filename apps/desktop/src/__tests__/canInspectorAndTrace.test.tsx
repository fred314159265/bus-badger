// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { BottomWorkbench } from "../components/BottomWorkbench";
import { RightInspector } from "../components/RightInspector";
import { WaveformViewport } from "../components/WaveformViewport";
import { buildRows } from "../components/waveform/rows";
import { fitCanSummary, formatFrameByRadix } from "../components/waveform/frameLabels";
import type { AnalyzerInstance, CaptureTab, DecodedFrame } from "../types/studio";
import { buildCliCommand } from "../utils/cliCommand";
import { getDefaultDecoderOptions, getNativeDecoderSchema } from "../utils/decoderConfig";
import {
  formatCanCrcHex,
  parseCanTrace,
  serializeSearchableFrameFields,
} from "../utils/canTrace";
import { installDomStubs } from "./helpers/domStubs";
import { fakeBackend } from "./helpers/fakeTauri";
import { makeChannel, makeNative, makeTab } from "./helpers/fixtures";
import {
  drawingCallsOf,
  drawingOf,
  installRecordingCanvas,
  installWaveformBackend,
  mountViewport,
} from "./helpers/waveformHarness";

vi.mock("@tauri-apps/api/core", async () => (await import("./helpers/fakeTauri")).coreModule);
vi.mock("@tauri-apps/api/event", async () => (await import("./helpers/fakeTauri")).eventModule);
vi.mock("@tauri-apps/api/webview", async () => (await import("./helpers/fakeTauri")).webviewModule);

beforeEach(() => {
  installDomStubs();
  installRecordingCanvas();
  installWaveformBackend();
});

afterEach(() => {
  cleanup();
  fakeBackend.reset();
});

// ---------------------------------------------------------------------------
// Fixture-like CAN / CAN FD frames with absolute sample positions
// ---------------------------------------------------------------------------

/** Classic 11-bit CAN frame at 500 kbps / 10 MHz (20 samples/bit) with bit trace & dynamic stuff bit. */
function classicCanBitsFrame(overrides: Partial<DecodedFrame> = {}): DecodedFrame {
  // 20 samples/bit starting at sample 1000
  const bitSamples: number[] = [];
  const bitValues: string[] = [];
  const bitKinds: string[] = [];
  const bitPhases: string[] = [];
  let s = 1015;
  const pushBits = (vals: string, kinds?: string, phase = "N") => {
    for (let i = 0; i < vals.length; i++) {
      bitSamples.push(s);
      bitValues.push(vals[i]);
      bitKinds.push(kinds ? kinds[i] : ".");
      bitPhases.push(phase);
      s += 20;
    }
  };
  pushBits("0"); // SOF
  pushBits("00100100011"); // ID 0x123
  pushBits("0"); // RTR
  pushBits("0"); // IDE
  pushBits("0"); // r0
  pushBits("0010"); // DLC 2
  pushBits("010000011", "......s.."); // D0 0x41 with dynamic stuff bit
  pushBits("01000010"); // D1 0x42
  pushBits("011101000011111"); // CRC 0x3A1F
  pushBits("1"); // CRC delimiter
  pushBits("0"); // ACK
  pushBits("1"); // ACK delimiter
  pushBits("1111111"); // EOF

  return {
    id: "can-classic-1",
    analyzerId: "can0",
    protocol: "CAN",
    layer: "ll",
    startSample: 1000,
    endSample: 2120,
    frameType: "can_frame",
    label: "0x123 [2] 41 42",
    row: 0,
    severity: "normal",
    fields: {
      id: 0x123,
      id_hex: "0x123",
      extended: false,
      rtr: false,
      dlc: 2,
      data: [0x41, 0x42],
      data_hex: "41 42",
      crc: 0x3a1f,
      crc_expected: 0x3a1f,
      crc_ok: true,
      ack: true,
      form_ok: true,
      stuff_bits: 1,
      can_trace: {
        fields: [
          { name: "SOF", start_sample: 1000, end_sample: 1020, value: 0 },
          { name: "ID", start_sample: 1020, end_sample: 1240, value: 0x123 },
          { name: "RTR", start_sample: 1240, end_sample: 1260, value: 0 },
          { name: "IDE", start_sample: 1260, end_sample: 1280, value: 0 },
          { name: "r0", start_sample: 1280, end_sample: 1300, value: 0 },
          { name: "DLC", start_sample: 1300, end_sample: 1380, value: 2 },
          { name: "D0", start_sample: 1380, end_sample: 1560, value: 0x41 },
          { name: "D1", start_sample: 1560, end_sample: 1720, value: 0x42 },
          { name: "CRC", start_sample: 1720, end_sample: 2020, value: 0x3a1f },
          { name: "CRC delimiter", start_sample: 2020, end_sample: 2040, value: 1 },
          { name: "ACK", start_sample: 2040, end_sample: 2060, value: 0 },
          { name: "ACK delimiter", start_sample: 2060, end_sample: 2080, value: 1 },
          { name: "EOF", start_sample: 2080, end_sample: 2120, value: 0x7f },
        ],
        bits: {
          samples: bitSamples,
          values: bitValues.join(""),
          kinds: bitKinds.join(""),
          phases: bitPhases.join(""),
        },
      },
    },
    ...overrides,
  };
}

/** Extended 29-bit ISO CAN FD frame with BRS phase switch (N -> D -> N), SBC, Parity, CRC-17, fixed stuff bits. */
function canFdIsoBitsFrame(overrides: Partial<DecodedFrame> = {}): DecodedFrame {
  return {
    id: "can-fd-iso-1",
    analyzerId: "can0",
    protocol: "CAN",
    layer: "ll",
    startSample: 3000,
    endSample: 3820,
    frameType: "can_fd_frame",
    label: "0x12345678X FD BRS ESI [2] DE AD",
    row: 0,
    severity: "normal",
    fields: {
      id: 0x12345678,
      id_hex: "0x12345678",
      extended: true,
      rtr: false,
      fd: true,
      brs: true,
      esi: true,
      dlc: 2,
      length: 2,
      data: [0xde, 0xad],
      data_hex: "DE AD",
      crc: 0x1a2b3,
      crc_expected: 0x1a2b3,
      crc_ok: true,
      crc_bits: 17,
      stuff_count: 3,
      stuff_count_expected: 3,
      stuff_count_ok: true,
      stuff_count_parity_ok: true,
      fixed_stuff_ok: true,
      ack: true,
      long_ack: true,
      form_ok: true,
      stuff_bits: 3,
      can_trace: {
        fields: [
          { name: "SOF", start_sample: 3000, end_sample: 3020, value: 0 },
          { name: "ID", start_sample: 3020, end_sample: 3240, value: 0x48d },
          { name: "SRR", start_sample: 3240, end_sample: 3260, value: 1 },
          { name: "IDE", start_sample: 3260, end_sample: 3280, value: 1 },
          { name: "ID_EXT", start_sample: 3280, end_sample: 3440, value: 0x05678 },
          { name: "RRS", start_sample: 3440, end_sample: 3460, value: 0 },
          { name: "FDF", start_sample: 3460, end_sample: 3480, value: 1 },
          { name: "res", start_sample: 3480, end_sample: 3500, value: 0 },
          { name: "BRS", start_sample: 3500, end_sample: 3515, value: 1 },
          { name: "ESI", start_sample: 3515, end_sample: 3525, value: 1 },
          { name: "DLC", start_sample: 3525, end_sample: 3565, value: 2 },
          { name: "D0", start_sample: 3565, end_sample: 3615, value: 0xde },
          { name: "D1", start_sample: 3615, end_sample: 3665, value: 0xad },
          { name: "SBC", start_sample: 3665, end_sample: 3685, value: 3 },
          { name: "Parity", start_sample: 3685, end_sample: 3695, value: 0 },
          { name: "CRC", start_sample: 3695, end_sample: 3770, value: 0x1a2b3 },
          { name: "CRC delimiter", start_sample: 3770, end_sample: 3780, value: 1 },
          { name: "ACK", start_sample: 3780, end_sample: 3800, value: 0 },
          { name: "ACK delimiter", start_sample: 3800, end_sample: 3810, value: 1 },
          { name: "EOF", start_sample: 3810, end_sample: 3820, value: 0x7f },
        ],
        bits: {
          samples: [3015, 3255, 3495, 3510, 3520, 3570, 3620, 3670, 3680, 3700, 3775, 3790],
          values: "010111010110",
          kinds: "..s..s.f.f..",
          phases: "NNNNDDDDDDNN",
        },
      },
    },
    ...overrides,
  };
}

/** Non-ISO (Bosch) CAN FD frame. */
function canFdNonIsoFrame(): DecodedFrame {
  return {
    id: "can-fd-noniso-1",
    analyzerId: "can0",
    protocol: "CAN",
    layer: "ll",
    startSample: 4000,
    endSample: 4400,
    frameType: "can_fd_frame",
    label: "0x200 FD [1] 55",
    row: 0,
    severity: "normal",
    fields: {
      id: 0x200,
      id_hex: "0x200",
      extended: false,
      rtr: false,
      fd: true,
      fd_variant: "non_iso",
      brs: false,
      esi: false,
      dlc: 1,
      length: 1,
      data: [0x55],
      data_hex: "55",
      crc: 0x0bcde,
      crc_expected: 0x0bcde,
      crc_ok: true,
      crc_bits: 17,
      fixed_stuff_ok: true,
      ack: true,
      form_ok: true,
      stuff_bits: 0,
    },
  };
}

/** CRC mismatch error frame (issue on CRC field, no ambiguous error_sample). */
function canCrcErrorFrame(): DecodedFrame {
  return {
    id: "can-crc-err-1",
    analyzerId: "can0",
    protocol: "CAN",
    layer: "ll",
    startSample: 5000,
    endSample: 5900,
    frameType: "crc_error",
    label: "0x321 [1] AA (CRC ERR)",
    row: 0,
    severity: "error",
    fields: {
      id: 0x321,
      id_hex: "0x321",
      extended: false,
      rtr: false,
      dlc: 1,
      data: [0xaa],
      data_hex: "AA",
      crc: 0x1234,
      crc_expected: 0x5678,
      crc_ok: false,
      ack: true,
      form_ok: true,
      stuff_bits: 2,
      can_trace: {
        fields: [
          { name: "SOF", start_sample: 5000, end_sample: 5020, value: 0 },
          { name: "ID", start_sample: 5020, end_sample: 5240, value: 0x321 },
          { name: "DLC", start_sample: 5300, end_sample: 5380, value: 1 },
          { name: "D0", start_sample: 5380, end_sample: 5540, value: 0xaa },
          {
            name: "CRC",
            start_sample: 5540,
            end_sample: 5840,
            value: 0x1234,
            issue: "CRC mismatch: received 0x1234, expected 0x5678",
          },
          { name: "EOF", start_sample: 5840, end_sample: 5900, value: 0x7f },
        ],
      },
    },
  };
}

/** Stuff error frame with exact error_sample. */
function canStuffErrorFrame(): DecodedFrame {
  return {
    id: "can-stuff-err-1",
    analyzerId: "can0",
    protocol: "CAN",
    layer: "ll",
    startSample: 6000,
    endSample: 6340,
    frameType: "stuff_error",
    label: "CAN STUFF ERR",
    row: 0,
    severity: "error",
    fields: {
      error_sample: 6295,
      stuff_bits_before_error: 2,
      can_trace: {
        fields: [
          { name: "SOF", start_sample: 6000, end_sample: 6020, value: 0 },
          { name: "ID", start_sample: 6020, end_sample: 6240, value: 0x101 },
          {
            name: "D0",
            start_sample: 6240,
            end_sample: 6340,
            issue: "Stuff error: 6 consecutive dominant bits",
            error_sample: 6295,
          },
        ],
        bits: {
          samples: [6015, 6255, 6275, 6295],
          values: "0000",
          kinds: "....",
          phases: "NNNN",
        },
      },
    },
  };
}

/** Adaptive recovery frame with recovered=true, original_error, and 'r' bit kind. */
function canRecoveredFrame(): DecodedFrame {
  return classicCanBitsFrame({
    id: "can-recovered-1",
    severity: "warning",
    label: "0x123 [2] 41 42 (RECOVERED)",
    fields: {
      ...classicCanBitsFrame().fields,
      recovered: true,
      original_error: "stuff error at sample 1415",
      can_trace: {
        fields: [
          { name: "SOF", start_sample: 1000, end_sample: 1020, value: 0 },
          { name: "ID", start_sample: 1020, end_sample: 1240, value: 0x123 },
          { name: "D0", start_sample: 1380, end_sample: 1560, value: 0x41 },
          { name: "CRC", start_sample: 1720, end_sample: 2020, value: 0x3a1f },
        ],
        bits: {
          samples: [1015, 1395, 1415, 1435],
          values: "0010",
          kinds: "..r.",
          phases: "NNNN",
        },
      },
    },
  });
}

/** Truncated partial frame emitted when detail != summary. */
function canTruncatedFrame(): DecodedFrame {
  return {
    id: "can-trunc-1",
    analyzerId: "can0",
    protocol: "CAN",
    layer: "ll",
    startSample: 7000,
    endSample: 7260,
    frameType: "truncated_frame",
    label: "0x155 TRUNCATED",
    row: 0,
    severity: "warning",
    fields: {
      id: 0x155,
      id_hex: "0x155",
      extended: false,
      can_trace: {
        fields: [
          { name: "SOF", start_sample: 7000, end_sample: 7020, value: 0 },
          {
            name: "ID",
            start_sample: 7020,
            end_sample: 7260,
            value: 0x155,
            issue: "Capture ended before frame completed",
          },
        ],
      },
    },
  };
}

/** Frame beyond the 512-frame trace budget: can_trace omitted. */
function canOmittedTraceFrame(): DecodedFrame {
  return {
    id: "can-omitted-1",
    analyzerId: "can0",
    protocol: "CAN",
    layer: "ll",
    startSample: 8000,
    endSample: 8600,
    frameType: "can_frame",
    label: "0x7DF [2] 02 01",
    row: 0,
    severity: "normal",
    fields: {
      id: 0x7df,
      id_hex: "0x7DF",
      extended: false,
      rtr: false,
      dlc: 2,
      data: [0x02, 0x01],
      data_hex: "02 01",
      crc: 0x01ab,
      crc_expected: 0x01ab,
      crc_ok: true,
      ack: true,
      form_ok: true,
      stuff_bits: 1,
      can_trace_omitted: true,
    },
  };
}

function makeCanTab(
  frames: DecodedFrame[],
  analyzerOverrides: Partial<AnalyzerInstance> = {},
  tabOverrides: Partial<CaptureTab> = {}
): CaptureTab {
  const canAnalyzer = makeNative("can0", "can", {
    name: "CAN0",
    rowLabels: ["CAN0"],
    channels: { rx: 0 },
    options: { ...getDefaultDecoderOptions("can"), detail: "bits" },
    frames,
    ...analyzerOverrides,
  });
  return makeTab({
    recordedSampleRate: 10_000_000,
    recordedSampleCount: 10_000,
    triggerSample: 1000,
    viewport: { startSample: 950, endSample: 2200 },
    channels: [makeChannel(0, { name: "CAN_RX", color: "#38bdf8" })],
    groups: [],
    analyzers: [canAnalyzer],
    ...tabOverrides,
  });
}

// ---------------------------------------------------------------------------
// 1. Native config options, defaults, summary badges, and CLI-copy sync
// ---------------------------------------------------------------------------

describe("CAN native decoder options, summary badges, and CLI sync", () => {
  it("exposes detail, fd_variant, and recovery options with fast summary/iso/strict defaults", () => {
    const schema = getNativeDecoderSchema("can");
    expect(schema).not.toBeNull();
    const byId = new Map(schema!.options.map((o) => [o.id, o]));

    expect(byId.get("detail")?.defaultValue).toBe("summary");
    expect(byId.get("detail")?.choices?.map((c) => c.value)).toEqual(["summary", "fields", "bits"]);

    expect(byId.get("fd_variant")?.defaultValue).toBe("iso");
    expect(byId.get("fd_variant")?.choices?.map((c) => c.value)).toEqual(["iso", "non_iso"]);

    expect(byId.get("recovery")?.defaultValue).toBe("strict");
    expect(byId.get("recovery")?.choices?.map((c) => c.value)).toEqual(["strict", "adaptive"]);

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
  });

  it("renders CAN config options and summary badges in RightInspector and updates them", () => {
    const onUpdateAnalyzerConfig = vi.fn();
    const tab = makeCanTab(
      [canRecoveredFrame(), canOmittedTraceFrame()],
      {
        options: {
          ...getDefaultDecoderOptions("can"),
          detail: "bits",
          fd_variant: "non_iso",
          recovery: "adaptive",
        },
      }
    );

    render(
      <RightInspector
        tab={tab}
        tabs={[tab]}
        theme="dark"
        activePanel="analyzers"
        mcpTargetTabId={tab.id}
        mcpAllowLiveCapture={false}
        mcpLog={[]}
        availableDevices={[]}
        compactRows={false}
        autoRunJs={true}
        showSampleDots={true}
        newlyAddedAnalyzerId="can0"
        onSelectPanel={() => {}}
        onSelectDevice={() => {}}
        onRescanDevices={() => {}}
        onToggleAnalyzerEnabled={() => {}}
        onUpdateAnalyzerConfig={onUpdateAnalyzerConfig}
        onSetCanStatusRow={() => {}}
        onAddAnalyzer={() => {}}
        onDeleteAnalyzer={() => {}}
        onSetAnalyzerParent={() => {}}
        onEditJsAnalyzer={() => {}}
        maxTriggerStages={4}
        onCreateGroup={() => {}}
        onRenameGroup={() => {}}
        onDeleteGroup={() => {}}
        onAssignChannelGroup={() => {}}
        onOpenTriggerDrawer={() => {}}
        onAddMarkerAtCursorA={() => {}}
        onRemoveMarker={() => {}}
        onJumpToSample={() => {}}
        onChangeMcpTargetTab={() => {}}
        onToggleMcpLiveCapture={() => {}}
        onSimulateMcpCall={() => {}}
        onToggleTheme={() => {}}
        onToggleCompactRows={() => {}}
        onToggleAutoRunJs={() => {}}
        onToggleShowSampleDots={() => {}}
        onNotify={() => {}}
        telemetryStatus={null}
        onToggleTelemetry={() => {}}
        onOpenDiagnostics={() => {}}
        onOpenTelemetryInfo={() => {}}
      />
    );

    // Summary badges reflect active non-default CAN options and frame telemetry
    const badges = screen.getByTestId("can-analyzer-badges");
    expect(badges.textContent).toContain("Bits");
    expect(badges.textContent).toContain("Non-ISO");
    expect(badges.textContent).toContain("Adaptive");
    expect(badges.textContent).toContain("1 recovered");
    expect(badges.textContent).toContain("Trace cap");

    const dataPoint = screen.getByLabelText("FD Data Sample Point (%) custom value");
    fireEvent.blur(dataPoint, { target: { value: "72.5" } });
    expect(onUpdateAnalyzerConfig).toHaveBeenCalledWith(
      "can0", { rx: 0 }, expect.objectContaining({ data_sample_point: 72.5 })
    );

    // Changing detail option calls onUpdateAnalyzerConfig with new value
    const detailSelect = screen.getByLabelText("Trace Detail");
    fireEvent.change(detailSelect, { target: { value: "fields" } });
    expect(onUpdateAnalyzerConfig).toHaveBeenCalledWith(
      "can0",
      { rx: 0 },
      expect.objectContaining({ detail: "fields", fd_variant: "non_iso", recovery: "adaptive" })
    );
  });

  it("syncs non-default CAN options to CLI command without cluttering default commands", () => {
    const defaultTab = makeCanTab([], { options: getDefaultDecoderOptions("can") });
    expect(buildCliCommand(defaultTab)).toBe("bus-badger-cli decode bench.sr --decoder can --channel rx=0");

    const detailedTab = makeCanTab([], {
      channels: { rx: 3 },
      options: {
        ...getDefaultDecoderOptions("can"),
        bitrate: 250_000,
        detail: "bits",
        fd_variant: "non_iso",
        recovery: "adaptive",
      },
    });
    const filePath = "/tmp/CAN capture.sr";
    expect(buildCliCommand({ ...detailedTab, filePath })).toContain("decode '/tmp/CAN capture.sr'");
    expect(buildCliCommand(detailedTab)).toBe(
      "bus-badger-cli decode bench.sr --decoder can --channel rx=3 --option bitrate=250000 --option detail=bits --option fd_variant=non_iso --option recovery=adaptive"
    );
  });
});

// ---------------------------------------------------------------------------
// 2. CAN radix formatting, CRC formatting, and can_trace search exclusion
// ---------------------------------------------------------------------------

describe("CAN radix, CRC pair formatting, and search exclusion", () => {
  it("formats CAN classic and FD payload bytes across hex, dec, bin, and ascii preserving suffixes", () => {
    const classic = classicCanBitsFrame();
    expect(formatFrameByRadix(classic, "hex")).toBe("0x123 [2] 41 42");
    expect(formatFrameByRadix(classic, "dec")).toBe("0x123 [2] 65 66");
    expect(formatFrameByRadix(classic, "bin")).toBe("0x123 [2] 01000001 01000010");
    expect(formatFrameByRadix(classic, "ascii")).toBe("0x123 [2] 'A' 'B'");

    const crcErr = canCrcErrorFrame();
    expect(formatFrameByRadix(crcErr, "hex")).toBe("0x321 [1] AA (CRC ERR)");
    expect(formatFrameByRadix(crcErr, "dec")).toBe("0x321 [1] 170 (CRC ERR)");
    expect(formatFrameByRadix(crcErr, "bin")).toBe("0x321 [1] 10101010 (CRC ERR)");
    expect(formatFrameByRadix(crcErr, "ascii")).toBe("0x321 [1] 0xAA (CRC ERR)");

    const fd = canFdIsoBitsFrame();
    expect(formatFrameByRadix(fd, "dec")).toBe("0x12345678X FD BRS ESI [2] 222 173");

    const stuffErr = canStuffErrorFrame();
    expect(formatFrameByRadix(stuffErr, "dec")).toBe("CAN STUFF ERR");
  });

  it("pads CRC hex values according to crc_bits (15 default, 17, 21)", () => {
    expect(formatCanCrcHex(0x1ab, 1e12)).toBe("0x01AB");
    expect(formatCanCrcHex(0x1ab)).toBe("0x01AB");
    expect(formatCanCrcHex(0x1ab, 15)).toBe("0x01AB");
    expect(formatCanCrcHex(0x1a2b3, 17)).toBe("0x1A2B3");
    expect(formatCanCrcHex(0x12345, 21)).toBe("0x012345");
  });

  it("parses can_trace safely and excludes can_trace from frame search", () => {
    const classic = classicCanBitsFrame();
    const parsed = parseCanTrace(classic.fields);
    expect(parsed?.fields).toHaveLength(13);
    expect(parsed?.bits?.samples.length).toBeGreaterThan(20);

    const searchable = serializeSearchableFrameFields(classic.fields);
    expect(searchable).toContain("0x123");
    expect(searchable).not.toContain("can_trace");
    expect(searchable).not.toContain("CRC delimiter");
    expect(searchable).not.toContain("SOF");
    expect(searchable).not.toContain("NNNN");
  });

  it("excludes can_trace tokens from BottomWorkbench protocol frame search", () => {
    const classic = classicCanBitsFrame();
    const recovered = canRecoveredFrame();
    const tab = makeCanTab([classic, recovered]);

    render(
      <BottomWorkbench
        tab={tab}
        theme="dark"
        activeTab="frames"
        dock="bottom"
        height={280}
        selectedFrameId={classic.id}
        activeJsAnalyzerId={null}
        autoRunJs={true}
        onSelectTab={() => {}}
        onChangeDock={() => {}}
        onPopOutJsStudio={() => {}}
        onClose={() => {}}
        onResizeHeight={() => {}}
        onSelectFrame={() => {}}
        onSelectJsAnalyzer={() => {}}
        onUpdateJsSource={() => {}}
        onRunJsAnalyzer={() => {}}
        onToggleAutoRunJs={() => {}}
        onLoadJsTemplate={() => {}}
        onOpenWatchJsFile={() => {}}
        onUnwatchJsFile={() => {}}
        onSaveJsFile={() => {}}
        onJumpToSample={() => {}}
        onNotify={() => {}}
      />
    );

    const searchInput = screen.getByPlaceholderText(/Filter/i);

    // Token present only inside can_trace must NOT match any frame
    fireEvent.change(searchInput, { target: { value: "CRC delimiter" } });
    expect(screen.getByText(/No decoded frames match/i)).toBeTruthy();

    fireEvent.change(searchInput, { target: { value: "NNNN" } });
    expect(screen.getByText(/No decoded frames match/i)).toBeTruthy();

    // Top-level fields (like original_error on recovered frame) MUST still match
    fireEvent.change(searchInput, { target: { value: "stuff error at sample 1415" } });
    expect(screen.queryByText(/No decoded frames match/i)).toBeNull();
    expect(screen.getAllByText(/RECOVERED/i).length).toBeGreaterThan(0);
  });
});

// ---------------------------------------------------------------------------
// 3. Waveform field bands at zoom + deep bit/sample/stuff/phase/error markers
// ---------------------------------------------------------------------------

describe("CAN waveform field bands and deep sample/stuff markers", () => {
  it.each([true, false])("keeps stacked rows fixed through zoom, faults and empty space (compact %s)", async (compact) => {
    const frames = [classicCanBitsFrame(), canCrcErrorFrame()];
    const makeView = (startSample: number, endSample: number) => {
      const tab = makeCanTab(frames, { options: { detail: "bits" } }, { viewport: { startSample, endSample } });
      tab.analyzers.push(makeNative("other", "uart"));
      return tab;
    };
    const positions = (tab: CaptureTab) => buildRows(tab, "", compact).map(({ y, height }) => [y, height]);
    const dots = makeView(1000, 2200);
    const baseline = positions(dots);
    expect(baseline.length).toBeGreaterThanOrEqual(3);
    for (const [start, end] of [[0, 10000], [0, 2400], [1380, 1980], [2400, 2600], [5385, 5535]]) {
      expect(positions(makeView(start, end))).toEqual(baseline);
    }
    const view = await mountViewport(WaveformViewport, { tab: dots, compactRows: compact });
    expect(drawingOf(view.waveform)).not.toMatch(/fillText\("[01]",/);
    await view.update({ tab: makeView(1380, 1980) });
    expect(drawingOf(view.waveform)).toContain('fillText("0",');
  });

  it("sizes the bit lane by decoder setting, even before decoding or after on-demand inspection", () => {
    const height = (detail: string, frames: DecodedFrame[]) =>
      buildRows(makeCanTab(frames, { options: { detail } }), "", false)[1].height;
    for (const frames of [[], [classicCanBitsFrame()]]) {
      expect(height("summary", frames)).toBe(25);
      expect(height("fields", frames)).toBe(25);
      expect(height("bits", frames)).toBe(48);
    }
  });

  it("reclaims the status row without hiding fault colours or changing the bit lane", async () => {
    const frame = canCrcErrorFrame();
    const tab = makeCanTab([frame], { showCanStatusRow: false }, {
      viewport: { startSample: 5385, endSample: 5535 },
    });
    expect(buildRows(tab, "", false)[1].height).toBe(48);
    const view = await mountViewport(WaveformViewport, { tab, selectedFrameId: frame.id });
    expect(drawingOf(view.waveform)).not.toContain("! CRC");
    expect(drawingOf(view.waveform)).toContain("D0 0xAA");
    expect(drawingCallsOf(view.waveform)).toContain('fillStyle="#ff8888"');
    const clean = makeCanTab([classicCanBitsFrame()], { showCanStatusRow: true });
    expect(buildRows(clean, "", false)[1].height).toBe(48);
  });

  it("keeps the failure reason visible on a selected payload even when the CRC is off screen", async () => {
    const frame = canCrcErrorFrame();
    const view = await mountViewport(WaveformViewport, {
      selectedFrameId: frame.id,
      tab: makeCanTab([frame], {}, { viewport: { startSample: 5385, endSample: 5535 } }),
    });
    expect(drawingOf(view.waveform)).toContain("D0 0xAA");
    expect(drawingOf(view.waveform)).toContain("! CRC ERROR");
    await view.update({ tab: makeCanTab([frame], {}, { viewport: { startSample: 0, endSample: 10000 } }) });
    expect(drawingOf(view.waveform)).toContain("! CRC");
    await view.update({ tab: makeCanTab([classicCanBitsFrame()]) });
    expect(drawingOf(view.waveform)).not.toContain("! CRC");
  });

  it.each([
    [canFdIsoBitsFrame(), "ESI=1 · ERROR PASSIVE"],
    [canRecoveredFrame(), "RECOVERED"],
    [canStuffErrorFrame(), "! STUFF ERROR"],
    [classicCanBitsFrame({ severity: "warning", fields: { ack: false } }), "NO ACK"],
  ] as const)("labels CAN status on the waveform for $1", async (frame, status) => {
    const tab = makeCanTab([frame], {}, {
      viewport: { startSample: frame.startSample, endSample: frame.endSample },
    });
    const view = await mountViewport(WaveformViewport, { tab, theme: "light" });
    expect(drawingOf(view.waveform)).toContain(status);
  });

  it.each([
    ["fixed_stuff_ok", "! FIXED STUFF ERROR"],
    ["stuff_count_parity_ok", "! STUFF COUNT PARITY"],
    ["stuff_count_ok", "! STUFF COUNT ERROR"],
  ])("identifies %s and preserves a simultaneous ESI indication", async (flag, reason) => {
    const frame = canFdIsoBitsFrame({ frameType: "crc_error", severity: "error" });
    frame.fields[flag] = false;
    const tab = makeCanTab([frame], {}, { viewport: { startSample: 3000, endSample: 3820 } });
    const view = await mountViewport(WaveformViewport, { tab });
    expect(drawingOf(view.waveform)).toContain(reason + " · ESI=1");
  });

  it("preserves whole identifiers, flags and bytes as the summary narrows", () => {
    const fit = (chars: number) => fitCanSummary("0x00000042X FD BRS [8] 00 01 02 03", (s) => s.length <= chars);
    expect(fit(28)).toBe("0x00000042X FD BRS [8] 00…");
    expect(fit(15)).toBe("42X FD BRS [8]");
    expect(fit(3)).toBe("42X");
    expect(fit(2)).toBe("");
  });

  it("bounds the phase strip by SOF, the actual switch samples and EOF", async () => {
    const frame = canFdIsoBitsFrame();
    const trace = parseCanTrace(frame.fields)!;
    // The BRS and CRC delimiter samples finish the two outgoing phases.
    frame.fields.can_trace = {
      ...trace,
      bits: {
        samples: [3015, 3035, 3510, 3520, 3775, 3785, 3795, 3815],
        values: "00000000", kinds: "........", phases: "NNNDDNNN",
      },
    };
    const tab = makeCanTab([frame], {}, { viewport: { startSample: 2970, endSample: 3870 } });
    const view = await mountViewport(WaveformViewport, { tab });
    const strips = () => drawingCallsOf(view.waveform).flatMap((call) => {
      const m = call.match(/^fillRect\(([^,]+),[^,]+,([^,]+),2\)$/);
      return m ? [[Number(m[1]), Number(m[1]) + Number(m[2])]] : [];
    });
    // The screen covers 900 samples in 480 px. Both endpoints must line up with the frame.
    const crcSwitch = expect.closeTo((3775 - 2970) * 480 / 900, 3);
    expect(strips()).toEqual([[16, 288], [288, crcSwitch], [crcSwitch, expect.closeTo(453.333, 3)]]);
    await view.update({ tab: { ...tab, viewport: { startSample: 3780, endSample: 3860 } } });
    expect(strips()).toEqual([[0, 240]]);
  });

  it("applies spacing locally when FD switches to a faster rate after the first 32 bits", async () => {
    const fd = canFdIsoBitsFrame();
    const trace = parseCanTrace(fd.fields)!;
    // 13.4 px/bit before the switch, 6.7 px/bit afterwards.
    const samples = Array.from({ length: 40 }, (_, i) =>
      3008 + Math.min(i, 34) * 15 + Math.max(0, i - 34) * 7.5
    );
    fd.fields.can_trace = {
      fields: trace.fields,
      bits: {
        samples: samples.map(Math.round),
        values: "0".repeat(34) + "1".repeat(6),
        kinds: ".".repeat(40),
        phases: "N".repeat(34) + "D".repeat(6),
      },
    };
    const tab = makeCanTab([fd], {}, { viewport: { startSample: 3000, endSample: 3540 } });
    const view = await mountViewport(WaveformViewport, { tab });
    expect(drawingOf(view.waveform)).toContain('fillText("0",');
    expect(drawingOf(view.waveform)).not.toContain('fillText("1",');
  });

  it("keeps a long FD payload together until individual bytes are legible, even when panning", async () => {
    const fd = canFdIsoBitsFrame();
    const bytes = Array.from({ length: 64 }, (_, i) => ({
      name: `D${i}`, start_sample: 3565 + 80 * i, end_sample: 3645 + 80 * i, value: i,
    }));
    fd.endSample = 9000;
    fd.label = "0x12345678X FD BRS [64] 00 01 02 03";
    fd.fields.can_trace = { fields: bytes };
    const tab = makeCanTab([classicCanBitsFrame(), fd], {}, {
      viewport: { startSample: 0, endSample: 20_000 },
    });
    const view = await mountViewport(WaveformViewport, { tab });
    const overview = drawingOf(view.waveform);
    expect(overview).toContain('fillText("12345678X FD BRS [64]"');
    expect(overview).not.toMatch(/fillText\("0(?:x[0-9A-F]*)?…?"/);
    // The viewport now cuts through the frame, but each byte is still only 9.6 px.
    await view.update({ tab: { ...tab, viewport: { startSample: 4000, endSample: 8000 } } });
    expect(drawingOf(view.waveform)).toContain("0x12345678X FD BRS [64]");
    await view.update({ tab: { ...tab, viewport: { startSample: 4000, endSample: 4600 } } });
    expect(drawingOf(view.waveform)).toContain("D6 0x06");
  });

  it.each([true, false])("centres values below sample points in a dedicated bit lane (compact %s)", async (compactRows) => {
    const tab = makeCanTab([classicCanBitsFrame()], {}, {
      viewport: { startSample: 1380, endSample: 1980 },
    });
    const view = await mountViewport(WaveformViewport, { tab, compactRows });
    const drawing = drawingOf(view.waveform);
    const row = buildRows(tab, "", compactRows)[1];
    // The first sample in D0 is 15 samples from the left, i.e. 12 CSS pixels.
    const label = drawing.match(/fillText\("0",12,([\d.]+)\)/);
    expect(label).toBeTruthy();
    const field = drawing.match(/fillText\("D0 0x41",[\d.]+,([\d.]+)\)/);
    expect(Number(label![1]) - Number(field![1])).toBeGreaterThanOrEqual(19);
    expect(Number(label![1])).toBeLessThanOrEqual(row.y + row.height - 4);
    expect(drawing).toContain('fillText("S",108,');
    const summary = makeCanTab([canOmittedTraceFrame()], { options: { detail: "summary" } });
    expect(buildRows(summary, "", compactRows)[1].height).toBe(compactRows ? 21 : 25);
  });

  it("keeps summary pill zoomed out, switches to field bands at zoom, and draws deep bit/stuff/phase/error markers", async () => {
    const classic = classicCanBitsFrame();
    const fd = canFdIsoBitsFrame();
    const stuffErr = canStuffErrorFrame();

    // 1) Zoomed out: entire 10k capture (classic frame is 1120 samples = ~54px < 72px -> summary pill)
    const zoomedOutTab = makeCanTab([classic, fd, stuffErr], {}, {
      viewport: { startSample: 0, endSample: 10_000 },
    });
    const view = await mountViewport(WaveformViewport, { tab: zoomedOutTab });
    const outDrawing = drawingOf(view.waveform);
    expect(outDrawing).toContain("0x123");
    expect(outDrawing).not.toContain("SOF");

    // 2) Field-band zoom: view classic frame closely (1000..2150 -> ~480px)
    await view.update({
      tab: makeCanTab([classic], { radix: "ascii" }, {
        viewport: { startSample: 980, endSample: 2150 },
      }),
    });
    const fieldDrawing = drawingOf(view.waveform);
    expect(fieldDrawing).toContain("ID 0x123");
    expect(fieldDrawing).toContain("D0 'A'");
    expect(fieldDrawing).toContain("D1 'B'");
    expect(fieldDrawing).toContain("CRC 0x3A1F");

    // 3) Deep bit zoom on classic frame around D0 (1360..1580 -> 220 samples over 480px = ~43px/bit!)
    await view.update({
      tab: makeCanTab([classic], { radix: "hex" }, {
        viewport: { startSample: 1360, endSample: 1580 },
      }),
    });
    const deepClassic = drawingOf(view.waveform);
    expect(deepClassic).toContain("D0 0x41");
    // Logical bit levels & dynamic stuff marker ('s') rendered at deep zoom
    expect(deepClassic).toMatch(/fillText\("(s[01]|S)"/);
    expect(deepClassic).toMatch(/fillText\("[01]"/);

    // 4) Deep bit zoom on FD ISO frame across BRS/DLC/D0 (BRS full label + N/D phase switch)
    await view.update({
      tab: makeCanTab([fd], {}, {
        viewport: { startSample: 3480, endSample: 3640 },
      }),
    });
    const deepFdBrs = drawingOf(view.waveform);
    expect(deepFdBrs).toContain("BRS");
    expect(deepFdBrs).toContain("DLC 2");

    // And across SBC/CRC (fixed stuff 'f' markers + CRC-17 band)
    await view.update({
      tab: makeCanTab([fd], {}, {
        viewport: { startSample: 3650, endSample: 3790 },
      }),
    });
    const deepFdCrc = drawingOf(view.waveform);
    expect(deepFdCrc).toContain("CRC 0x1A2B3");
    expect(deepFdCrc).toMatch(/fillText\("(f[01]|F)"/);

    // 5) Error sample marker and recovered stuff marker render cleanly in light theme too
    await view.update({
      theme: "light",
      tab: makeCanTab([canRecoveredFrame(), stuffErr], {}, {
        viewport: { startSample: 6220, endSample: 6350 },
      }),
    });
    const errDrawing = drawingOf(view.waveform);
    expect(errDrawing).toContain("D0");
  });
});

// ---------------------------------------------------------------------------
// 4. CAN Frame Inspector: summary, CRC pair, validation, click-to-jump, recovery, omission, raw JSON
// ---------------------------------------------------------------------------

describe("CAN Frame Inspector in BottomWorkbench", () => {
  function mountWorkbench(frames: DecodedFrame[], selectedFrameId: string, radix: "hex" | "dec" | "bin" | "ascii" = "hex") {
    const onJumpToSample = vi.fn();
    const onSelectFrame = vi.fn();
    const tab = makeCanTab(frames, { radix });
    const utils = render(
      <BottomWorkbench
        tab={tab}
        theme="dark"
        activeTab="frames"
        dock="bottom"
        height={320}
        selectedFrameId={selectedFrameId}
        activeJsAnalyzerId={null}
        autoRunJs={true}
        onSelectTab={() => {}}
        onChangeDock={() => {}}
        onPopOutJsStudio={() => {}}
        onClose={() => {}}
        onResizeHeight={() => {}}
        onSelectFrame={onSelectFrame}
        onSelectJsAnalyzer={() => {}}
        onUpdateJsSource={() => {}}
        onRunJsAnalyzer={() => {}}
        onToggleAutoRunJs={() => {}}
        onLoadJsTemplate={() => {}}
        onOpenWatchJsFile={() => {}}
        onUnwatchJsFile={() => {}}
        onSaveJsFile={() => {}}
        onJumpToSample={onJumpToSample}
        onNotify={() => {}}
      />
    );
    return { ...utils, onJumpToSample, onSelectFrame };
  }

  it("shows structured summary, CRC pair, ISO FD validation, click-to-jump fields, and collapsed raw JSON", () => {
    const fd = canFdIsoBitsFrame();
    const { onJumpToSample } = mountWorkbench([fd], fd.id, "dec");
    const pane = screen.getByLabelText("Selected frame details");

    // Badges & variant
    expect(pane.textContent).toContain("CAN FD");
    expect(pane.textContent).toContain("Ext 29b");
    expect(pane.textContent).toContain("BRS");
    expect(pane.textContent).toContain("ESI");
    expect(pane.textContent).toContain("Long ACK");

    // CRC-17 pair & ISO SBC/Parity/Fixed-stuff validation
    expect(pane.textContent).toContain("CRC-17");
    expect(pane.textContent).toContain("0x1A2B3");
    expect(pane.textContent).toContain("SBC");
    expect(pane.textContent).toContain("Parity");
    expect(pane.textContent).toContain("Fixed Stuff");

    // Payload respects analyzer radix (dec: 222 173)
    expect(pane.textContent).toContain("222 173");

    // Raw JSON is collapsed by default (<details> without open)
    const rawDetails = pane.querySelector("details.can-raw-json") as HTMLDetailsElement | null;
    expect(rawDetails).not.toBeNull();
    expect(rawDetails!.open).toBe(false);

    // Clicking a field row jumps to that field's span
    const brsBtn = within(pane).getByRole("button", { name: /Jump to field BRS/i });
    fireEvent.click(brsBtn);
    expect(onJumpToSample).toHaveBeenCalledTimes(1);
    const [jumpSample, jumpSpan] = onJumpToSample.mock.calls[0];
    expect(jumpSample).toBeGreaterThanOrEqual(3500);
    expect(jumpSample).toBeLessThanOrEqual(3515);
    expect(jumpSpan).toBeGreaterThanOrEqual(80);
  });

  it("shows CRC mismatch pair and jumps to CRC field span when error_sample is omitted", () => {
    const crcErr = canCrcErrorFrame();
    const { onJumpToSample } = mountWorkbench([crcErr], crcErr.id);
    const pane = screen.getByLabelText("Selected frame details");

    expect(pane.textContent).toContain("0x1234");
    expect(pane.textContent).toContain("0x5678");
    expect(pane.textContent).toContain("MISMATCH");

    const issueBtn = within(pane).getByRole("button", { name: /CRC mismatch/i });
    fireEvent.click(issueBtn);
    expect(onJumpToSample).toHaveBeenCalledTimes(1);
    expect(onJumpToSample.mock.calls[0][0]).toBe(5690); // midpoint of [5540, 5840)
  });

  it("jumps directly to exact error_sample on stuff error issue click", () => {
    const stuffErr = canStuffErrorFrame();
    const { onJumpToSample } = mountWorkbench([stuffErr], stuffErr.id);
    const pane = screen.getByLabelText("Selected frame details");

    const issueBtn = within(pane).getByRole("button", { name: /6 consecutive dominant bits/i });
    fireEvent.click(issueBtn);
    expect(onJumpToSample).toHaveBeenCalledTimes(1);
    expect(onJumpToSample.mock.calls[0][0]).toBe(6295);
  });

  it("renders adaptive recovery banner with original_error, non-ISO FD variant, truncated state, and trace omission notice", () => {
    const recovered = canRecoveredFrame();
    const nonIso = canFdNonIsoFrame();
    const truncated = canTruncatedFrame();
    const omitted = canOmittedTraceFrame();

    // Recovery state
    const r1 = mountWorkbench([recovered], recovered.id);
    const p1 = screen.getByLabelText("Selected frame details");
    expect(p1.textContent).toContain("Adaptive Recovery");
    expect(p1.textContent).toContain("stuff error at sample 1415");
    r1.unmount();

    // Non-ISO FD variant
    const r2 = mountWorkbench([nonIso], nonIso.id);
    const p2 = screen.getByLabelText("Selected frame details");
    expect(p2.textContent).toContain("Non-ISO");
    expect(p2.textContent).toContain("0x0BCDE");
    r2.unmount();

    // Truncated frame warning
    const r3 = mountWorkbench([truncated], truncated.id);
    const p3 = screen.getByLabelText("Selected frame details");
    expect(p3.textContent).toContain("Truncated");
    expect(p3.textContent).toContain("Capture ended before frame completed");
    r3.unmount();

    // Trace omission state
    const r4 = mountWorkbench([omitted], omitted.id);
    const p4 = screen.getByLabelText("Selected frame details");
    expect(p4.textContent).toMatch(/trace omitted/i);
    expect(p4.textContent).toContain("512");
    r4.unmount();
  });
});
