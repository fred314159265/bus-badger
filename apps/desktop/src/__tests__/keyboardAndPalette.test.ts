import { describe, expect, it, vi } from "vitest";
import {
  buildPaletteItems,
  paletteFrameSources,
  searchPalette,
  type PaletteActions,
  type PaletteFrameContext,
  type PaletteItem,
} from "../utils/commandPalette";
import {
  cycleTabId,
  globalShortcut,
  isTextEntryTarget,
  waveformKeyAction,
  type KeyLike,
} from "../utils/keyboard";
import { makeFrame, makeNative, makeTab } from "./helpers/fixtures";

function key(k: string, mods: Partial<KeyLike> = {}): KeyLike {
  return { key: k, ctrlKey: false, metaKey: false, altKey: false, shiftKey: false, ...mods };
}

describe("waveform keyboard navigation", () => {
  it("pans with the arrow and page keys", () => {
    expect(waveformKeyAction(key("ArrowLeft"))).toEqual({ type: "pan", fraction: -0.1 });
    expect(waveformKeyAction(key("ArrowRight"))).toEqual({ type: "pan", fraction: 0.1 });
    expect(waveformKeyAction(key("ArrowRight", { shiftKey: true }))).toEqual({
      type: "pan",
      fraction: 0.5,
    });
    expect(waveformKeyAction(key("PageUp"))).toEqual({ type: "pan", fraction: -0.9 });
    expect(waveformKeyAction(key("PageDown"))).toEqual({ type: "pan", fraction: 0.9 });
  });

  it("zooms with up/down and plus/minus, and jumps with Home/End", () => {
    for (const k of ["ArrowUp", "+", "="]) {
      expect(waveformKeyAction(key(k))).toEqual({ type: "zoom", factor: 0.5 });
    }
    for (const k of ["ArrowDown", "-"]) {
      expect(waveformKeyAction(key(k))).toEqual({ type: "zoom", factor: 2 });
    }
    expect(waveformKeyAction(key("Home"))).toEqual({ type: "jump", to: "start" });
    expect(waveformKeyAction(key("End"))).toEqual({ type: "jump", to: "end" });
  });

  it("nudges cursor A with , and . and cursor B with Shift", () => {
    expect(waveformKeyAction(key(",", { code: "Comma" }))).toEqual({
      type: "nudge",
      cursor: "A",
      delta: -1,
    });
    expect(waveformKeyAction(key(".", { code: "Period" }))).toEqual({
      type: "nudge",
      cursor: "A",
      delta: 1,
    });
    expect(waveformKeyAction(key("<", { code: "Comma", shiftKey: true }))).toEqual({
      type: "nudge",
      cursor: "B",
      delta: -1,
    });
    expect(waveformKeyAction(key(">", { code: "Period", shiftKey: true }))).toEqual({
      type: "nudge",
      cursor: "B",
      delta: 1,
    });
  });

  it("leaves modified keys to the global shortcuts (Alt+Arrow is zoom history)", () => {
    expect(waveformKeyAction(key("ArrowLeft", { altKey: true }))).toBeNull();
    expect(waveformKeyAction(key("ArrowUp", { ctrlKey: true }))).toBeNull();
    expect(waveformKeyAction(key("=", { metaKey: true }))).toBeNull();
    expect(waveformKeyAction(key("f"))).toBeNull();
    expect(waveformKeyAction(key(" "))).toBeNull();
  });
});

