// @vitest-environment jsdom
import { act, cleanup, fireEvent, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createDemoCapture } from "../backend/browserFallback";
import { WaveformViewport } from "../components/WaveformViewport";
import { installDomStubs } from "./helpers/domStubs";
import { fakeBackend, setTauriRuntime } from "./helpers/fakeTauri";
import {
  at,
  busyTab,
  drag,
  drawingOf,
  installRecordingCanvas,
  installWaveformBackend,
  mountViewport,
  SCENARIOS,
} from "./helpers/waveformHarness";

vi.mock("@tauri-apps/api/core", async () => (await import("./helpers/fakeTauri")).coreModule);
vi.mock("@tauri-apps/api/event", async () => (await import("./helpers/fakeTauri")).eventModule);
vi.mock("@tauri-apps/api/webview", async () => (await import("./helpers/fakeTauri")).webviewModule);

/*
 * The canvas is 480 px wide and shows samples 1,000 to 2,000, so x = (sample - 1000) * 0.48.
 * Rows from the top: group 0, SCL 22, SDA 60, I2C 98, TMP102 123, IRQ 148 to 186.
 */
const x = (sample: number) => (sample - 1_000) * 0.48;
const SCL = 40;
const SDA = 80;
const I2C = 110;
const IRQ = 170;

const mount = (props: Parameters<typeof mountViewport>[1] = {}) =>
  mountViewport(WaveformViewport, props);
const host = () => screen.getByRole("application");
const rulerWrap = (view: { container: HTMLElement }) =>
  view.container.querySelector(".ruler-canvas-wrap")!;
const settle = () => act(async () => {});

beforeEach(() => {
  installDomStubs();
  installRecordingCanvas();
  installWaveformBackend();
});

afterEach(() => {
  cleanup();
  fakeBackend.reset();
  document.body.style.cursor = "";
});

describe("waveform drawing", () => {
  for (const [name, props] of Object.entries(SCENARIOS)) {
    it(`draws the same picture: ${name}`, async () => {
      const view = await mount(props);
      expect(drawingOf(view.ruler)).toMatchSnapshot("ruler");
      expect(drawingOf(view.waveform)).toMatchSnapshot("waveform");
      // Everything on top of the canvas: labels, buttons and their positions.
      const overlays = view.container.querySelectorAll(
        ".channel-gutter > *, .ruler-gutter-head, .cursor-span-pill, .offscreen-chip, .activity-jump-btn"
      );
      expect(
        [...overlays].map((el) => `${el.className} [${el.getAttribute("style") ?? ""}] ${el.textContent}`)
      ).toMatchSnapshot("overlays");
    });
  }

  it("draws the browser demo without a backend", async () => {
    setTauriRuntime(false);
    createDemoCapture("tab-1", 8, 1_000_000, 10_000);
    const view = await mount();
    fireEvent.mouseMove(host(), at(x(1_450), SCL));
    expect(view.container.querySelector(".hover-pulse-hud")?.textContent).toMatchSnapshot("pulse");
    expect(drawingOf(view.waveform)).toMatchSnapshot("waveform");
    expect(fakeBackend.calls).toEqual([]);
  });

  for (const [level, sample] of [
    ["high", 1_450],
    ["low", 1_451],
  ] as const) {
    it(`measures the ${level} pulse under the pointer on the canvas`, async () => {
      const view = await mount();
      fireEvent.mouseMove(host(), at(x(sample) + 0.01, SDA));
      await settle();
      expect(drawingOf(view.waveform)).toMatchSnapshot();
    });
  }

  it("redraws when the capture, the theme or the view changes", async () => {
    const view = await mount();
    const first = drawingOf(view.waveform);
    await view.update({ tab: busyTab({ viewport: { startSample: 1_200, endSample: 1_700 } }) });
    const zoomed = drawingOf(view.waveform);
    expect(zoomed).not.toBe(first);
    await view.update({ theme: "light" });
    expect(drawingOf(view.waveform)).not.toBe(zoomed);
    await view.update({ tab: busyTab(), theme: "dark" });
    expect(drawingOf(view.waveform)).toBe(first);
  });
});

