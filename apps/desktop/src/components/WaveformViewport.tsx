import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { Braces, ChevronDown, ChevronRight, Code2 } from "lucide-react";
import {
  findNearestEdge,
  inspectPulseAt,
  inspectPulseAtSync,
  isTauriRuntime,
  logFrontendEvent,
  queryBinsBatch,
  queryBinsSync,
  queryChannelActivity,
  queryChannelActivitySync,
  queryEdgesSync,
} from "../backend/api";
import {
  computeActivityJumpViewport,
  computeChannelJumpButtons,
  type ActivityJumpButtonSpec,
} from "../utils/activityNav";
import {
  buildChannelGlitchIndex,
  computeMaxFrameDuration,
  isPointEventFrame,
  layoutPointEventMarker,
  visibleFrameIndexRange,
  visibleGlitchIndexRange,
} from "../utils/rangeIndex";
import { waveformKeyAction, type WaveformKeyAction } from "../utils/keyboard";
import { computeWheelViewportAction } from "../utils/viewportWheel";
import { resolveSignalColorForTheme } from "../utils/themeColors";
import {
  isOverscanCacheFresh,
  planOverscanWindow,
  type OverscanBinsCache,
} from "../utils/waveformCache";
import {
  formatDuration,
  formatFrequency,
  formatRulerTick,
  formatTimeUs,
  type AnalyzerInstance,
  type BusGroup,
  type CaptureTab,
  type ChannelActivityBounds,
  type ChannelConfig,
  type DecodedFrame,
  type GlitchPulse,
  type HoverMeasurement,
  type PulseInspection,
  type RadixFormat,
  type ThemeMode,
} from "../types/studio";

interface WaveformViewportProps {
  tab: CaptureTab;
  theme: ThemeMode;
  gutterWidth: number;
  compactRows: boolean;
  channelFilter: string;
  selectedFrameId: string | null;
  activeGlitchId: string | null;
  canvasRef: React.RefObject<HTMLCanvasElement | null>;
  onGutterWidthChange: (w: number) => void;
  onViewportChange: (start: number, end: number, recordHistory?: boolean) => void;
  onMoveCursor: (which: "A" | "B", sample: number, snappedChannel?: number, snappedEdge?: "R" | "F") => void;
  showSampleDots?: boolean;
  onAddMarkerAtSample?: (sample: number) => void;
  onRemoveMarker?: (id: string) => void;
  onMoveMarker?: (id: string, sample: number) => void;
  onToggleGroupCollapsed: (groupId: string) => void;
  onRenameChannel: (chIndex: number, nextName: string) => void;
  onCycleChannelColor: (chIndex: number) => void;
  onCycleChannelTrigger: (chIndex: number) => void;
  onCycleAnalyzerRadix: (analyzerId: string) => void;
  onSelectFrame: (frame: DecodedFrame) => void;
  onSelectGlitch: (glitch: GlitchPulse) => void;
  onZoomToCursors: () => void;
  onAddMarkerAtCursorA: () => void;
  /** Keyboard pan / zoom / cursor nudge while the waveform is focused. */
  onKeyboardAction?: (action: WaveformKeyAction) => void;
  onJumpToSample: (sample: number) => void;
  onEditJsAnalyzer: (analyzerId: string) => void;
}

type RenderRow =
  | { kind: "group"; group: BusGroup; height: number; y: number }
  | { kind: "channel"; channel: ChannelConfig; groupColor: string | null; height: number; y: number }
  | {
      kind: "decoder";
      analyzer: AnalyzerInstance;
      rowIndex: number;
      label: string;
      groupColor: string | null;
      height: number;
      y: number;
    };

const RADIX_LABEL: Record<RadixFormat, string> = {
  hex: "HEX",
  ascii: "ASC",
  dec: "DEC",
  bin: "BIN",
};

const COND_GLYPH: Record<string, string> = {
  "0": "0",
  "1": "1",
  R: "↑",
  F: "↓",
  E: "↕",
};

const SPI_RADIX_FRAME_TYPES = new Set(["mosi_word", "miso_word", "mosi", "miso", "transfer"]);

export function formatFrameByRadix(frame: DecodedFrame, radix: RadixFormat): string {
  const protoUpper = frame.protocol.toUpperCase();
  if (protoUpper === "SWD" && frame.frameType === "data" && typeof frame.fields.value === "number") {
    const uval = frame.fields.value >>> 0;
    const suffix =
      frame.fields.ignored === true
        ? " (ignored)"
        : frame.fields.parity_ok === false
          ? " (PARITY ERR)"
          : "";
    if (radix === "dec") return `${uval}${suffix}`;
    if (radix === "bin") return `${uval.toString(2).padStart(32, "0")}${suffix}`;
    return `0x${uval.toString(16).toUpperCase().padStart(8, "0")}${suffix}`;
  }
  if (
    protoUpper === "I2S" &&
    (frame.frameType === "left" || frame.frameType === "right") &&
    typeof frame.fields.value === "number"
  ) {
    const tag = frame.frameType === "left" ? "L" : "R";
    const bits = typeof frame.fields.bits === "number" ? frame.fields.bits : 16;
    if (radix === "dec") {
      const signed =
        typeof frame.fields.signed === "number" ? frame.fields.signed : frame.fields.value;
      return `${tag}: ${signed}`;
    }
    if (radix === "bin") {
      return bits > 32
        ? `${tag}: ${frame.fields.value.toString(2)}`
        : `${tag}: ${(frame.fields.value >>> 0).toString(2).padStart(Math.max(1, bits), "0")}`;
    }
    // Preserve exact 64-bit Rust hex formatting when bits > 32 (avoid IEEE-754 precision loss).
    if (bits > 32) return frame.label;
    const digits = Math.max(1, Math.ceil(bits / 4));
    return `${tag}: 0x${(frame.fields.value >>> 0).toString(16).toUpperCase().padStart(digits, "0")}`;
  }

  const isSpi = SPI_RADIX_FRAME_TYPES.has(frame.frameType) || protoUpper === "SPI";
  const rawVal =
    frame.fields.value ??
    (frame.frameType.includes("mosi") ? frame.fields.mosi : undefined) ??
    (frame.frameType.includes("miso") ? frame.fields.miso : undefined) ??
    frame.fields.mosi ??
    frame.fields.miso;
  const val = typeof rawVal === "number" ? rawVal : undefined;
  if (
    val !== undefined &&
    (frame.frameType === "data" || frame.frameType === "byte" || isSpi)
  ) {
    const spiBits = isSpi
      ? typeof frame.fields.word_size === "number"
        ? frame.fields.word_size
        : typeof frame.fields.bits === "number"
          ? frame.fields.bits
          : 8
      : 8;
    const hexDigits = Math.max(1, Math.ceil(spiBits / 4));
    let formatted: string;
    if (radix === "ascii") {
      if (val >= 0x20 && val <= 0x7e) formatted = `'${String.fromCharCode(val)}'`;
      else if (val === 0x0d) formatted = "\\r";
      else if (val === 0x0a) formatted = "\\n";
      else formatted = `0x${(val >>> 0).toString(16).toUpperCase().padStart(hexDigits, "0")}`;
    } else if (radix === "dec") {
      formatted = String(val);
    } else if (radix === "bin") {
      formatted = (val >>> 0).toString(2).padStart(Math.max(1, spiBits), "0");
    } else {
      formatted = `0x${(val >>> 0).toString(16).toUpperCase().padStart(hexDigits, "0")}`;
    }
    if (typeof frame.fields.ack === "boolean") {
      return `${formatted} ${frame.fields.ack ? "ACK" : "NACK"}`;
    }
    return formatted;
  }
  return frame.label;
}

function getChannelTriggerBadge(tab: CaptureTab, chIndex: number): string | null {
  if (!tab.hardware.trigger.enabled) return null;
  for (const st of tab.hardware.trigger.stages) {
    const cond = st.conditions[chIndex];
    if (cond && cond !== "X") {
      const glyph = COND_GLYPH[cond] ?? cond;
      return tab.hardware.trigger.stages.length > 1 ? `${st.id}${glyph}` : `S1${glyph}`;
    }
  }
  return null;
}

function mapAnalyzerToGroup(analyzer: AnalyzerInstance, channels: ChannelConfig[]): string | null {
  const mappedIndices = Object.values(analyzer.channels);
  for (const chIdx of mappedIndices) {
    const ch = channels[chIdx];
    if (ch?.groupId) return ch.groupId;
  }
  if (analyzer.decoderId.includes("uart")) return "grp-uart";
  if (analyzer.decoderId.includes("spi") || analyzer.decoderId.includes("w25q")) return "grp-spi";
  if (analyzer.decoderId.includes("i2c") || analyzer.decoderId.includes("tmp102")) return "grp-i2c";
  return null;
}

