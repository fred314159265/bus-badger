import type { CaptureSummaryResult } from "../backend/api";
import type {
  AnalyzerInstance,
  BusGroup,
  CaptureTab,
  ChannelConfig,
  GlitchPulse,
  GlitchRule,
  HardwareAcquisitionSettings,
  RadixFormat,
  TimingMarker,
  TriggerCondition,
  TriggerPipelineConfig,
  TriggerStageConfig,
} from "../types/studio";
import { descendantsOf, eligibleParents, mergeRunResults } from "./analyzerChain";

// ---------------------------------------------------------------------------
// Tab list state + reducer
// ---------------------------------------------------------------------------

export interface TabsState {
  tabs: CaptureTab[];
  /** Id of the focused tab; `""` when no tab is open. */
  activeTabId: string;
}

export const EMPTY_TABS_STATE: TabsState = { tabs: [], activeTabId: "" };

export type TabsAction =
  /** Add a tab (or replace the tab with the same id) and focus it unless `activate` is false. */
  | { type: "tab_opened"; tab: CaptureTab; activate?: boolean }
  /** Remove a tab; focus moves to the neighbour that takes its place. */
  | { type: "tab_closed"; id: string }
  | { type: "tab_selected"; id: string }
  /** Apply a pure transition to one tab. A no-op for ids that are no longer open. */
  | { type: "tab_updated"; id: string; update: (tab: CaptureTab) => CaptureTab };

export function tabsReducer(state: TabsState, action: TabsAction): TabsState {
  switch (action.type) {
    case "tab_opened": {
      const exists = state.tabs.some((t) => t.id === action.tab.id);
      const tabs = exists
        ? state.tabs.map((t) => (t.id === action.tab.id ? action.tab : t))
        : [...state.tabs, action.tab];
      const activate = action.activate !== false || state.activeTabId === "";
      return { tabs, activeTabId: activate ? action.tab.id : state.activeTabId };
    }
    case "tab_closed": {
      const closedIdx = state.tabs.findIndex((t) => t.id === action.id);
      if (closedIdx < 0) return state;
      const tabs = state.tabs.filter((t) => t.id !== action.id);
      let activeTabId = state.activeTabId;
      if (activeTabId === action.id || !tabs.some((t) => t.id === activeTabId)) {
        activeTabId = tabs.length > 0 ? tabs[Math.min(closedIdx, tabs.length - 1)].id : "";
      }
      return { tabs, activeTabId };
    }
    case "tab_selected": {
      if (state.activeTabId === action.id) return state;
      if (!state.tabs.some((t) => t.id === action.id)) return state;
      return { ...state, activeTabId: action.id };
    }
    case "tab_updated": {
      let changed = false;
      const tabs = state.tabs.map((t) => {
        if (t.id !== action.id) return t;
        const next = action.update(t);
        if (next !== t) changed = true;
        return next;
      });
      return changed ? { ...state, tabs } : state;
    }
  }
}

export function selectActiveTab(state: TabsState): CaptureTab | null {
  return state.tabs.find((t) => t.id === state.activeTabId) ?? state.tabs[0] ?? null;
}

// ---------------------------------------------------------------------------
// Palettes
// ---------------------------------------------------------------------------

export const SIGNAL_PALETTE = [
  "#38bdf8", // UART sky
  "#34d399", // SPI emerald
  "#fbbf24", // I2C amber
  "#f472b6", // PWM/GPIO rose
  "#60a5fa",
  "#4ade80",
  "#22d3ee",
  "#fb923c",
];

export const MARKER_PALETTE = ["#0ea5e9", "#10b981", "#f59e0b", "#6366f1"];

const ZOOM_HISTORY_LIMIT = 24;

// ---------------------------------------------------------------------------
// Viewport & cursors (never mark the tab dirty)
// ---------------------------------------------------------------------------

function pushZoomHistory(tab: CaptureTab): Pick<CaptureTab, "zoomHistory" | "zoomFuture"> {
  return {
    zoomHistory: [...tab.zoomHistory.slice(-ZOOM_HISTORY_LIMIT), tab.viewport],
    zoomFuture: [],
  };
}

