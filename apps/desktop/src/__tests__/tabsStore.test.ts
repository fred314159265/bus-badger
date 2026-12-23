import { describe, expect, it } from "vitest";
import type { CaptureSummaryResult } from "../backend/api";
import {
  EMPTY_TABS_STATE,
  addMarker,
  analyzerTreeIds,
  applyAnalyzerResults,
  applyCaptureProgress,
  applyDemoCaptureResult,
  applyHardwareCaptureResult,
  applyHardwareSettings,
  assignChannelToGroup,
  beginHardwareCapture,
  centerViewportOn,
  clearTrigger,
  createGroup,
  cycleChannelTrigger,
  deleteGroup,
  jumpViewportTo,
  markSaved,
  moveMarker,
  nudgeCursor,
  panViewport,
  patchAnalyzer,
  removeAnalyzerTree,
  removeMarker,
  renameGroup,
  restoreAfterFailedCapture,
  selectActiveTab,
  setAnalyzerParent,
  setGlitches,
  setViewport,
  switchDevice,
  syncChannelsToTier,
  tabsReducer,
  toggleGroupCollapsed,
  toggleSnap,
  zoomBack,
  zoomForward,
  zoomToFit,
  zoomViewport,
  type TabsState,
} from "../state/tabsStore";
import type { CaptureTab } from "../types/studio";
import { makeChannel, makeFrame, makeNative, makeScript, makeTab } from "./helpers/fixtures";

function stateWith(...tabs: CaptureTab[]): TabsState {
  return tabs.reduce<TabsState>(
    (s, tab) => tabsReducer(s, { type: "tab_opened", tab }),
    EMPTY_TABS_STATE
  );
}

describe("tabsReducer — open / select / close", () => {
  const a = makeTab({ id: "a" });
  const b = makeTab({ id: "b" });
  const c = makeTab({ id: "c" });

  it("opens tabs in order and focuses the newest", () => {
    const s = stateWith(a, b);
    expect(s.tabs.map((t) => t.id)).toEqual(["a", "b"]);
    expect(s.activeTabId).toBe("b");
    expect(selectActiveTab(s)?.id).toBe("b");
  });

  it("can open in the background, except when it is the first tab", () => {
    const first = tabsReducer(EMPTY_TABS_STATE, { type: "tab_opened", tab: a, activate: false });
    expect(first.activeTabId).toBe("a");
    const second = tabsReducer(first, { type: "tab_opened", tab: b, activate: false });
    expect(second.activeTabId).toBe("a");
  });

  it("replaces a tab that is opened again with the same id instead of duplicating it", () => {
    const s = tabsReducer(stateWith(a, b), {
      type: "tab_opened",
      tab: { ...a, title: "reloaded" },
    });
    expect(s.tabs.map((t) => [t.id, t.title])).toEqual([
      ["a", "reloaded"],
      ["b", "bench.sr"],
    ]);
  });

  it("moves focus to the neighbour when the active tab closes", () => {
    const s = stateWith(a, b, c);
    const midActive = tabsReducer(s, { type: "tab_selected", id: "b" });
    expect(tabsReducer(midActive, { type: "tab_closed", id: "b" }).activeTabId).toBe("c");
    expect(tabsReducer(s, { type: "tab_closed", id: "c" }).activeTabId).toBe("b");
    // Closing a background tab leaves focus alone.
    expect(tabsReducer(s, { type: "tab_closed", id: "a" }).activeTabId).toBe("c");
  });

  it("allows the last tab to close, leaving an honest empty workspace", () => {
    const s = tabsReducer(stateWith(a), { type: "tab_closed", id: "a" });
    expect(s).toEqual({ tabs: [], activeTabId: "" });
    expect(selectActiveTab(s)).toBeNull();
  });

  it("ignores unknown ids and keeps identity when nothing changes", () => {
    const s = stateWith(a, b);
    expect(tabsReducer(s, { type: "tab_closed", id: "zzz" })).toBe(s);
    expect(tabsReducer(s, { type: "tab_selected", id: "zzz" })).toBe(s);
    expect(tabsReducer(s, { type: "tab_selected", id: "b" })).toBe(s);
    expect(tabsReducer(s, { type: "tab_updated", id: "zzz", update: (t) => ({ ...t }) })).toBe(s);
    expect(tabsReducer(s, { type: "tab_updated", id: "a", update: (t) => t })).toBe(s);
  });

  it("applies a transition to exactly one tab", () => {
    const s = tabsReducer(stateWith(a, b), {
      type: "tab_updated",
      id: "a",
      update: (t) => addMarker(t, 100, 1),
    });
    expect(s.tabs[0].markers).toHaveLength(1);
    expect(s.tabs[1]).toBe(b);
  });
});