describe("waveform loading", () => {
  const binRequests = () => fakeBackend.callsTo("query_waveform_bins_batch");

  it("loads visible channels once and reuses them for small pans", async () => {
    const view = await mount();
    expect(binRequests()).toHaveLength(1);
    expect(binRequests()[0].args).toMatchObject({ sessionId: "tab-1", channels: [0, 1, 2] });

    await view.update({ tab: busyTab({ viewport: { startSample: 1_050, endSample: 2_050 } }) });
    expect(binRequests()).toHaveLength(1);
    await view.update({ tab: busyTab({ viewport: { startSample: 7_000, endSample: 8_000 } }) });
    expect(binRequests()).toHaveLength(2);
  });

  it("loads again when a new capture replaces the data", async () => {
    const view = await mount();
    const activityRequests = () => fakeBackend.callsTo("query_channel_activity").length;
    const tab = busyTab();
    await view.update({ tab });
    const before = activityRequests();
    // Nothing but the revision tells the two captures apart.
    await view.update({ tab: { ...tab, dataRevision: 1 } });
    expect(binRequests()).toHaveLength(2);
    expect(activityRequests()).toBe(before + 1);
  });

  it("asks only for the newest view while a request is running", async () => {
    let answer = (_: ArrayBuffer) => {};
    const pending = new Promise<ArrayBuffer>((resolve) => (answer = resolve));
    fakeBackend.on("query_waveform_bins_batch", () => pending);
    const view = await mount();
    for (const start of [4_000, 6_000, 8_000]) {
      await view.update({ tab: busyTab({ viewport: { startSample: start, endSample: start + 500 } }) });
    }
    expect(binRequests()).toHaveLength(1);
    installWaveformBackend();
    await act(async () => answer(new ArrayBuffer(4)));
    await settle();
    expect(binRequests()).toHaveLength(2);
    expect(binRequests()[1].args.startSample).toBeGreaterThan(7_000);
  });
});

describe("waveform pointer", () => {
  it("drags a cursor and snaps it to the nearest edge on that row", async () => {
    const view = await mount();
    await drag(host(), [x(1_300), SCL], [x(1_500), SDA]);
    expect(view.events).toEqual([["onMoveCursor", "A", 1_503, 1, "R"]]);
    expect(document.body.style.cursor).toBe("");
  });

  it("does not snap over a decoder row or with snapping off", async () => {
    const view = await mount();
    await drag(host(), [x(1_600), SCL], [x(1_500), I2C]);
    await view.update({ tab: busyTab({ snapEnabled: false }) });
    await drag(host(), [x(1_600), SCL], [x(1_550), SDA]);
    expect(view.events).toEqual([
      ["onMoveCursor", "B", 1_500],
      ["onMoveCursor", "B", 1_550],
    ]);
  });

  it("moves a marker with Shift, and pans without it", async () => {
    const view = await mount({ tab: busyTab({ snapEnabled: false }) });
    await drag(host(), [x(1_400), SCL], [x(1_450), SCL], { shiftKey: true });
    expect(view.events).toEqual([["onMoveMarker", "m1", 1_450]]);
    view.events.length = 0;
    await drag(host(), [x(1_400), SCL], [x(1_300), SCL]);
    expect(view.events[0]).toEqual(["onViewportChange", 1_100, 2_100, false]);
  });

  it("stops a pan at the start and end of the capture", async () => {
    const view = await mount({ tab: busyTab({ cursorsEnabled: false }) });
    await drag(host(), [10, SCL], [4_000, SCL]);
    await drag(host(), [470, SCL], [-9_000, SCL]);
    const pans = view.events.filter(([name]) => name === "onViewportChange");
    expect(pans).toContainEqual(["onViewportChange", 0, 1_000, false]);
    expect(pans).toContainEqual(["onViewportChange", 9_000, 10_000, false]);
  });

  it("selects decoded frames, and prefers point events", async () => {
    const view = await mount({ tab: busyTab({ cursorsEnabled: false }) });
    for (const sample of [1_150, 1_480, 1_600]) {
      fireEvent.mouseDown(host(), at(x(sample), I2C));
      fireEvent.mouseUp(host());
    }
    expect(view.events).toEqual([
      ["onSelectFrame", "i2c-addr"],
      ["onSelectFrame", "i2c-sr"],
      ["onSelectFrame", "i2c-d1"],
    ]);
  });

  it("selects the glitch under the pointer", async () => {
    const view = await mount({ tab: busyTab({ cursorsEnabled: false }) });
    fireEvent.mouseDown(host(), at(x(1_700), IRQ + 12));
    expect(view.events).toEqual([["onSelectGlitch", "g3"]]);
  });

  it("shows the pulse under the pointer and hides it again", async () => {
    const view = await mount();
    fireEvent.mouseMove(host(), at(x(1_450), SCL));
    await settle();
    expect(view.container.querySelector(".hover-pulse-hud")?.textContent).toMatchSnapshot();
    fireEvent.mouseMove(host(), at(x(1_460), SCL));
    await settle();
    expect(fakeBackend.callsTo("inspect_pulse_at")).toHaveLength(1);
    fireEvent.mouseMove(host(), at(x(1_460), I2C));
    await settle();
    expect(view.container.querySelector(".hover-pulse-hud")).toBeNull();
  });

  it("zooms and pans with the wheel", async () => {
    const view = await mount();
    fireEvent.wheel(host(), at(240, SCL, { deltaY: -100, ctrlKey: true }));
    fireEvent.wheel(host(), at(240, SCL, { deltaX: 60 }));
    expect(view.events).toMatchSnapshot();
    expect(view.events.length).toBeGreaterThan(0);
  });

  it("jumps to activity outside the view", async () => {
    const view = await mount();
    const jumps = view.container.querySelectorAll(".activity-jump-btn");
    expect(jumps.length).toBeGreaterThan(0);
    for (const jump of jumps) fireEvent.click(jump);
    expect(view.events).toMatchSnapshot();
  });

  it("passes on keyboard actions", async () => {
    const view = await mount();
    for (const key of ["ArrowLeft", "Home", "+", ",", "q"]) fireEvent.keyDown(host(), { key });
    expect(view.events).toMatchSnapshot();
  });
});