export function WaveformViewport({
  tab,
  theme,
  gutterWidth,
  compactRows,
  channelFilter,
  selectedFrameId,
  activeGlitchId,
  canvasRef,
  onGutterWidthChange,
  onViewportChange,
  onMoveCursor,
  onToggleGroupCollapsed,
  onRenameChannel,
  onCycleChannelColor,
  onCycleChannelTrigger,
  onCycleAnalyzerRadix,
  onSelectFrame,
  onSelectGlitch,
  onZoomToCursors,
  onAddMarkerAtCursorA,
  onKeyboardAction,
  onJumpToSample,
  onEditJsAnalyzer,
  showSampleDots = true,
  onAddMarkerAtSample,
  onRemoveMarker,
  onMoveMarker,
}: WaveformViewportProps) {
  const rulerCanvasRef = useRef<HTMLCanvasElement>(null);
  const rulerWrapRef = useRef<HTMLDivElement>(null);
  const canvasHostRef = useRef<HTMLDivElement>(null);
  const [canvasWidth, setCanvasWidth] = useState(900);
  const [editingChannel, setEditingChannel] = useState<number | null>(null);
  const [editValue, setEditValue] = useState("");
  const [hoverHud, setHoverHud] = useState<HoverMeasurement | null>(null);
  const [hoverHudPos, setHoverHudPos] = useState<{ x: number; y: number }>({ x: 10, y: 10 });
  const [hoveredChannel, setHoveredChannel] = useState<number | null>(null);
  const [hoveredMarkerId, setHoveredMarkerId] = useState<string | null>(null);
  const [markerMenu, setMarkerMenu] = useState<{ id: string; x: number } | null>(null);
  const [binsCache, setBinsCache] = useState<OverscanBinsCache | null>(null);
  const [activityBounds, setActivityBounds] = useState<Record<number, ChannelActivityBounds>>({});
  const binsCacheRef = useRef<OverscanBinsCache | null>(null);
  binsCacheRef.current = binsCache;
  const activeSessionRef = useRef(tab.id);
  activeSessionRef.current = tab.id;
  const binsInFlightRef = useRef(false);
  const binsPendingRef = useRef<{
    sessionId: string;
    channels: number[];
    channelsKey: string;
    startSample: number;
    endSample: number;
    recordedSampleCount: number;
    canvasWidth: number;
  } | null>(null);
  const activityInFlightRef = useRef(false);
  const activityPendingRef = useRef<{
    sessionId: string;
    channels: number[];
    startSample: number;
    endSample: number;
  } | null>(null);
  const hoverReqSeqRef = useRef(0);
  const snapSeqRef = useRef(0);
  const lastIpcErrorRef = useRef<string | null>(null);
  const panRafRef = useRef<number | null>(null);
  const pendingPanRef = useRef<{ start: number; end: number } | null>(null);
  const dragModeRef = useRef<
    | null
    | { kind: "pan"; startX: number; startSa: number; endSa: number }
    | { kind: "cursor"; which: "A" | "B" }
    | { kind: "marker"; id: string }
  >(null);
  const drawnGlitchBadgesRef = useRef<
    { glitch: GlitchPulse; x1: number; y1: number; x2: number; y2: number }[]
  >([]);
  const drawnMarkersRef = useRef<{ id: string; x1: number; x2: number }[]>([]);
  const gutterResizeRef = useRef<{ startX: number; startW: number } | null>(null);

  // Cache resolved CSS theme colors per theme change (avoids forced style recalc via getComputedStyle on every frame)
  const palette = useMemo(() => {
    const cs = getComputedStyle(document.documentElement);
    return {
      bgCanvas: cs.getPropertyValue("--bg-canvas").trim() || "#141416",
      bgSurface: cs.getPropertyValue("--bg-surface").trim() || "#1b1b1e",
      bgPanel: cs.getPropertyValue("--bg-panel").trim() || "#222226",
      rowDiv: cs.getPropertyValue("--row-divider").trim() || "rgba(255,255,255,0.065)",
      gridCol: cs.getPropertyValue("--grid-line").trim() || "rgba(255,255,255,0.055)",
      tickCol: cs.getPropertyValue("--border-strong").trim() || "#4c4c56",
      textPrimary: cs.getPropertyValue("--text-primary").trim() || "#e8e8ec",
      textMuted: cs.getPropertyValue("--text-muted").trim() || "#767680",
      accent: cs.getPropertyValue("--accent").trim() || "#14b8a6",
      accentSoft: cs.getPropertyValue("--accent-soft").trim() || "rgba(20,184,166,0.12)",
      trigCol: cs.getPropertyValue("--trigger-line").trim() || "#e5a00d",
      curACol: cs.getPropertyValue("--cursor-a").trim() || "#38bdf8",
      curBCol: cs.getPropertyValue("--cursor-b").trim() || "#f472b6",
      errCol: cs.getPropertyValue("--status-err-strong").trim() || "#dc4a4a",
      warnCol: cs.getPropertyValue("--status-warn").trim() || "#e5a00d",
      pillBg: cs.getPropertyValue("--decoder-pill-bg").trim() || "#232328",
      pillBorder: cs.getPropertyValue("--decoder-pill-border").trim() || "#484852",
      hlaBg: cs.getPropertyValue("--decoder-hla-bg").trim() || "#1e2324",
    };
  }, [theme]);

  // Pre-index glitches by channel and max frame durations per analyzer for O(log N) viewport slicing
  const glitchIndex = useMemo(() => buildChannelGlitchIndex(tab.glitches), [tab.glitches]);
  const analyzerMaxDurations = useMemo(() => {
    const map = new Map<string, number>();
    for (const a of tab.analyzers) {
      map.set(a.id, computeMaxFrameDuration(a.frames));
    }
    return map;
  }, [tab.analyzers]);

  // Cancel any pending pan rAF on unmount
  useEffect(() => {
    return () => {
      if (panRafRef.current !== null) cancelAnimationFrame(panRafRef.current);
    };
  }, []);

  const chRowH = compactRows ? 26 : 38;
  const decRowH = compactRows ? 21 : 25;
  const grpRowH = 22;

  // Build ordered render rows: Bus Groups -> Raw Wire Tracks -> Stacked Decoder Sub-Lanes
  const rows = useMemo<RenderRow[]>(() => {
    const out: RenderRow[] = [];
    const q = channelFilter.trim().toLowerCase();
    let y = 0;

    const enabledAnalyzers = tab.analyzers.filter((a) => a.enabled);
    const analyzersByGroup = new Map<string, AnalyzerInstance[]>();
    const ungroupedAnalyzers: AnalyzerInstance[] = [];

    for (const a of enabledAnalyzers) {
      let gid = mapAnalyzerToGroup(a, tab.channels);
      if (!gid && a.parentId) {
        const parent = tab.analyzers.find((p) => p.id === a.parentId);
        if (parent) gid = mapAnalyzerToGroup(parent, tab.channels);
      }
      if (gid && tab.groups.some((g) => g.id === gid)) {
        const list = analyzersByGroup.get(gid) ?? [];
        list.push(a);
        analyzersByGroup.set(gid, list);
      } else {
        ungroupedAnalyzers.push(a);
      }
    }

    const pushDecoderSubRows = (list: AnalyzerInstance[], groupColor: string | null) => {
      // Order LL decoders first, then their child HLAs directly underneath
      const ll = list.filter((a) => a.kind !== "js_hla");
      const hlas = list.filter((a) => a.kind === "js_hla");
      const ordered: AnalyzerInstance[] = [];
      for (const a of ll) {
        ordered.push(a);
        for (const h of hlas) {
          if (h.parentId === a.id) ordered.push(h);
        }
      }
      for (const h of hlas) {
        if (!ordered.includes(h)) ordered.push(h);
      }

      for (const a of ordered) {
        const labels = a.rowLabels.length > 0 ? a.rowLabels : [a.name];
        labels.forEach((lbl, rIdx) => {
          out.push({
            kind: "decoder",
            analyzer: a,
            rowIndex: rIdx,
            label: lbl,
            groupColor,
            height: decRowH,
            y,
          });
          y += decRowH;
        });
      }
    };

    const groupedChannelSet = new Set<number>();

    for (const grp of tab.groups) {
      const grpChannels = tab.channels.filter((c) => {
        if (c.groupId !== grp.id || !c.visible) return false;
        if (q && !c.name.toLowerCase().includes(q) && !`d${c.index}`.includes(q)) return false;
        return true;
      });
      const grpAnalyzers = analyzersByGroup.get(grp.id) ?? [];
      const matchingAnalyzers = q
        ? grpAnalyzers.filter(
            (a) =>
              a.name.toLowerCase().includes(q) ||
              a.decoderId.toLowerCase().includes(q) ||
              a.rowLabels.some((lbl) => lbl.toLowerCase().includes(q))
          )
        : grpAnalyzers;
      if (!q) {
        // Keep group header + decoder lanes even when all its raw wires are hidden.
        if (grpChannels.length === 0 && grpAnalyzers.length === 0) continue;
      } else if (grpChannels.length === 0 && matchingAnalyzers.length === 0) {
        continue;
      }

      out.push({ kind: "group", group: grp, height: grpRowH, y });
      y += grpRowH;

      grpChannels.forEach((c) => groupedChannelSet.add(c.index));

      if (!grp.collapsed) {
        for (const ch of grpChannels) {
          out.push({ kind: "channel", channel: ch, groupColor: grp.color, height: chRowH, y });
          y += chRowH;
        }
        pushDecoderSubRows(q ? matchingAnalyzers : grpAnalyzers, grp.color);
      }
    }

    // Any remaining visible ungrouped channels
    const ungroupedChs = tab.channels.filter((c) => {
      if (groupedChannelSet.has(c.index) || !c.visible) return false;
      if (q && !c.name.toLowerCase().includes(q) && !`d${c.index}`.includes(q)) return false;
      return true;
    });
    for (const ch of ungroupedChs) {
      out.push({ kind: "channel", channel: ch, groupColor: null, height: chRowH, y });
      y += chRowH;
    }

    pushDecoderSubRows(ungroupedAnalyzers, null);
    return out;
  }, [tab.channels, tab.groups, tab.analyzers, channelFilter, chRowH, decRowH]);

  const totalHeight = useMemo(
    () => Math.max(240, rows.reduce((acc, r) => acc + r.height, 0) + 18),
    [rows]
  );

  // Track canvas width via ResizeObserver
  useEffect(() => {
    const host = canvasHostRef.current;
    if (!host) return;
    const update = () => {
      const w = Math.max(240, Math.floor(host.getBoundingClientRect().width));
      setCanvasWidth(w);
    };
    update();
    const ro = new ResizeObserver(update);
    ro.observe(host);
    return () => ro.disconnect();
  }, []);

  // Load 3x-overscanned waveform bins in a single batched binary IPC call (zero JSON, non-starving during drag)
  useEffect(() => {
    if (!isTauriRuntime()) return;
    if (tab.recordedSampleCount <= 0) {
      if (binsCacheRef.current?.sessionId === tab.id) {
        binsCacheRef.current = null;
        setBinsCache(null);
      }
      return;
    }
    const visibleChannelRows = rows.filter(
      (r): r is Extract<RenderRow, { kind: "channel" }> => r.kind === "channel"
    );
    const visibleChannelIndices = visibleChannelRows.map((r) => r.channel.index);
    if (visibleChannelIndices.length === 0) return;

    const edgeSignature = visibleChannelRows.reduce((acc, r) => acc + r.channel.edgeCount, 0);
    // `dataRevision` separates acquisitions that happen to have the same length and
    // edge totals (e.g. a failed re-capture rolled back to the previous capture).
    const channelsKey = `${tab.dataRevision ?? 0}:${tab.recordedSampleCount}:${edgeSignature}:${visibleChannelIndices.join(",")}`;

    const req = {
      sessionId: tab.id,
      channels: visibleChannelIndices,
      channelsKey,
      startSample: tab.viewport.startSample,
      endSample: tab.viewport.endSample,
      recordedSampleCount: tab.recordedSampleCount,
      canvasWidth,
    };

    // Fast path: existing 3x overscan window already covers viewport with headroom & matching zoom resolution
    if (isOverscanCacheFresh(binsCacheRef.current, req)) {
      return;
    }

    const drainNext = (nextReq: typeof req) => {
      // Re-check freshness before issuing IPC in case an in-flight batch already satisfied it
      if (isOverscanCacheFresh(binsCacheRef.current, nextReq)) {
        binsInFlightRef.current = false;
        return;
      }
      binsInFlightRef.current = true;
      const plan = planOverscanWindow({
        startSample: nextReq.startSample,
        endSample: nextReq.endSample,
        recordedSampleCount: nextReq.recordedSampleCount,
        canvasWidth: nextReq.canvasWidth,
      });

      queryBinsBatch(
        nextReq.sessionId,
        nextReq.channels,
        plan.qStart,
        plan.qEnd,
        plan.numBins
      )
        .then((byChannel) => {
          if (activeSessionRef.current === nextReq.sessionId) {
            const nextCache: OverscanBinsCache = {
              sessionId: nextReq.sessionId,
              channelsKey: nextReq.channelsKey,
              qStart: plan.qStart,
              qEnd: plan.qEnd,
              binsPerSample: plan.binsPerSample,
              byChannel,
            };
            binsCacheRef.current = nextCache;
            setBinsCache(nextCache);
          }
        })
        .catch((err) => {
          const msg = err instanceof Error ? err.message : String(err);
          if (lastIpcErrorRef.current !== `bins:${msg}`) {
            lastIpcErrorRef.current = `bins:${msg}`;
            logFrontendEvent("viewport.queryBinsBatch", msg);
          }
        })
        .finally(() => {
          const queued = binsPendingRef.current;
          binsPendingRef.current = null;
          if (queued && activeSessionRef.current === queued.sessionId) {
            drainNext(queued);
          } else {
            binsInFlightRef.current = false;
          }
        });
    };

    if (binsInFlightRef.current) {
      binsPendingRef.current = req;
      return;
    }
    drainNext(req);
  }, [
    tab.id,
    tab.recordedSampleCount,
    tab.viewport.startSample,
    tab.viewport.endSample,
    canvasWidth,
    rows,
  ]);

  // Query visible edge endpoints and nearest off-screen activity per visible channel (coalesced, non-starving)
  useEffect(() => {
    const visibleChannelIndices = rows
      .filter((r): r is Extract<RenderRow, { kind: "channel" }> => r.kind === "channel")
      .map((r) => r.channel.index);

    if (visibleChannelIndices.length === 0 || tab.recordedSampleCount <= 0) {
      setActivityBounds({});
      return;
    }

    if (!isTauriRuntime()) {
      const list = queryChannelActivitySync(
        tab.id,
        visibleChannelIndices,
        tab.viewport.startSample,
        tab.viewport.endSample
      );
      const next: Record<number, ChannelActivityBounds> = {};
      for (const b of list) next[b.channel] = b;
      setActivityBounds(next);
      return;
    }

    const req = {
      sessionId: tab.id,
      channels: visibleChannelIndices,
      startSample: tab.viewport.startSample,
      endSample: tab.viewport.endSample,
    };

    const drainActivity = (nextReq: typeof req) => {
      activityInFlightRef.current = true;
      queryChannelActivity(
        nextReq.sessionId,
        nextReq.channels,
        nextReq.startSample,
        nextReq.endSample
      )
        .then((list) => {
          if (activeSessionRef.current === nextReq.sessionId) {
            const next: Record<number, ChannelActivityBounds> = {};
            for (const b of list) next[b.channel] = b;
            setActivityBounds(next);
          }
        })
        .catch((err) => {
          const msg = err instanceof Error ? err.message : String(err);
          if (lastIpcErrorRef.current !== `activity:${msg}`) {
            lastIpcErrorRef.current = `activity:${msg}`;
            logFrontendEvent("viewport.queryChannelActivity", msg);
          }
          if (activeSessionRef.current === nextReq.sessionId) setActivityBounds({});
        })
        .finally(() => {
          const queued = activityPendingRef.current;
          activityPendingRef.current = null;
          if (queued && activeSessionRef.current === queued.sessionId) {
            drainActivity(queued);
          } else {
            activityInFlightRef.current = false;
          }
        });
    };

    if (activityInFlightRef.current) {
      activityPendingRef.current = req;
      return;
    }
    drainActivity(req);
  }, [
    tab.id,
    tab.recordedSampleCount,
    tab.viewport.startSample,
    tab.viewport.endSample,
    rows,
  ]);

  const sampleToX = useCallback(
    (sample: number) => {
      const span = Math.max(1, tab.viewport.endSample - tab.viewport.startSample);
      return ((sample - tab.viewport.startSample) / span) * canvasWidth;
    },
    [tab.viewport.startSample, tab.viewport.endSample, canvasWidth]
  );

  const xToSample = useCallback(
    (x: number) => {
      const span = Math.max(1, tab.viewport.endSample - tab.viewport.startSample);
      return tab.viewport.startSample + (x / Math.max(1, canvasWidth)) * span;
    },
    [tab.viewport.startSample, tab.viewport.endSample, canvasWidth]
  );

  // Channels eligible for edge-snapping at a given canvas-local Y. A negative Y means the
  // pointer is up in the ruler bar above the canvas (A/B tag drags), so any visible
  // channel is a valid snap target; over a group/decoder row there is no snap target.
  const resolveSnapChannels = useCallback(
    (localY: number): number[] => {
      if (localY < 0) {
        return rows
          .filter((r): r is Extract<RenderRow, { kind: "channel" }> => r.kind === "channel")
          .map((r) => r.channel.index);
      }
      const row = rows.find((r) => localY >= r.y && localY < r.y + r.height);
      return row && row.kind === "channel" ? [row.channel.index] : [];
    },
    [rows]
  );

  // Synchronous nearest-edge search across channels (browser fallback path).
  const findNearestEdgeSync = useCallback(
    (channels: number[], rawSample: number, tol: number) => {
      let best: { channel: number; sample: number; level: number } | null = null;
      let bestDist = tol;
      for (const chIdx of channels) {
        const edges = queryEdgesSync(tab.id, chIdx, rawSample - tol, rawSample + tol);
        for (const e of edges) {
          const d = Math.abs(e.sample - rawSample);
          if (d <= bestDist) {
            bestDist = d;
            best = { channel: chIdx, sample: e.sample, level: e.level };
          }
        }
      }
      return best;
    },
    [tab.id]
  );

  const snapTolerance = useCallback(() => {
    const span = tab.viewport.endSample - tab.viewport.startSample;
    return Math.max(2, Math.ceil((12 / Math.max(1, canvasWidth)) * span));
  }, [tab.viewport.startSample, tab.viewport.endSample, canvasWidth]);

  // Move a cursor, snapping to the nearest real signal edge when snap is enabled.
  // In Tauri the edge lookup is async IPC, so a sequence guard drops stale replies
  // from earlier drag positions once a newer move has been issued.
  const moveCursorWithSnap = useCallback(
    (which: "A" | "B", rawSample: number, localY: number) => {
      const clamped = Math.max(0, Math.min(tab.recordedSampleCount, Math.round(rawSample)));
      const seq = ++snapSeqRef.current;
      if (!tab.snapEnabled) {
        onMoveCursor(which, clamped);
        return;
      }
      const channels = resolveSnapChannels(localY);
      if (channels.length === 0) {
        onMoveCursor(which, clamped);
        return;
      }
      const tol = snapTolerance();
      if (!isTauriRuntime()) {
        const hit = findNearestEdgeSync(channels, rawSample, tol);
        if (hit) {
          onMoveCursor(which, hit.sample, hit.channel, hit.level === 1 ? "R" : "F");
        } else {
          onMoveCursor(which, clamped);
        }
        return;
      }
      findNearestEdge(tab.id, channels, rawSample, tol)
        .then((hit) => {
          if (seq !== snapSeqRef.current) return;
          if (hit) {
            onMoveCursor(which, hit.sample, hit.channel, hit.level === 1 ? "R" : "F");
          } else {
            onMoveCursor(which, clamped);
          }
        })
        .catch(() => {
          if (seq === snapSeqRef.current) onMoveCursor(which, clamped);
        });
    },
    [tab.id, tab.recordedSampleCount, tab.snapEnabled, onMoveCursor, resolveSnapChannels, snapTolerance, findNearestEdgeSync]
  );

  // Move a persistent marker, snapping to real edges when Snap is enabled.
  const moveMarkerWithSnap = useCallback(
    (id: string, rawSample: number, localY: number) => {
      if (!onMoveMarker) return;
      const clamped = Math.max(0, Math.min(tab.recordedSampleCount, Math.round(rawSample)));
      const seq = ++snapSeqRef.current;
      if (!tab.snapEnabled) {
        onMoveMarker(id, clamped);
        return;
      }
      const channels = resolveSnapChannels(localY);
      if (channels.length === 0) {
        onMoveMarker(id, clamped);
        return;
      }
      const tol = snapTolerance();
      if (!isTauriRuntime()) {
        const hit = findNearestEdgeSync(channels, rawSample, tol);
        onMoveMarker(id, hit ? hit.sample : clamped);
        return;
      }
      findNearestEdge(tab.id, channels, rawSample, tol)
        .then((hit) => {
          if (seq !== snapSeqRef.current) return;
          onMoveMarker(id, hit ? hit.sample : clamped);
        })
        .catch(() => {
          if (seq === snapSeqRef.current) onMoveMarker(id, clamped);
        });
    },
    [tab.id, tab.recordedSampleCount, tab.snapEnabled, onMoveMarker, resolveSnapChannels, snapTolerance, findNearestEdgeSync]
  );

  // Render Time Ruler Canvas (2-lane layout: top 0..20px markers/cursors/span, bottom 21..44px timebase axis)
  useEffect(() => {
    const canvas = rulerCanvasRef.current;
    if (!canvas) return;
    const dpr = window.devicePixelRatio || 1;
    const h = 44;
    const laneSplitY = 20;
    if (canvas.width !== Math.floor(canvasWidth * dpr) || canvas.height !== Math.floor(h * dpr)) {
      canvas.width = Math.floor(canvasWidth * dpr);
      canvas.height = Math.floor(h * dpr);
    }
    const ctx = canvas.getContext("2d");
    if (!ctx) return;
    ctx.setTransform(dpr, 0, 0, dpr, 0, 0);

    const { bgSurface: bg, bgPanel, rowDiv, tickCol, textMuted, trigCol, curACol, curBCol } = palette;

    // Top annotation lane background + bottom timebase axis background
    ctx.fillStyle = bgPanel;
    ctx.fillRect(0, 0, canvasWidth, laneSplitY);
    ctx.fillStyle = bg;
    ctx.fillRect(0, laneSplitY, canvasWidth, h - laneSplitY);

    // Subtle divider separating marker/cursor lane from timebase axis
    ctx.strokeStyle = rowDiv;
    ctx.lineWidth = 1;
    ctx.beginPath();
    ctx.moveTo(0, laneSplitY + 0.5);
    ctx.lineTo(canvasWidth, laneSplitY + 0.5);
    ctx.stroke();

    // Choose clean engineering tick step
    const spanSec = Math.max(1e-9, (tab.viewport.endSample - tab.viewport.startSample) / tab.recordedSampleRate);
    const targetTicks = Math.max(4, Math.floor(canvasWidth / 110));
    const rawStepSec = spanSec / targetTicks;
    const mag = Math.pow(10, Math.floor(Math.log10(rawStepSec)));
    const norm = rawStepSec / mag;
    const stepMult = norm <= 1 ? 1 : norm <= 2 ? 2 : norm <= 5 ? 5 : 10;
    const stepSec = stepMult * mag;
    const stepSamples = stepSec * tab.recordedSampleRate;

    const triggerOrigin = tab.triggerSample ?? 0;
    const firstTick =
      Math.floor((tab.viewport.startSample - triggerOrigin) / stepSamples) * stepSamples +
      triggerOrigin;

    ctx.font = "500 10px 'JetBrains Mono', monospace";
    ctx.fillStyle = textMuted;
    ctx.strokeStyle = tickCol;
    ctx.lineWidth = 1;

    for (let s = firstTick; s <= tab.viewport.endSample + stepSamples; s += stepSamples) {
      const x = Math.round(sampleToX(s)) + 0.5;
      if (x < -40 || x > canvasWidth + 40) continue;
      ctx.beginPath();
      ctx.moveTo(x, h - 9);
      ctx.lineTo(x, h);
      ctx.stroke();

      // Minor sub-ticks
      for (let m = 1; m < 5; m++) {
        const mx = Math.round(sampleToX(s + (stepSamples * m) / 5)) + 0.5;
        if (mx >= 0 && mx <= canvasWidth) {
          ctx.beginPath();
          ctx.moveTo(mx, h - 4.5);
          ctx.lineTo(mx, h);
          ctx.stroke();
        }
      }

      ctx.fillText(
        formatRulerTick(s, tab.recordedSampleRate, tab.triggerSample, stepSec),
        x + 4,
        h - 10
      );
    }

    // Trigger T badge in top annotation lane + subtle stem to bottom edge
    if (tab.triggerSample !== null) {
      const tx = sampleToX(tab.triggerSample);
      if (tx >= -10 && tx <= canvasWidth + 10) {
        ctx.save();
        ctx.strokeStyle = trigCol;
        ctx.globalAlpha = 0.5;
        ctx.lineWidth = 1;
        ctx.beginPath();
        ctx.moveTo(Math.round(tx) + 0.5, 16);
        ctx.lineTo(Math.round(tx) + 0.5, h);
        ctx.stroke();
        ctx.restore();

        ctx.fillStyle = trigCol;
        ctx.beginPath();
        ctx.roundRect(tx - 7, 3, 14, 14, 2);
        ctx.fill();
        ctx.fillStyle = "#141416";
        ctx.font = "700 9.5px 'JetBrains Mono', monospace";
        ctx.textAlign = "center";
        ctx.fillText("T", tx, 13.5);
        ctx.textAlign = "left";
      }
    }

    // Persistent M1/M2 markers in top annotation lane + subtle stem
    const nextDrawnMarkers: { id: string; x1: number; x2: number }[] = [];
    for (const m of tab.markers) {
      const mx = sampleToX(m.sample);
      if (mx < -14 || mx > canvasWidth + 14) continue;
      ctx.save();
      ctx.strokeStyle = resolveSignalColorForTheme(m.color, theme);
      ctx.globalAlpha = 0.45;
      ctx.lineWidth = 1;
      ctx.beginPath();
      ctx.moveTo(Math.round(mx) + 0.5, 16);
      ctx.lineTo(Math.round(mx) + 0.5, h);
      ctx.stroke();
      ctx.restore();

      ctx.fillStyle = resolveSignalColorForTheme(m.color, theme);
      ctx.font = "700 9px 'JetBrains Mono', monospace";
      const pillW = Math.max(22, Math.ceil(ctx.measureText(m.label).width) + 10);
      nextDrawnMarkers.push({ id: m.id, x1: mx - pillW / 2, x2: mx + pillW / 2 });
      ctx.beginPath();
      ctx.roundRect(mx - pillW / 2, 3, pillW, 14, 2);
      ctx.fill();
      ctx.fillStyle = "#ffffff";
      ctx.textAlign = "center";
      ctx.fillText(m.label, mx, 13);
      ctx.textAlign = "left";
    }
    drawnMarkersRef.current = nextDrawnMarkers;

    // Cursor A & B ruler tags in top annotation lane + crisp pointer stem down to waveform
    if (tab.cursorsEnabled) {
      const axRaw = sampleToX(tab.cursorA.sample);
      const bxRaw = sampleToX(tab.cursorB.sample);
      const near = Math.abs(axRaw - bxRaw) < 16;
      const drawTag = (sample: number, label: string, color: string, tagOffset = 0) => {
        const cx = sampleToX(sample);
        if (cx < -10 || cx > canvasWidth + 10) return;
        const tagCx = cx + tagOffset;
        ctx.save();
        ctx.strokeStyle = color;
        ctx.globalAlpha = 0.65;
        ctx.lineWidth = 1.2;
        ctx.beginPath();
        ctx.moveTo(Math.round(cx) + 0.5, 16);
        ctx.lineTo(Math.round(cx) + 0.5, h);
        ctx.stroke();
        ctx.restore();

        ctx.fillStyle = color;
        ctx.beginPath();
        ctx.roundRect(tagCx - 7, 3, 14, 14, 2);
        ctx.fill();
        ctx.fillStyle = "#141416";
        ctx.font = "700 9.5px 'JetBrains Mono', monospace";
        ctx.textAlign = "center";
        ctx.fillText(label, tagCx, 13.5);
        ctx.textAlign = "left";
      };
      // When A and B nearly coincide, offset their tags apart so both stay visible/clickable.
      drawTag(tab.cursorA.sample, "A", curACol, near ? -14 : 0);
      drawTag(tab.cursorB.sample, "B", curBCol, near ? 14 : 0);
    }
  }, [
    tab.viewport.startSample,
    tab.viewport.endSample,
    tab.recordedSampleRate,
    tab.triggerSample,
    tab.markers,
    tab.cursorsEnabled,
    tab.cursorA.sample,
    tab.cursorB.sample,
    palette,
    canvasWidth,
    sampleToX,
  ]);

  // Render Main Waveform + Stacked Decoder Canvas (60fps Canvas 2D)
  useEffect(() => {
    const canvas = canvasRef.current;
    if (!canvas) return;
    const dpr = window.devicePixelRatio || 1;
    if (
      canvas.width !== Math.floor(canvasWidth * dpr) ||
      canvas.height !== Math.floor(totalHeight * dpr)
    ) {
      canvas.width = Math.floor(canvasWidth * dpr);
      canvas.height = Math.floor(totalHeight * dpr);
    }
    const ctx = canvas.getContext("2d");
    if (!ctx) return;
    drawnGlitchBadgesRef.current = [];
    ctx.setTransform(dpr, 0, 0, dpr, 0, 0);

    const {
      bgCanvas,
      bgSurface,
      rowDiv,
      gridCol,
      textPrimary,
      textMuted,
      accent,
      trigCol,
      curACol,
      curBCol,
      errCol,
      warnCol,
      pillBg,
      pillBorder,
      hlaBg,
    } = palette;

    // Clear background
    ctx.fillStyle = bgCanvas;
    ctx.fillRect(0, 0, canvasWidth, totalHeight);

    // Subtle vertical time grid
    const spanSec = Math.max(1e-9, (tab.viewport.endSample - tab.viewport.startSample) / tab.recordedSampleRate);
    const targetTicks = Math.max(4, Math.floor(canvasWidth / 110));
    const rawStepSec = spanSec / targetTicks;
    const mag = Math.pow(10, Math.floor(Math.log10(rawStepSec)));
    const norm = rawStepSec / mag;
    const stepSamples = (norm <= 1 ? 1 : norm <= 2 ? 2 : norm <= 5 ? 5 : 10) * mag * tab.recordedSampleRate;
    const triggerOrigin = tab.triggerSample ?? 0;
    const firstTick =
      Math.floor((tab.viewport.startSample - triggerOrigin) / stepSamples) * stepSamples +
      triggerOrigin;

    ctx.strokeStyle = gridCol;
    ctx.lineWidth = 1;
    for (let s = firstTick; s <= tab.viewport.endSample + stepSamples; s += stepSamples) {
      const x = Math.round(sampleToX(s)) + 0.5;
      if (x < 0 || x > canvasWidth) continue;
      ctx.beginPath();
      ctx.moveTo(x, 0);
      ctx.lineTo(x, totalHeight);
      ctx.stroke();
    }

    // Selected frame vertical correlation highlight band
    let selectedFrame: DecodedFrame | null = null;
    if (selectedFrameId) {
      for (const a of tab.analyzers) {
        const hit = a.frames.find((f) => f.id === selectedFrameId);
        if (hit) {
          selectedFrame = hit;
          break;
        }
      }
    }
    if (selectedFrame) {
      const sx1 = sampleToX(selectedFrame.startSample);
      const sx2 = Math.max(sx1 + 2, sampleToX(selectedFrame.endSample));
      ctx.fillStyle = theme === "dark" ? "rgba(20, 184, 166, 0.08)" : "rgba(13, 148, 136, 0.08)";
      ctx.fillRect(sx1, 0, sx2 - sx1, totalHeight);
    }

    // Cursor A-B shaded span band
    if (tab.cursorsEnabled) {
      const ax = sampleToX(tab.cursorA.sample);
      const bx = sampleToX(tab.cursorB.sample);
      const lo = Math.min(ax, bx);
      const hi = Math.max(ax, bx);
      ctx.fillStyle = theme === "dark" ? "rgba(255, 255, 255, 0.04)" : "rgba(24, 24, 27, 0.045)";
      ctx.fillRect(lo, 0, hi - lo, totalHeight);
    }

    // Draw rows
    const visSampleSpan = Math.max(1, tab.viewport.endSample - tab.viewport.startSample);
    const pxPerSample = canvasWidth / visSampleSpan;
    const numBins = Math.max(120, Math.min(2048, canvasWidth));
    const syncQStart = Math.max(0, Math.floor(tab.viewport.startSample));
    const syncQEnd = Math.min(
      Math.max(1, tab.recordedSampleCount),
      Math.max(syncQStart + 1, Math.ceil(tab.viewport.endSample))
    );
    const syncSpan = Math.max(1, syncQEnd - syncQStart);
    const syncNumBins =
      syncSpan <= 4096 && canvasWidth / visSampleSpan >= 0.45 ? syncSpan : numBins;

    for (const row of rows) {
      // Row separator
      ctx.strokeStyle = rowDiv;
      ctx.lineWidth = 1;
      ctx.beginPath();
      ctx.moveTo(0, row.y + row.height - 0.5);
      ctx.lineTo(canvasWidth, row.y + row.height - 0.5);
      ctx.stroke();

      if (row.kind === "group") {
        ctx.fillStyle = bgSurface;
        ctx.fillRect(0, row.y, canvasWidth, row.height - 1);
        continue;
      }

      if (row.kind === "channel") {
        const ch = row.channel;
        const pad = compactRows ? 4 : 7;
        const yHigh = Math.floor(row.y + pad) + 0.5;
        const yLow = Math.floor(row.y + row.height - pad) + 0.5;
        const activeCache = binsCache && binsCache.sessionId === tab.id ? binsCache : null;
        const binEntry = isTauriRuntime()
          ? activeCache && activeCache.byChannel[ch.index]
            ? {
                qStart: activeCache.qStart,
                qEnd: activeCache.qEnd,
                bins: activeCache.byChannel[ch.index],
              }
            : null
          : {
              qStart: syncQStart,
              qEnd: syncQEnd,
              bins: queryBinsSync(tab.id, ch.index, syncQStart, syncQEnd, syncNumBins),
            };

        if (binEntry && binEntry.bins.length > 0) {
          const { qStart, qEnd, bins } = binEntry;
          const binSpan = Math.max(1, qEnd - qStart);
          const binCount = bins.length;
          const binX = (idx: number) => sampleToX(qStart + (binSpan * idx) / binCount);

          // Restrict iteration to the visible slice of the 3x overscan window
          const startIdx = Math.max(
            0,
            Math.floor(((tab.viewport.startSample - qStart) / binSpan) * binCount) - 1
          );
          const endIdx = Math.min(
            binCount,
            Math.ceil(((tab.viewport.endSample - qStart) / binSpan) * binCount) + 1
          );

          if (startIdx < endIdx) {
            // Very subtle grounding tint under HIGH states (coalesced per contiguous HIGH run
            // to avoid sub-pixel overlap seams and reduce draw calls).
            ctx.fillStyle = resolveSignalColorForTheme(ch.color, theme);
            ctx.globalAlpha = theme === "dark" ? 0.038 : 0.055;
            let fillRunX0: number | null = null;
            let fillRunX1 = 0;
            const flushFillRun = () => {
              if (fillRunX0 !== null) {
                const clampedX0 = Math.max(0, fillRunX0);
                const clampedX1 = Math.min(canvasWidth, fillRunX1);
                if (clampedX1 > clampedX0) {
                  ctx.fillRect(clampedX0, yHigh, Math.max(0.75, clampedX1 - clampedX0), yLow - yHigh);
                }
                fillRunX0 = null;
              }
            };
            for (let i = startIdx; i < endIdx; i++) {
              const b = bins[i];
              if (b.max !== 1) {
                flushFillRun();
                continue;
              }
              const x0 = binX(i);
              const x1 = binX(i + 1);
              if (x1 < 0 || x0 > canvasWidth) {
                flushFillRun();
                continue;
              }
              if (b.hasTransition && b.edgeCount < 4) {
                const xm = (x0 + x1) * 0.5;
                if (b.first === 0 && b.last === 1) {
                  flushFillRun();
                  fillRunX0 = xm;
                  fillRunX1 = x1;
                } else if (b.first === 1 && b.last === 0) {
                  if (fillRunX0 === null) fillRunX0 = x0;
                  fillRunX1 = xm;
                  flushFillRun();
                } else {
                  if (fillRunX0 === null) fillRunX0 = x0;
                  fillRunX1 = x1;
                }
              } else {
                if (fillRunX0 === null) fillRunX0 = x0;
                fillRunX1 = x1;
              }
            }
            flushFillRun();
            ctx.globalAlpha = 1;

            // Crisp digital square-wave path (collapses consecutive flat bins into a single
            // horizontal segment so GPU path tessellation never creates uneven thickness artifacts).
            ctx.strokeStyle = resolveSignalColorForTheme(ch.color, theme);
            ctx.lineWidth = 1.5;
            ctx.beginPath();
            let prevY = bins[startIdx].first === 1 ? yHigh : yLow;
            let flatEndX: number | null = null;
            ctx.moveTo(binX(startIdx), prevY);

            const flushFlat = () => {
              if (flatEndX !== null) {
                ctx.lineTo(flatEndX, prevY);
                flatEndX = null;
              }
            };

            for (let i = startIdx; i < endIdx; i++) {
              const b = bins[i];
              const x0 = binX(i);
              const x1 = binX(i + 1);
              const yStart = b.first === 1 ? yHigh : yLow;
              const yEnd = b.last === 1 ? yHigh : yLow;

              if (b.hasTransition) {
                flushFlat();
                if (b.edgeCount >= 4) {
                  // High-density toggling band
                  ctx.stroke();
                  ctx.fillStyle = resolveSignalColorForTheme(ch.color, theme);
                  ctx.globalAlpha = theme === "dark" ? 0.36 : 0.32;
                  ctx.fillRect(x0, yHigh, Math.max(1.2, x1 - x0), yLow - yHigh);
                  ctx.globalAlpha = 1;
                  ctx.beginPath();
                  ctx.moveTo(x1, yEnd);
                  prevY = yEnd;
                } else {
                  const xm = (x0 + x1) * 0.5;
                  if (yStart !== prevY) ctx.lineTo(x0, yStart);
                  ctx.lineTo(xm, yStart);
                  ctx.lineTo(xm, b.min === 0 && b.max === 1 ? (yStart === yHigh ? yLow : yHigh) : yEnd);
                  ctx.lineTo(x1, yEnd);
                  prevY = yEnd;
                }
              } else if (yStart === prevY && yEnd === prevY) {
                flatEndX = x1;
              } else {
                flushFlat();
                if (yStart !== prevY) ctx.lineTo(x0, yStart);
                ctx.lineTo(x1, yEnd);
                prevY = yEnd;
              }
            }
            flushFlat();
            ctx.stroke();

            // PulseView-style per-sample dots when zoomed in far enough that each
            // sample is several pixels wide and bins are exact 1:1 per-sample.
            if (showSampleDots && pxPerSample >= 6 && binCount === binSpan) {
              const dotAlpha = Math.min(1, (pxPerSample - 5) / 5);
              const dotRadius = pxPerSample >= 14 ? 2.5 : 2.0;
              ctx.fillStyle = resolveSignalColorForTheme(ch.color, theme);
              ctx.globalAlpha = dotAlpha;
              ctx.beginPath();
              for (let i = startIdx; i < endIdx; i++) {
                const sx = binX(i);
                if (sx < -dotRadius || sx > canvasWidth + dotRadius) continue;
                const sy = bins[i].first === 1 ? yHigh : yLow;
                ctx.moveTo(sx + dotRadius, sy);
                ctx.arc(sx, sy, dotRadius, 0, Math.PI * 2);
              }
              ctx.fill();
              ctx.globalAlpha = 1;
            }
          }
        }

        // Draw anchored glitch highlights & non-overlapping callout badges on this channel
        // (binary-searched to visible viewport + pixel-culled so 100k+ glitches stay at 60fps)
        const chGlitches = glitchIndex.byChannel.get(ch.index);
        if (chGlitches && chGlitches.items.length > 0) {
          const gRange = visibleGlitchIndexRange(
            chGlitches.items,
            chGlitches.maxWidth,
            tab.viewport.startSample,
            tab.viewport.endSample
          );
          let focusedGlitch: (typeof tab.glitches)[number] | null = null;
          let lastHighlightX = -Infinity;
          let lastBadgeRightX = -Infinity;
          ctx.font = "600 9.5px 'JetBrains Mono', monospace";

          // Reserve the focused glitch's badge interval FIRST so zoomed-out
          // neighbor badges never overprint it (e.g. "GLITCH 1.0 µs s").
          let focusedBadgeInterval: { x1: number; x2: number } | null = null;
          if (activeGlitchId) {
            for (let gi = gRange.startIdx; gi < gRange.endIdx; gi++) {
              const g = chGlitches.items[gi];
              if (g.id === activeGlitchId) {
                focusedGlitch = g;
                const fgx2 = Math.max(sampleToX(g.startSample) + 3, sampleToX(g.endSample));
                const fText = `GLITCH ${g.widthUs.toFixed(1)} µs`;
                const fTw = ctx.measureText(fText).width + 10;
                const fBx = Math.min(canvasWidth - fTw - 4, Math.max(4, fgx2 + 5));
                focusedBadgeInterval = { x1: fBx - 6, x2: fBx + fTw + 6 };
                break;
              }
            }
          }

          for (let gi = gRange.startIdx; gi < gRange.endIdx; gi++) {
            const g = chGlitches.items[gi];
            const gx1 = sampleToX(g.startSample);
            const gx2 = Math.max(gx1 + 3, sampleToX(g.endSample));
            if (gx2 < -20 || gx1 > canvasWidth + 20) continue;
            if (g.id === activeGlitchId) {
              continue;
            }

            if (gx1 - lastHighlightX >= 3) {
              ctx.fillStyle = "rgba(239, 68, 68, 0.22)";
              ctx.fillRect(gx1 - 2, row.y + 1, gx2 - gx1 + 4, row.height - 2);
              ctx.strokeStyle = errCol;
              ctx.lineWidth = 1.2;
              ctx.strokeRect(gx1 - 2, row.y + 1.5, gx2 - gx1 + 4, row.height - 3);
              lastHighlightX = gx1;
            }

            // Only draw callout badge when it won't pile on top of the previous badge
            // or intersect the reserved focused badge interval.
            const approxBx = Math.max(4, gx2 + 5);
            if (approxBx > lastBadgeRightX + 8) {
              const badgeText = `GLITCH ${g.widthUs.toFixed(1)} µs`;
              const tw = ctx.measureText(badgeText).width + 10;
              const bx = Math.min(canvasWidth - tw - 4, approxBx);
              const intersectsFocused =
                focusedBadgeInterval !== null &&
                bx < focusedBadgeInterval.x2 &&
                bx + tw > focusedBadgeInterval.x1;
              if (!intersectsFocused && bx > lastBadgeRightX + 6) {
                const by = row.y + 3;
                ctx.fillStyle = errCol;
                ctx.beginPath();
                ctx.roundRect(bx, by, tw, 15, 3);
                ctx.fill();
                ctx.fillStyle = "#ffffff";
                ctx.fillText(badgeText, bx + 5, by + 10.5);
                drawnGlitchBadgesRef.current.push({
                  glitch: g,
                  x1: bx,
                  y1: by,
                  x2: bx + tw,
                  y2: by + 15,
                });
                lastBadgeRightX = bx + tw;
              }
            }
          }

          // Always render the focused glitch last/on top so it wins hit-tests.
          if (focusedGlitch) {
            const gx1 = sampleToX(focusedGlitch.startSample);
            const gx2 = Math.max(gx1 + 3, sampleToX(focusedGlitch.endSample));
            ctx.fillStyle = "rgba(239, 68, 68, 0.36)";
            ctx.fillRect(gx1 - 2, row.y + 1, gx2 - gx1 + 4, row.height - 2);
            ctx.strokeStyle = errCol;
            ctx.lineWidth = 1.8;
            ctx.strokeRect(gx1 - 2, row.y + 1.5, gx2 - gx1 + 4, row.height - 3);

            const badgeText = `GLITCH ${focusedGlitch.widthUs.toFixed(1)} µs`;
            const tw = ctx.measureText(badgeText).width + 10;
            const bx = Math.min(canvasWidth - tw - 4, Math.max(4, gx2 + 5));
            const by = row.y + 3;
            ctx.fillStyle = errCol;
            ctx.beginPath();
            ctx.roundRect(bx, by, tw, 15, 3);
            ctx.fill();
            ctx.fillStyle = "#ffffff";
            ctx.fillText(badgeText, bx + 5, by + 10.5);
            drawnGlitchBadgesRef.current.push({
              glitch: focusedGlitch,
              x1: bx,
              y1: by,
              x2: bx + tw,
              y2: by + 15,
            });
          }
        }

        // On-canvas pulse width measurement bracket when hovering a HIGH or LOW pulse
        if (hoverHud && hoverHud.channel === ch.index) {
          const px1 = sampleToX(hoverHud.pulseStart);
          const px2 = sampleToX(hoverHud.pulseEnd);
          const vx1 = Math.max(0, px1);
          const vx2 = Math.min(canvasWidth, px2);
          const visW = vx2 - vx1;
          if (visW > 0.5) {
            const bracketY = Math.round((yHigh + yLow) * 0.5) + 0.5;
            const pulseCol = hoverHud.level === 1 ? resolveSignalColorForTheme(ch.color, theme) : accent;

            ctx.save();
            ctx.fillStyle = pulseCol;
            ctx.globalAlpha = theme === "dark" ? 0.14 : 0.12;
            ctx.fillRect(vx1, yHigh, Math.max(1.5, visW), yLow - yHigh);

            ctx.globalAlpha = 0.95;
            ctx.strokeStyle = pulseCol;
            ctx.lineWidth = 1.25;
            ctx.beginPath();
            ctx.moveTo(vx1, bracketY);
            ctx.lineTo(vx2, bracketY);
            if (px1 >= 0 && px1 <= canvasWidth) {
              ctx.moveTo(px1, yHigh + 1);
              ctx.lineTo(px1, yLow - 1);
            }
            if (px2 >= 0 && px2 <= canvasWidth) {
              ctx.moveTo(px2, yHigh + 1);
              ctx.lineTo(px2, yLow - 1);
            }
            ctx.stroke();

            // Inline width badge centered on the pulse when wide enough on screen
            const label = `${hoverHud.bounded ? "" : "≥"}${formatDuration(hoverHud.widthSamples, tab.recordedSampleRate)}`;
            ctx.font = "600 9.5px 'JetBrains Mono', monospace";
            const labelW = ctx.measureText(label).width + 10;
            if (visW >= labelW + 10) {
              const midX = (vx1 + vx2) * 0.5;
              const pillH = 14;
              const pillX = midX - labelW * 0.5;
              const pillY = bracketY - pillH * 0.5;
              ctx.fillStyle = bgCanvas;
              ctx.beginPath();
              ctx.roundRect(pillX, pillY, labelW, pillH, 3);
              ctx.fill();
              ctx.strokeStyle = pulseCol;
              ctx.lineWidth = 1;
              ctx.stroke();
              ctx.fillStyle = textPrimary;
              ctx.textAlign = "center";
              ctx.fillText(label, midX, pillY + 10);
              ctx.textAlign = "left";
            }
            ctx.restore();
          }
        }
        continue;
      }

      // Dedicated Stacked Decoder Sub-Row (strictly below raw wire tracks)
      if (row.kind === "decoder") {
        const { analyzer, rowIndex } = row;
        const isHla = analyzer.kind === "js_hla";
        ctx.fillStyle = bgSurface;
        ctx.fillRect(0, row.y, canvasWidth, row.height - 1);

        const maxDur = analyzerMaxDurations.get(analyzer.id) ?? 0;
        const { startIdx, endIdx } = visibleFrameIndexRange(
          analyzer.frames,
          tab.viewport.startSample,
          tab.viewport.endSample,
          maxDur
        );

        const pillTop = row.y + 2.5;
        const pillH = row.height - 5.5;
        const midY = pillTop + pillH / 2;
        const chm = Math.min(5, pillH * 0.35);

        // Two-pass / coalesced draw: render standard span pills first while recording their
        // pixel bounds, then lay out point-event markers (I2C S / Sr / P) with 3-tier zoom LOD:
        // full non-overlapping badge -> slim color-coded bar -> hidden when zoomed out.
        const spanPills: { x1: number; x2: number; width: number }[] = [];
        const pointEvents: { frame: DecodedFrame; prevPillIdx: number; nextPillIdx: number }[] = [];
        let lastDenseNormalPx = -10;
        let lastDenseAlertPx = -10;

        for (let fi = startIdx; fi < endIdx; fi++) {
          const f = analyzer.frames[fi];
          if (f.row !== rowIndex) continue;
          if (f.endSample < tab.viewport.startSample || f.startSample > tab.viewport.endSample) {
            continue;
          }

          if (isPointEventFrame(f)) {
            pointEvents.push({
              frame: f,
              prevPillIdx: spanPills.length - 1,
              nextPillIdx: spanPills.length,
            });
            continue;
          }

          const rawX1 = sampleToX(f.startSample);
          const rawX2 = sampleToX(f.endSample);
          spanPills.push({ x1: rawX1, x2: rawX2, width: Math.max(0, rawX2 - rawX1) });

          const x1 = Math.max(-2, rawX1);
          const x2 = Math.min(canvasWidth + 2, rawX2);
          const pw = x2 - x1;
          if (pw < 1.5) {
            // Pixel-coalesce ultra-dense zoomed-out frames so 50k+ frames render at 60fps
            const pxCol = Math.floor(x1);
            const isAlert = f.severity === "warning" || f.severity === "error";
            if (isAlert) {
              if (pxCol - lastDenseAlertPx < 2) continue;
              lastDenseAlertPx = pxCol;
              ctx.fillStyle = f.severity === "error" ? errCol : warnCol;
              ctx.fillRect(x1, pillTop, 1.8, pillH);
            } else {
              if (pxCol - lastDenseNormalPx < 2) continue;
              lastDenseNormalPx = pxCol;
              ctx.fillStyle = row.groupColor ? resolveSignalColorForTheme(row.groupColor, theme) : accent;
              ctx.fillRect(x1, pillTop, 1.5, pillH);
            }
            continue;
          }

          const isSelected = f.id === selectedFrameId;
          const isDataNack = f.frameType === "data" && f.fields.ack === false;
          let fill = pillBg;
          let stroke = row.groupColor ? resolveSignalColorForTheme(row.groupColor, theme) : pillBorder;
          const textCol = textPrimary;

          if (isHla) {
            fill = hlaBg;
            stroke = accent;
          }
          if (f.severity === "warning" || isDataNack) {
            fill = theme === "dark" ? "rgba(229, 160, 13, 0.16)" : "rgba(180, 83, 9, 0.12)";
            stroke = warnCol;
          } else if (f.severity === "error") {
            fill = theme === "dark" ? "rgba(220, 74, 74, 0.2)" : "rgba(220, 38, 38, 0.12)";
            stroke = errCol;
          }

          // Hexagonal beveled protocol pill (classic logic analyzer diamond-end packet)
          const c = Math.min(chm, pw * 0.28);
          ctx.beginPath();
          ctx.moveTo(x1 + c, pillTop);
          ctx.lineTo(x2 - c, pillTop);
          ctx.lineTo(x2, midY);
          ctx.lineTo(x2 - c, pillTop + pillH);
          ctx.lineTo(x1 + c, pillTop + pillH);
          ctx.lineTo(x1, midY);
          ctx.closePath();

          ctx.fillStyle = fill;
          ctx.fill();
          ctx.strokeStyle = isSelected ? textPrimary : stroke;
          ctx.lineWidth = isSelected ? 1.8 : 1.1;
          ctx.stroke();

          const innerW = Math.max(0, pw - c * 2 - 2);
          if (innerW >= 9) {
            const full = formatFrameByRadix(f, analyzer.radix);
            ctx.font = `${isHla ? "600" : "500"} 10px 'JetBrains Mono', monospace`;
            ctx.fillStyle = textCol;

            let textToDraw = full;
            if (ctx.measureText(textToDraw).width > innerW) {
              // Try compact domain-aware label before falling back to ellipsis
              const compact = full
                .replace(/^'(.)'$/, "$1")
                .replace(/^W25Q Flash:\s*/i, "")
                .replace(/\s+ACK$/i, "✓")
                .replace(/\s+NACK$/i, "!")
                .replace(/^0x([0-9A-F]{2})\s+/i, "$1 ");
              textToDraw = compact;
              if (ctx.measureText(textToDraw).width > innerW) {
                let end = textToDraw.length;
                while (end > 1 && ctx.measureText(textToDraw.slice(0, end) + "…").width > innerW) {
                  end--;
                }
                textToDraw = end > 1 ? textToDraw.slice(0, end) + "…" : textToDraw.slice(0, 1);
              }
            }

            ctx.save();
            ctx.beginPath();
            ctx.rect(x1 + c + 1, pillTop, innerW, pillH);
            ctx.clip();
            ctx.textAlign = "center";
            ctx.fillText(textToDraw, (x1 + x2) / 2, midY + 3.5);
            ctx.restore();
            ctx.textAlign = "left";
          }
        }

        // Draw point-event markers (I2C START `S`, REPEATED START `Sr`, STOP `P`)
        // using 3-tier LOD: full non-overlapping badge -> slim color-coded bar -> hidden.
        if (pointEvents.length > 0) {
          let lastMarkerRightX = -Infinity;
          ctx.font = "700 10px 'JetBrains Mono', monospace";

          for (let pi = 0; pi < pointEvents.length; pi++) {
            const { frame: f, prevPillIdx, nextPillIdx } = pointEvents[pi];
            const centerX = sampleToX((f.startSample + f.endSample) * 0.5);
            if (centerX < -18 || centerX > canvasWidth + 18) continue;

            const prevPill = prevPillIdx >= 0 ? spanPills[prevPillIdx] : null;
            const nextPill = nextPillIdx < spanPills.length ? spanPills[nextPillIdx] : null;
            const adjWidths: number[] = [];
            if (prevPill) adjWidths.push(prevPill.width);
            if (nextPill) adjWidths.push(nextPill.width);
            // Prefer the tighter adjacent pill width so badges scale cleanly with the nearest byte pill
            const adjacentPillWidthPx = adjWidths.length > 0 ? Math.min(...adjWidths) : null;

            const nextCenterX =
              pi + 1 < pointEvents.length
                ? sampleToX(
                    (pointEvents[pi + 1].frame.startSample + pointEvents[pi + 1].frame.endSample) *
                      0.5
                  )
                : Infinity;

            const isSelected = f.id === selectedFrameId;
            const layout = layoutPointEventMarker({
              centerX,
              label: f.label,
              frameType: f.frameType,
              prevPillRightX: prevPill ? prevPill.x2 : null,
              nextPillLeftX: nextPill ? nextPill.x1 : null,
              adjacentPillWidthPx,
              lastMarkerRightX,
              nextEventCenterX: nextCenterX,
              isSelected,
            });

            if (layout.mode === "hidden") continue;

            const isStop = f.frameType === "stop";
            const isRepStart = f.frameType === "repeated_start";
            const strokeCol = isStop
              ? theme === "dark" ? "#fb7185" : "#e11d48"
              : isRepStart
                ? theme === "dark" ? "#38bdf8" : "#0284c7"
                : theme === "dark" ? "#34d399" : "#059669";
            const fillCol = isStop
              ? theme === "dark" ? "#2e1a1e" : "#ffe4e6"
              : isRepStart
                ? theme === "dark" ? "#192630" : "#e0f2fe"
                : theme === "dark" ? "#172923" : "#d1fae5";

            if (layout.mode === "slim") {
              // Intermediate zoom: crisp slim color-coded rounded marker bar in the seam
              ctx.beginPath();
              ctx.roundRect(layout.x1, pillTop + 1, layout.width, pillH - 2, 1.5);
              ctx.fillStyle = strokeCol;
              ctx.fill();
              if (isSelected) {
                ctx.strokeStyle = textPrimary;
                ctx.lineWidth = 1.2;
                ctx.stroke();
              }
              lastMarkerRightX = layout.x2;
              continue;
            }

            // Zoomed in: full readable pill badge positioned strictly outside adjacent pills
            ctx.beginPath();
            ctx.roundRect(layout.x1, pillTop, layout.width, pillH, 2);
            ctx.fillStyle = fillCol;
            ctx.fill();
            ctx.strokeStyle = isSelected ? textPrimary : strokeCol;
            ctx.lineWidth = isSelected ? 1.8 : 1.25;
            ctx.stroke();

            ctx.fillStyle = strokeCol;
            ctx.textAlign = "center";
            ctx.fillText(f.label, layout.centerX, midY + 3.5);
            ctx.textAlign = "left";
            lastMarkerRightX = layout.x2;
          }
        }
      }
    }

    // Trigger vertical dashed line
    if (tab.triggerSample !== null) {
      const tx = sampleToX(tab.triggerSample);
      if (tx >= 0 && tx <= canvasWidth) {
        const txAligned = Math.round(tx) + 0.5;
        ctx.save();
        ctx.strokeStyle = trigCol;
        ctx.lineWidth = 1.25;
        ctx.setLineDash([5, 4]);
        ctx.beginPath();
        ctx.moveTo(txAligned, 0);
        ctx.lineTo(txAligned, totalHeight);
        ctx.stroke();
        ctx.restore();
      }
    }

    // Persistent markers M1 / M2 vertical lines
    for (const m of tab.markers) {
      const mx = sampleToX(m.sample);
      if (mx < 0 || mx > canvasWidth) continue;
      const mxAligned = Math.round(mx) + 0.5;
      ctx.save();
      ctx.strokeStyle = resolveSignalColorForTheme(m.color, theme);
      ctx.lineWidth = 1.2;
      ctx.setLineDash([3, 3]);
      ctx.beginPath();
      ctx.moveTo(mxAligned, 0);
      ctx.lineTo(mxAligned, totalHeight);
      ctx.stroke();
      ctx.restore();
    }

    // Dual A / B Non-Trace-Hue Cursors with edge-snap dots
    if (tab.cursorsEnabled) {
      const drawCursor = (
        binding: CaptureTab["cursorA"],
        color: string
      ) => {
        const cx = sampleToX(binding.sample);
        if (cx < -2 || cx > canvasWidth + 2) return;
        ctx.strokeStyle = color;
        ctx.lineWidth = 1.5;
        ctx.beginPath();
        ctx.moveTo(Math.round(cx) + 0.5, 0);
        ctx.lineTo(Math.round(cx) + 0.5, totalHeight);
        ctx.stroke();

        // Highlight snapped edge target ring
        if (binding.snappedChannel !== undefined) {
          const r = rows.find(
            (rr) => rr.kind === "channel" && rr.channel.index === binding.snappedChannel
          );
          if (r) {
            const cy = r.y + r.height / 2;
            ctx.fillStyle = color;
            ctx.beginPath();
            ctx.arc(cx, cy, 3.8, 0, Math.PI * 2);
            ctx.fill();
            ctx.strokeStyle = bgCanvas;
            ctx.lineWidth = 1.2;
            ctx.stroke();
          }
        }
      };
      drawCursor(tab.cursorA, curACol);
      drawCursor(tab.cursorB, curBCol);
    }

    // Subtle hint if all channels filtered out
    if (rows.length === 0) {
      ctx.fillStyle = textMuted;
      ctx.font = "500 13px 'IBM Plex Sans', sans-serif";
      ctx.textAlign = "center";
      ctx.fillText("No visible channels match the current filter.", canvasWidth / 2, 80);
      ctx.textAlign = "left";
    }
  }, [
    tab.id,
    tab.recordedSampleRate,
    tab.recordedSampleCount,
    tab.triggerSample,
    tab.viewport.startSample,
    tab.viewport.endSample,
    tab.analyzers,
    tab.markers,
    tab.cursorsEnabled,
    tab.cursorA,
    tab.cursorB,
    theme,
    palette,
    rows,
    glitchIndex,
    analyzerMaxDurations,
    canvasWidth,
    totalHeight,
    binsCache,
    compactRows,
    selectedFrameId,
    activeGlitchId,
    hoverHud,
    sampleToX,
    canvasRef,
    showSampleDots,
  ]);

  // Gutter resize mouse handlers
  useEffect(() => {
    const onMove = (e: MouseEvent) => {
      if (!gutterResizeRef.current) return;
      const dx = e.clientX - gutterResizeRef.current.startX;
      const next = Math.max(165, Math.min(340, gutterResizeRef.current.startW + dx));
      onGutterWidthChange(next);
    };
    const onUp = () => {
      gutterResizeRef.current = null;
    };
    window.addEventListener("mousemove", onMove);
    window.addEventListener("mouseup", onUp);
    return () => {
      window.removeEventListener("mousemove", onMove);
      window.removeEventListener("mouseup", onUp);
    };
  }, [onGutterWidthChange]);

  // Non-passive native wheel listener so zoom/pan prevents simultaneous vertical track scrolling.
  // (React synthetic `onWheel` is passive in Chromium/WebView2, which ignores `preventDefault()`.)
  const wheelStateRef = useRef({
    startSample: tab.viewport.startSample,
    endSample: tab.viewport.endSample,
    recordedSampleCount: tab.recordedSampleCount,
    onViewportChange,
  });
  wheelStateRef.current = {
    startSample: tab.viewport.startSample,
    endSample: tab.viewport.endSample,
    recordedSampleCount: tab.recordedSampleCount,
    onViewportChange,
  };

  useEffect(() => {
    const onNativeWheel = (e: WheelEvent) => {
      const targetEl = (e.currentTarget as HTMLElement | null) ?? canvasHostRef.current;
      const rect = targetEl?.getBoundingClientRect();
      if (!rect) return;

      const state = wheelStateRef.current;
      const action = computeWheelViewportAction({
        deltaX: e.deltaX,
        deltaY: e.deltaY,
        deltaMode: e.deltaMode,
        shiftKey: e.shiftKey,
        altKey: e.altKey,
        ctrlKey: e.ctrlKey,
        metaKey: e.metaKey,
        localX: e.clientX - rect.left,
        canvasWidth: rect.width,
        startSample: state.startSample,
        endSample: state.endSample,
        recordedSampleCount: state.recordedSampleCount,
      });

      if (action.preventDefault) {
        e.preventDefault();
      }
      if (action.kind === "zoom" || action.kind === "pan") {
        state.onViewportChange(action.startSample, action.endSample, action.recordHistory);
      }
    };

    const host = canvasHostRef.current;
    const rulerWrap = rulerWrapRef.current;
    host?.addEventListener("wheel", onNativeWheel, { passive: false });
    rulerWrap?.addEventListener("wheel", onNativeWheel, { passive: false });
    return () => {
      host?.removeEventListener("wheel", onNativeWheel);
      rulerWrap?.removeEventListener("wheel", onNativeWheel);
    };
  }, []);

  const hitTestCanvasCursor = useCallback(
    (localX: number): "A" | "B" | null => {
      if (!tab.cursorsEnabled) return null;
      const ax = sampleToX(tab.cursorA.sample);
      const bx = sampleToX(tab.cursorB.sample);
      const distA = Math.abs(localX - ax);
      const distB = Math.abs(localX - bx);
      if (Math.min(distA, distB) > 8) return null;
      if (distA === distB) {
        // Exact coincidence (A == B): match the offset visual tags.
        return localX >= bx ? "B" : "A";
      }
      return distA < distB ? "A" : "B";
    },
    [tab.cursorsEnabled, tab.cursorA.sample, tab.cursorB.sample, sampleToX]
  );

  const hitTestRulerCursor = useCallback(
    (localX: number, localY: number): "A" | "B" | null => {
      if (!tab.cursorsEnabled || localY > 20) return null;
      const ax = sampleToX(tab.cursorA.sample);
      const bx = sampleToX(tab.cursorB.sample);
      const near = Math.abs(ax - bx) < 16;
      const tagAx = near ? Math.round(ax) - 14 : ax;
      const tagBx = near ? Math.round(bx) + 14 : bx;
      const distA = Math.abs(localX - tagAx);
      const distB = Math.abs(localX - tagBx);
      if (Math.min(distA, distB) > 8) return null;
      if (distA === distB) {
        return localX >= bx ? "B" : "A";
      }
      return distA < distB ? "A" : "B";
    },
    [tab.cursorsEnabled, tab.cursorA.sample, tab.cursorB.sample, sampleToX]
  );

  const handleCanvasMouseDown = (e: React.MouseEvent<HTMLDivElement>) => {
    const rect = canvasHostRef.current?.getBoundingClientRect();
    if (!rect) return;
    const localX = e.clientX - rect.left;
    const localY = e.clientY - rect.top;

    // Check if grabbing Cursor A or B handle (within 8px; nearest cursor wins
    // so B stays grabbable when A/B are only a few pixels apart at full fit)
    const hitCursor = hitTestCanvasCursor(localX);
    if (hitCursor) {
      dragModeRef.current = { kind: "cursor", which: hitCursor };
      document.body.style.cursor = "ew-resize";
      if (canvasHostRef.current) canvasHostRef.current.style.cursor = "ew-resize";
      return;
    }

    // Shift+drag or Ctrl+drag on a persistent marker vertical line in the canvas
    // lets you reposition markers without interfering with normal canvas panning.
    if (onMoveMarker && (e.shiftKey || e.ctrlKey || e.metaKey) && tab.markers.length > 0) {
      let bestId: string | null = null;
      let bestDist = 8;
      for (const m of tab.markers) {
        const d = Math.abs(localX - sampleToX(m.sample));
        if (d <= bestDist) {
          bestDist = d;
          bestId = m.id;
        }
      }
      if (bestId) {
        dragModeRef.current = { kind: "marker", id: bestId };
        document.body.style.cursor = "ew-resize";
        if (canvasHostRef.current) canvasHostRef.current.style.cursor = "ew-resize";
        setHoveredMarkerId(null);
        setMarkerMenu(null);
        return;
      }
    }

    // Exact drawn glitch badge hit-test first (reverse order: focused/last drawn wins).
    const badgeHit = [...drawnGlitchBadgesRef.current]
      .reverse()
      .find((b) => localX >= b.x1 && localX <= b.x2 && localY >= b.y1 && localY <= b.y2);
    if (badgeHit) {
      onSelectGlitch(badgeHit.glitch);
      return;
    }

    // Check if clicking a decoded protocol pill (including point-event badges S / Sr / P)
    const row = rows.find((r) => localY >= r.y && localY < r.y + r.height);

    // Tight glitch pulse hit on its channel row (badge rects already handled above;
    // no symmetric 90px left-side tolerance).
    if (row && row.kind === "channel") {
      const chGlitches = glitchIndex.byChannel.get(row.channel.index);
      if (chGlitches && chGlitches.items.length > 0) {
        const gRange = visibleGlitchIndexRange(
          chGlitches.items,
          chGlitches.maxWidth,
          tab.viewport.startSample,
          tab.viewport.endSample
        );
        let best: GlitchPulse | null = null;
        let bestDist = Infinity;
        for (let gi = gRange.startIdx; gi < gRange.endIdx; gi++) {
          const g = chGlitches.items[gi];
          const gx1 = sampleToX(g.startSample);
          const gx2 = Math.max(gx1 + 3, sampleToX(g.endSample));
          if (localX >= gx1 - 6 && localX <= gx2 + 6 && localY >= row.y && localY <= row.y + row.height) {
            const dist = Math.abs(localX - gx1);
            if (dist < bestDist) {
              best = g;
              bestDist = dist;
            }
          }
        }
        if (best) {
          onSelectGlitch(best);
          return;
        }
      }
    }

    if (row && row.kind === "decoder") {
      const sa = xToSample(localX);
      const maxDur = analyzerMaxDurations.get(row.analyzer.id) ?? 0;
      const hitTolSa = (12 / Math.max(1, canvasWidth)) * Math.max(1, tab.viewport.endSample - tab.viewport.startSample);
      const { startIdx, endIdx } = visibleFrameIndexRange(
        row.analyzer.frames,
        sa - hitTolSa,
        sa + hitTolSa,
        maxDur
      );
      let pointHit: DecodedFrame | null = null;
      let spanHit: DecodedFrame | null = null;
      for (let fi = startIdx; fi < endIdx; fi++) {
        const f = row.analyzer.frames[fi];
        if (f.row !== row.rowIndex) continue;
        if (isPointEventFrame(f)) {
          const cx = sampleToX((f.startSample + f.endSample) * 0.5);
          if (Math.abs(localX - cx) <= 11) {
            pointHit = f;
            break;
          }
        } else if (sa >= f.startSample && sa <= f.endSample) {
          spanHit = f;
        }
      }
      const hit = pointHit ?? spanHit;
      if (hit) {
        onSelectFrame(hit);
        return;
      }
    }

    // Start pan drag
    hoverReqSeqRef.current++;
    if (hoverHud) setHoverHud(null);
    dragModeRef.current = {
      kind: "pan",
      startX: e.clientX,
      startSa: tab.viewport.startSample,
      endSa: tab.viewport.endSample,
    };
    document.body.style.cursor = "grabbing";
    if (canvasHostRef.current) canvasHostRef.current.style.cursor = "grabbing";
  };

  const applyPulseToHud = useCallback(
    (
      pulse: PulseInspection | null,
      fallbackName: string,
      sample: number,
      hudX: number,
      hudY: number
    ) => {
      if (!pulse) {
        setHoverHud(null);
        return;
      }
      setHoverHudPos({ x: hudX, y: hudY });
      setHoverHud({
        channel: pulse.channel,
        channelName: fallbackName || pulse.channelName,
        level: pulse.level,
        bounded: pulse.bounded,
        sample,
        pulseStart: pulse.startSample,
        pulseEnd: pulse.endSample,
        widthSamples: pulse.widthSamples,
        widthUs: pulse.widthUs,
        periodUs: pulse.periodUs,
        freqHz: pulse.freqHz,
        dutyPercent: pulse.dutyPercent,
        clientX: hudX,
        clientY: hudY,
      });
    },
    []
  );

  const handleCanvasMouseMove = (e: React.MouseEvent<HTMLDivElement>) => {
    const rect = canvasHostRef.current?.getBoundingClientRect();
    if (!rect) return;
    const localX = e.clientX - rect.left;
    const localY = e.clientY - rect.top;

    if (dragModeRef.current) {
      // Cursor and marker drags are driven solely by the window mousemove listener below
      // (handles pointers leaving the canvas / up in the ruler); handling them
      // here too would double every IPC call per mousemove event.
      if (dragModeRef.current.kind === "cursor" || dragModeRef.current.kind === "marker") {
        return;
      }
      const dx = e.clientX - dragModeRef.current.startX;
      const span = dragModeRef.current.endSa - dragModeRef.current.startSa;
      const deltaSa = -(dx / Math.max(1, canvasWidth)) * span;
      let ns = dragModeRef.current.startSa + deltaSa;
      let ne = dragModeRef.current.endSa + deltaSa;
      if (ns < 0) {
        ne -= ns;
        ns = 0;
      }
      if (ne > tab.recordedSampleCount) {
        ns -= ne - tab.recordedSampleCount;
        ne = tab.recordedSampleCount;
      }
      const nextStart = Math.max(0, ns);
      const nextEnd = Math.min(tab.recordedSampleCount, ne);
      pendingPanRef.current = { start: nextStart, end: nextEnd };
      if (panRafRef.current === null) {
        panRafRef.current = requestAnimationFrame(() => {
          panRafRef.current = null;
          const pending = pendingPanRef.current;
          pendingPanRef.current = null;
          if (pending) {
            onViewportChange(pending.start, pending.end, false);
          }
        });
      }
      return;
    }

    // Update pointer cursor directly (zero React re-render overhead): show ew-resize
    // over draggable A/B cursor lines (or persistent marker lines while holding Shift/Ctrl),
    // else fall back to default crosshair.
    if (canvasHostRef.current) {
      const notJumpBtn = !(e.target as HTMLElement | null)?.closest(".activity-jump-btn");
      const overCursor = notJumpBtn && hitTestCanvasCursor(localX) !== null;
      const overModMarker =
        notJumpBtn &&
        Boolean(onMoveMarker) &&
        (e.shiftKey || e.ctrlKey || e.metaKey) &&
        tab.markers.some((m) => Math.abs(localX - sampleToX(m.sample)) <= 8);
      canvasHostRef.current.style.cursor = overCursor || overModMarker ? "ew-resize" : "";
    }

    const row = rows.find((r) => localY >= r.y && localY < r.y + r.height);
    if (!row || row.kind !== "channel") {
      hoverReqSeqRef.current++;
      if (hoveredChannel !== null) setHoveredChannel(null);
      if (hoverHud) setHoverHud(null);
      return;
    }

    if (hoveredChannel !== row.channel.index) {
      setHoveredChannel(row.channel.index);
    }

    // Do not show pulse HUD while directly hovering an edge-jump pill
    if ((e.target as HTMLElement | null)?.closest(".activity-jump-btn")) {
      hoverReqSeqRef.current++;
      if (hoverHud) setHoverHud(null);
      return;
    }

    if (row.channel.edgeCount < 1 || tab.recordedSampleCount <= 0) {
      hoverReqSeqRef.current++;
      if (hoverHud) setHoverHud(null);
      return;
    }

    const sa = Math.max(0, Math.min(tab.recordedSampleCount - 1, Math.floor(xToSample(localX))));
    const hudX = Math.min(Math.max(8, canvasWidth - 310), Math.max(10, localX + 14));
    const hudY = row.y >= 32 ? row.y - 28 : row.y + row.height + 6;

    // Zero-IPC, zero-canvas-redraw fast path while cursor remains inside the same pulse
    if (
      hoverHud &&
      hoverHud.channel === row.channel.index &&
      sa >= hoverHud.pulseStart &&
      sa < hoverHud.pulseEnd
    ) {
      setHoverHudPos((prev) => (prev.x === hudX && prev.y === hudY ? prev : { x: hudX, y: hudY }));
      return;
    }

    if (!isTauriRuntime()) {
      const pulse = inspectPulseAtSync(tab.id, row.channel.index, sa);
      applyPulseToHud(pulse, row.channel.name, sa, hudX, hudY);
      return;
    }

    const seq = ++hoverReqSeqRef.current;
    const chIdx = row.channel.index;
    const chName = row.channel.name;
    inspectPulseAt(tab.id, chIdx, sa)
      .then((pulse) => {
        if (seq !== hoverReqSeqRef.current) return;
        applyPulseToHud(pulse, chName, sa, hudX, hudY);
      })
      .catch(() => {
        if (seq === hoverReqSeqRef.current) setHoverHud(null);
      });
  };

  const handleCanvasMouseUp = () => {
    dragModeRef.current = null;
    document.body.style.cursor = "";
    if (canvasHostRef.current) canvasHostRef.current.style.cursor = "";
    if (rulerWrapRef.current) rulerWrapRef.current.style.cursor = "";
  };

  // Track active pan/cursor drags on window so leaving the canvas mid-drag doesn't abort.
  useEffect(() => {
    const onMove = (e: MouseEvent) => {
      const drag = dragModeRef.current;
      if (!drag) return;
      const rect = canvasHostRef.current?.getBoundingClientRect();
      if (!rect) return;
      const localX = e.clientX - rect.left;
      const localY = e.clientY - rect.top;
      if (drag.kind === "cursor") {
        moveCursorWithSnap(drag.which, xToSample(localX), localY);
        return;
      }
      if (drag.kind === "marker") {
        moveMarkerWithSnap(drag.id, xToSample(localX), localY);
        return;
      }
      const dx = e.clientX - drag.startX;
      const span = drag.endSa - drag.startSa;
      const deltaSa = -(dx / Math.max(1, canvasWidth)) * span;
      let ns = drag.startSa + deltaSa;
      let ne = drag.endSa + deltaSa;
      if (ns < 0) {
        ne -= ns;
        ns = 0;
      }
      if (ne > tab.recordedSampleCount) {
        ns -= ne - tab.recordedSampleCount;
        ne = tab.recordedSampleCount;
      }
      onViewportChange(Math.max(0, ns), Math.min(tab.recordedSampleCount, ne), false);
    };
    const onUp = () => {
      if (dragModeRef.current) {
        dragModeRef.current = null;
        document.body.style.cursor = "";
        if (canvasHostRef.current) canvasHostRef.current.style.cursor = "";
        if (rulerWrapRef.current) rulerWrapRef.current.style.cursor = "";
      }
    };
    window.addEventListener("mousemove", onMove);
    window.addEventListener("mouseup", onUp);
    return () => {
      window.removeEventListener("mousemove", onMove);
      window.removeEventListener("mouseup", onUp);
      if (dragModeRef.current) {
        document.body.style.cursor = "";
      }
    };
  }, [moveCursorWithSnap, moveMarkerWithSnap, xToSample, canvasWidth, tab.recordedSampleCount, onViewportChange]);

  // Dismiss ruler marker context popover on outside click or Escape
  useEffect(() => {
    if (!markerMenu) return;
    const onWindowMouseDown = (e: MouseEvent) => {
      if ((e.target as HTMLElement | null)?.closest(".ruler-marker-menu")) return;
      setMarkerMenu(null);
    };
    const onWindowKeyDown = (e: KeyboardEvent) => {
      if (e.key === "Escape") setMarkerMenu(null);
    };
    window.addEventListener("mousedown", onWindowMouseDown);
    window.addEventListener("keydown", onWindowKeyDown);
    return () => {
      window.removeEventListener("mousedown", onWindowMouseDown);
      window.removeEventListener("keydown", onWindowKeyDown);
    };
  }, [markerMenu]);

  const hitTestRulerMarker = useCallback((localX: number, localY: number): string | null => {
    if (localY < 1 || localY > 19) return null;
    const items = drawnMarkersRef.current;
    for (let i = items.length - 1; i >= 0; i--) {
      if (localX >= items[i].x1 - 2 && localX <= items[i].x2 + 2) {
        return items[i].id;
      }
    }
    return null;
  }, []);

  const handleRulerMouseDown = (e: React.MouseEvent<HTMLDivElement>) => {
    // Second click of a double-click must not start a cursor drag near an A/B tag;
    // the dblclick handler below turns it into a marker instead.
    if (e.detail >= 2) return;
    if ((e.target as HTMLElement | null)?.closest("button, .ruler-marker-menu")) return;
    const rect = rulerWrapRef.current?.getBoundingClientRect();
    if (!rect) return;
    const localX = e.clientX - rect.left;
    const localY = e.clientY - rect.top;

    // Middle-click on a persistent marker tag deletes it immediately
    if (e.button === 1 && onRemoveMarker) {
      const hitMarkerId = hitTestRulerMarker(localX, localY);
      if (hitMarkerId) {
        e.preventDefault();
        onRemoveMarker(hitMarkerId);
        setHoveredMarkerId(null);
        setMarkerMenu(null);
        return;
      }
    }

    if (e.button !== 0) return;
    if (markerMenu) setMarkerMenu(null);

    const hitCursor = hitTestRulerCursor(localX, localY);
    if (hitCursor) {
      dragModeRef.current = { kind: "cursor", which: hitCursor };
      document.body.style.cursor = "ew-resize";
      if (rulerWrapRef.current) rulerWrapRef.current.style.cursor = "ew-resize";
      if (hoveredMarkerId !== null) setHoveredMarkerId(null);
      return;
    }

    if (onMoveMarker) {
      const hitMarkerId = hitTestRulerMarker(localX, localY);
      if (hitMarkerId) {
        dragModeRef.current = { kind: "marker", id: hitMarkerId };
        document.body.style.cursor = "ew-resize";
        if (rulerWrapRef.current) rulerWrapRef.current.style.cursor = "ew-resize";
        setHoveredMarkerId(null);
        setMarkerMenu(null);
      }
    }
  };

  const handleRulerMouseMove = (e: React.MouseEvent<HTMLDivElement>) => {
    if (dragModeRef.current) return;
    const wrap = rulerWrapRef.current;
    if (!wrap) return;
    const targetEl = e.target as HTMLElement | null;
    if (targetEl?.closest(".ruler-marker-hover-pill, .ruler-marker-menu")) {
      wrap.style.cursor = "";
      return;
    }
    if (targetEl?.closest("button")) {
      wrap.style.cursor = "";
      if (hoveredMarkerId !== null) setHoveredMarkerId(null);
      return;
    }
    const rect = wrap.getBoundingClientRect();
    const localX = e.clientX - rect.left;
    const localY = e.clientY - rect.top;
    if (hitTestRulerCursor(localX, localY) !== null) {
      wrap.style.cursor = "ew-resize";
      if (hoveredMarkerId !== null) setHoveredMarkerId(null);
      return;
    }
    wrap.style.cursor = "";
    if (onRemoveMarker || onMoveMarker) {
      const hitMarkerId = hitTestRulerMarker(localX, localY);
      if (hitMarkerId && onMoveMarker) {
        wrap.style.cursor = "ew-resize";
      }
      if (hitMarkerId !== hoveredMarkerId) {
        setHoveredMarkerId(hitMarkerId);
      }
    }
  };

  const handleRulerMouseLeave = () => {
    if (dragModeRef.current) return;
    if (rulerWrapRef.current) rulerWrapRef.current.style.cursor = "";
    if (hoveredMarkerId !== null) setHoveredMarkerId(null);
  };

  const handleRulerContextMenu = (e: React.MouseEvent<HTMLDivElement>) => {
    if (!onRemoveMarker) return;
    const rect = rulerWrapRef.current?.getBoundingClientRect();
    if (!rect) return;
    const localX = e.clientX - rect.left;
    const localY = e.clientY - rect.top;
    const hitMarkerId = hitTestRulerMarker(localX, localY);
    if (!hitMarkerId) return;
    e.preventDefault();
    const m = tab.markers.find((item) => item.id === hitMarkerId);
    if (!m) return;
    setMarkerMenu({ id: m.id, x: sampleToX(m.sample) });
  };

  const handleRulerDoubleClick = (e: React.MouseEvent<HTMLDivElement>) => {
    if ((e.target as HTMLElement | null)?.closest("button, .ruler-marker-hover-pill, .ruler-marker-menu")) return;
    if (!onAddMarkerAtSample || tab.recordedSampleCount <= 0) return;
    const rect = e.currentTarget.getBoundingClientRect();
    const localX = e.clientX - rect.left;
    const rawSample = xToSample(localX);
    const clamped = Math.max(0, Math.min(tab.recordedSampleCount, Math.round(rawSample)));
    if (!tab.snapEnabled) {
      onAddMarkerAtSample(clamped);
      return;
    }
    // Ruler sits above the canvas rows, so snap across all visible channels.
    const channels = resolveSnapChannels(-1);
    if (channels.length === 0) {
      onAddMarkerAtSample(clamped);
      return;
    }
    const tol = snapTolerance();
    if (!isTauriRuntime()) {
      const hit = findNearestEdgeSync(channels, rawSample, tol);
      onAddMarkerAtSample(hit ? hit.sample : clamped);
      return;
    }
    findNearestEdge(tab.id, channels, rawSample, tol)
      .then((hit) => {
        onAddMarkerAtSample(hit ? hit.sample : clamped);
      })
      .catch(() => {
        onAddMarkerAtSample(clamped);
      });
  };

  const handleJumpToActivity = useCallback(
    (btn: ActivityJumpButtonSpec) => {
      hoverReqSeqRef.current++;
      setHoverHud(null);
      const next = computeActivityJumpViewport(
        btn.direction,
        btn.targetSample,
        tab.viewport.startSample,
        tab.viewport.endSample,
        tab.recordedSampleCount
      );
      onViewportChange(next.startSample, next.endSample, true);
    },
    [tab.viewport.startSample, tab.viewport.endSample, tab.recordedSampleCount, onViewportChange]
  );

  // Compute edge-adjacent / border-pinned "Jump to Prev / Next Activity" buttons per channel row
  const activityJumpOverlays = useMemo(() => {
    const out: {
      btn: ActivityJumpButtonSpec;
      rowY: number;
      rowHeight: number;
      channelName: string;
      channelColor: string;
    }[] = [];
    for (const row of rows) {
      if (row.kind !== "channel") continue;
      const bounds = activityBounds[row.channel.index];
      if (!bounds) continue;
      const buttons = computeChannelJumpButtons({
        bounds,
        startSample: tab.viewport.startSample,
        endSample: tab.viewport.endSample,
        canvasWidth,
        isHovered: hoveredChannel === row.channel.index,
      });
      for (const btn of buttons) {
        out.push({
          btn,
          rowY: row.y,
          rowHeight: row.height,
          channelName: row.channel.name,
          channelColor: resolveSignalColorForTheme(row.channel.color, theme),
        });
      }
    }
    return out;
  }, [
    rows,
    activityBounds,
    tab.viewport.startSample,
    tab.viewport.endSample,
    canvasWidth,
    hoveredChannel,
    theme,
  ]);

  // Cursor span pill coordinates & off-screen directional chips
  const ax = sampleToX(tab.cursorA.sample);
  const bx = sampleToX(tab.cursorB.sample);
  const aOffLeft = tab.cursorsEnabled && ax < 0;
  const aOffRight = tab.cursorsEnabled && ax > canvasWidth;
  const bOffLeft = tab.cursorsEnabled && bx < 0;
  const bOffRight = tab.cursorsEnabled && bx > canvasWidth;
  const deltaSamples = Math.abs(tab.cursorB.sample - tab.cursorA.sample);
  const deltaSec = deltaSamples / tab.recordedSampleRate;
  const spanMidX = Math.max(125, Math.min(canvasWidth - 135, (ax + bx) / 2));
  const hoveredMarker =
    (onRemoveMarker || onMoveMarker) && hoveredMarkerId
      ? tab.markers.find((m) => m.id === hoveredMarkerId) ?? null
      : null;
  const hoveredMarkerX = hoveredMarker ? sampleToX(hoveredMarker.sample) : -999;
  const menuMarker =
    onRemoveMarker && markerMenu
      ? tab.markers.find((m) => m.id === markerMenu.id) ?? null
      : null;

  return (
    <section className="waveform-section" aria-label="Waveform and stacked protocol viewport">
      {/* Time Ruler Row */}
      <div className="ruler-row">
        <div className="ruler-gutter-head" style={{ width: gutterWidth }}>
          <span style={{ fontWeight: 600 }}>Channels</span>
          <span className="mono" style={{ fontSize: 10 }}>
            {tab.triggerSample !== null
              ? `T = ${formatTimeUs(tab.triggerSample, tab.recordedSampleRate, 0)}`
              : "t = 0 s"}
          </span>
        </div>
        <div
          ref={rulerWrapRef}
          className="ruler-canvas-wrap"
          onMouseDown={handleRulerMouseDown}
          onMouseMove={handleRulerMouseMove}
          onMouseLeave={handleRulerMouseLeave}
          onContextMenu={handleRulerContextMenu}
          onDoubleClick={handleRulerDoubleClick}
        >
          <div style={{ position: "relative", width: canvasWidth, height: "100%" }}>
            <canvas
              ref={rulerCanvasRef}
              style={{ width: canvasWidth, height: "100%", display: "block" }}
            />

            {/* Interactive Hover Pill for Persistent Marker Tag (drag label to move, × to delete) */}
            {hoveredMarker &&
              (onRemoveMarker || onMoveMarker) &&
              hoveredMarkerX >= -14 &&
              hoveredMarkerX <= canvasWidth + 14 && (
                <div
                  className="ruler-marker-hover-pill"
                  style={{
                    left: Math.max(24, Math.min(canvasWidth - 24, hoveredMarkerX)),
                    background: resolveSignalColorForTheme(hoveredMarker.color, theme),
                    cursor: onMoveMarker ? "ew-resize" : "default",
                  }}
                  title={
                    onMoveMarker
                      ? `Drag to move ${hoveredMarker.label} · Click × or middle-click to delete`
                      : `Click × or middle-click to delete ${hoveredMarker.label}`
                  }
                  onMouseDown={(e) => {
                    if ((e.target as HTMLElement | null)?.closest("button")) return;
                    if (e.button === 1 && onRemoveMarker) {
                      e.preventDefault();
                      e.stopPropagation();
                      onRemoveMarker(hoveredMarker.id);
                      setHoveredMarkerId(null);
                      setMarkerMenu(null);
                      return;
                    }
                    if (e.button === 0 && onMoveMarker) {
                      e.preventDefault();
                      e.stopPropagation();
                      dragModeRef.current = { kind: "marker", id: hoveredMarker.id };
                      document.body.style.cursor = "ew-resize";
                      if (rulerWrapRef.current) rulerWrapRef.current.style.cursor = "ew-resize";
                      setHoveredMarkerId(null);
                      setMarkerMenu(null);
                    }
                  }}
                  onContextMenu={(e) => {
                    if (!onRemoveMarker) return;
                    e.preventDefault();
                    e.stopPropagation();
                    setMarkerMenu({ id: hoveredMarker.id, x: hoveredMarkerX });
                  }}
                  onMouseLeave={() => setHoveredMarkerId(null)}
                >
                  <span>{hoveredMarker.label}</span>
                  {onRemoveMarker && (
                    <button
                      type="button"
                      className="ruler-marker-delete-btn"
                      aria-label={`Delete marker ${hoveredMarker.label}`}
                      title={`Delete marker ${hoveredMarker.label}`}
                      onClick={(e) => {
                        e.stopPropagation();
                        onRemoveMarker(hoveredMarker.id);
                        setHoveredMarkerId(null);
                        setMarkerMenu(null);
                      }}
                    >
                      ×
                    </button>
                  )}
                </div>
              )}

            {/* Right-click Popover Menu for Persistent Marker Tag */}
            {menuMarker && onRemoveMarker && (
              <div
                className="ruler-marker-menu"
                style={{
                  left: Math.max(48, Math.min(canvasWidth - 48, markerMenu?.x ?? 48)),
                }}
              >
                <button
                  type="button"
                  className="ruler-marker-menu-btn"
                  onClick={() => {
                    onRemoveMarker(menuMarker.id);
                    setMarkerMenu(null);
                    setHoveredMarkerId(null);
                  }}
                >
                  Delete {menuMarker.label}
                </button>
              </div>
            )}

            {/* Floating Cursor A–B Measurement Span Pill */}
            {tab.cursorsEnabled && !(aOffLeft && bOffLeft) && !(aOffRight && bOffRight) && (
              <div className="cursor-span-pill" style={{ left: spanMidX }}>
                <span style={{ color: "var(--cursor-a)", fontWeight: 700 }}>A↔B</span>
                <span>Δt: {formatDuration(deltaSamples, tab.recordedSampleRate)}</span>
                {deltaSec > 0 && (
                  <span style={{ color: "var(--text-secondary)" }}>
                    ({formatFrequency(1 / deltaSec)})
                  </span>
                )}
                <button
                  type="button"
                  className="span-mini-action"
                  onClick={onZoomToCursors}
                  title="Zoom viewport to Cursor A–B range"
                >
                  Zoom
                </button>
                <button
                  type="button"
                  className="span-mini-action"
                  onClick={onAddMarkerAtCursorA}
                  aria-label="Add marker at Cursor A"
                  title="Drop persistent marker at Cursor A"
                >
                  +M
                </button>
              </div>
            )}

            {/* Off-screen cursor directional chips */}
            {aOffLeft && (
              <button
                type="button"
                className="offscreen-chip"
                style={{ left: 6, borderColor: "var(--cursor-a)", color: "var(--cursor-a)" }}
                onClick={() => onJumpToSample(tab.cursorA.sample)}
              >
                ◀ A
              </button>
            )}
            {bOffLeft && (
              <button
                type="button"
                className="offscreen-chip"
                style={{ left: aOffLeft ? 48 : 6, borderColor: "var(--cursor-b)", color: "var(--cursor-b)" }}
                onClick={() => onJumpToSample(tab.cursorB.sample)}
              >
                ◀ B
              </button>
            )}
            {aOffRight && (
              <button
                type="button"
                className="offscreen-chip"
                style={{ right: bOffRight ? 48 : 6, borderColor: "var(--cursor-a)", color: "var(--cursor-a)" }}
                onClick={() => onJumpToSample(tab.cursorA.sample)}
              >
                A ▶
              </button>
            )}
            {bOffRight && (
              <button
                type="button"
                className="offscreen-chip"
                style={{ right: 6, borderColor: "var(--cursor-b)", color: "var(--cursor-b)" }}
                onClick={() => onJumpToSample(tab.cursorB.sample)}
              >
                B ▶
              </button>
            )}
          </div>
        </div>
      </div>

      {/* Scrollable Synchronized Left Gutter + Waveform Canvas */}
      <div className="tracks-scroll-area">
        {/* Pinned Left Channel Gutter */}
        <div className="channel-gutter" style={{ width: gutterWidth, height: totalHeight }}>
          {rows.map((row) => {
            if (row.kind === "group") {
              const totalVis = tab.channels.filter(
                (c) => c.groupId === row.group.id && c.visible
              ).length;
              const qFilter = channelFilter.trim().toLowerCase();
              const shownCount = qFilter
                ? tab.channels.filter(
                    (c) =>
                      c.groupId === row.group.id &&
                      c.visible &&
                      (c.name.toLowerCase().includes(qFilter) || `d${c.index}`.includes(qFilter))
                  ).length
                : totalVis;
              const gCount = shownCount;
              return (
                <div
                  key={row.group.id}
                  className="bus-group-row"
                  style={{ height: row.height }}
                  onClick={() => onToggleGroupCollapsed(row.group.id)}
                  title={`Click to ${row.group.collapsed ? "expand" : "collapse"} ${row.group.name}`}
                >
                  <span style={{ display: "inline-flex", alignItems: "center", gap: 5 }}>
                    {row.group.collapsed ? <ChevronRight size={12} /> : <ChevronDown size={12} />}
                    <span
                      style={{
                        width: 7,
                        height: 7,
                        borderRadius: 2,
                        background: resolveSignalColorForTheme(row.group.color, theme),
                      }}
                    />
                    <span>{row.group.name}</span>
                  </span>
                  <span className="mono" style={{ fontSize: 10, color: "var(--text-muted)" }}>
                    {channelFilter.trim() ? `${shownCount}/${totalVis}ch` : `${gCount}ch`}
                  </span>
                </div>
              );
            }

            if (row.kind === "channel") {
              const ch = row.channel;
              const trigBadge = getChannelTriggerBadge(tab, ch.index);
              const isEditing = editingChannel === ch.index;
              const stuck = ch.stuckLevel !== null;

              return (
                <div
                  key={`ch-${ch.index}`}
                  className="channel-row-gutter"
                  style={{ height: row.height }}
                >
                  {row.groupColor && (
                    <span className="bus-bracket" style={{ background: resolveSignalColorForTheme(row.groupColor, theme) }} />
                  )}
                  <button
                    type="button"
                    className="ch-swatch"
                    style={{ background: resolveSignalColorForTheme(ch.color, theme) }}
                    onClick={() => onCycleChannelColor(ch.index)}
                    title={`Cycle D${ch.index} trace color`}
                    aria-label={`Cycle D${ch.index} trace color`}
                  />
                  <span className="ch-index">D{ch.index}</span>

                  {isEditing ? (
                    <input
                      type="text"
                      className="ch-name-input"
                      autoFocus
                      value={editValue}
                      onChange={(e) => setEditValue(e.target.value)}
                      onBlur={() => {
                        if (editValue.trim()) onRenameChannel(ch.index, editValue.trim());
                        setEditingChannel(null);
                      }}
                      onKeyDown={(e) => {
                        if (e.key === "Enter") {
                          if (editValue.trim()) onRenameChannel(ch.index, editValue.trim());
                          setEditingChannel(null);
                        } else if (e.key === "Escape") {
                          setEditingChannel(null);
                        }
                      }}
                    />
                  ) : (
                    <span
                      className="ch-name"
                      onDoubleClick={() => {
                        setEditingChannel(ch.index);
                        setEditValue(ch.name);
                      }}
                      title={`${ch.name} (double-click to rename)`}
                    >
                      {ch.name}
                    </span>
                  )}

                  {stuck ? (
                    <span
                      className="pin-state-chip stuck"
                      title={`No transitions detected — line stayed ${ch.stuckLevel === 1 ? "HIGH" : "LOW"}`}
                    >
                      {ch.stuckLevel === 1 ? "HIGH" : "LOW"}
                    </span>
                  ) : (
                    <span className="pin-state-chip" title={`Final pin state: ${ch.finalLevel === 1 ? "High" : "Low"}`}>
                      {ch.finalLevel === 1 ? "H" : "L"}
                    </span>
                  )}

                  {tab.kind !== "file" && (
                    <button
                      type="button"
                      className={`ch-trig-slot${trigBadge ? " active" : ""}`}
                      onClick={() => onCycleChannelTrigger(ch.index)}
                      aria-label={`Cycle stage 1 hardware trigger on D${ch.index} ${ch.name}`}
                      title={`Click to cycle Stage 1 hardware trigger on D${ch.index} (${ch.name})`}
                    >
                      {trigBadge ?? "–"}
                    </button>
                  )}
                </div>
              );
            }

            // Dedicated Pinned Decoder Sub-Row Gutter
            const isHla = row.analyzer.kind === "js_hla";
            return (
              <div
                key={`dec-${row.analyzer.id}-${row.rowIndex}`}
                className={`decoder-row-gutter${isHla ? " hla" : ""}`}
                style={{ height: row.height }}
              >
                {isHla ? (
                  <Braces size={11} style={{ color: "var(--accent)", flexShrink: 0 }} />
                ) : (
                  <Code2 size={11} style={{ color: "var(--text-muted)", flexShrink: 0 }} />
                )}
                <span
                  style={{
                    overflow: "hidden",
                    textOverflow: "ellipsis",
                    whiteSpace: "nowrap",
                    fontWeight: isHla ? 600 : 500,
                    cursor: isHla ? "pointer" : "default",
                  }}
                  onClick={() => {
                    if (isHla) onEditJsAnalyzer(row.analyzer.id);
                  }}
                  title={isHla ? `${row.label} — click to edit in JS Studio` : row.label}
                >
                  {row.label}
                </span>
                {row.analyzer.kind === "native" && (
                  <button
                    type="button"
                    className="radix-mini-btn"
                    onClick={() => onCycleAnalyzerRadix(row.analyzer.id)}
                    aria-label={`Cycle display radix for ${row.label}`}
                    title="Cycle display radix (HEX / ASC / DEC / BIN)"
                  >
                    {RADIX_LABEL[row.analyzer.radix]}
                  </button>
                )}
              </div>
            );
          })}

          {/* Gutter resize handle */}
          <div
            className="gutter-resizer"
            onMouseDown={(e) => {
              gutterResizeRef.current = { startX: e.clientX, startW: gutterWidth };
            }}
            title="Drag to resize channel gutter"
          />
        </div>

        {/* High-FPS Canvas 2D Waveform & Protocol Pill Host */}
        <div
          ref={canvasHostRef}
          className="waveform-canvas-host"
          style={{ height: totalHeight }}
          tabIndex={0}
          role="application"
          aria-label="Waveform. Arrow keys pan and zoom, Home and End jump to the ends, comma and period move cursor A, with Shift cursor B."
          onKeyDown={(e) => {
            if (!onKeyboardAction || e.target !== e.currentTarget) return;
            const action = waveformKeyAction(e);
            if (!action) return;
            e.preventDefault();
            onKeyboardAction(action);
          }}
          onMouseDown={handleCanvasMouseDown}
          onMouseMove={handleCanvasMouseMove}
          onMouseUp={handleCanvasMouseUp}
          onMouseLeave={() => {
            if (dragModeRef.current) return;
            if (canvasHostRef.current) canvasHostRef.current.style.cursor = "";
            hoverReqSeqRef.current++;
            setHoveredChannel(null);
            setHoverHud(null);
          }}
        >
          <canvas
            ref={canvasRef}
            className="waveform-canvas"
            style={{ width: canvasWidth, height: totalHeight }}
          />

          {/* Edge-Adjacent "Jump to Prev / Next Activity" Arrows (Expand to Full Pill on Hover) */}
          {activityJumpOverlays.map(({ btn, rowY, rowHeight, channelName, channelColor }) => {
            const deltaText = formatDuration(btn.deltaSamples, tab.recordedSampleRate);
            const isPrev = btn.direction === "prev";
            const posStyle: React.CSSProperties & { "--jump-accent": string } = {
              top: rowY + rowHeight / 2,
              ...(btn.align === "left"
                ? { left: btn.anchorX }
                : { right: Math.max(4, canvasWidth - btn.anchorX) }),
              "--jump-accent": channelColor,
            };
            return (
              <button
                key={`act-${btn.channel}-${btn.direction}`}
                type="button"
                className={`activity-jump-btn${btn.pinned ? " pinned" : ""}${btn.emphasized ? " emphasized" : ""}`}
                style={posStyle}
                onMouseDown={(e) => e.stopPropagation()}
                onClick={(e) => {
                  e.stopPropagation();
                  handleJumpToActivity(btn);
                }}
                title={`Jump to ${isPrev ? "previous" : "next"} activity on ${channelName} (${isPrev ? "-" : "+"}${deltaText}, keeps current zoom)`}
                aria-label={`Jump to ${isPrev ? "previous" : "next"} activity on ${channelName}`}
              >
                {isPrev ? (
                  <>
                    <span className="activity-jump-arrow" style={{ color: channelColor }}>◀</span>
                    <span className="activity-jump-label">-{deltaText}</span>
                  </>
                ) : (
                  <>
                    <span className="activity-jump-label">+{deltaText}</span>
                    <span className="activity-jump-arrow" style={{ color: channelColor }}>▶</span>
                  </>
                )}
              </button>
            );
          })}

          {/* Instant Hover Pulse Measurement HUD (HIGH or LOW pulses) */}
          {hoverHud && (
            <div
              className="hover-pulse-hud"
              style={{ left: hoverHudPos.x, top: hoverHudPos.y }}
            >
              <span style={{ color: "var(--accent)", fontWeight: 600 }}>{hoverHud.channelName}</span>
              <span className={`pulse-level-badge ${hoverHud.level === 1 ? "high" : "low"}`}>
                {hoverHud.level === 1 ? "HIGH" : "LOW"}
              </span>
              <span>
                W: {hoverHud.bounded ? "" : "≥"}
                {formatDuration(hoverHud.widthSamples, tab.recordedSampleRate)}
              </span>
              {hoverHud.periodUs !== null && (
                <span>
                  {" · "}T: {formatDuration((hoverHud.periodUs / 1e6) * tab.recordedSampleRate, tab.recordedSampleRate)}
                </span>
              )}
              {hoverHud.freqHz !== null && <span>{` · f: ${formatFrequency(hoverHud.freqHz)}`}</span>}
              {hoverHud.dutyPercent !== null && (
                <span>{` · Duty: ${hoverHud.dutyPercent.toFixed(0)}%`}</span>
              )}
            </div>
          )}
        </div>
      </div>
    </section>
  );
}