describe("failed hardware capture keeps the previous capture (regression)", () => {
  const previous = makeTab({
    kind: "live",
    dirty: true,
    recordedSampleCount: 40_000,
    triggerSample: 4_000,
    memoryBytes: 80_000,
    hardware: { ...makeTab().hardware, channelTier: 4 },
    channels: [0, 1, 2, 3].map((i) => makeChannel(i, { edgeCount: 100 + i, name: `SIG${i}` })),
    markers: [{ id: "m-1", label: "M1", sample: 4030, color: "#0ea5e9" }],
    glitches: [
      {
        id: "g-1",
        channel: 0,
        channelName: "SIG0",
        startSample: 10,
        endSample: 11,
        widthSamples: 1,
        widthUs: 1,
        level: 1,
      },
    ],
    viewport: { startSample: 3000, endSample: 6000 },
    zoomHistory: [{ startSample: 0, endSample: 40_000 }],
    analyzers: [makeNative("an-i2c", "i2c", { frames: [makeFrame("an-i2c", 0)] })],
  });
  const hw = { ...previous.hardware, sampleCount: 1_000_000 };

  it("hides the old annotations while the new acquisition streams in", () => {
    const live = applyCaptureProgress(beginHardwareCapture(previous, hw), {
      sampleRate: 2_000_000,
      samplesCaptured: 512,
      memoryBytes: 0,
      diskBytes: 0,
      compressionRatio: 1,
    });
    expect(live.markers).toEqual([]);
    expect(live.glitches).toEqual([]);
    expect(live.triggerSample).toBeNull();
    expect(live.recordedSampleCount).toBe(512);
    expect(live.recordedSampleRate).toBe(2_000_000);
    expect(live.viewport).toEqual({ startSample: 0, endSample: 512 });
    expect(live.hardware.sampleCount).toBe(1_000_000);
  });

  it("restores sample counts, trigger, markers, glitches, channel stats and viewport on failure", () => {
    let live = beginHardwareCapture(previous, hw);
    live = applyCaptureProgress(live, {
      sampleRate: 2_000_000,
      samplesCaptured: 512,
      memoryBytes: 64,
      diskBytes: 0,
      compressionRatio: 1,
    });
    // Things the user did while it was running must survive the restore.
    live = patchAnalyzer(live, "an-i2c", { name: "renamed during capture" });

    const restored = restoreAfterFailedCapture(live, previous);
    expect(restored.recordedSampleCount).toBe(40_000);
    expect(restored.recordedSampleRate).toBe(1_000_000);
    expect(restored.triggerSample).toBe(4_000);
    expect(restored.memoryBytes).toBe(80_000);
    expect(restored.markers).toEqual(previous.markers);
    expect(restored.glitches).toEqual(previous.glitches);
    expect(restored.viewport).toEqual(previous.viewport);
    expect(restored.zoomHistory).toEqual(previous.zoomHistory);
    expect(restored.channels.map((c) => c.edgeCount)).toEqual([100, 101, 102, 103]);
    expect(restored.channels.map((c) => c.name)).toEqual(["SIG0", "SIG1", "SIG2", "SIG3"]);
    expect(restored.analyzers[0].name).toBe("renamed during capture");
    expect(restored.analyzers[0].frames).toHaveLength(1);
    expect(restored.hardware.sampleCount).toBe(1_000_000);
    expect(restored.dirty).toBe(true);
  });

  it("bumps the data revision at every step so view caches never mix acquisitions", () => {
    const begun = beginHardwareCapture(previous, hw);
    const restored = restoreAfterFailedCapture(begun, previous);
    const revisions = [previous.dataRevision ?? 0, begun.dataRevision, restored.dataRevision];
    expect(new Set(revisions).size).toBe(3);
    // Same length and edge totals as before the failed capture, but a different revision.
    expect(restored.recordedSampleCount).toBe(previous.recordedSampleCount);
    expect(restored.dataRevision).not.toBe(previous.dataRevision ?? 0);
  });

  it("is harmless when the tab had no capture before (first capture failed)", () => {
    const fresh = makeTab({
      kind: "live",
      recordedSampleCount: 0,
      triggerSample: null,
      markers: [],
      viewport: { startSample: 0, endSample: 1000 },
    });
    const restored = restoreAfterFailedCapture(beginHardwareCapture(fresh, fresh.hardware), fresh);
    expect(restored.recordedSampleCount).toBe(0);
    expect(restored.markers).toEqual([]);
    expect(restored.viewport).toEqual({ startSample: 0, endSample: 1000 });
  });

  it("adopts new data on success: old markers go, names/colours/groups stay", () => {
    const grouped = assignChannelToGroup(
      createGroup(previous, { id: "grp-1", name: "Bus" }),
      1,
      "grp-1"
    );
    const cap: CaptureSummaryResult = {
      sessionId: grouped.id,
      sampleRate: 4_000_000,
      sampleCount: 9_000,
      triggerSample: 900,
      memoryBytes: 1234,
      channels: [0, 1, 2, 3].map((index) => ({
        index,
        name: `D${index}`,
        initialLevel: 0,
        finalLevel: 1,
        edgeCount: 7,
        stuckLevel: null,
      })),
    };
    const next = applyHardwareCaptureResult(grouped, cap, hw, grouped.analyzers);
    expect(next.kind).toBe("live");
    expect(next.dirty).toBe(true);
    expect(next.dataRevision).toBe((grouped.dataRevision ?? 0) + 1);
    expect(next.recordedSampleCount).toBe(9_000);
    expect(next.triggerSample).toBe(900);
    expect(next.markers).toEqual([]);
    expect(next.glitches).toEqual([]);
    expect(next.viewport).toEqual({ startSample: 0, endSample: 9_000 });
    expect(next.channels.map((c) => c.name)).toEqual(["SIG0", "SIG1", "SIG2", "SIG3"]);
    expect(next.channels.map((c) => c.edgeCount)).toEqual([7, 7, 7, 7]);
    expect(next.channels[1].groupId).toBe("grp-1");
    expect(next.groups).toEqual(grouped.groups);
  });

  it("a new capture forgets the file the tab came from, so Save cannot overwrite it unasked", () => {
    const fromFile: CaptureTab = { ...previous, kind: "file", filePath: "/caps/bench.sr", dirty: false };
    const cap: CaptureSummaryResult = {
      sessionId: fromFile.id,
      sampleRate: 1_000_000,
      sampleCount: 500,
      triggerSample: null,
      memoryBytes: 64,
      channels: [],
    };
    const next = applyHardwareCaptureResult(fromFile, cap, hw, fromFile.analyzers);
    expect(next.filePath).toBeUndefined();
    expect(next.kind).toBe("live");
    expect(next.dirty).toBe(true);
    // A failed capture, by contrast, leaves the tab pointing at its file.
    expect(restoreAfterFailedCapture(fromFile, fromFile).filePath).toBe("/caps/bench.sr");
  });
});

