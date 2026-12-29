// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { RightInspector } from "../components/RightInspector";
import { BottomWorkbench } from "../components/BottomWorkbench";
import { UartFrameInspector } from "../components/UartFrameInspector";
import { WaveformViewport } from "../components/WaveformViewport";
import { buildRows } from "../components/waveform/rows";
import { pickDefaultDecoderChannels, getDefaultDecoderOptions } from "../utils/decoderConfig";
import { serializeSearchableFrameFields } from "../utils/canTrace";
import { uartBits, uartSettings } from "../utils/uartTrace";
import { buildCliCommand } from "../utils/cliCommand";
import { makeFrame, makeChannel, makeNative, makeTab } from "./helpers/fixtures";
import { installDomStubs } from "./helpers/domStubs";
import { fakeBackend } from "./helpers/fakeTauri";
import { drawingOf, installRecordingCanvas, installWaveformBackend, mountViewport } from "./helpers/waveformHarness";

vi.mock("@tauri-apps/api/core", async () => (await import("./helpers/fakeTauri")).coreModule);
vi.mock("@tauri-apps/api/event", async () => (await import("./helpers/fakeTauri")).eventModule);
vi.mock("@tauri-apps/api/webview", async () => (await import("./helpers/fakeTauri")).webviewModule);

beforeEach(() => {
  installDomStubs();
  installRecordingCanvas();
  installWaveformBackend();
});
afterEach(() => { cleanup(); fakeBackend.reset(); });

const bits = ["Start", "D0", "D1", "D2", "D3", "D4", "Parity", "Stop"].map((name, i) => ({
  name, sample: 110 + 20 * i, start_sample: 100 + i * 20, end_sample: 120 + i * 20,
  value: i % 2, ...(i === 6 ? { issue: "Parity mismatch", expected: 1 } : {}),
}));
const frame = { ...makeFrame("u", 1), startSample: 100, endSample: 260, protocol: "UART", row: 1,
  frameType: "parity_error", severity: "error" as const,
  fields: { value: 21, direction: "TX", uart_trace: { bits }, parity_expected: 1, parity_received: 0 } };
const analyzer = makeNative("u", "uart", { channels: { rx: 0, tx: 1 }, frames: [frame],
  options: { ...getDefaultDecoderOptions("uart"), parity: "mark", data_bits: 5, detail: "bits" } });
const tab = makeTab({ analyzers: [analyzer], viewport: { startSample: 90, endSample: 270 } });

it("only maps a labelled second wire and produces a reproducible CLI command", () => {
  expect(pickDefaultDecoderChannels("uart", [makeChannel(0), makeChannel(1)])).toEqual({ rx: 0 });
  expect(pickDefaultDecoderChannels("uart", [makeChannel(0, { name: "TX" }), makeChannel(1, { name: "RX" })]))
    .toEqual({ rx: 1, tx: 0 });
  expect(buildCliCommand(tab)).toContain("--channel rx=0 --channel tx=1");
  expect(buildCliCommand(tab)).toContain("--option detail=bits");
});

it("keeps the TX row stable while zooming from byte summaries to sampled bits", async () => {
  const rows = buildRows(tab, "", false).filter(r => r.kind === "decoder");
  expect(rows.map(r => r.label)).toEqual(["u RX", "u TX"]);
  expect(rows.map(r => r.height)).toEqual([48, 48]);
  const close = await mountViewport(WaveformViewport, { tab });
  expect(drawingOf(close.waveform)).toContain("D0 1");
  expect(drawingOf(close.waveform)).toContain("Parity");
  cleanup();
  const far = await mountViewport(WaveformViewport, { tab: { ...tab, viewport: { startSample: 0, endSample: 4000 } } });
  expect(drawingOf(far.waveform)).not.toContain("D0 1");
});