export function setViewport(
  tab: CaptureTab,
  startSample: number,
  endSample: number,
  record: boolean
): CaptureTab {
  return {
    ...tab,
    ...(record ? pushZoomHistory(tab) : {}),
    viewport: { startSample, endSample },
  };
}

export function zoomToFit(tab: CaptureTab): CaptureTab {
  return {
    ...tab,
    ...pushZoomHistory(tab),
    viewport: { startSample: 0, endSample: tab.recordedSampleCount },
  };
}

/** Centre the viewport on `sample`, keeping the current span unless `desiredSpan` is given. */
export function centerViewportOn(
  tab: CaptureTab,
  sample: number,
  desiredSpan?: number
): CaptureTab {
  const curSpan = tab.viewport.endSample - tab.viewport.startSample;
  const span = Math.max(80, Math.min(tab.recordedSampleCount, desiredSpan ?? curSpan));
  let start = sample - span / 2;
  let end = sample + span / 2;
  if (start < 0) {
    end -= start;
    start = 0;
  }
  if (end > tab.recordedSampleCount) {
    start -= end - tab.recordedSampleCount;
    end = tab.recordedSampleCount;
  }
  return {
    ...tab,
    ...pushZoomHistory(tab),
    viewport: {
      startSample: Math.max(0, start),
      endSample: Math.min(tab.recordedSampleCount, end),
    },
  };
}

export function zoomBack(tab: CaptureTab): CaptureTab {
  if (tab.zoomHistory.length === 0) return tab;
  const prev = tab.zoomHistory[tab.zoomHistory.length - 1];
  return {
    ...tab,
    zoomHistory: tab.zoomHistory.slice(0, -1),
    zoomFuture: [tab.viewport, ...tab.zoomFuture.slice(0, ZOOM_HISTORY_LIMIT)],
    viewport: prev,
  };
}

export function zoomForward(tab: CaptureTab): CaptureTab {
  if (tab.zoomFuture.length === 0) return tab;
  const next = tab.zoomFuture[0];
  return {
    ...tab,
    zoomHistory: [...tab.zoomHistory.slice(-ZOOM_HISTORY_LIMIT), tab.viewport],
    zoomFuture: tab.zoomFuture.slice(1),
    viewport: next,
  };
}

export function zoomToCursors(tab: CaptureTab): CaptureTab {
  const lo = Math.min(tab.cursorA.sample, tab.cursorB.sample);
  const hi = Math.max(tab.cursorA.sample, tab.cursorB.sample);
  const pad = Math.max(100, (hi - lo) * 0.12);
  return {
    ...tab,
    ...pushZoomHistory(tab),
    viewport: {
      startSample: Math.max(0, lo - pad),
      endSample: Math.min(tab.recordedSampleCount, hi + pad),
    },
  };
}

/** Pan by a fraction of the visible span (negative = left), clamped to the capture. */
export function panViewport(tab: CaptureTab, fraction: number): CaptureTab {
  const span = tab.viewport.endSample - tab.viewport.startSample;
  const maxStart = Math.max(0, tab.recordedSampleCount - span);
  const start = Math.max(0, Math.min(maxStart, tab.viewport.startSample + span * fraction));
  if (start === tab.viewport.startSample) return tab;
  return { ...tab, viewport: { startSample: start, endSample: start + span } };
}

/** Keep the current zoom and show the very start or the very end of the capture. */
export function jumpViewportTo(tab: CaptureTab, edge: "start" | "end"): CaptureTab {
  const span = tab.viewport.endSample - tab.viewport.startSample;
  const start = edge === "start" ? 0 : Math.max(0, tab.recordedSampleCount - span);
  if (start === tab.viewport.startSample) return tab;
  return { ...tab, viewport: { startSample: start, endSample: start + span } };
}