describe("channel groups are real, editable state", () => {
  const base = makeTab();

  it("creates uniquely named groups with distinct colours and marks the tab dirty", () => {
    const one = createGroup(base, { id: "g1" });
    const two = createGroup(one, { id: "g2" });
    expect(two.groups.map((g) => g.name)).toEqual(["Group 1", "Group 2"]);
    expect(two.groups[0].color).not.toBe(two.groups[1].color);
    expect(two.groups.every((g) => !g.collapsed)).toBe(true);
    expect(two.dirty).toBe(true);
    // Same id twice is a no-op.
    expect(createGroup(two, { id: "g2" })).toBe(two);
  });

  it("renames, ignoring blank names", () => {
    const g = createGroup(base, { id: "g1" });
    expect(renameGroup(g, "g1", "  SPI Flash ").groups[0].name).toBe("SPI Flash");
    expect(renameGroup(g, "g1", "   ")).toBe(g);
    expect(renameGroup(g, "nope", "x")).toBe(g);
  });

  it("assigns and unassigns channels, rejecting unknown groups", () => {
    const g = createGroup({ ...base, dirty: false }, { id: "g1" });
    const assigned = assignChannelToGroup(g, 2, "g1");
    expect(assigned.channels[2].groupId).toBe("g1");
    expect(assignChannelToGroup(assigned, 2, "ghost")).toBe(assigned);
    expect(assignChannelToGroup(assigned, 99, "g1")).toBe(assigned);
    expect(assignChannelToGroup(assigned, 2, null).channels[2].groupId).toBeNull();
  });

  it("deleting a group ungroups its channels instead of removing them", () => {
    let t = createGroup(base, { id: "g1" });
    t = assignChannelToGroup(t, 0, "g1");
    t = assignChannelToGroup(t, 1, "g1");
    const after = deleteGroup(t, "g1");
    expect(after.groups).toEqual([]);
    expect(after.channels).toHaveLength(4);
    expect(after.channels.every((c) => c.groupId === null)).toBe(true);
  });

  it("collapsing is view state and does not mark the tab dirty", () => {
    const g = { ...createGroup(base, { id: "g1" }), dirty: false };
    const collapsed = toggleGroupCollapsed(g, "g1");
    expect(collapsed.groups[0].collapsed).toBe(true);
    expect(collapsed.dirty).toBe(false);
  });

  it("keeps group membership when the channel tier changes", () => {
    const chans = [makeChannel(0, { groupId: "g1", name: "CLK" }), makeChannel(1)];
    const widened = syncChannelsToTier(chans, 4);
    expect(widened).toHaveLength(4);
    expect(widened[0]).toMatchObject({ name: "CLK", groupId: "g1", visible: true });
    expect(widened[3]).toMatchObject({ name: "D3", groupId: null, visible: true });
    const narrowed = syncChannelsToTier(widened, 1);
    expect(narrowed.map((c) => c.visible)).toEqual([true, false, false, false]);
  });
});