describe("global shortcuts", () => {
  it("maps Cmd/Ctrl+K, Cmd/Ctrl+S and the tab keys", () => {
    expect(globalShortcut(key("k", { metaKey: true }))).toEqual({ type: "palette" });
    expect(globalShortcut(key("K", { ctrlKey: true }))).toEqual({ type: "palette" });
    expect(globalShortcut(key("s", { ctrlKey: true }))).toEqual({ type: "save" });
    expect(globalShortcut(key("Tab", { ctrlKey: true }))).toEqual({
      type: "cycle_tab",
      direction: 1,
    });
    expect(globalShortcut(key("Tab", { ctrlKey: true, shiftKey: true }))).toEqual({
      type: "cycle_tab",
      direction: -1,
    });
    expect(globalShortcut(key("PageUp", { ctrlKey: true }))).toEqual({
      type: "cycle_tab",
      direction: -1,
    });
    expect(globalShortcut(key("3", { metaKey: true }))).toEqual({ type: "select_tab", index: 2 });
  });

  it("ignores plain keys, Alt combinations and unrelated chords", () => {
    expect(globalShortcut(key("k"))).toBeNull();
    expect(globalShortcut(key("s"))).toBeNull();
    expect(globalShortcut(key("Tab"))).toBeNull();
    expect(globalShortcut(key("k", { ctrlKey: true, altKey: true }))).toBeNull();
    expect(globalShortcut(key("s", { ctrlKey: true, shiftKey: true }))).toBeNull();
    expect(globalShortcut(key("0", { ctrlKey: true }))).toBeNull();
    expect(globalShortcut(key("o", { ctrlKey: true }))).toBeNull();
    // Cmd+Tab belongs to the operating system.
    expect(globalShortcut(key("Tab", { metaKey: true }))).toBeNull();
  });

  it("cycles through tabs with wrap-around", () => {
    const ids = ["a", "b", "c"];
    expect(cycleTabId(ids, "a", 1)).toBe("b");
    expect(cycleTabId(ids, "c", 1)).toBe("a");
    expect(cycleTabId(ids, "a", -1)).toBe("c");
    expect(cycleTabId(ids, "gone", 1)).toBe("a");
    expect(cycleTabId([], "a", 1)).toBeNull();
    expect(cycleTabId(["only"], "only", 1)).toBe("only");
  });

  it("treats non-element targets as 'not typing' instead of throwing", () => {
    expect(isTextEntryTarget(null)).toBe(false);
    expect(isTextEntryTarget({} as EventTarget)).toBe(false);
  });
});

function recordingActions(): { actions: PaletteActions; log: string[] } {
  const log: string[] = [];
  const actions: PaletteActions = {
    openFile: () => log.push("openFile"),
    save: () => log.push("save"),
    startCapture: () => log.push("startCapture"),
    stopCapture: () => log.push("stopCapture"),
    newLive: () => log.push("newLive"),
    openDemo: () => log.push("openDemo"),
    openExport: () => log.push("openExport"),
    addDecoder: (kind) => log.push(`addDecoder:${kind}`),
    toggleTheme: () => log.push("toggleTheme"),
    zoomToFit: () => log.push("zoomToFit"),
    addMarker: () => log.push("addMarker"),
    openTriggerMatrix: () => log.push("openTriggerMatrix"),
    toggleWorkbench: () => log.push("toggleWorkbench"),
    closeTab: (id) => log.push(`closeTab:${id}`),
    selectTab: (id) => log.push(`selectTab:${id}`),
    jumpToSample: (sample) => log.push(`jump:${sample}`),
    selectGlitch: (g) => log.push(`glitch:${g.id}`),
  };
  return { actions, log };
}

const glitch = {
  id: "g-1",
  channel: 2,
  channelName: "IRQ",
  startSample: 5_000,
  endSample: 5_001,
  widthSamples: 1,
  widthUs: 1,
  level: 1 as const,
};

