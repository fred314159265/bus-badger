// @vitest-environment jsdom
import { it, expect, vi } from "vitest";
import { render, fireEvent } from "@testing-library/react";
import { createDemoCapture, runSyntheticNativeDecoder } from "../backend/browserFallback";
import { buildRows } from "../components/waveform/rows";
import { fitSpiLabel, formatFrameByRadix } from "../components/waveform/frameLabels";
import { serializeSearchableFrameFields } from "../utils/canTrace";
import { makeFrame, makeNative, makeTab } from "./helpers/fixtures";

it("keeps bit height on the data lane only and maps SPI transactions independently", () => {
  const a = makeNative("SPI0", "spi", { channels: { clk: 1, mosi: 2, miso: 3, cs: 4 },
    options: { detail: "bits" }, rowLabels: ["SPI0 MOSI", "SPI0 MISO"] });
  const rows = buildRows(makeTab({ channels: [], analyzers: [a] }), "", false);
  expect(rows.map(r => r.height)).toEqual([48, 25]);
  expect(rows[1]).toMatchObject({ label: "SPI0 Transactions" });
  const i = makeNative("Bus", "i2c", { options: { detail: "bits", transactions: true } });
  expect(buildRows(makeTab({ channels: [], analyzers: [i] }), "", false).map(r => r.height)).toEqual([48, 25]);
});

it("retains both values and wire width across radix changes", () => {
  const f = { ...makeFrame("spi", 0), protocol: "SPI", frameType: "transfer", fields: { mosi: 257, miso: 1, word_size: 9 } };
  expect(formatFrameByRadix(f, "hex")).toBe("MOSI 0x101  MISO 0x001");
  expect(formatFrameByRadix(f, "bin")).toContain("MISO 000000001");
});

it("indexes clocked issues without indexing every trace sample", () => {
  const text = serializeSearchableFrameFields({clock_trace: { bits: [{sample: 12345}], pulses: [{sample: 23456, level: 0}] }, issues: [{ code: "write_nack" }]});
  expect(text).toContain("write_nack");
  expect(text).not.toContain("12345");
  expect(text).not.toContain("23456");
});

it("keeps the browser demo in native wire order with duplex bits, ACK slots and grouped transactions", () => {
  createDemoCapture("clocks", 8, 4_000_000, 200_000);
  const {frames} = runSyntheticNativeDecoder("clocks", "spi", "spi", {clk:1,mosi:2,miso:3,cs:4}, {detail:"bits",bit_order:"lsb", word_size:16});
  const word = frames.find(f => f.frameType === "transfer");
  expect(word?.fields).toMatchObject({mosi:0xf9, miso:0xf7ff});
  expect((word?.fields.clock_trace as {bits:unknown[]}).bits).toHaveLength(16);
  const i = runSyntheticNativeDecoder("clocks","i","i2c",{scl:5,sda:6},{detail:"bits",transactions:true});
  expect(i.frames.filter(f=>f.frameType==="transaction")).toHaveLength(3);
  const read = i.frames.find(f=>f.frameType==="data" && f.fields.ack===false);
  expect(read?.fields.rw).toBe("read");
  expect(read?.severity).toBe("normal");
});

it("jumps to the actual flagged edge and wire bit", async () => {
  const { ClockFrameInspector } = await import("../components/ClockFrameInspector");
  const frame = { ...makeFrame("i", 1), protocol:"I2C", fields: {
    issues:[{kind:"bus",code:"write_nack",sample:14,message:"Write rejected"}],
    clock_trace:{bits:[{sample:11,name:"D7",sda:1},{sample:14,name:"NACK",sda:1}]},
  }};
  const jump=vi.fn();
  const view=render(<ClockFrameInspector frame={frame} frames={[frame]} sampleRate={1e6} onJumpToSample={jump}/>);
  fireEvent.click(view.getByRole("button", {name:/Write rejected/}));
  expect(jump.mock.calls[0][0]).toBe(14);
  fireEvent.click(view.getByText("D7"));
  expect(jump.mock.calls[1][0]).toBe(11);
});

it("never silently ignores desktop-only limits or PEC in preview", () => {
  createDemoCapture("clock-preview", 8, 1_000_000, 40_000);
  expect(() => runSyntheticNativeDecoder("clock-preview","i","i2c",{scl:5,sda:6},{pec:true})).toThrow(/desktop/i);
  expect(() => runSyntheticNativeDecoder("clock-preview","s","spi",{clk:1,mosi:2},{min_setup_ns:200})).toThrow(/desktop/i);
});

