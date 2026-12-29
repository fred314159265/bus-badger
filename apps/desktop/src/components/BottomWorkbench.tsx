import { ClockFrameInspector } from "./ClockFrameInspector";
import { uartSettings } from "../utils/uartTrace";
import { UartFrameInspector } from "./UartFrameInspector";
import { lazy, Suspense, useEffect, useMemo, useRef, useState } from "react";
import {
  AlertCircle,
  ArrowUpRight,
  Braces,
  Check,
  ChevronDown,
  Code2,
  Copy,
  Download,
  ExternalLink,
  FolderOpen,
  PanelBottom,
  PanelRight,
  Play,
  Save,
  Search,
  Table2,
  Terminal,
  X,
} from "lucide-react";
import { buildLlmDecoderPrompt, JS_TEMPLATES } from "../templates/jsTemplates";
import {
  formatDuration,
  formatTimeUs,
  type AnalyzerInstance,
  type CaptureTab,
  type DecodedFrame,
  type ThemeMode,
  type WorkbenchDock,
  type WorkbenchFilterState,
  type WorkbenchTab,
} from "../types/studio";
import { saveGeneratedFile } from "../backend/api";
import { framesToCsv, framesToJson, safeJsonStringify } from "../utils/frameExport";
import { compileFrameFilter } from "../utils/frameFilter";
import { isCanFrame, serializeSearchableFrameFields } from "../utils/canTrace";
import { CanFrameInspector } from "./CanFrameInspector";
import { formatFrameByRadix } from "./waveform/frameLabels";

export { safeJsonStringify };

const LazyCodeEditor = lazy(() =>
  import("./CodeEditor").then((m) => ({ default: m.CodeEditor }))
);

interface BottomWorkbenchProps {
  tab: CaptureTab;
  theme: ThemeMode;
  activeTab: WorkbenchTab;
  dock: WorkbenchDock;
  height: number;
  width?: number;
  filterState?: WorkbenchFilterState;
  onFilterStateChange?: (patch: Partial<WorkbenchFilterState>) => void;
  onAddJsAnalyzer?: (kind: "js_hla" | "js_protocol") => void;
  onResizeWidth?: (w: number) => void;
  selectedFrameId: string | null;
  activeJsAnalyzerId: string | null;
  autoRunJs: boolean;
  onSelectTab: (t: WorkbenchTab) => void;
  onChangeDock: (d: WorkbenchDock) => void;
  onPopOutJsStudio: () => void;
  onClose: () => void;
  onResizeHeight: (h: number) => void;
  onSelectFrame: (frame: DecodedFrame) => void;
  onSelectJsAnalyzer: (id: string) => void;
  onUpdateJsSource: (analyzerId: string, source: string) => void;
  onRunJsAnalyzer: (analyzerId: string) => void;
  onToggleAutoRunJs: () => void;
  onLoadJsTemplate: (templateId: string) => void;
  onOpenWatchJsFile: (analyzerId: string) => void;
  onUnwatchJsFile: (analyzerId: string) => void;
  onSaveJsFile: (analyzerId: string) => void;
  onJumpToSample: (sample: number, desiredSpan?: number) => void;
  onNotify: (msg: string) => void;
}

type JsDebugSubTab = "console" | "output" | "input";