describe("dirty tracking — what asks for confirmation on close", () => {
  const clean = makeTab({
    dirty: false,
    analyzers: [makeNative("an-i2c"), makeScript("an-hla", "js_hla", "an-i2c")],
  });

  it("edits to markers, decoders and scripts make the tab dirty", () => {
    const withMarker = addMarker(clean, 10, 1);
    expect(withMarker.dirty).toBe(true);
    expect(removeMarker({ ...withMarker, dirty: false }, withMarker.markers[0].id).dirty).toBe(true);
    expect(moveMarker({ ...withMarker, dirty: false }, withMarker.markers[0].id, 20).dirty).toBe(true);
    expect(patchAnalyzer(clean, "an-hla", { source: "// edited" }).dirty).toBe(true);
    expect(removeAnalyzerTree(clean, "an-hla").dirty).toBe(true);
  });

  it("navigation and trigger setup do not", () => {
    expect(setViewport(clean, 0, 100, true).dirty).toBe(false);
    expect(zoomToFit(clean).dirty).toBe(false);
    expect(centerViewportOn(clean, 500).dirty).toBe(false);
    expect(nudgeCursor(clean, "A", 5).dirty).toBe(false);
    expect(cycleChannelTrigger(clean, 0).dirty).toBe(false);
    expect(patchAnalyzer(clean, "an-hla", { watching: false }, { dirty: false }).dirty).toBe(false);
  });

  it("saving clears it and records where the capture went", () => {
    const saved = markSaved({ ...clean, dirty: true }, { filePath: "/x/run.sr", title: "run.sr" });
    expect(saved).toMatchObject({ dirty: false, filePath: "/x/run.sr", title: "run.sr" });
  });

  it("clamps markers into the capture and numbers them after the highest existing label", () => {
    const t = addMarker(addMarker(clean, -50, 1), 10_000_000, 2);
    expect(t.markers.map((m) => [m.label, m.sample])).toEqual([
      ["M1", 0],
      ["M2", 40_000],
    ]);
  });
});