it("makes capture uncertainty visible without a fault badge", async () => {
  const { BottomWorkbench } = await import("../components/BottomWorkbench");
  const { installDomStubs } = await import("./helpers/domStubs");
  installDomStubs();
  const frame={...makeFrame("s",1),protocol:"SPI",frameType:"transfer",severity:"info" as const,fields:{mosi:1,issues:[{code:"coincident_data",kind:"capture",sample:12,message:"Edge order unresolved"}]}};
  const tab = makeTab({analyzers:[makeNative("s","spi",{frames:[frame]})]});
  const noop=()=>{};
  const {container}=render(<BottomWorkbench tab={tab} theme="dark" activeTab="frames" dock="bottom" height={280}
    selectedFrameId={null} activeJsAnalyzerId={null} autoRunJs={true} onSelectTab={noop}
    onChangeDock={noop} onPopOutJsStudio={noop} onClose={noop} onResizeHeight={noop}
    onSelectFrame={noop} onSelectJsAnalyzer={noop} onUpdateJsSource={noop} onRunJsAnalyzer={noop}
    onToggleAutoRunJs={noop} onLoadJsTemplate={noop} onOpenWatchJsFile={noop} onUnwatchJsFile={noop}
    onSaveJsFile={noop} onJumpToSample={noop} onNotify={noop} />);
  expect(container.querySelector(".sev-badge")?.textContent).toBe("INFO");
});