describe("command palette entries", () => {
  const live = makeTab({
    id: "live-1",
    title: "DSLogic — Live",
    kind: "live",
    dirty: true,
    markers: [{ id: "m-1", label: "M1", sample: 4100, color: "#0ea5e9" }],
    glitches: [glitch],
  });
  const file = makeTab({ id: "file-1", title: "bench.sr", kind: "file", triggerSample: null });

  function build(overrides: Partial<Parameters<typeof buildPaletteItems>[0]> = {}) {
    const { actions, log } = recordingActions();
    const items = buildPaletteItems({
      tabs: [live, file],
      activeTab: live,
      isCapturing: false,
      theme: "dark",
      mod: "Ctrl+",
      actions: () => actions,
      ...overrides,
    });
    return { items, log };
  }
  const labels = (items: PaletteItem[], section: string) =>
    items.filter((i) => i.section === section).map((i) => i.label);
  const run = (items: PaletteItem[], label: string) => {
    const item = items.find((i) => i.label === label);
    if (!item) throw new Error(`no palette entry "${label}"`);
    item.run();
  };

  it("offers the requested actions for a live tab and runs the matching handler", () => {
    const { items, log } = build();
    expect(labels(items, "Actions")).toEqual([
      "Open .sr capture…",
      "Save capture as .sr",
      "Start capture",
      "Open trigger matrix",
      "Export…",
      "Add decoder: I2C",
      "Add decoder: SPI",
      "Add decoder: UART",
      "Add decoder: CAN / CAN FD",
      "Add decoder: 1-Wire",
      "Add decoder: I2S",
      "Add decoder: SWD",
      "Add decoder: JS high-level analyzer",
      "Add decoder: JS protocol decoder",
      "Zoom to fit",
      "Add marker at cursor A",
      "Jump to trigger",
      "Toggle bottom workbench",
      "Close tab",
      "New live hardware capture",
      "Open demo capture",
      "Switch to light theme",
    ]);
    for (const label of [
      "Open .sr capture…",
      "Save capture as .sr",
      "Start capture",
      "Export…",
      "Add decoder: SPI",
      "Switch to light theme",
      "Jump to trigger",
      "Close tab",
    ]) {
      run(items, label);
    }
    expect(log).toEqual([
      "openFile",
      "save",
      "startCapture",
      "openExport",
      "addDecoder:spi",
      "toggleTheme",
      "jump:4000",
      "closeTab:live-1",
    ]);
    expect(items.find((i) => i.label === "Save capture as .sr")?.hint).toBe("Ctrl+S");
  });

  it("lists tabs, markers and glitches as jump targets", () => {
    const { items, log } = build();
    expect(labels(items, "Tabs")).toEqual(["DSLogic — Live", "bench.sr"]);
    expect(items.find((i) => i.id === "tab:live-1")?.detail).toBe("live · unsaved · current");
    expect(items.find((i) => i.id === "tab:file-1")?.hint).toBe("Ctrl+2");
    expect(labels(items, "Markers")).toEqual(["M1"]);
    expect(labels(items, "Glitches")).toEqual(["IRQ glitch"]);
    run(items, "bench.sr");
    run(items, "M1");
    run(items, "IRQ glitch");
    expect(log).toEqual(["selectTab:file-1", "jump:4100", "glitch:g-1"]);
  });

  it("leaves out what cannot work: capture on a file tab, anything tab-bound with nothing open", () => {
    const onFile = labels(build({ activeTab: file }).items, "Actions");
    expect(onFile).not.toContain("Start capture");
    expect(onFile).not.toContain("Open trigger matrix");
    expect(onFile).not.toContain("Jump to trigger");
    expect(onFile).toContain("Save capture as .sr");

    const capturing = labels(build({ isCapturing: true }).items, "Actions");
    expect(capturing).toContain("Stop capture");
    expect(capturing).not.toContain("Start capture");

    const empty = build({ tabs: [], activeTab: null, theme: "light" }).items;
    expect(empty.map((i) => i.label)).toEqual([
      "Open .sr capture…",
      "New live hardware capture",
      "Open demo capture",
      "Switch to dark theme",
    ]);
  });

  it("always calls the handlers that are current when the entry runs", () => {
    const first = recordingActions();
    const second = recordingActions();
    let current = first.actions;
    const items = buildPaletteItems({
      tabs: [live],
      activeTab: live,
      isCapturing: false,
      theme: "dark",
      mod: "⌘",
      actions: () => current,
    });
    current = second.actions;
    run(items, "Zoom to fit");
    expect(first.log).toEqual([]);
    expect(second.log).toEqual(["zoomToFit"]);
  });
});