/** Zoom around the viewport centre; `factor` < 1 zooms in, > 1 zooms out. */
export function zoomViewport(tab: CaptureTab, factor: number): CaptureTab {
  const total = Math.max(1, tab.recordedSampleCount);
  const span = tab.viewport.endSample - tab.viewport.startSample;
  const nextSpan = Math.max(Math.min(16, total), Math.min(total, span * factor));
  if (nextSpan === span) return tab;
  const mid = (tab.viewport.startSample + tab.viewport.endSample) / 2;
  let start = mid - nextSpan / 2;
  let end = mid + nextSpan / 2;
  if (start < 0) {
    end -= start;
    start = 0;
  }
  if (end > total) {
    start = Math.max(0, start - (end - total));
    end = total;
  }
  return { ...tab, viewport: { startSample: start, endSample: end } };
}

export function moveCursor(
  tab: CaptureTab,
  which: "A" | "B",
  sample: number,
  snappedChannel?: number,
  snappedEdge?: "R" | "F"
): CaptureTab {
  return {
    ...tab,
    [which === "A" ? "cursorA" : "cursorB"]: { sample, snappedChannel, snappedEdge },
  };
}

/** Move a cursor by whole samples (keyboard nudge), clamped to the capture. */
export function nudgeCursor(tab: CaptureTab, which: "A" | "B", deltaSamples: number): CaptureTab {
  const cur = which === "A" ? tab.cursorA.sample : tab.cursorB.sample;
  const next = Math.max(0, Math.min(tab.recordedSampleCount, Math.round(cur + deltaSamples)));
  if (next === cur) return tab;
  return moveCursor(tab, which, next);
}

export function toggleCursors(tab: CaptureTab): CaptureTab {
  if (tab.cursorsEnabled) return { ...tab, cursorsEnabled: false };
  const visSpan = Math.max(1, tab.viewport.endSample - tab.viewport.startSample);
  const maxS = Math.max(0, tab.recordedSampleCount);
  const clampS = (s: number) => Math.max(0, Math.min(maxS, Math.round(s)));
  return {
    ...tab,
    cursorsEnabled: true,
    cursorA: { sample: clampS(tab.viewport.startSample + visSpan * 0.25) },
    cursorB: { sample: clampS(tab.viewport.startSample + visSpan * 0.75) },
  };
}

export function toggleSnap(tab: CaptureTab): CaptureTab {
  return { ...tab, snapEnabled: !tab.snapEnabled };
}

// ---------------------------------------------------------------------------
// Glitch scan results (derived from the capture; never dirty)
// ---------------------------------------------------------------------------

export function setGlitches(
  tab: CaptureTab,
  glitches: GlitchPulse[],
  config?: { rule: GlitchRule; scope: CaptureTab["glitchScope"] }
): CaptureTab {
  return {
    ...tab,
    glitches,
    glitchRule: config ? config.rule : tab.glitchRule,
    glitchScope: config ? config.scope : tab.glitchScope,
  };
}

// ---------------------------------------------------------------------------
// Markers (dirty)
// ---------------------------------------------------------------------------

export function createNextMarker(
  markers: TimingMarker[],
  sample: number,
  now: number = Date.now()
): TimingMarker {
  const maxNum = markers.reduce((m, mk) => {
    const mm = /^M(\d+)$/.exec(mk.label);
    return mm ? Math.max(m, Number(mm[1])) : m;
  }, 0);
  const idx = maxNum + 1;
  return {
    id: `m-${now}-${idx}`,
    label: `M${idx}`,
    sample,
    color: MARKER_PALETTE[(idx - 1) % MARKER_PALETTE.length],
  };
}

function clampSample(tab: CaptureTab, sample: number): number {
  return Math.max(0, Math.min(tab.recordedSampleCount, Math.round(sample)));
}

export function addMarker(tab: CaptureTab, sample: number, now?: number): CaptureTab {
  return {
    ...tab,
    dirty: true,
    markers: [...tab.markers, createNextMarker(tab.markers, clampSample(tab, sample), now)],
  };
}