it("draws duplex values at the sampling edges and flags the exact timing violation", async () => {
  const { installDomStubs } = await import("./helpers/domStubs");
  const { installRecordingCanvas, installWaveformBackend, mountViewport, drawingCallsOf, drawingOf } =
    await import("./helpers/waveformHarness");
  const { WaveformViewport } = await import("../components/WaveformViewport");
  const { cleanup } = await import("@testing-library/react");
  const { fakeBackend } = await import("./helpers/fakeTauri");
  installDomStubs();
  installRecordingCanvas();
  installWaveformBackend();
  const bits = [110, 130, 150, 170].map((sample, i) => ({
    sample, name: "D" + (3 - i), mosi: i % 2, miso: 1 - i % 2,
  }));
  const frame = {
    ...makeFrame("s", 1), startSample: 110, endSample: 171, row: 0, protocol: "SPI",
    frameType: "transfer", severity: "warning" as const,
    fields: { mosi: 5, miso: 10, word_size: 4, clock_trace: { bits },
      issues: [{ code: "setup_short", kind: "timing", sample: 150, message: "Setup too short" }] },
  };
  const analyzer = makeNative("s", "spi", {
    channels: { clk: 0, mosi: 1, miso: 2 }, options: { detail: "bits" }, frames: [frame],
  });
  const tab = makeTab({ analyzers: [analyzer], viewport: { startSample: 100, endSample: 200 } });
  try {
    const { waveform } = await mountViewport(WaveformViewport, { tab });
    expect(drawingOf(waveform)).toContain("0/1");
    expect(drawingOf(waveform)).toContain("1/0");
    // A hover anywhere on the word reports the precise sample, without an arrow or tick.
    const row = buildRows(tab, "", false).find(r => r.kind === "decoder")!;
    const calls = drawingCallsOf(waveform);
    expect(calls).not.toContain(`moveTo(236,${row.y + 2})`);
    expect(calls).not.toContain(`lineTo(240,${row.y + 7})`);
    expect(calls).not.toContain(`fillRect(239,${row.y + 2.5},2,6)`);
    fireEvent.mouseMove(waveform, { clientX: 86, clientY: row.y + 12 });
    const tooltip = document.querySelector('[role="tooltip"]');
    expect(tooltip?.textContent).toContain("Setup too short");
    expect(tooltip?.textContent).toContain("Sample 150");
    fireEvent.scroll(waveform.closest(".tracks-scroll-area")!);
    expect(document.querySelector('[role="tooltip"]')).toBeNull();
    fireEvent.mouseMove(waveform, { clientX: 420, clientY: row.y + 12 });
    expect(document.querySelector('[role="tooltip"]')).toBeNull();
    cleanup();
    const info = { ...frame, startSample: 522, endSample: 552, severity: "info" as const,
      fields: { mosi: 0, miso: 0xcc, word_size: 8, issues: [
        { code: "single_sample_clock", kind: "capture", sample: 531, message: "2 one-sample clock pulses" },
      ], clock_trace: { pulses: [{sample: 531, level: 1}, {sample: 535, level: 1}] } } };
    const capture = { ...tab, analyzers: [{ ...analyzer, frames: [info] }],
      viewport: { startSample: 471, endSample: 591 } };
    const detail = await mountViewport(WaveformViewport, { tab: capture });
    fireEvent.mouseMove(detail.waveform, { clientX: 300, clientY: row.y + 12 });
    expect(detail.getByRole("tooltip").textContent).toContain("Samples 531, 535");
    expect(detail.getByRole("tooltip").textContent).toContain("2 one-sample clock pulses");
    await detail.update({ tab: { ...capture, viewport: { startSample: 0, endSample: 1468 } } });
    expect(detail.queryByRole("tooltip")).toBeNull();
    fireEvent.mouseMove(detail.waveform, { clientX: 174, clientY: row.y + 23 });
    expect(detail.getByRole("tooltip").textContent).toContain("Samples 531, 535");
    cleanup();
    const far = await mountViewport(WaveformViewport, {
      tab: { ...tab, viewport: { startSample: 0, endSample: 4000 } },
    });
    expect(drawingOf(far.waveform)).not.toContain("0/1");
    cleanup();
    const i2c = makeNative("i", "i2c", { channels: {scl: 0, sda: 1}, options: {detail:"bits"}, frames: [{
      ...frame, analyzerId: "i", protocol:"I2C", frameType:"data", startSample: 100, endSample: 130,
      fields:{value: 3, ack:true, clock_trace:{bits: Array.from({length:9}, (_,i) => ({
        sample:100 + i * 3, name:"D"+i, sda:0,
      }))}},
    }] });
    const small = await mountViewport(WaveformViewport, { tab: {
      ...tab, analyzers:[i2c], viewport:{startSample:0,endSample:480},
    } });
    expect(drawingCallsOf(small.waveform)).toContain(`lineTo(130,${row.y + 23.5})`);
    cleanup();
    const word = { ...frame, endSample: 139, fields: {
      mosi: 0xfb, miso: 0x0d, word_size: 8,
      clock_trace: { bits: Array.from({length: 8}, (_, i) => ({
        name: "D" + (7 - i), sample: 110 + 4*i, mosi: 1, miso: 0,
      })) },
      issues: [{ code: "setup_short", kind: "timing", sample: 122, message: "Setup too short" }],
    }};
    for (const span of [800, 320]) {
      const overview = await mountViewport(WaveformViewport, { tab: {
        ...tab, analyzers: [{ ...analyzer, frames: [word] }], viewport: { startSample: 0, endSample: span },
      } });
      const calls = drawingCallsOf(overview.waveform);
      const labels = calls.filter(c => c.startsWith("fillText("));
      const values = span === 800 ? ["FB", "0D"] : ["FB/0D"];
      for (const text of values) expect(labels.some(c => c.startsWith('fillText("' + text + '",'))).toBe(true);
      expect(labels.join("")).not.toContain("MOSI…");
      const x = Math.round(122 * 480 / span);
      fireEvent.mouseMove(overview.waveform, { clientX: x, clientY: row.y + (span === 800 ? 5 : 11) });
      expect(overview.getByRole("tooltip").textContent).toContain("Setup too short");
      fireEvent.mouseLeave(overview.waveform.parentElement!);
      expect(overview.queryByRole("tooltip")).toBeNull();
      cleanup();
    }
  } finally {
    cleanup();
    fakeBackend.reset();
  }
});