describe("decoder stack edits", () => {
  const i2c = makeNative("an-i2c");
  const hla1 = makeScript("an-hla1", "js_hla", "an-i2c");
  const hla2 = makeScript("an-hla2", "js_hla", "an-hla1");
  const tab = makeTab({ analyzers: [i2c, hla1, hla2] });

  it("deleting a decoder removes everything stacked on it, at any depth", () => {
    expect([...analyzerTreeIds(tab, "an-i2c")]).toEqual(["an-i2c", "an-hla1", "an-hla2"]);
    expect(removeAnalyzerTree(tab, "an-i2c").analyzers).toEqual([]);
    expect(removeAnalyzerTree(tab, "an-hla1").analyzers.map((a) => a.id)).toEqual(["an-i2c"]);
  });

  it("re-stacks an HLA but refuses a parent that would create a cycle", () => {
    const moved = setAnalyzerParent(tab, "an-hla2", "an-i2c");
    expect(moved.analyzers[2].parentId).toBe("an-i2c");
    expect(moved.dirty).toBe(true);
    expect(setAnalyzerParent(tab, "an-hla1", "an-hla2")).toBe(tab);
    expect(setAnalyzerParent(tab, "an-hla1", "an-hla1")).toBe(tab);
    expect(setAnalyzerParent(tab, "an-hla1", "missing")).toBe(tab);
    expect(setAnalyzerParent(tab, "an-i2c", "an-hla1")).toBe(tab); // native decoders take no input
    expect(setAnalyzerParent(tab, "an-hla1", undefined).analyzers[1].parentId).toBeUndefined();
  });
});

describe("viewport, cursor and trigger transitions", () => {
  const tab = makeTab({ viewport: { startSample: 10_000, endSample: 20_000 } });

  it("records zoom history and walks it back and forward", () => {
    const zoomed = setViewport(tab, 12_000, 13_000, true);
    expect(zoomed.zoomHistory).toEqual([{ startSample: 10_000, endSample: 20_000 }]);
    const back = zoomBack(zoomed);
    expect(back.viewport).toEqual({ startSample: 10_000, endSample: 20_000 });
    expect(zoomForward(back).viewport).toEqual({ startSample: 12_000, endSample: 13_000 });
    expect(zoomBack(tab)).toBe(tab);
    expect(zoomForward(tab)).toBe(tab);
  });

  it("centres on a sample without leaving the capture", () => {
    expect(centerViewportOn(tab, 100).viewport).toEqual({ startSample: 0, endSample: 10_000 });
    expect(centerViewportOn(tab, 39_990).viewport).toEqual({
      startSample: 30_000,
      endSample: 40_000,
    });
    expect(centerViewportOn(tab, 20_000, 2_000).viewport).toEqual({
      startSample: 19_000,
      endSample: 21_000,
    });
  });

  it("pans and zooms from the keyboard within bounds", () => {
    expect(panViewport(tab, 0.5).viewport).toEqual({ startSample: 15_000, endSample: 25_000 });
    expect(panViewport(tab, -5).viewport).toEqual({ startSample: 0, endSample: 10_000 });
    expect(panViewport(tab, 50).viewport).toEqual({ startSample: 30_000, endSample: 40_000 });
    expect(zoomViewport(tab, 0.5).viewport).toEqual({ startSample: 12_500, endSample: 17_500 });
    expect(zoomViewport(tab, 100).viewport).toEqual({ startSample: 0, endSample: 40_000 });
    const full = zoomToFit(tab);
    expect(zoomViewport(full, 2)).toBe(full);
  });

  it("jumps to the start or end of the capture at the current zoom", () => {
    expect(jumpViewportTo(tab, "end").viewport).toEqual({ startSample: 30_000, endSample: 40_000 });
    expect(jumpViewportTo(tab, "start").viewport).toEqual({ startSample: 0, endSample: 10_000 });
    const atStart = jumpViewportTo(tab, "start");
    expect(jumpViewportTo(atStart, "start")).toBe(atStart);
    expect(jumpViewportTo(tab, "end").dirty).toBe(false);
    // A view wider than the capture cannot move.
    const wide = { ...tab, recordedSampleCount: 5_000, viewport: { startSample: 0, endSample: 10_000 } };
    expect(jumpViewportTo(wide, "end")).toBe(wide);
  });

  it("nudges cursors by whole samples and clamps at the ends", () => {
    expect(nudgeCursor(tab, "A", 1).cursorA.sample).toBe(4001);
    expect(nudgeCursor(tab, "B", -10_000).cursorB.sample).toBe(0);
    expect(nudgeCursor(tab, "A", 1e9).cursorA.sample).toBe(40_000);
  });

  it("cycles a channel's trigger condition and clears back to one empty stage", () => {
    const rising = cycleChannelTrigger(tab, 2);
    expect(rising.hardware.trigger.enabled).toBe(true);
    expect(rising.hardware.trigger.stages[0].conditions).toEqual({ 2: "R" });
    let t = rising;
    for (let i = 0; i < 5; i += 1) t = cycleChannelTrigger(t, 2);
    expect(t.hardware.trigger.stages[0].conditions).toEqual({});
    expect(clearTrigger(rising).hardware.trigger).toEqual({
      enabled: false,
      preTriggerPercent: 10,
      stages: [{ id: "S1", repeatCount: 1, conditions: {} }],
    });
  });
});