export function removeMarker(tab: CaptureTab, id: string): CaptureTab {
  if (!tab.markers.some((m) => m.id === id)) return tab;
  return { ...tab, dirty: true, markers: tab.markers.filter((m) => m.id !== id) };
}

export function moveMarker(tab: CaptureTab, id: string, sample: number): CaptureTab {
  const clamped = clampSample(tab, sample);
  return {
    ...tab,
    dirty: true,
    markers: tab.markers.map((m) => (m.id === id ? { ...m, sample: clamped } : m)),
  };
}

// ---------------------------------------------------------------------------
// Channels (dirty) and channel groups (dirty; persisted in the session sidecar)
// ---------------------------------------------------------------------------

export function renameChannel(tab: CaptureTab, index: number, name: string): CaptureTab {
  return {
    ...tab,
    dirty: true,
    channels: tab.channels.map((c) => (c.index === index ? { ...c, name } : c)),
  };
}

export function toggleChannelVisible(tab: CaptureTab, index: number): CaptureTab {
  return {
    ...tab,
    dirty: true,
    channels: tab.channels.map((c) => (c.index === index ? { ...c, visible: !c.visible } : c)),
  };
}

export function showAllChannels(tab: CaptureTab): CaptureTab {
  return { ...tab, channels: tab.channels.map((c) => ({ ...c, visible: true })) };
}

export function hideIdleChannels(tab: CaptureTab): CaptureTab {
  return { ...tab, channels: tab.channels.map((c) => ({ ...c, visible: c.edgeCount > 0 })) };
}

export function cycleChannelColor(tab: CaptureTab, index: number): CaptureTab {
  return {
    ...tab,
    dirty: true,
    channels: tab.channels.map((c) => {
      if (c.index !== index) return c;
      const next = SIGNAL_PALETTE[(SIGNAL_PALETTE.indexOf(c.color) + 1) % SIGNAL_PALETTE.length];
      return { ...c, color: next };
    }),
  };
}

function nextGroupName(groups: BusGroup[]): string {
  const taken = new Set(groups.map((g) => g.name.trim().toLowerCase()));
  for (let n = groups.length + 1; ; n += 1) {
    const candidate = `Group ${n}`;
    if (!taken.has(candidate.toLowerCase())) return candidate;
  }
}

/** Create an empty, expanded group. `id` is injectable for deterministic tests. */
export function createGroup(
  tab: CaptureTab,
  opts: { id?: string; name?: string } = {}
): CaptureTab {
  const id =
    opts.id ?? `grp-${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 6)}`;
  if (tab.groups.some((g) => g.id === id)) return tab;
  const name = opts.name?.trim() || nextGroupName(tab.groups);
  const used = new Set(tab.groups.map((g) => g.color));
  const color =
    SIGNAL_PALETTE.find((c) => !used.has(c)) ??
    SIGNAL_PALETTE[tab.groups.length % SIGNAL_PALETTE.length];
  return {
    ...tab,
    dirty: true,
    groups: [...tab.groups, { id, name, color, collapsed: false }],
  };
}

/** Rename a group. Blank names are ignored so a group can never become unlabeled. */
export function renameGroup(tab: CaptureTab, id: string, name: string): CaptureTab {
  const trimmed = name.trim();
  const group = tab.groups.find((g) => g.id === id);
  if (!group || trimmed.length === 0 || group.name === trimmed) return tab;
  return {
    ...tab,
    dirty: true,
    groups: tab.groups.map((g) => (g.id === id ? { ...g, name: trimmed } : g)),
  };
}

/** Delete a group; its channels become ungrouped (they are never hidden or removed). */
export function deleteGroup(tab: CaptureTab, id: string): CaptureTab {
  if (!tab.groups.some((g) => g.id === id)) return tab;
  return {
    ...tab,
    dirty: true,
    groups: tab.groups.filter((g) => g.id !== id),
    channels: tab.channels.map((c) => (c.groupId === id ? { ...c, groupId: null } : c)),
  };
}