export function BottomWorkbench({
  tab,
  theme,
  activeTab,
  dock,
  height,
  width,
  filterState,
  onFilterStateChange,
  onAddJsAnalyzer,
  onResizeWidth,
  selectedFrameId,
  activeJsAnalyzerId,
  autoRunJs,
  onSelectTab,
  onChangeDock,
  onPopOutJsStudio,
  onClose,
  onResizeHeight,
  onSelectFrame,
  onSelectJsAnalyzer,
  onUpdateJsSource,
  onRunJsAnalyzer,
  onToggleAutoRunJs,
  onLoadJsTemplate,
  onOpenWatchJsFile,
  onUnwatchJsFile,
  onSaveJsFile,
  onJumpToSample,
  onNotify,
}: BottomWorkbenchProps) {
  // Filter/terminal/debug state is lifted per-tab into App (survives dock switches);
  // local state is only a fallback when no lifted state is supplied.
  const [localFrameSearch, setLocalFrameSearch] = useState("");
  const [localRegexMode, setLocalRegexMode] = useState(false);
  const [localProtoFilter, setLocalProtoFilter] = useState<string>("ALL");
  const [localOnlyErrors, setLocalOnlyErrors] = useState(false);
  const [localOnlyCursorsRange, setLocalOnlyCursorsRange] = useState(false);
  const [localTermHex, setLocalTermHex] = useState(false);
  const [localTermTimestamps, setLocalTermTimestamps] = useState(true);
  const [localJsDebugTab, setLocalJsDebugTab] = useState<JsDebugSubTab>("console");

  const frameSearch = filterState?.frameSearch ?? localFrameSearch;
  const regexMode = filterState?.regexMode ?? localRegexMode;
  const protoFilter = filterState?.protoFilter ?? localProtoFilter;
  const onlyErrors = filterState?.onlyErrors ?? localOnlyErrors;
  const onlyCursorsRange = filterState?.onlyCursorsRange ?? localOnlyCursorsRange;
  const termHex = filterState?.termHex ?? localTermHex;
  const termTimestamps = filterState?.termTimestamps ?? localTermTimestamps;
  const jsDebugTab = filterState?.jsDebugTab ?? localJsDebugTab;

  const setFrameSearch = (v: string | ((p: string) => string)) => {
    const next = typeof v === "function" ? v(frameSearch) : v;
    setLocalFrameSearch(next);
    onFilterStateChange?.({ frameSearch: next });
  };
  const setRegexMode = (v: boolean | ((p: boolean) => boolean)) => {
    const next = typeof v === "function" ? v(regexMode) : v;
    setLocalRegexMode(next);
    onFilterStateChange?.({ regexMode: next });
  };
  const setProtoFilter = (v: string | ((p: string) => string)) => {
    const next = typeof v === "function" ? v(protoFilter) : v;
    setLocalProtoFilter(next);
    onFilterStateChange?.({ protoFilter: next });
  };
  const setOnlyErrors = (v: boolean | ((p: boolean) => boolean)) => {
    const next = typeof v === "function" ? v(onlyErrors) : v;
    setLocalOnlyErrors(next);
    onFilterStateChange?.({ onlyErrors: next });
  };
  const setOnlyCursorsRange = (v: boolean | ((p: boolean) => boolean)) => {
    const next = typeof v === "function" ? v(onlyCursorsRange) : v;
    setLocalOnlyCursorsRange(next);
    onFilterStateChange?.({ onlyCursorsRange: next });
  };
  const setTermHex = (v: boolean | ((p: boolean) => boolean)) => {
    const next = typeof v === "function" ? v(termHex) : v;
    setLocalTermHex(next);
    onFilterStateChange?.({ termHex: next });
  };
  const setTermTimestamps = (v: boolean | ((p: boolean) => boolean)) => {
    const next = typeof v === "function" ? v(termTimestamps) : v;
    setLocalTermTimestamps(next);
    onFilterStateChange?.({ termTimestamps: next });
  };
  const setJsDebugTab = (v: JsDebugSubTab | ((p: JsDebugSubTab) => JsDebugSubTab)) => {
    const next = typeof v === "function" ? v(jsDebugTab) : v;
    setLocalJsDebugTab(next);
    onFilterStateChange?.({ jsDebugTab: next });
  };

  const [promptMenuOpen, setPromptMenuOpen] = useState(false);
  const [templateMenuOpen, setTemplateMenuOpen] = useState(false);
  const [promptAlignRight, setPromptAlignRight] = useState(true);
  const [templateAlignRight, setTemplateAlignRight] = useState(true);
  const promptAnchorRef = useRef<HTMLDivElement>(null);
  const templateAnchorRef = useRef<HTMLDivElement>(null);

  useEffect(() => {
    if (!promptMenuOpen && !templateMenuOpen) return;
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        setPromptMenuOpen(false);
        setTemplateMenuOpen(false);
      }
    };
    const onDown = (e: MouseEvent) => {
      const target = e.target as Node;
      const inPrompt = promptAnchorRef.current?.contains(target);
      const inTemplate = templateAnchorRef.current?.contains(target);
      if (!inPrompt && !inTemplate) {
        setPromptMenuOpen(false);
        setTemplateMenuOpen(false);
      }
    };
    window.addEventListener("keydown", onKeyDown);
    window.addEventListener("mousedown", onDown);
    return () => {
      window.removeEventListener("keydown", onKeyDown);
      window.removeEventListener("mousedown", onDown);
    };
  }, [promptMenuOpen, templateMenuOpen]);
  const resizeDragRef = useRef<{ startY: number; startH: number } | null>(null);
  const framesWrapRef = useRef<HTMLDivElement | null>(null);
  const [framesScrollTop, setFramesScrollTop] = useState(0);
  const [framesViewportH, setFramesViewportH] = useState(220);

  const FRAME_ROW_H = 26;
  const FRAME_OVERSCAN = 12;

  useEffect(() => {
    const el = framesWrapRef.current;
    if (!el || activeTab !== "frames") return;
    const updateH = () => {
      const h = el.clientHeight || 220;
      setFramesViewportH((prev) => (prev === h ? prev : h));
    };
    updateH();
    const ro = new ResizeObserver(updateH);
    ro.observe(el);
    return () => ro.disconnect();
  }, [activeTab, height, dock]);

  // Reset virtual scroll whenever the visible frame set definition changes so
  // filtering never leaves a blank viewport scrolled past the end.
  useEffect(() => {
    setFramesScrollTop(0);
    if (framesWrapRef.current) framesWrapRef.current.scrollTop = 0;
  }, [tab.id, frameSearch, regexMode, protoFilter, onlyErrors, onlyCursorsRange]);

  const allFrames = useMemo(() => {
    const enabled = tab.analyzers.filter((a) => a.enabled && a.frames.length > 0);
    if (enabled.length === 0) return [];
    const total = enabled.reduce((acc, a) => acc + a.frames.length, 0);
    const out: (DecodedFrame & { analyzerName: string })[] = new Array(total);
    let idx = 0;
    for (const a of enabled) {
      const aName = a.name;
      const list = a.frames;
      for (let i = 0; i < list.length; i++) {
        out[idx++] = { ...list[i], analyzerName: aName };
      }
    }
    if (enabled.length > 1) {
      out.sort((a, b) => a.startSample - b.startSample);
    }
    return out;
  }, [tab.analyzers]);

  const errorCount = useMemo(
    () => allFrames.filter((f) => f.severity === "warning" || f.severity === "error").length,
    [allFrames]
  );

  const compiledFilter = useMemo(
    () => compileFrameFilter(frameSearch, regexMode),
    [frameSearch, regexMode]
  );

  const effectiveCursorsRange = onlyCursorsRange && tab.cursorsEnabled;
  const cursorLo = effectiveCursorsRange ? Math.min(tab.cursorA.sample, tab.cursorB.sample) : 0;
  const cursorHi = effectiveCursorsRange ? Math.max(tab.cursorA.sample, tab.cursorB.sample) : 0;

  const analyzerById = useMemo(
    () => new Map(tab.analyzers.map((a) => [a.id, a])),
    [tab.analyzers]
  );
  const analyzerRadixMap = useMemo(
    () => new Map(tab.analyzers.map((a) => [a.id, a.radix])),
    [tab.analyzers]
  );

  const protoChips = useMemo(() => {
    const knownOrder = ["UART", "SPI", "I2C", "CAN", "1-WIRE", "I2S", "SWD", "HLA"];
    const customs = new Set<string>();
    let hasHla = allFrames.some((f) => f.layer === "hla");
    for (const a of tab.analyzers) {
      if (a.kind === "js_hla") hasHla = true;
      else if (a.kind === "js_protocol") customs.add(a.name);
      else if (a.decoderId === "onewire") customs.add("1-WIRE");
      else customs.add(a.decoderId.toUpperCase());
    }
    const chips = ["ALL", ...knownOrder.filter((k) => k === "HLA" ? hasHla : customs.has(k))];
    for (const c of customs) {
      if (!chips.includes(c)) chips.push(c);
    }
    return chips;
  }, [tab.analyzers, allFrames]);

  useEffect(() => {
    if (!protoChips.includes(protoFilter)) {
      setProtoFilter("ALL");
    }
  }, [protoChips, protoFilter]);

  const matchesProtoFilter = (f: (typeof allFrames)[number]) => {
    if (protoFilter === "ALL") return true;
    if (protoFilter === "HLA") return f.layer === "hla";
    const analyzer = analyzerById.get(f.analyzerId);
    if (protoFilter.toUpperCase() === "1-WIRE") {
      const hay = `${f.protocol} ${analyzer?.decoderId ?? ""} ${analyzer?.name ?? ""}`.toLowerCase();
      return hay.includes("onewire") || hay.includes("1-wire") || hay.includes("1 wire");
    }
    const needle = protoFilter.toUpperCase();
    return (
      f.protocol.toUpperCase().includes(needle) ||
      (analyzer?.name.toUpperCase().includes(needle) ?? false) ||
      (analyzer?.decoderId.toUpperCase().includes(needle) ?? false)
    );
  };

  const filteredFrames = useMemo(() => {
    if (
      protoFilter === "ALL" &&
      !onlyErrors &&
      !effectiveCursorsRange &&
      compiledFilter.mode === "empty"
    ) {
      return allFrames;
    }

    return allFrames.filter((f) => {
      if (!matchesProtoFilter(f)) return false;
      if (onlyErrors && f.severity !== "warning" && f.severity !== "error") return false;
      if (effectiveCursorsRange && (f.endSample < cursorLo || f.startSample > cursorHi)) return false;
      if (compiledFilter.mode !== "empty") {
        const hay = `${f.protocol} ${f.analyzerName} ${f.frameType} ${f.label} ${formatFrameByRadix(f, analyzerRadixMap.get(f.analyzerId) ?? "hex")} ${serializeSearchableFrameFields(f.fields)}`;
        if (!compiledFilter.test(hay)) return false;
      }
      return true;
    });
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [allFrames, protoFilter, onlyErrors, effectiveCursorsRange, compiledFilter, cursorLo, cursorHi, analyzerById, analyzerRadixMap]);

  const selectedFrame = useMemo(
    () => filteredFrames.find((f) => f.id === selectedFrameId) ?? allFrames.find((f) => f.id === selectedFrameId) ?? filteredFrames[0] ?? null,
    [filteredFrames, allFrames, selectedFrameId]
  );

  // Virtualized slice of filteredFrames so 50k+ decoded frames mount only ~25 DOM <tr> nodes
  const rawVirtualStart = Math.max(0, Math.floor(framesScrollTop / FRAME_ROW_H) - FRAME_OVERSCAN);
  const virtualStart =
    filteredFrames.length === 0
      ? 0
      : Math.min(rawVirtualStart, Math.max(0, filteredFrames.length - 1));
  const virtualVisibleCount = Math.ceil(framesViewportH / FRAME_ROW_H) + FRAME_OVERSCAN * 2;
  const virtualEnd = Math.min(filteredFrames.length, virtualStart + virtualVisibleCount);
  const virtualTopPad = virtualStart * FRAME_ROW_H;
  const virtualBottomPad = Math.max(0, (filteredFrames.length - virtualEnd) * FRAME_ROW_H);
  const visibleFrames = useMemo(
    () => filteredFrames.slice(virtualStart, virtualEnd),
    [filteredFrames, virtualStart, virtualEnd]
  );

  // Keep each terminal stream independent, including when both lines overlap.
  const streams = useMemo(() => tab.analyzers
    .filter(a => a.enabled && a.decoderId === "uart")
    .flatMap(a => (a.channels.tx === undefined ? ["rx"] : ["rx", "tx"]).map((line, row) =>
      ({ a, row, line, id: a.id + "-" + line }))), [tab.analyzers]);
  const [streamId, setStreamId] = useState("");
  const stream = streams.find(s => s.id === streamId) ?? streams[0];
  const uartBytes = useMemo(() => {
    const bytes: { sample: number; value: number }[] = [];
    for (const f of stream?.a.frames ?? []) {
      if (f.row === stream?.row && f.frameType === "data" && typeof f.fields.value === "number") {
        bytes.push({ sample: f.startSample, value: f.fields.value });
      }
    }
    return bytes;
  }, [stream]);

  const uartHeader = useMemo(() => {
    if (!stream) return "No active UART analyzer";
    const { a, line } = stream;
    const idx = a.channels[line] ?? 0;
    const chName = tab.channels.find((c) => c.index === idx)?.name ?? `D${idx}`;
    const inverted = a.options[line === "rx" ? "invert" : "invert_tx"];
    return `${chName} · ${uartSettings(a)}${inverted ? " · inverted" : ""}`;
  }, [stream, tab.channels]);

  const formatUartAsciiByte = (value: number): string => {
    if (value === 0x0a) return "\n";
    if (value === 0x0d) return "\r";
    if (value === 0x09) return "\t";
    if (value >= 0x20 && value <= 0x7e) return String.fromCharCode(value);
    return `\\x${value.toString(16).toUpperCase().padStart(2, "0")}`;
  };

  // Active JS Analyzer
  const jsAnalyzers = useMemo(
    () => tab.analyzers.filter((a) => a.kind === "js_hla" || a.kind === "js_protocol"),
    [tab.analyzers]
  );

  const activeJs: AnalyzerInstance | null = useMemo(
    () =>
      jsAnalyzers.find((a) => a.id === activeJsAnalyzerId) ?? jsAnalyzers[0] ?? null,
    [jsAnalyzers, activeJsAnalyzerId]
  );

  const upstreamFrames = useMemo(() => {
    if (!activeJs || !activeJs.parentId) return [];
    const parent = tab.analyzers.find((a) => a.id === activeJs.parentId);
    return parent ? parent.frames : [];
  }, [tab.analyzers, activeJs]);

  const copyPrompt = async (scope: "cursor_ab" | "full" | "api_only") => {
    setPromptMenuOpen(false);
    if (!activeJs) return;
    const text = buildLlmDecoderPrompt({
      tab,
      source: activeJs.source ?? "",
      upstreamFrames,
      logs: activeJs.logs ?? [],
      diagnostic: activeJs.diagnostic ?? null,
      scope,
    });
    try {
      await navigator.clipboard.writeText(text);
      onNotify(
        scope === "cursor_ab"
          ? "Copied LLM decoder prompt (Cursor A–B slice)"
          : scope === "full"
            ? "Copied LLM decoder prompt (Full capture context)"
            : "Copied Bus Badger JS Decoder API contract"
      );
    } catch {
      onNotify("Prompt ready (clipboard blocked in headless browser)");
    }
  };

  const exportFramesFile = async (format: "csv" | "json") => {
    const content =
      format === "json"
        ? framesToJson(filteredFrames)
        : framesToCsv(filteredFrames, tab.recordedSampleRate, tab.triggerSample);
    try {
      const res = await saveGeneratedFile({
        defaultName: `${tab.title.replace(/[^a-z0-9_-]/gi, "_")}_frames.${format}`,
        kind: format,
        mime: format === "json" ? "application/json" : "text/csv",
        data: content,
      });
      if (res.status === "cancelled") return;
      onNotify(`Exported ${filteredFrames.length} frames as .${format}`);
    } catch (err) {
      onNotify(`Frame export failed: ${String(err)}`);
    }
  };

  const widthDragRef = useRef<{ startX: number; startW: number } | null>(null);

  const startResizeWidth = (e: React.MouseEvent) => {
    e.preventDefault();
    widthDragRef.current = { startX: e.clientX, startW: width ?? 440 };
    const onMove = (ev: MouseEvent) => {
      if (!widthDragRef.current || !onResizeWidth) return;
      const dx = widthDragRef.current.startX - ev.clientX;
      const nextW = widthDragRef.current.startW + dx;
      const maxW = Math.min(640, Math.floor(window.innerWidth * 0.48));
      onResizeWidth(Math.max(300, Math.min(maxW, nextW)));
    };
    const onUp = () => {
      widthDragRef.current = null;
      window.removeEventListener("mousemove", onMove);
      window.removeEventListener("mouseup", onUp);
    };
    window.addEventListener("mousemove", onMove);
    window.addEventListener("mouseup", onUp);
  };

  const startResize = (e: React.MouseEvent) => {
    e.preventDefault();
    resizeDragRef.current = { startY: e.clientY, startH: height };
    const onMove = (ev: MouseEvent) => {
      if (!resizeDragRef.current) return;
      const dy = resizeDragRef.current.startY - ev.clientY;
      const nextH = resizeDragRef.current.startH + dy;
      onResizeHeight(
        Math.max(150, Math.min(540, Math.floor(window.innerHeight * 0.58), nextH))
      );
    };
    const onUp = () => {
      resizeDragRef.current = null;
      window.removeEventListener("mousemove", onMove);
      window.removeEventListener("mouseup", onUp);
    };
    window.addEventListener("mousemove", onMove);
    window.addEventListener("mouseup", onUp);
  };

  // Render clickable @sample links inside ctx.log lines
  const renderLogLine = (line: string, idx: number) => {
    const match = line.match(/^@(\d+)\s+(.*)$/);
    if (!match) {
      return (
        <div key={idx} style={{ padding: "2px 0", color: "var(--text-primary)" }}>
          {line}
        </div>
      );
    }
    const sample = Number(match[1]);
    const rest = match[2];
    const isWarn = /WARN|ERR|NACK|GLITCH/i.test(rest);
    return (
      <div
        key={idx}
        style={{
          padding: "2.5px 0",
          display: "flex",
          gap: 8,
          alignItems: "baseline",
          borderBottom: "1px solid var(--row-divider)",
        }}
      >
        <button
          type="button"
          className="log-sample-link"
          onClick={() => onJumpToSample(sample)}
          title={`Jump waveform to sample ${sample}`}
        >
          @{sample}
        </button>
        <span style={{ color: isWarn ? "var(--status-warn)" : "var(--text-primary)" }}>{rest}</span>
      </div>
    );
  };

  return (
    <>
      {dock === "bottom" && (
        <div
          className="workbench-resizer"
          onMouseDown={startResize}
          title="Drag to resize bottom workbench"
        />
      )}

      <section
        className={`bottom-workbench${dock === "right" ? " docked-right dock-right" : ""}`}
        style={
          dock === "bottom"
            ? { height: Math.min(height, Math.floor(window.innerHeight * 0.58)) }
            : { width: width ?? 440 }
        }
        aria-label="Analysis and JS Studio Workbench"
      >
        {dock === "right" && (
          <div
            className="workbench-resizer-vertical"
            onMouseDown={startResizeWidth}
            title="Drag to resize right workbench"
          />
        )}
        {/* TIER A: Workbench Tabs + Dock Controls */}
        <div className="workbench-tier-a">
          <div className="workbench-tabs" role="tablist">
            <button
              type="button"
              role="tab"
              aria-selected={activeTab === "frames"}
              className={`wb-tab${activeTab === "frames" ? " active" : ""}`}
              onClick={() => onSelectTab("frames")}
            >
              <Table2 size={13} />
              <span>Protocol Frames</span>
              <span className="wb-count">{allFrames.length}</span>
            </button>
            <button
              type="button"
              role="tab"
              aria-selected={activeTab === "terminal"}
              className={`wb-tab${activeTab === "terminal" ? " active" : ""}`}
              onClick={() => onSelectTab("terminal")}
            >
              <Terminal size={13} />
              <span>UART Terminal</span>
              <span className="wb-count">{uartBytes.length}B</span>
            </button>
            <button
              type="button"
              role="tab"
              aria-selected={activeTab === "js_studio"}
              className={`wb-tab${activeTab === "js_studio" ? " active" : ""}`}
              onClick={() => onSelectTab("js_studio")}
            >
              <Code2 size={13} />
              <span>JS Studio</span>
              {activeJs?.diagnostic && (
                <span
                  className="wb-count"
                  style={{ background: "var(--status-err-bg)", color: "var(--status-err)" }}
                >
                  ERR
                </span>
              )}
            </button>
          </div>

          <div style={{ display: "inline-flex", alignItems: "center", gap: 3 }}>
            {activeTab === "js_studio" && jsAnalyzers.length > 0 && (
              <button
                type="button"
                className="btn-chip ghost"
                style={{ height: 22, padding: "0 6px", fontSize: 11 }}
                onClick={onPopOutJsStudio}
                title="Open JS Studio in a separate synced window"
              >
                <ArrowUpRight size={12} /> Pop Out
              </button>
            )}
            <button
              type="button"
              className={`btn-icon ghost${dock === "bottom" ? " active" : ""}`}
              style={{ width: 22, height: 22 }}
              onClick={() => onChangeDock("bottom")}
              title="Dock workbench at bottom"
              aria-label="Dock workbench at bottom"
            >
              <PanelBottom size={13} />
            </button>
            <button
              type="button"
              className={`btn-icon ghost${dock === "right" ? " active" : ""}`}
              style={{ width: 22, height: 22 }}
              onClick={() => onChangeDock("right")}
              title="Dock workbench on right (ideal for ultrawide JS Studio)"
              aria-label="Dock workbench on right"
            >
              <PanelRight size={13} />
            </button>
            <button
              type="button"
              className="btn-icon ghost"
              style={{ width: 22, height: 22 }}
              onClick={onClose}
              title="Collapse workbench (Ctrl+J)"
              aria-label="Collapse workbench"
            >
              <X size={13} />
            </button>
          </div>
        </div>

        {/* TIER B + CONTENT: Protocol Frames */}
        {activeTab === "frames" && (
          <>
            <div className="workbench-tier-b">
              <div style={{ display: "flex", alignItems: "center", gap: 5, flexWrap: "wrap" }}>
                <div
                  className={`frame-search-box${compiledFilter.error ? " invalid" : ""}`}
                  title={
                    compiledFilter.error
                      ? `Invalid regex: ${compiledFilter.error}`
                      : regexMode
                        ? "Regular expression filter active (case-insensitive)"
                        : "Wildcard filter active (* matches any chars, ? matches one char)"
                  }
                >
                  <Search
                    size={12}
                    style={{
                      position: "absolute",
                      left: 7,
                      color: compiledFilter.error ? "var(--status-err)" : "var(--text-muted)",
                      pointerEvents: "none",
                    }}
                  />
                  <input
                    type="text"
                    className={`channel-filter-input frame-search-input${compiledFilter.error ? " invalid" : ""}`}
                    placeholder={
                      regexMode
                        ? "Regex (e.g. 0x4[89]|NACK)…"
                        : "Filter (*0x48*, JEDEC)…"
                    }
                    value={frameSearch}
                    onChange={(e) => setFrameSearch(e.target.value)}
                    aria-invalid={Boolean(compiledFilter.error)}
                  />
                  <button
                    type="button"
                    className={`regex-toggle-btn${regexMode ? " active" : ""}`}
                    onClick={() => setRegexMode((v) => !v)}
                    aria-pressed={regexMode}
                    title={
                      regexMode
                        ? "Regex mode ON (click to switch back to * / ? wildcards)"
                        : "Enable Regular Expression mode (currently using * / ? wildcards)"
                    }
                  >
                    .*
                  </button>
                </div>
                {compiledFilter.error && (
                  <span className="frame-filter-error" title={compiledFilter.error}>
                    Invalid regex
                  </span>
                )}
                {protoChips.map((p) => (
                  <button
                    key={p}
                    type="button"
                    className={`filter-chip${protoFilter === p ? " active" : ""}`}
                    onClick={() => setProtoFilter(p)}
                  >
                    {p}
                  </button>
                ))}
                <button
                  type="button"
                  className={`filter-chip err${onlyErrors ? " active" : ""}`}
                  onClick={() => setOnlyErrors((v) => !v)}
                >
                  Errors/NACK ({errorCount})
                </button>
                <button
                  type="button"
                  className={`filter-chip${effectiveCursorsRange ? " active" : ""}`}
                  disabled={!tab.cursorsEnabled}
                  title={
                    !tab.cursorsEnabled
                      ? "Enable Cursors to filter by A–B range"
                      : "Show only frames between Cursors A and B"
                  }
                  onClick={() => setOnlyCursorsRange((v) => !v)}
                >
                  A–B Only
                </button>
              </div>

              <div style={{ display: "inline-flex", alignItems: "center", gap: 4 }}>
                <button
                  type="button"
                  className="btn-chip"
                  style={{ height: 22, fontSize: 11 }}
                  onClick={() => void exportFramesFile("csv")}
                >
                  <Download size={11} /> CSV
                </button>
                <button
                  type="button"
                  className="btn-chip"
                  style={{ height: 22, fontSize: 11 }}
                  onClick={() => void exportFramesFile("json")}
                >
                  <Download size={11} /> JSON
                </button>
              </div>
            </div>

            <div className="frames-split">
              <div
                ref={framesWrapRef}
                className="frames-table-wrap"
                onScroll={(e) => setFramesScrollTop(e.currentTarget.scrollTop)}
              >
                <table className="frames-table">
                  <thead>
                    <tr>
                      <th style={{ width: 96 }}>Time</th>
                      <th style={{ width: 88 }}>Protocol</th>
                      <th style={{ width: 96 }}>Type</th>
                      <th>Decoded Value</th>
                      <th style={{ width: 78 }}>Duration</th>
                      <th style={{ width: 76 }}>Status</th>
                    </tr>
                  </thead>
                  <tbody>
                    {virtualTopPad > 0 && (
                      <tr aria-hidden="true" style={{ height: virtualTopPad, pointerEvents: "none" }}>
                        <td colSpan={6} style={{ padding: 0, border: "none" }} />
                      </tr>
                    )}
                    {visibleFrames.map((f) => {
                      const isSel = selectedFrame?.id === f.id;
                      const sevClass =
                        f.severity === "error"
                          ? " sev-error"
                          : f.severity === "warning"
                            ? " sev-warning"
                            : "";
                      return (
                        <tr
                          key={f.id}
                          className={`${isSel ? "selected" : ""}${sevClass}`}
                          style={{ height: FRAME_ROW_H }}
                          onClick={() => onSelectFrame(f)}
                        >
                          <td className="mono" style={{ color: "var(--text-secondary)" }}>
                            {formatTimeUs(f.startSample, tab.recordedSampleRate, tab.triggerSample)}
                          </td>
                          <td className="mono" style={{ fontWeight: 600 }}>
                            {f.layer === "hla" ? (
                              <span style={{ color: "var(--accent)" }}>{f.analyzerName}</span>
                            ) : (
                              f.protocol
                            )}
                          </td>
                          <td className="mono" style={{ color: "var(--text-secondary)" }}>
                            {f.frameType}
                          </td>
                          <td className="mono" style={{ fontWeight: 500 }}>
                            {f.protocol.toUpperCase() === "UART" && f.frameType === "data" && analyzerById.get(f.analyzerId)?.channels.tx !== undefined && (f.row === 1 ? "TX " : "RX ")}
                            {formatFrameByRadix(f, analyzerRadixMap.get(f.analyzerId) ?? "hex")}
                          </td>
                          <td className="mono" style={{ color: "var(--text-muted)" }}>
                            {formatDuration(f.endSample - f.startSample, tab.recordedSampleRate)}
                          </td>
                          <td>
                            {f.severity === "error" ? (
                              <span className="sev-badge err">ERROR</span>
                            ) : f.severity === "warning" ? (
                              <span className="sev-badge warn">WARN</span>
                            ) : f.severity === "info" ? (
                              <span className="sev-badge info">INFO</span>
                            ) : (
                              <span className="sev-badge ok">OK</span>
                            )}
                          </td>
                        </tr>
                      );
                    })}
                    {virtualBottomPad > 0 && (
                      <tr aria-hidden="true" style={{ height: virtualBottomPad, pointerEvents: "none" }}>
                        <td colSpan={6} style={{ padding: 0, border: "none" }} />
                      </tr>
                    )}
                    {filteredFrames.length === 0 && (
                      <tr>
                        <td colSpan={6} style={{ textAlign: "center", padding: 18, color: "var(--text-muted)" }}>
                          No decoded frames match the active filters.
                        </td>
                      </tr>
                    )}
                  </tbody>
                </table>
              </div>

              {selectedFrame && (
                <aside
                  className={`frame-detail-pane${isCanFrame(selectedFrame) || ["UART","I2C","SPI","SWD","ONEWIRE","1-WIRE"].includes(selectedFrame.protocol.toUpperCase()) ? " can-detail-pane" : ""}`}
                  aria-label="Selected frame details"
                >
                  {selectedFrame.protocol.toUpperCase() === "UART" && selectedFrame.frameType !== "unknown_option" ? (
                    <UartFrameInspector frame={selectedFrame} sampleRate={tab.recordedSampleRate} onJumpToSample={onJumpToSample} />
                  ) : ["I2C","SPI","SWD","ONEWIRE","1-WIRE"].includes(selectedFrame.protocol.toUpperCase()) ? (
                    <ClockFrameInspector frame={selectedFrame} frames={analyzerById.get(selectedFrame.analyzerId)?.frames ?? []}
                      sampleRate={tab.recordedSampleRate} onJumpToSample={onJumpToSample} />
                  ) : isCanFrame(selectedFrame) ? (
                    <CanFrameInspector
                      frame={selectedFrame}
                      radix={analyzerRadixMap.get(selectedFrame.analyzerId) ?? "hex"}
                      sampleRate={tab.recordedSampleRate}
                      triggerSample={tab.triggerSample}
                      onJumpToSample={onJumpToSample}
                    />
                  ) : (
                    <>
                      <div style={{ display: "flex", justifyContent: "space-between", alignItems: "center" }}>
                        <strong style={{ fontSize: 12 }}>{selectedFrame.label}</strong>
                        <span className="mono" style={{ fontSize: 10.5, color: "var(--text-muted)" }}>
                          @{selectedFrame.startSample}
                        </span>
                      </div>
                      <div style={{ fontSize: 11, color: "var(--text-secondary)", marginTop: 3 }}>
                        {selectedFrame.analyzerName} · {selectedFrame.frameType} ·{" "}
                        {formatDuration(
                          selectedFrame.endSample - selectedFrame.startSample,
                          tab.recordedSampleRate
                        )}
                      </div>
                      <pre className="frame-detail-pre">
                        {safeJsonStringify(selectedFrame.fields, 2)}
                      </pre>
                    </>
                  )}
                </aside>
              )}
            </div>
          </>
        )}

        {/* TIER B + CONTENT: UART Terminal */}
        {activeTab === "terminal" && (
          <>
            <div className="workbench-tier-b">
              <div style={{ display: "flex", alignItems: "center", gap: 6 }}>
                {streams.length > 1 && (
                  <select className="analyzer-config-select mono" aria-label="UART stream"
                    value={stream?.id} onChange={e => setStreamId(e.target.value)}>
                    {streams.map(s => <option key={s.id} value={s.id}>
                      {s.a.name} {s.line.toUpperCase()} {tab.channels.find(c => c.index === s.a.channels[s.line])?.name ?? "D" + s.a.channels[s.line]}
                    </option>)}
                  </select>
                )}
                <span className="mono" style={{ fontSize: 11.5, color: "var(--text-secondary)" }}>
                  {uartHeader}
                </span>
                <button
                  type="button"
                  className={`filter-chip${!termHex ? " active" : ""}`}
                  onClick={() => setTermHex(false)}
                >
                  ASCII
                </button>
                <button
                  type="button"
                  className={`filter-chip${termHex ? " active" : ""}`}
                  onClick={() => setTermHex(true)}
                >
                  HEX
                </button>
                <button
                  type="button"
                  className={`filter-chip${termTimestamps ? " active" : ""}`}
                  onClick={() => setTermTimestamps((v) => !v)}
                >
                  Timestamps
                </button>
              </div>
              <button
                type="button"
                className="btn-chip"
                style={{ height: 22, fontSize: 11 }}
                disabled={uartBytes.length === 0}
                onClick={async () => {
                  const text = termHex
                    ? uartBytes
                        .map((b) => b.value.toString(16).toUpperCase().padStart(2, "0"))
                        .join(" ")
                    : uartBytes.map((b) => formatUartAsciiByte(b.value)).join("");
                  try {
                    await navigator.clipboard.writeText(text);
                    onNotify("Copied UART terminal stream");
                  } catch {
                    onNotify("Clipboard write failed — copy the UART terminal text manually");
                  }
                }}
              >
                <Copy size={11} /> Copy Text
              </button>
            </div>
            <div className="uart-terminal">
              {uartBytes.length === 0 ? (
                <span style={{ color: "var(--text-muted)" }}>No UART bytes decoded in this capture.</span>
              ) : (
                <div style={{ display: "flex", alignItems: "baseline", gap: 10, flexWrap: "wrap" }}>
                  {termTimestamps && (
                    <button
                      type="button"
                      className="log-sample-link"
                      onClick={() => onJumpToSample(uartBytes[0].sample)}
                    >
                      [{formatTimeUs(uartBytes[0].sample, tab.recordedSampleRate, tab.triggerSample)}]
                    </button>
                  )}
                  <span style={{ color: "var(--text-primary)", letterSpacing: termHex ? "0.04em" : undefined }}>
                    {termHex
                      ? uartBytes
                          .map((b) => b.value.toString(16).toUpperCase().padStart(2, "0"))
                          .join(" ")
                      : uartBytes.map((b) => formatUartAsciiByte(b.value)).join("")}
                  </span>
                </div>
              )}
            </div>
          </>
        )}

        {/* TIER B + CONTENT: JS Studio */}
        {activeTab === "js_studio" && activeJs && (
          <>
            <div className="workbench-tier-b">
              <div style={{ display: "flex", alignItems: "center", gap: 6, flexWrap: "wrap" }}>
                <select
                  className="config-inline-chip"
                  style={{ height: 23, fontSize: 11.5 }}
                  value={activeJs.id}
                  onChange={(e) => onSelectJsAnalyzer(e.target.value)}
                  aria-label="Select JS decoder script"
                >
                  {jsAnalyzers.map((a) => (
                    <option key={a.id} value={a.id}>
                      {a.fileName ?? `${a.decoderId}.js`} ({a.name})
                    </option>
                  ))}
                </select>

                <button
                  type="button"
                  className="btn-primary"
                  style={{ height: 23, padding: "0 9px", fontSize: 11.5 }}
                  onClick={() => onRunJsAnalyzer(activeJs.id)}
                  title="Execute JS decoder on active capture (Ctrl+S)"
                >
                  <Play size={11} fill="currentColor" /> Run
                  <span style={{ opacity: 0.75, fontSize: 10 }}>Ctrl+S</span>
                </button>

                <button
                  type="button"
                  className={`filter-chip${autoRunJs ? " active" : ""}`}
                  onClick={onToggleAutoRunJs}
                  title="Auto-run script 250ms after edits"
                >
                  {autoRunJs && <Check size={10} />} Auto-run
                </button>

                <span className="mono" style={{ fontSize: 11, color: "var(--text-secondary)" }}>
                  {activeJs.diagnostic ? (
                    <span style={{ color: "var(--status-err)" }}>Error</span>
                  ) : (
                    <>
                      <span style={{ color: "var(--status-ok)" }}>●</span>{" "}
                      {activeJs.elapsedMs ?? 0} ms · {activeJs.frames.length} frames
                    </>
                  )}
                </span>

                {activeJs.filePath && activeJs.watching ? (
                  <button
                    type="button"
                    className="filter-chip active"
                    onClick={() => onUnwatchJsFile(activeJs.id)}
                    title={`Watching ${activeJs.filePath} for external editor saves — click to stop`}
                  >
                    <ExternalLink size={10} /> Watching · Stop
                  </button>
                ) : (
                  <button
                    type="button"
                    className="filter-chip"
                    onClick={() => onOpenWatchJsFile(activeJs.id)}
                    title="Open a local .js decoder and live-reload on external IDE saves (VS Code / Cursor / Claude Code)"
                  >
                    <FolderOpen size={10} /> Open & Watch .js
                  </button>
                )}

                <button
                  type="button"
                  className="filter-chip"
                  onClick={() => onSaveJsFile(activeJs.id)}
                  title={
                    activeJs.filePath
                      ? `Save script to ${activeJs.filePath}`
                      : "Save script to disk (and start watching for external edits)"
                  }
                >
                  <Save size={10} /> Save .js
                </button>
              </div>

              <div style={{ display: "inline-flex", alignItems: "center", gap: 5 }}>
                {/* Templates Dropdown */}
                <div className="popover-anchor" ref={templateAnchorRef}>
                  <button
                    type="button"
                    className="btn-chip"
                    style={{ height: 23, fontSize: 11 }}
                    onClick={() => {
                      setPromptMenuOpen(false);
                      if (!templateMenuOpen) {
                        const left = templateAnchorRef.current?.getBoundingClientRect().left ?? 999;
                        setTemplateAlignRight(left >= 240);
                      }
                      setTemplateMenuOpen((v) => !v);
                    }}
                  >
                    Templates <ChevronDown size={10} />
                  </button>
                  {templateMenuOpen && (
                    <div className={`popover-menu${templateAlignRight ? " align-right" : ""} align-top`} style={{ minWidth: 215 }}>
                      <div className="popover-section-label">Starter templates</div>
                      {JS_TEMPLATES.map((tpl) => (
                        <button
                          key={tpl.id}
                          type="button"
                          className="popover-item"
                          onClick={() => {
                            setTemplateMenuOpen(false);
                            onLoadJsTemplate(tpl.id);
                          }}
                        >
                          <span>{tpl.name}</span>
                          <span className="kbd-hint">{tpl.inputDecoder ?? "raw"}</span>
                        </button>
                      ))}
                    </div>
                  )}
                </div>

                {/* Copy LLM Prompt Split Button */}
                <div className="popover-anchor" ref={promptAnchorRef}>
                  <div className="split-btn">
                    <button
                      type="button"
                      className="btn-chip active"
                      style={{ height: 23, fontSize: 11 }}
                      onClick={() => copyPrompt("cursor_ab")}
                      title="Copy API contract + Cursor A–B upstream frames + script for your LLM"
                    >
                      <Braces size={11} /> Copy LLM Prompt (A–B)
                    </button>
                    <button
                      type="button"
                      className="btn-chip active"
                      style={{ height: 23, padding: "0 5px" }}
                      onClick={() => {
                        setTemplateMenuOpen(false);
                        if (!promptMenuOpen) {
                          const left = promptAnchorRef.current?.getBoundingClientRect().left ?? 999;
                          setPromptAlignRight(left >= 240);
                        }
                        setPromptMenuOpen((v) => !v);
                      }}
                      aria-label="More LLM prompt scopes"
                    >
                      <ChevronDown size={10} />
                    </button>
                  </div>
                  {promptMenuOpen && (
                    <div className={`popover-menu${promptAlignRight ? " align-right" : ""} align-top`} style={{ minWidth: 245 }}>
                      <div className="popover-section-label">LLM context scope</div>
                      <button
                        type="button"
                        className="popover-item"
                        onClick={() => copyPrompt("cursor_ab")}
                      >
                        <span>Cursor A–B Window + Script</span>
                        <span className="kbd-hint">Compact</span>
                      </button>
                      <button
                        type="button"
                        className="popover-item"
                        onClick={() => copyPrompt("full")}
                      >
                        <span>Full Capture + Latest Logs/Error</span>
                        <span className="kbd-hint">Full</span>
                      </button>
                      <button
                        type="button"
                        className="popover-item"
                        onClick={() => copyPrompt("api_only")}
                      >
                        <span>JS Decoder API Contract Only</span>
                        <span className="kbd-hint">Docs</span>
                      </button>
                    </div>
                  )}
                </div>
              </div>
            </div>

            <div className="js-studio-body">
              {/* Left: CodeMirror 6 Editor + Error-to-LLM banner */}
              <div className="js-editor-pane">
                <Suspense
                  fallback={
                    <div style={{ padding: 14, fontSize: 12, color: "var(--text-muted)" }}>
                      Loading JS editor…
                    </div>
                  }
                >
                  <LazyCodeEditor
                    value={activeJs.source ?? ""}
                    theme={theme}
                    errorLine={activeJs.diagnostic?.line ?? null}
                    onChange={(src) => onUpdateJsSource(activeJs.id, src)}
                    onRun={() => onRunJsAnalyzer(activeJs.id)}
                  />
                </Suspense>

                {activeJs.diagnostic && (
                  <div className="js-error-banner" role="alert">
                    <span style={{ display: "inline-flex", alignItems: "center", gap: 6, minWidth: 0 }}>
                      <AlertCircle size={13} style={{ flexShrink: 0 }} />
                      <span className="mono" style={{ overflow: "hidden", textOverflow: "ellipsis", whiteSpace: "nowrap" }}>
                        {activeJs.diagnostic.line ? `Line ${activeJs.diagnostic.line}: ` : ""}
                        {activeJs.diagnostic.message}
                      </span>
                    </span>
                    <button
                      type="button"
                      className="btn-chip"
                      style={{ height: 21, fontSize: 10.5, flexShrink: 0 }}
                      onClick={() => copyPrompt("full")}
                    >
                      <Copy size={10} /> Copy Error for LLM
                    </button>
                  </div>
                )}
              </div>

              {/* Right: Mutually Exclusive Debug Tabs (Console | Output | Input) */}
              <div className="js-debug-pane">
                <div className="js-debug-tabs" role="tablist">
                  <button
                    type="button"
                    role="tab"
                    aria-selected={jsDebugTab === "console"}
                    className={`wb-tab${jsDebugTab === "console" ? " active" : ""}`}
                    style={{ fontSize: 11.5, padding: "0 8px" }}
                    onClick={() => setJsDebugTab("console")}
                  >
                    Console (ctx.log)
                    <span className="wb-count">{activeJs.logs?.length ?? 0}</span>
                  </button>
                  <button
                    type="button"
                    role="tab"
                    aria-selected={jsDebugTab === "output"}
                    className={`wb-tab${jsDebugTab === "output" ? " active" : ""}`}
                    style={{ fontSize: 11.5, padding: "0 8px" }}
                    onClick={() => setJsDebugTab("output")}
                  >
                    Output
                    <span className="wb-count">{activeJs.frames.length}</span>
                  </button>
                  <button
                    type="button"
                    role="tab"
                    aria-selected={jsDebugTab === "input"}
                    className={`wb-tab${jsDebugTab === "input" ? " active" : ""}`}
                    style={{ fontSize: 11.5, padding: "0 8px" }}
                    onClick={() => setJsDebugTab("input")}
                  >
                    Input (ctx.frames)
                    <span className="wb-count">{upstreamFrames.length}</span>
                  </button>
                </div>

                <div className="js-debug-content">
                  {jsDebugTab === "console" && (
                    <>
                      {(activeJs.logs ?? []).length === 0 ? (
                        <div style={{ color: "var(--text-muted)" }}>
                          No ctx.log() output yet. Prefix logs with @sample for clickable jump links.
                        </div>
                      ) : (
                        (activeJs.logs ?? []).map((line, i) => renderLogLine(line, i))
                      )}
                    </>
                  )}

                  {jsDebugTab === "output" && (
                    <>
                      {activeJs.frames.length === 0 ? (
                        <div style={{ color: "var(--text-muted)" }}>
                          No frames emitted by this script yet.
                        </div>
                      ) : (
                        activeJs.frames.map((f) => (
                          <div
                            key={f.id}
                            style={{
                              padding: "4px 6px",
                              borderBottom: "1px solid var(--row-divider)",
                              display: "flex",
                              justifyContent: "space-between",
                              gap: 8,
                              cursor: "pointer",
                            }}
                            onClick={() => onSelectFrame(f)}
                          >
                            <span style={{ color: "var(--accent)", fontWeight: 600 }}>{f.label}</span>
                            <span style={{ color: "var(--text-muted)" }}>
                              {formatTimeUs(f.startSample, tab.recordedSampleRate, tab.triggerSample)}
                            </span>
                          </div>
                        ))
                      )}
                    </>
                  )}

                  {jsDebugTab === "input" && (
                    <pre style={{ margin: 0, whiteSpace: "pre-wrap", color: "var(--text-secondary)" }}>
                      {safeJsonStringify(
                        upstreamFrames.slice(0, 20).map((f) => ({
                          start_sample: f.startSample,
                          end_sample: f.endSample,
                          frame_type: f.frameType,
                          label: f.label,
                          fields: f.fields,
                        })),
                        2
                      )}
                    </pre>
                  )}
                </div>
              </div>
            </div>
          </>
        )}

        {activeTab === "js_studio" && !activeJs && (
          <div
            style={{
              flex: 1,
              display: "flex",
              flexDirection: "column",
              alignItems: "center",
              justifyContent: "center",
              gap: 10,
              padding: 20,
              color: "var(--text-secondary)",
              fontSize: 12.5,
            }}
          >
            <span>No JavaScript decoders in this capture</span>
            <div style={{ display: "flex", gap: 6 }}>
              <button
                type="button"
                className="btn-chip"
                onClick={() => onAddJsAnalyzer?.("js_hla")}
              >
                + Add JS HLA
              </button>
              <button
                type="button"
                className="btn-chip"
                onClick={() => onAddJsAnalyzer?.("js_protocol")}
              >
                + Add JS Protocol
              </button>
            </div>
          </div>
        )}
      </section>
    </>
  );
}