describe("command palette search", () => {
  const { actions } = recordingActions();
  const tab = makeTab({
    markers: [
      { id: "m-1", label: "M1", sample: 4100, color: "#0ea5e9" },
      { id: "m-2", label: "M2", sample: 4500, color: "#0ea5e9" },
    ],
    glitches: [glitch],
    analyzers: [
      makeNative("an-i2c", "i2c", {
        name: "I2C0",
        frames: [
          makeFrame("an-i2c", 0, "START"),
          makeFrame("an-i2c", 1, "ADDR 0x48 W"),
          makeFrame("an-i2c", 2, "DATA 0xA5"),
          makeFrame("an-i2c", 3, "ADDR 0x48 R"),
        ],
      }),
      makeNative("an-off", "spi", {
        name: "SPI0",
        enabled: false,
        frames: [makeFrame("an-off", 0, "ADDR hidden")],
      }),
    ],
  });
  const items = buildPaletteItems({
    tabs: [tab],
    activeTab: tab,
    isCapturing: false,
    theme: "dark",
    mod: "Ctrl+",
    actions: () => actions,
  });
  const onSelect = vi.fn();
  const frames: PaletteFrameContext = {
    sources: paletteFrameSources(tab),
    sampleRate: tab.recordedSampleRate,
    triggerSample: tab.triggerSample,
    onSelect,
  };

  it("shows actions and jump targets but no frames until something is typed", () => {
    const results = searchPalette(items, frames, "");
    expect(results.some((r) => r.section === "Frames")).toBe(false);
    expect(results.filter((r) => r.section === "Markers")).toHaveLength(2);
    expect(results[0].label).toBe("Open .sr capture…");
    // Sections stay in a fixed order.
    const order = results.map((r) => r.section).filter((s, i, all) => i === 0 || all[i - 1] !== s);
    expect(order).toEqual(["Actions", "Tabs", "Markers", "Glitches"]);
  });

  it("requires every typed word and ranks label matches first", () => {
    const decoder = searchPalette(items, frames, "add spi");
    expect(decoder.map((r) => r.label)).toEqual(["Add decoder: SPI"]);
    expect(searchPalette(items, frames, "add i2s").map((r) => r.label)).toEqual([
      "Add decoder: I2S",
    ]);
    expect(searchPalette(items, frames, "add swd").map((r) => r.label)).toEqual([
      "Add decoder: SWD",
    ]);
    // "export" matches the Export action's label and nothing else's.
    expect(searchPalette(items, frames, "EXPORT")[0].label).toBe("Export…");
    // A keyword-only match ("png") still finds the action.
    expect(searchPalette(items, frames, "png").map((r) => r.label)).toEqual(["Export…"]);
    expect(searchPalette(items, frames, "zzz-no-such-thing")).toEqual([]);
  });

  it("finds decoded frames of enabled decoders and jumps to the chosen one", () => {
    const results = searchPalette(items, frames, "addr 0x48");
    const found = results.filter((r) => r.section === "Frames");
    expect(found.map((r) => r.label)).toEqual(["ADDR 0x48 W", "ADDR 0x48 R"]);
    expect(found[0].detail).toContain("I2C0");
    found[1].run();
    expect(onSelect).toHaveBeenCalledTimes(1);
    expect(onSelect.mock.calls[0][0].id).toBe("an-i2c-3");
    // The disabled decoder's frames are not offered.
    expect(searchPalette(items, frames, "hidden")).toEqual([]);
  });

  it("caps results so a huge capture cannot flood the list", () => {
    const many: PaletteFrameContext = {
      ...frames,
      sources: [
        {
          analyzerName: "UART0",
          frames: Array.from({ length: 5_000 }, (_, i) => makeFrame("u", i, `byte ${i}`)),
        },
      ],
    };
    expect(searchPalette(items, many, "byte")).toHaveLength(30);
    expect(searchPalette(items, many, "byte", { maxFrames: 5 })).toHaveLength(5);
    expect(
      searchPalette(items, null, "add decoder", { perSection: 3 }).filter(
        (r) => r.section === "Actions"
      )
    ).toHaveLength(3);
  });
});