/** Put a channel in a group (`null` = ungrouped). Unknown group ids are rejected. */
export function assignChannelToGroup(
  tab: CaptureTab,
  channelIndex: number,
  groupId: string | null
): CaptureTab {
  if (groupId !== null && !tab.groups.some((g) => g.id === groupId)) return tab;
  const channel = tab.channels.find((c) => c.index === channelIndex);
  if (!channel || channel.groupId === groupId) return tab;
  return {
    ...tab,
    dirty: true,
    channels: tab.channels.map((c) => (c.index === channelIndex ? { ...c, groupId } : c)),
  };
}

export function toggleGroupCollapsed(tab: CaptureTab, id: string): CaptureTab {
  return {
    ...tab,
    groups: tab.groups.map((g) => (g.id === id ? { ...g, collapsed: !g.collapsed } : g)),
  };
}

// ---------------------------------------------------------------------------
// Trigger configuration (hardware setting; not part of the dirty state)
// ---------------------------------------------------------------------------

export function emptyTriggerStage(id = "S1"): TriggerStageConfig {
  return { id, repeatCount: 1, conditions: {} };
}

export function setTriggerConfig(tab: CaptureTab, trigger: TriggerPipelineConfig): CaptureTab {
  return { ...tab, hardware: { ...tab.hardware, trigger } };
}

export function toggleTriggerEnabled(tab: CaptureTab): CaptureTab {
  return setTriggerConfig(tab, {
    ...tab.hardware.trigger,
    enabled: !tab.hardware.trigger.enabled,
  });
}

export function clearTrigger(tab: CaptureTab): CaptureTab {
  return setTriggerConfig(tab, {
    ...tab.hardware.trigger,
    enabled: false,
    stages: [emptyTriggerStage()],
  });
}

const TRIGGER_CYCLE_ORDER: TriggerCondition[] = ["X", "R", "F", "1", "0", "E"];

/** Cycle one channel's condition in the first trigger stage (gutter trigger badge). */
export function cycleChannelTrigger(tab: CaptureTab, channelIndex: number): CaptureTab {
  const s0 = tab.hardware.trigger.stages[0] ?? emptyTriggerStage();
  const cur = s0.conditions[channelIndex] ?? "X";
  const next = TRIGGER_CYCLE_ORDER[(TRIGGER_CYCLE_ORDER.indexOf(cur) + 1) % TRIGGER_CYCLE_ORDER.length];
  const conditions = { ...s0.conditions };
  if (next === "X") delete conditions[channelIndex];
  else conditions[channelIndex] = next;
  return setTriggerConfig(tab, {
    ...tab.hardware.trigger,
    enabled: true,
    stages: [{ ...s0, conditions }, ...tab.hardware.trigger.stages.slice(1)],
  });
}

/** Next {@link CaptureTab.dataRevision}: the samples behind the tab changed. */
function nextDataRevision(tab: CaptureTab): number {
  return (tab.dataRevision ?? 0) + 1;
}

// ---------------------------------------------------------------------------
// Analyzer stack (dirty)
// ---------------------------------------------------------------------------

export function patchAnalyzer(
  tab: CaptureTab,
  id: string,
  patch: Partial<AnalyzerInstance>,
  opts: { dirty?: boolean } = {}
): CaptureTab {
  return {
    ...tab,
    dirty: opts.dirty === false ? tab.dirty : true,
    analyzers: tab.analyzers.map((a) => (a.id === id ? { ...a, ...patch } : a)),
  };
}

/**
 * Fold decode results into the tab. Only run-derived fields are copied, so edits made
 * while the decode was in flight survive; this never marks the tab dirty.
 */
export function applyAnalyzerResults(
  tab: CaptureTab,
  results: AnalyzerInstance[],
  ids?: ReadonlySet<string>
): CaptureTab {
  return { ...tab, analyzers: mergeRunResults(tab.analyzers, results, ids) };
}

export function addAnalyzer(tab: CaptureTab, analyzer: AnalyzerInstance): CaptureTab {
  return { ...tab, dirty: true, analyzers: [...tab.analyzers, analyzer] };
}