it("keeps complete SPI values and useful CS labels as the view narrows", () => {
  const frame = { ...makeFrame("spi", 0), protocol: "SPI", frameType: "transfer",
    fields: { mosi: 0xfb, miso: 0x0d, word_size: 8 } };
  const width = (n: number) => (text: string) => text.length <= n;
  expect(fitSpiLabel(frame, "hex", width(30), false)).toEqual(["MOSI 0xFB  MISO 0x0D"]);
  expect(fitSpiLabel(frame, "hex", width(5), true)).toEqual(["FB/0D"]);
  expect(fitSpiLabel(frame, "hex", width(2), true)).toEqual(["FB", "0D"]);
  expect(fitSpiLabel(frame, "hex", width(2), false)).toEqual([]);
  expect(fitSpiLabel(frame, "bin", width(5), true)).toEqual([]);
  expect(fitSpiLabel({ ...frame, fields: { miso: 13 } }, "hex", width(2), true)).toEqual(["0D"]);
  const tx = { ...frame, frameType: "transaction", label: "CS#2 (11 words)",
    fields: { transaction: 2, mosi_words: Array(11).fill(0) } };
  expect(fitSpiLabel(tx, "hex", width(8), false)).toEqual(["#2 · 11w"]);
  expect(fitSpiLabel(tx, "hex", width(3), false)).toEqual(["#2"]);
  const partial = { ...frame, frameType: "incomplete_word", label: "Incomplete word: 5 bits of 8 at CS deassert",
    fields: { bits: 5, word_size: 8 } };
  expect(fitSpiLabel(partial, "hex", width(4), false)).toEqual(["5/8b"]);
});

it("navigates each short clock pulse and explains both clipped ends once", async () => {
  const { ClockFrameInspector } = await import("../components/ClockFrameInspector");
  const frame = { ...makeFrame("s", 1), protocol: "SPI", frameType: "partial_capture",
    startSample: 522, endSample: 546, fields: { alignment_unknown: true, issues: [
      { kind: "capture", code: "alignment_unknown", sample: 521, message: "Word alignment unknown" },
      { kind: "capture", code: "range_end", sample: 545, message: "Range ends before word is complete" },
      { kind: "capture", code: "single_sample_clock", sample: 531, message: "2 one-sample clock pulses" },
    ], clock_trace: { pulses: [{ sample: 531, level: 1 }, { sample: 535, level: 1 }] } } };
  const jump = vi.fn();
  const view = render(<ClockFrameInspector frame={frame} frames={[frame]} sampleRate={16e6} onJumpToSample={jump}/>);
  expect(view.queryByText(/Verify word alignment/i, { selector: "span" })).toBeNull();
  expect(view.getByRole("button", {name: /Word alignment unknown/})).toBeTruthy();
  fireEvent.click(view.getByRole("button", {name: /Range ends/}));
  fireEvent.click(view.getByRole("button", {name: /high @531/i}));
  fireEvent.click(view.getByRole("button", {name: /high @535/i}));
  expect(jump.mock.calls.map(([sample]) => sample)).toEqual([545, 531, 535]);
});

it("inspects the final SWD edge and jumps back to the originating AP read", async () => {
  const { ClockFrameInspector } = await import("../components/ClockFrameInspector");
  const frame = { ...makeFrame("s", 1), protocol:"SWD", startSample:100, endSample:410, fields:{
    read_source:{apsel:2, ap_address:252, sample:35}, parity_sample:420, parity:1,
    clock_trace:{bits:[{sample:410,name:"D31",value:1}]},
  }};
  const jump = vi.fn();
  const view = render(<ClockFrameInspector frame={frame} frames={[frame]} sampleRate={1e6} onJumpToSample={jump}/>);
  fireEvent.click(view.getByText("D31"));
  fireEvent.click(view.getByText(/Posted read from AP2 0xFC/));
  fireEvent.click(view.getByText(/Parity bit 1/));
  expect(jump.mock.calls.map(call => call[0])).toEqual([410,35,420]);
  view.unmount();
});

it("keeps 1-Wire CRC errors in every radix and shows the measured low time", async () => {
  const { ClockFrameInspector } = await import("../components/ClockFrameInspector");
  const frame = { ...makeFrame("ow", 1), protocol:"ONEWIRE", frameType:"data", startSample:10, endSample:26,
    fields:{rom:"28-01-02-03-04-05-06-9F", value:159, crc_received:159, crc_expected:158, crc_ok:false,
      clock_trace:{bits:[{sample:25,name:"D0",value:1,low_samples:6}]}} };
  expect(formatFrameByRadix(frame, "dec")).toBe("CRC ERR 159");
  const view=render(<ClockFrameInspector frame={frame} frames={[frame]} sampleRate={1e6} onJumpToSample={vi.fn()}/>);
  expect(view.getByText(/0x9F · expected 0x9E/)).toBeTruthy();
  expect(view.getByText(/1 · low 6/)).toBeTruthy();
  view.unmount();
});
