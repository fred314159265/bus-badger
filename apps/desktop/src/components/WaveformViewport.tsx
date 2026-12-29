import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { Braces, ChevronDown, ChevronRight, Code2 } from "lucide-react";
import {
  findNearestEdge,
  inspectPulseAt,
  inspectPulseAtSync,
  isTauriRuntime,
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
  visibleFrameIndexRange,
  visibleGlitchIndexRange,
} from "../utils/rangeIndex";
import { waveformKeyAction, type WaveformKeyAction } from "../utils/keyboard";
import { computeWheelViewportAction } from "../utils/viewportWheel";
import { resolveSignalColorForTheme } from "../utils/themeColors";
import {
  formatDuration,
  formatFrequency,
  formatTimeUs,
  type CaptureTab,
  type DecodedFrame,
  type GlitchPulse,
  type HoverMeasurement,
  type PulseInspection,
  type RadixFormat,
  type ThemeMode,
} from "../types/studio";
import { prepareCanvas } from "./waveform/canvas";
import { drawRuler, RULER_HEIGHT, type DrawnMarker } from "./waveform/drawRuler";
import { FrameNavigation } from "./waveform/FrameNavigation";
import { clockIssues, clockIssueSeverity, clockPulses } from "../utils/clockTrace";
import { drawWaveform, type DrawnGlitchBadge } from "./waveform/drawWaveform";
import { readPalette } from "./waveform/palette";
import { buildRows, isChannelRow, type DecoderRow } from "./waveform/rows";
import { useWaveformData } from "./waveform/useWaveformData";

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
  const hoverReqSeqRef = useRef(0);
  const snapSeqRef = useRef(0);
  const panRafRef = useRef<number | null>(null);
  const pendingPanRef = useRef<{ start: number; end: number } | null>(null);
  const dragModeRef = useRef<
    | null
    | { kind: "pan"; startX: number; startSa: number; endSa: number }
    | { kind: "cursor"; which: "A" | "B" }
    | { kind: "marker"; id: string }
  >(null);
  const drawnGlitchBadgesRef = useRef<DrawnGlitchBadge[]>([]);
  const [hoveredIssue, setHoveredIssue] = useState<{
    frame: DecodedFrame;
    x: number;
    row: DecoderRow;
    above: boolean;
  } | null>(null);
  const drawnMarkersRef = useRef<DrawnMarker[]>([]);
  const gutterResizeRef = useRef<{ startX: number; startW: number } | null>(null);

  const palette = useMemo(readPalette, [theme]);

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

  const rows = useMemo(
    () => buildRows(tab, channelFilter, compactRows),
    [tab.channels, tab.groups, tab.analyzers, channelFilter, compactRows]
  );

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

  const { binsCache, activityBounds } = useWaveformData(tab, rows, canvasWidth);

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
          .filter(isChannelRow)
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

  useEffect(() => {
    const canvas = rulerCanvasRef.current;
    const ctx = canvas && prepareCanvas(canvas, canvasWidth, RULER_HEIGHT);
    if (!ctx) return;
    drawnMarkersRef.current = drawRuler(ctx, { tab, theme, palette, canvasWidth, sampleToX });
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

  useEffect(() => {
    const canvas = canvasRef.current;
    const ctx = canvas && prepareCanvas(canvas, canvasWidth, totalHeight);
    if (!ctx) return;
    drawnGlitchBadgesRef.current = drawWaveform(ctx, {
      tab,
      theme,
      palette,
      canvasWidth,
      totalHeight,
      sampleToX,
      rows,
      binsCache,
      compactRows,
      showSampleDots,
      glitchIndex,
      analyzerMaxDurations,
      selectedFrameId,
      activeGlitchId,
      hoverHud,
    });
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

  useEffect(() => {
    setHoveredIssue(null);
  }, [rows, sampleToX, tab.id]);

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

  const frameAt = (row: DecoderRow, localX: number) => {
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
    return pointHit ?? spanHit;
  };

  const handleCanvasMouseDown = (e: React.MouseEvent<HTMLDivElement>) => {
    setHoveredIssue(null);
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
      const hit = frameAt(row, localX);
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
    if (row?.kind === "decoder" && ["i2c", "spi", "swd", "onewire"].includes(row.analyzer.decoderId)) {
      const frame = frameAt(row, localX);
      if (frame && frame !== hoveredIssue?.frame && clockIssues(frame).length) {
        const scrollTop = canvasHostRef.current?.parentElement?.scrollTop ?? 0;
        setHoveredIssue({ frame, row, x: localX, above: row.y - scrollTop >= 100 });
      } else if (hoveredIssue && frame !== hoveredIssue.frame) {
        setHoveredIssue(null);
      }
    } else if (hoveredIssue) {
      setHoveredIssue(null);
    }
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
      <div className="tracks-scroll-area" onScroll={() => setHoveredIssue(null)}>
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
                <FrameNavigation
                  row={row}
                  viewport={tab.viewport}
                  sampleCount={tab.recordedSampleCount}
                  selectedFrameId={selectedFrameId}
                  onSelectFrame={onSelectFrame}
                  onViewportChange={onViewportChange}
                />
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
            setHoveredIssue(null);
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

          {hoveredIssue && (
            <div
              role="tooltip"
              className="hover-pulse-hud clock-issue-tooltip"
              style={{
                left: Math.max(4, Math.min(canvasWidth - 284, hoveredIssue.x - 140)),
                ...(hoveredIssue.above
                  ? { bottom: totalHeight - hoveredIssue.row.y + 4 }
                  : { top: hoveredIssue.row.y + hoveredIssue.row.height + 4 }),
              }}
            >
              {clockIssues(hoveredIssue.frame).map((issue, i) => {
                const severity = clockIssueSeverity(issue);
                const color = severity === "error" ? palette.errCol : severity === "warning" ? palette.warnCol : palette.accent;
                const pulses = issue.code === "single_sample_clock" ? clockPulses(hoveredIssue.frame) : [];
                const locations = pulses.length > 1
                  ? "Samples " + pulses.slice(0, 4).map(p => p.sample).join(", ") + (pulses.length > 4 ? "…" : "")
                  : "Sample " + issue.sample;
                return <div key={i}><strong style={{ color }}>{locations}</strong> · {issue.message}</div>;
              })}
            </div>
          )}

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