describe("decoder frame navigation", () => {
  const next = (name = "I2C0") => screen.getByRole("button", { name: `Next frame on ${name}` });
  const prev = (name = "I2C0") => screen.getByRole("button", { name: `Previous frame on ${name}` });

  it.each([["MacIntel", "Option"], ["Win32", "Alt"]])(
    "shows a short frame tooltip with platform shortcuts on %s",
    async (platform, modifier) => {
      const platformSpy = vi.spyOn(navigator, "platform", "get").mockReturnValue(platform);
      try {
        const view = await mount({ selectedFrameId: "i2c-d1" });
        expect(next().title).toBe([
          "Next frame",
          `${modifier}-click — Fit frame`,
          "Shift-click — Next warning or error",
          `Shift+${modifier}-click — Fit next warning or error`,
        ].join("\n"));
        await view.update({ selectedFrameId: "i2c-p" });
        expect(next().title).toBe("Next frame");
        expect(prev().title).toContain("Shift-click — Previous warning or error");
      } finally {
        platformSpy.mockRestore();
      }
    }
  );

  it("steps through point events, keeps an in-view selection still and skips to issues with Shift", async () => {
    const view = await mount({ selectedFrameId: "i2c-d0" });
    fireEvent.click(next());
    await view.update({ selectedFrameId: "i2c-sr" });
    fireEvent.click(prev());
    fireEvent.click(next(), { shiftKey: true });
    await view.update({ selectedFrameId: "i2c-bad" });
    fireEvent.click(next(), { shiftKey: true });
    await view.update({ selectedFrameId: "i2c-p" });
    fireEvent.click(prev(), { shiftKey: true });
    expect((next() as HTMLButtonElement).disabled).toBe(true);
    expect(view.events).toEqual([
      ["onSelectFrame", "i2c-sr"],
      ["onSelectFrame", "i2c-d0"],
      ["onSelectFrame", "i2c-bad"],
      ["onSelectFrame", "i2c-warn"],
      ["onSelectFrame", "i2c-warn"],
    ]);
  });

  it("navigates from a gap after a manual pan and preserves zoom in both directions", async () => {
    const tab = busyTab({ viewport: { startSample: 1265, endSample: 1269 } });
    const view = await mount({ tab, selectedFrameId: "i2c-warn" });
    fireEvent.click(next());
    fireEvent.click(prev());
    expect(view.events[0]).toEqual(["onSelectFrame", "i2c-d0"]);
    expect(view.events[2]).toEqual(["onSelectFrame", "i2c-addr"]);
    for (const [event, edge] of [[1, 1270], [3, 1060]]) {
      const [name, start, end, record] = view.events[event];
      expect(name).toBe("onViewportChange");
      expect(record).toBe(true);
      expect(Number(end) - Number(start)).toBeCloseTo(4);
      expect(start).toBeCloseTo(edge - 0.4);
    }
  });

  it("fits a whole frame on Alt-click, including when combined with Shift", async () => {
    const view = await mount({ selectedFrameId: "i2c-d0" });
    fireEvent.click(prev(), { altKey: true });
    fireEvent.click(next(), { altKey: true, shiftKey: true });
    expect(view.events).toEqual([
      ["onSelectFrame", "i2c-addr"], ["onViewportChange", 1020, 1300, true],
      ["onSelectFrame", "i2c-bad"], ["onViewportChange", 1670, 1790, true],
    ]);
  });

  it("can fit a frame wider than the current view", async () => {
    const tab = busyTab({ viewport: { startSample: 1060, endSample: 1100 } });
    const view = await mount({ tab, selectedFrameId: "i2c-addr" });
    fireEvent.click(next(), { altKey: true });
    expect(view.events).toEqual([
      ["onSelectFrame", "i2c-d0"], ["onViewportChange", 1230, 1510, true],
    ]);
  });

  it("fits a backward jump at the capture start even when only the zoom changes", async () => {
    const tab = busyTab({ viewport: { startSample: 0, endSample: 2000 } });
    tab.analyzers[0].frames[0].startSample = 0;
    tab.analyzers[0].frames[0].endSample = 0;
    const view = await mount({ tab, selectedFrameId: "i2c-addr" });
    fireEvent.click(prev(), { altKey: true });
    expect(view.events).toEqual([
      ["onSelectFrame", "i2c-s"], ["onViewportChange", 0, 120, true],
    ]);
  });

  it("steps out of an unselected long frame and clamps to the capture boundaries", async () => {
    const tab = busyTab({ viewport: { startSample: 4500, endSample: 5500 } });
    const analyzer = tab.analyzers[0];
    const base = analyzer.frames[1];
    analyzer.frames = [
      { ...base, id: "first", startSample: 0, endSample: 40 },
      { ...base, id: "long", startSample: 3000, endSample: 7000 },
      { ...base, id: "last", startSample: 9990, endSample: 10000 },
    ];
    const view = await mount({ tab });
    fireEvent.click(prev());
    fireEvent.click(next());
    expect(view.events).toEqual([
      ["onSelectFrame", "first"], ["onViewportChange", 0, 1000, true],
      ["onSelectFrame", "last"], ["onViewportChange", 9000, 10000, true],
    ]);
  });

  it("does not wrap or select a clean frame after the last issue", async () => {
    const view = await mount({ selectedFrameId: "i2c-warn" });
    expect(next().title).toContain("No later warning or error");
    fireEvent.click(next(), { shiftKey: true });
    expect(view.events).toEqual([]);
  });

  it("keeps interleaved decoder rows independent, including frames at the same sample", async () => {
    const tab = busyTab();
    const analyzer = tab.analyzers[0];
    analyzer.rowLabels = ["MOSI", "MISO"];
    const base = analyzer.frames[1];
    analyzer.frames = [
      { ...base, id: "out1" },
      { ...base, id: "in1", row: 1 },
      { ...base, id: "out2" },
      { ...base, id: "in2", row: 1 },
    ];
    const view = await mount({ tab, selectedFrameId: "out1" });
    expect((prev("MOSI") as HTMLButtonElement).disabled).toBe(true);
    fireEvent.click(next("MOSI"));
    fireEvent.click(next("MISO"));
    expect(view.events).toEqual([["onSelectFrame", "out2"], ["onSelectFrame", "in1"]]);
  });
});