it("jumps to the failing sample at word scale and rejects invalid trace coordinates", () => {
  const jump = vi.fn();
  render(<UartFrameInspector frame={frame} sampleRate={1e6} onJumpToSample={jump} />);
  fireEvent.click(screen.getByRole("button", { name: /Parity mismatch/ }));
  expect(jump).toHaveBeenCalledWith(230, 200);
  expect(serializeSearchableFrameFields(frame.fields)).not.toContain("uart_trace");
  expect(uartBits({ ...frame, fields: { uart_trace: { bits: [{ ...bits[0], sample: 120 }] } } })).toEqual([]);
});

it("keeps RX and TX text independent even for simultaneous events", () => {
  const frames = [0, 1].map(row => ({ ...frame, id: "f" + row, row, frameType: "data",
    severity: "normal" as const, fields: { value: 65 + row } }));
  const tab = makeTab({ analyzers: [{ ...analyzer, frames }] });
  const { container } = render(
      <BottomWorkbench
        tab={tab}
        theme="dark"
        activeTab="terminal"
        dock="bottom"
        height={280}
        selectedFrameId={null}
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
  const terminal = container.querySelector(".uart-terminal")!;
  expect(terminal.textContent).toMatch(/A$/);
  fireEvent.change(screen.getByLabelText("UART stream"), { target: { value: "u-tx" } });
  expect(terminal.textContent).toMatch(/B$/);
});

it("samples the browser demo at a manual baud and never silently substitutes a rate for auto baud", async () => {
  const { createDemoCapture, runSyntheticNativeDecoder } = await import("../backend/browserFallback");
  const id = "uart-detail-preview";
  createDemoCapture(id, 8, 1_000_000, 40_000);
  const run = (options: Record<string, unknown>) => runSyntheticNativeDecoder(id, "u", "uart", { rx: 0 }, options);
  const frames = run({ detail: "bits", baud: 115200 }).frames;
  expect(uartBits(frames[0])).toHaveLength(10);
  expect(frames[0].fields.value).toBe(72);
  expect(() => runSyntheticNativeDecoder(id, "u", "uart", {}, { baud: 115200 })).toThrow(/RX/i);
  expect(() => run({ sample_point: 50.5 })).toThrow(/timing/);
  expect(() => run({ auto_baud: true })).toThrow(/desktop app/);
});

it.each([
  "TX", "UART_TX", "UART_TXD", "Serial TX", "TXD", "SerialTX", "UART1TX", "UARTTX", "uartTxd",
  "USART1TX", "TXUART",
])("prefers a lone %s over unrelated activity", name => {
  const other = makeChannel(0, { name: "D0", edgeCount: 100 });
  const tx = makeChannel(2, { name });
  expect(pickDefaultDecoderChannels("uart", [other, makeChannel(1), tx])).toEqual({ rx: 2 });
  const rx = makeChannel(1, { name: name.replace(/tx/i, "RX") });
  expect(pickDefaultDecoderChannels("uart", [other, tx, rx]))
    .toEqual({ rx: 1, tx: 2 });
});

it("flags ambiguous auto baud in the analyzer and the frame inspector", () => {
  const word = { ...frame, fields: { ...frame.fields, baud: 25000, baud_confidence: 0.5, baud_ambiguous: true } };
  const auto = { ...analyzer, options: { auto_baud: true }, frames: [word] };
  expect(uartSettings(auto)).toContain("Auto 25000 ?");
  render(<UartFrameInspector frame={word} sampleRate={1e6} onJumpToSample={vi.fn()} />);
  expect(screen.getByText(/Ambiguous baud rate/)).toBeTruthy();
});

it("prioritizes UART direction labels and excludes control and other bus pins", () => {
  const pick = (...names: string[]) => pickDefaultDecoderChannels("uart",
    names.map((name, i) => makeChannel(i, { name, edgeCount: 100 })));
  expect(pick("USART1_CLK", "UART_EN", "Serial", "USART1RX", "CAN_TX", "USART1TX"))
    .toEqual({ rx: 3, tx: 5 });
  expect(pick("CAN_RX", "TX_CLK", "UART_RX", "ETH_TX", "TX_EN")).toEqual({ rx: 2 });
  expect(pick("UART_RTS#", "UART_CTS#", "D2")).toEqual({ rx: 2 });
  expect(pick("UART_EN", "USART1_CLK", "D2")).toEqual({ rx: 2 });
  expect(pick("D0", "Serial", "CAN_TX")).toEqual({ rx: 1 });
  expect(pick("UART_EN", "UART_TX")).toEqual({ rx: 1 });
  expect(pick("UART2TX", "UART1RX")).toEqual({ rx: 1 });
  expect(pick("UART2TX", "UART1RX", "UART1TX")).toEqual({ rx: 1, tx: 2 });
  expect(pick("CAN_TX", "UART_EN")).toEqual({});
  expect(pick("CAN_TX", "TX_EN", "UART_RX", "TXD")).toEqual({ rx: 2, tx: 3 });
});

it("renders word timing, idle gap, turnaround, narrow pulses and missing cells", () => {
  const fields = { measured_baud: 50000, baud_error_pct: -2, gap_samples: 25, turnaround_samples: 12,
    drift_samples: 1.25, jitter_samples: 0.5, narrow_pulses: 2, missing: "D5" };
  render(<UartFrameInspector frame={{ ...frame, fields }} sampleRate={1e6} onJumpToSample={vi.fn()} />);
  for (const [label, text] of [["Word estimate", "50000 baud (-2%)"], ["Idle gap", "25.0 µs"],
    ["Direction change", "12.0 µs"], ["Narrow pulses", "2"], ["End drift", "1.25 samples"],
    ["Peak jitter", "0.5 samples"]]) {
    expect(screen.getByText(label).nextElementSibling?.textContent).toBe(text);
  }
  expect(screen.getByText("Capture ended before D5")).toBeTruthy();
});

it("keeps browser UART stops and partial starts consistent with native decoding", async () => {
  const { createDemoCapture, runSyntheticNativeDecoder, closeSyntheticSession } = await import("../backend/browserFallback");
  const id = "uart-overlap";
  const cap = createDemoCapture(id, 8, 1_000_000, 40_000);
  const run = (end: number, start: number, point = 50, detail = "bits") => {
    cap.sampleCount = end;
    cap.planes[0].fill(0xffffffff);
    cap.edges[0] = [];
    for (const word of [100, start]) {
      for (let at = word; at < Math.min(end, word + 200); at += 20) {
        const level = (at - word) % 40 === 0 ? 0 : 1;
        cap.edges[0].push({ sample: at, level });
        if (level === 0) for (let i = at; i < at + 20; i++) cap.planes[0][i >>> 5] &= ~(1 << (i & 31));
      }
    }
    return runSyntheticNativeDecoder(id, "u", "uart", { rx: 0 }, { baud: 50000, detail, sample_point: point }).frames;
  };
  for (const end of [410, 550]) {
    const rows = run(end, 296);
    expect(rows[0].endSample).toBe(296);
    expect(uartBits(rows[0]).at(-1)?.end_sample).toBe(296);
    expect(rows[1].startSample).toBe(296);
    expect(rows[1].frameType).toBe(end === 410 ? "truncated_frame" : "data");
    expect(run(end, 296, 50, "summary")[0].endSample).toBe(296);
  }
  expect(run(300, 294, 20)).toHaveLength(1);
  expect(run(300, 294)).toHaveLength(1);
  const cut = run(325, 320);
  expect(cut[1].frameType).toBe("truncated_frame");
  expect(cut[1].fields.missing).toBe("Start");
  expect(cut[1].fields.uart_trace).toBeUndefined();
  closeSyntheticSession(id);
});

it("rejects fractional UART sample points before sending an update", () => {
  const onUpdateAnalyzerConfig = vi.fn();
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
      newlyAddedAnalyzerId="u"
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

  const input = screen.getByLabelText("Sample point (%)") as HTMLInputElement;
  fireEvent.change(input, { target: { value: "50.5" } });
  fireEvent.blur(input);
  expect(onUpdateAnalyzerConfig).not.toHaveBeenCalled();
  expect(input.value).toBe("50");
  fireEvent.blur(input, { target: { value: "65" } });
  expect(onUpdateAnalyzerConfig).toHaveBeenCalledWith("u", analyzer.channels, expect.objectContaining({ sample_point: 65 }));
});