export function setAnalyzerEnabled(tab: CaptureTab, id: string, enabled: boolean): CaptureTab {
  return patchAnalyzer(tab, id, { enabled });
}

const RADIX_ORDER: RadixFormat[] = ["hex", "ascii", "dec", "bin"];

export function cycleAnalyzerRadix(tab: CaptureTab, id: string): CaptureTab {
  return {
    ...tab,
    dirty: true,
    analyzers: tab.analyzers.map((a) =>
      a.id === id
        ? { ...a, radix: RADIX_ORDER[(RADIX_ORDER.indexOf(a.radix) + 1) % RADIX_ORDER.length] }
        : a
    ),
  };
}

/** Ids removed when deleting an analyzer: itself and everything stacked on it. */
export function analyzerTreeIds(tab: CaptureTab, id: string): Set<string> {
  return new Set([id, ...descendantsOf(tab.analyzers, id).map((d) => d.analyzer.id)]);
}

export function removeAnalyzerTree(tab: CaptureTab, id: string): CaptureTab {
  const removed = analyzerTreeIds(tab, id);
  return {
    ...tab,
    dirty: true,
    analyzers: tab.analyzers.filter((a) => !removed.has(a.id)),
  };
}

/**
 * Re-stack a script on another decoder (`undefined` = no input decoder). Rejected —
 * the tab is returned unchanged — when it would make the analyzer its own ancestor.
 */
export function setAnalyzerParent(
  tab: CaptureTab,
  id: string,
  parentId: string | undefined
): CaptureTab {
  const target = tab.analyzers.find((a) => a.id === id);
  if (!target || target.kind === "native" || target.parentId === parentId) return tab;
  if (
    parentId !== undefined &&
    !eligibleParents(tab.analyzers, id).some((a) => a.id === parentId)
  ) {
    return tab;
  }
  return {
    ...tab,
    dirty: true,
    analyzers: tab.analyzers.map((a) => (a.id === id ? { ...a, parentId } : a)),
  };
}

// ---------------------------------------------------------------------------
// Hardware capture lifecycle
// ---------------------------------------------------------------------------

/**
 * Resize the channel list to the device's channel tier, keeping user names, colours
 * and group membership.
 */
export function syncChannelsToTier(
  prevChannels: ChannelConfig[],
  tier: number,
  resetNames = false
): ChannelConfig[] {
  const byIdx = new Map(prevChannels.map((c) => [c.index, c]));
  const total = Math.max(tier, prevChannels.length);
  const out: ChannelConfig[] = [];
  for (let idx = 0; idx < total; idx++) {
    const prev = resetNames ? undefined : byIdx.get(idx);
    out.push({
      index: idx,
      name: prev?.name || `D${idx}`,
      color: prev?.color ?? SIGNAL_PALETTE[idx % SIGNAL_PALETTE.length],
      visible: idx < tier,
      groupId: resetNames ? null : (prev?.groupId ?? null),
      initialLevel: prev?.initialLevel ?? 0,
      finalLevel: prev?.finalLevel ?? 0,
      edgeCount: prev?.edgeCount ?? 0,
      stuckLevel: prev?.stuckLevel ?? null,
    });
  }
  return out;
}

/**
 * Apply already-sanitized acquisition settings, growing or hiding channel rows when
 * the channel tier changes. Settings are not part of the saved session, so this does
 * not mark the tab dirty.
 */
export function applyHardwareSettings(
  tab: CaptureTab,
  hardware: HardwareAcquisitionSettings
): CaptureTab {
  return {
    ...tab,
    hardware,
    channels:
      hardware.channelTier !== tab.hardware.channelTier
        ? syncChannelsToTier(tab.channels, hardware.channelTier, false)
        : tab.channels,
  };
}

/**
 * Point the tab at another capture device. Moving from the demo simulator to real
 * hardware drops the simulator's channel names, groups and decoder stack — they
 * described signals that only exist in the simulation.
 */