describe("decode results, device and settings transitions", () => {
  const i2c = makeNative("an-i2c", "i2c", { frames: [makeFrame("an-i2c", 0)] });
  const hla = makeScript("an-hla", "js_hla", "an-i2c");
  const tab = makeTab({
    kind: "demo",
    dirty: false,
    analyzers: [i2c, hla],
    hardware: { ...makeTab().hardware, deviceId: "demo:0", channelTier: 4 },
  });

  it("merges decode results without clobbering edits made while the decode ran", () => {
    const edited = patchAnalyzer(tab, "an-hla", { source: "// newer edit" }, { dirty: false });
    const results = [
      { ...i2c, frames: [makeFrame("an-i2c", 1), makeFrame("an-i2c", 2)], elapsedMs: 3 },
      { ...hla, source: "// stale", frames: [makeFrame("an-hla", 9)], logs: ["ran"] },
    ];
    const merged = applyAnalyzerResults(edited, results);
    expect(merged.analyzers[0].frames).toHaveLength(2);
    expect(merged.analyzers[0].elapsedMs).toBe(3);
    expect(merged.analyzers[1].source).toBe("// newer edit");
    expect(merged.analyzers[1].frames).toHaveLength(1);
    expect(merged.analyzers[1].logs).toEqual(["ran"]);
    expect(merged.dirty).toBe(false);
    // Restricting to an id set leaves the others exactly as they were.
    const partial = applyAnalyzerResults(edited, results, new Set(["an-hla"]));
    expect(partial.analyzers[0]).toBe(edited.analyzers[0]);
    // Results for an analyzer that was deleted meanwhile are dropped.
    const afterDelete = applyAnalyzerResults(removeAnalyzerTree(edited, "an-hla"), results);
    expect(afterDelete.analyzers.map((a) => a.id)).toEqual(["an-i2c"]);
  });

  it("stores glitch scan results and, when given, the rule and scope that produced them", () => {
    const pulse = {
      id: "g-1",
      channel: 0,
      channelName: "D0",
      startSample: 1,
      endSample: 2,
      widthSamples: 1,
      widthUs: 1,
      level: 1 as const,
    };
    const scanned = setGlitches(tab, [pulse]);
    expect(scanned.glitches).toEqual([pulse]);
    expect(scanned.glitchScope).toBe("non_clock");
    expect(scanned.dirty).toBe(false);
    const reconfigured = setGlitches(tab, [], { rule: tab.glitchRule, scope: "all" });
    expect(reconfigured.glitchScope).toBe("all");
    expect(reconfigured.glitches).toEqual([]);
  });

  it("toggles snapping", () => {
    expect(toggleSnap(tab).snapEnabled).toBe(false);
    expect(toggleSnap(toggleSnap(tab)).snapEnabled).toBe(true);
  });

  it("applies hardware settings, resizing channel rows only when the tier changes", () => {
    const sameTier = applyHardwareSettings(tab, { ...tab.hardware, sampleRateHz: 2_000_000 });
    expect(sameTier.channels).toBe(tab.channels);
    expect(sameTier.hardware.sampleRateHz).toBe(2_000_000);
    expect(sameTier.dirty).toBe(false);
    const wider = applyHardwareSettings(tab, { ...tab.hardware, channelTier: 8 });
    expect(wider.channels).toHaveLength(8);
    expect(wider.channels.every((c) => c.visible)).toBe(true);
  });

  it("drops the simulator's names, groups and decoders when moving to real hardware", () => {
    const grouped = assignChannelToGroup(createGroup(tab, { id: "g1" }), 0, "g1");
    const named = { ...grouped, channels: grouped.channels.map((c) => ({ ...c, name: "SPI_CLK" })) };
    const hw = { ...tab.hardware, deviceId: "dslogic:1", deviceName: "DSLogic Plus", channelTier: 8 };
    const live = switchDevice(named, {
      hardware: hw,
      isReal: true,
      title: "DSLogic Plus — Live",
      switchingFromDemo: true,
    });
    expect(live.kind).toBe("live");
    expect(live.title).toBe("DSLogic Plus — Live");
    expect(live.groups).toEqual([]);
    expect(live.analyzers).toEqual([]);
    expect(live.channels.map((c) => c.name)).toEqual(["D0", "D1", "D2", "D3", "D4", "D5", "D6", "D7"]);
    expect(live.channels.every((c) => c.groupId === null)).toBe(true);

    // Between two real devices everything the user set up is kept.
    const keep = switchDevice(
      { ...named, kind: "live" },
      { hardware: hw, isReal: true, title: "Other — Live", switchingFromDemo: false }
    );
    expect(keep.groups).toHaveLength(1);
    expect(keep.analyzers).toHaveLength(2);
    expect(keep.channels[0]).toMatchObject({ name: "SPI_CLK", groupId: "g1" });
  });

  it("adopts a finished demo capture while keeping the user's setup", () => {
    let latest = assignChannelToGroup(createGroup(tab, { id: "g1", name: "Bus" }), 1, "g1");
    latest = addMarker(latest, 100, 1);
    latest = {
      ...latest,
      snapEnabled: false,
      channels: latest.channels.map((c) => (c.index === 1 ? { ...c, name: "MY_SIG" } : c)),
    };
    const fresh = makeTab({
      kind: "demo",
      recordedSampleCount: 12_345,
      viewport: { startSample: 0, endSample: 12_345 },
      channels: [0, 1, 2, 3].map((i) => makeChannel(i, { edgeCount: 77, groupId: "demo-group" })),
      groups: [{ id: "demo-group", name: "Simulator", color: "#fff", collapsed: false }],
      analyzers: [makeNative("fresh-default")],
    });
    const decoded = [{ ...i2c, frames: [] }, hla];
    const next = applyDemoCaptureResult(latest, fresh, decoded);
    expect(next.recordedSampleCount).toBe(12_345);
    expect(next.hardware.sampleCount).toBe(12_345);
    expect(next.viewport).toEqual({ startSample: 0, endSample: 12_345 });
    expect(next.analyzers).toBe(decoded);
    expect(next.groups).toEqual(latest.groups);
    expect(next.channels[1]).toMatchObject({ name: "MY_SIG", groupId: "g1", edgeCount: 77 });
    // The simulator's own group id is not one of the user's groups.
    expect(next.channels[0].groupId).toBeNull();
    expect(next.markers).toEqual([]);
    expect(next.snapEnabled).toBe(false);
    expect(next.dirty).toBe(true);
  });
});