describe("ruler pointer", () => {
  it("moves a marker by its label", async () => {
    const view = await mount({ tab: busyTab({ snapEnabled: false }) });
    await drag(rulerWrap(view), [x(1_400), 10], [x(1_450), 10]);
    expect(view.events).toEqual([["onMoveMarker", "m1", 1_450]]);
  });

  it("deletes a marker by middle click, hover button and menu", async () => {
    const view = await mount();
    fireEvent.mouseDown(rulerWrap(view), at(x(1_400), 10, { button: 1 }));
    fireEvent.mouseMove(rulerWrap(view), at(x(1_900), 10));
    fireEvent.click(screen.getByRole("button", { name: "Delete marker Reset" }));
    fireEvent.contextMenu(rulerWrap(view), at(x(1_400), 10));
    fireEvent.click(screen.getByRole("button", { name: "Delete M1" }));
    expect(view.events).toEqual([
      ["onRemoveMarker", "m1"],
      ["onRemoveMarker", "m2"],
      ["onRemoveMarker", "m1"],
    ]);
  });

  it("closes the marker menu with Escape or a click elsewhere", async () => {
    const view = await mount();
    const menu = () => view.container.querySelector(".ruler-marker-menu");
    for (const close of [
      () => fireEvent.keyDown(window, { key: "Escape" }),
      () => fireEvent.mouseDown(document.body),
    ]) {
      fireEvent.contextMenu(rulerWrap(view), at(x(1_400), 10));
      expect(menu()).not.toBeNull();
      close();
      expect(menu()).toBeNull();
    }
  });

  it("adds a marker on double click, snapped to an edge", async () => {
    const view = await mount();
    fireEvent.doubleClick(rulerWrap(view), at(x(1_750), 30));
    await settle();
    await view.update({ tab: busyTab({ snapEnabled: false }) });
    fireEvent.doubleClick(rulerWrap(view), at(x(1_750), 30));
    expect(view.events).toEqual([
      ["onAddMarkerAtSample", 1_753],
      ["onAddMarkerAtSample", 1_750],
    ]);
  });

  it("jumps to cursors outside the view", async () => {
    const view = await mount({
      tab: busyTab({ cursorA: { sample: 100 }, cursorB: { sample: 9_000 } }),
    });
    fireEvent.click(screen.getByRole("button", { name: "◀ A" }));
    fireEvent.click(screen.getByRole("button", { name: "B ▶" }));
    expect(view.events).toEqual([
      ["onJumpToSample", 100],
      ["onJumpToSample", 9_000],
    ]);
  });
});