export function switchDevice(
  tab: CaptureTab,
  next: {
    hardware: HardwareAcquisitionSettings;
    isReal: boolean;
    title: string;
    switchingFromDemo: boolean;
  }
): CaptureTab {
  return {
    ...tab,
    kind: next.isReal ? "live" : "demo",
    title: next.title,
    channels: next.isReal
      ? syncChannelsToTier(tab.channels, next.hardware.channelTier, next.switchingFromDemo)
      : tab.channels,
    groups: next.switchingFromDemo ? [] : tab.groups,
    analyzers: next.switchingFromDemo ? [] : tab.analyzers,
    hardware: next.hardware,
  };
}

/**
 * Enter the live-acquisition view for a hardware capture. Annotations of the previous
 * capture are hidden while the new data streams in; pass the pre-capture tab to
 * {@link restoreAfterFailedCapture} to bring them back if the capture fails.
 */
export function beginHardwareCapture(
  tab: CaptureTab,
  hardware: HardwareAcquisitionSettings
): CaptureTab {
  return {
    ...tab,
    hardware,
    dataRevision: nextDataRevision(tab),
    channels: syncChannelsToTier(tab.channels, hardware.channelTier),
    glitches: [],
    markers: [],
    triggerSample: null,
  };
}

/** Live preview update while samples are streaming in. */
export function applyCaptureProgress(
  tab: CaptureTab,
  ev: {
    sampleRate: number;
    samplesCaptured: number;
    memoryBytes: number;
    diskBytes: number;
    compressionRatio: number;
  }
): CaptureTab {
  const chCount = Math.max(1, tab.hardware.channelTier);
  return {
    ...tab,
    recordedSampleRate: ev.sampleRate || tab.recordedSampleRate,
    recordedSampleCount: ev.samplesCaptured,
    memoryBytes:
      ev.memoryBytes > 0 ? ev.memoryBytes : Math.ceil(ev.samplesCaptured / 8) * chCount,
    diskBytes: ev.diskBytes,
    compressionRatio: ev.compressionRatio,
    viewport: { startSample: 0, endSample: Math.max(1, ev.samplesCaptured) },
  };
}

/**
 * A hardware capture failed or was cancelled before producing data: the backend kept
 * the previous capture, so put back everything the live view replaced — sample
 * counts, trigger position, markers, glitches, channel statistics and the viewport.
 * Edits the user made meanwhile to decoders, scripts and hardware settings are kept.
 */
export function restoreAfterFailedCapture(current: CaptureTab, snapshot: CaptureTab): CaptureTab {
  const snapshotChannels = new Map(snapshot.channels.map((c) => [c.index, c]));
  return {
    ...current,
    kind: snapshot.kind,
    dirty: snapshot.dirty || current.dirty,
    dataRevision: nextDataRevision(current),
    recordedSampleRate: snapshot.recordedSampleRate,
    recordedSampleCount: snapshot.recordedSampleCount,
    triggerSample: snapshot.triggerSample,
    memoryBytes: snapshot.memoryBytes,
    diskBytes: snapshot.diskBytes,
    compressionRatio: snapshot.compressionRatio,
    rleRatio: snapshot.rleRatio,
    channels: current.channels.map((c) => {
      const prev = snapshotChannels.get(c.index);
      return prev
        ? {
            ...c,
            visible: prev.visible,
            initialLevel: prev.initialLevel,
            finalLevel: prev.finalLevel,
            edgeCount: prev.edgeCount,
            stuckLevel: prev.stuckLevel,
          }
        : c;
    }),
    glitches: snapshot.glitches,
    markers: snapshot.markers,
    cursorA: snapshot.cursorA,
    cursorB: snapshot.cursorB,
    viewport: snapshot.viewport,
    zoomHistory: snapshot.zoomHistory,
    zoomFuture: snapshot.zoomFuture,
  };
}

/**
 * A hardware capture completed: adopt the new data. Markers and glitches of the old
 * capture are gone (they pointed at samples that no longer exist); channel names,
 * colours and groups carry over.
 */
export function applyHardwareCaptureResult(
  latest: CaptureTab,
  cap: CaptureSummaryResult,
  hardware: HardwareAcquisitionSettings,
  analyzers: AnalyzerInstance[]
): CaptureTab {
  const prevByIdx = new Map(latest.channels.map((c) => [c.index, c]));
  const groupIds = new Set(latest.groups.map((g) => g.id));
  const channels: ChannelConfig[] = cap.channels.map((c) => {
    const prev = prevByIdx.get(c.index);
    const groupId = prev?.groupId ?? null;
    return {
      index: c.index,
      name: prev?.name || c.name || `D${c.index}`,
      color: prev?.color ?? SIGNAL_PALETTE[c.index % SIGNAL_PALETTE.length],
      visible: c.index < hardware.channelTier,
      groupId: groupId !== null && groupIds.has(groupId) ? groupId : null,
      initialLevel: c.initialLevel,
      finalLevel: c.finalLevel,
      edgeCount: c.edgeCount,
      stuckLevel: c.stuckLevel,
    };
  });
  return {
    ...latest,
    hardware,
    kind: "live",
    // New data is not the content of the file this tab was opened from or last saved to.
    // Forgetting the path makes the next Save ask where to write instead of silently
    // replacing that earlier capture.
    filePath: undefined,
    partiallyLoaded: false,
    dirty: true,
    dataRevision: nextDataRevision(latest),
    recordedSampleRate: cap.sampleRate,
    recordedSampleCount: cap.sampleCount,
    triggerSample: cap.triggerSample,
    memoryBytes: cap.memoryBytes,
    diskBytes: cap.diskBytes ?? 0,
    compressionRatio: cap.compressionRatio ?? 1.0,
    channels,
    analyzers,
    glitches: [],
    markers: [],
    viewport: { startSample: 0, endSample: Math.max(1, cap.sampleCount) },
    zoomHistory: [],
    zoomFuture: [],
  };
}

/**
 * A simulated (demo) capture finished: adopt the freshly generated data from `fresh`
 * while keeping what the user set up on the tab — decoder stack, channel names,
 * colours, visibility, groups and cursor/snap preferences. Markers of the previous
 * run are dropped because they pointed at samples that no longer exist.
 */
export function applyDemoCaptureResult(
  latest: CaptureTab,
  fresh: CaptureTab,
  analyzers: AnalyzerInstance[]
): CaptureTab {
  const prevByIdx = new Map(latest.channels.map((c) => [c.index, c]));
  const groupIds = new Set(latest.groups.map((g) => g.id));
  return {
    ...fresh,
    dirty: latest.dirty,
    dataRevision: nextDataRevision(latest),
    analyzers,
    channels: fresh.channels.map((c) => {
      const prev = prevByIdx.get(c.index);
      if (!prev) return { ...c, groupId: null };
      return {
        ...c,
        name: prev.name,
        color: prev.color,
        visible: prev.visible,
        groupId: prev.groupId !== null && groupIds.has(prev.groupId) ? prev.groupId : null,
      };
    }),
    groups: latest.groups,
    markers: [],
    cursorsEnabled: latest.cursorsEnabled,
    snapEnabled: latest.snapEnabled,
    glitchRule: latest.glitchRule,
    glitchScope: latest.glitchScope,
    // Show the depth that was actually recorded (the simulator caps it) instead of
    // leaving the requested depth on screen.
    hardware: { ...latest.hardware, sampleCount: fresh.recordedSampleCount },
  };
}

/** The capture and its annotations were written to disk. */
export function markSaved(
  tab: CaptureTab,
  saved: { filePath?: string; title?: string } = {}
): CaptureTab {
  return {
    ...tab,
    dirty: false,
    partiallyLoaded: saved.filePath !== undefined ? false : tab.partiallyLoaded,
    filePath: saved.filePath ?? tab.filePath,
    title: saved.title ?? tab.title,
  };
}