describe("channel gutter", () => {
  it("renames a channel with Enter and leaves it alone with Escape", async () => {
    const view = await mount();
    for (const [typed, key] of [
      ["CLK", "Enter"],
      ["nope", "Escape"],
    ]) {
      fireEvent.doubleClick(screen.getByText("SCL"));
      const input = view.container.querySelector(".ch-name-input")!;
      fireEvent.change(input, { target: { value: typed } });
      fireEvent.keyDown(input, { key });
    }
    expect(view.events).toEqual([["onRenameChannel", 0, "CLK"]]);
  });

  it("offers color, group, radix and script actions", async () => {
    const view = await mount();
    fireEvent.click(screen.getByRole("button", { name: "Cycle D1 trace color" }));
    fireEvent.click(screen.getByText("Sensor bus"));
    fireEvent.click(screen.getByRole("button", { name: "Cycle display radix for I2C0" }));
    fireEvent.click(screen.getByText("temp"));
    expect(view.events).toEqual([
      ["onCycleChannelColor", 1],
      ["onToggleGroupCollapsed", "bus"],
      ["onCycleAnalyzerRadix", "i2c"],
      ["onEditJsAnalyzer", "temp"],
    ]);
  });

  it("resizes within its limits", async () => {
    const view = await mount();
    await drag(view.container.querySelector(".gutter-resizer")!, [216, 50], [256, 50]);
    await drag(view.container.querySelector(".gutter-resizer")!, [216, 50], [900, 50]);
    expect(view.events).toEqual([
      ["onGutterWidthChange", 256],
      ["onGutterWidthChange", 340],
    ]);
  });
});
