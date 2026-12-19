import { lazy, Suspense, useEffect, useMemo, useRef, useState } from "react";
import {
  AlertCircle,
  ArrowUpRight,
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
  Sparkles,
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
  type WorkbenchTab,
} from "../types/studio";
import { compileFrameFilter } from "../utils/frameFilter";

const LazyCodeEditor = lazy(() =>
  import("./CodeEditor").then((m) => ({ default: m.CodeEditor }))
);

interface BottomWorkbenchProps {
  tab: CaptureTab;
  theme: ThemeMode;
  activeTab: WorkbenchTab;
  dock: WorkbenchDock;
  height: number;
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
  onJumpToSample: (sample: number) => void;
  onNotify: (msg: string) => void;
}

type JsDebugSubTab = "console" | "output" | "input";

export function BottomWorkbench({
  tab,
  theme,
  activeTab,
  dock,
  height,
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
  const [frameSearch, setFrameSearch] = useState("");
  const [regexMode, setRegexMode] = useState(false);
  const [protoFilter, setProtoFilter] = useState<string>("ALL");
  const [onlyErrors, setOnlyErrors] = useState(false);
  const [onlyCursorsRange, setOnlyCursorsRange] = useState(false);
  const [termHex, setTermHex] = useState(false);
  const [termTimestamps, setTermTimestamps] = useState(true);
  const [jsDebugTab, setJsDebugTab] = useState<JsDebugSubTab>("console");
  const [promptMenuOpen, setPromptMenuOpen] = useState(false);
  const [templateMenuOpen, setTemplateMenuOpen] = useState(false);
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

  const cursorLo = onlyCursorsRange ? Math.min(tab.cursorA.sample, tab.cursorB.sample) : 0;
  const cursorHi = onlyCursorsRange ? Math.max(tab.cursorA.sample, tab.cursorB.sample) : 0;

  const filteredFrames = useMemo(() => {
    if (
      protoFilter === "ALL" &&
      !onlyErrors &&
      !onlyCursorsRange &&
      compiledFilter.mode === "empty"
    ) {
      return allFrames;
    }

    return allFrames.filter((f) => {
      if (protoFilter !== "ALL" && !f.protocol.toUpperCase().includes(protoFilter)) return false;
      if (onlyErrors && f.severity !== "warning" && f.severity !== "error") return false;
      if (onlyCursorsRange && (f.endSample < cursorLo || f.startSample > cursorHi)) return false;
      if (compiledFilter.mode !== "empty") {
        const hay = `${f.protocol} ${f.analyzerName} ${f.frameType} ${f.label} ${JSON.stringify(f.fields)}`;
        if (!compiledFilter.test(hay)) return false;
      }
      return true;
    });
  }, [allFrames, protoFilter, onlyErrors, onlyCursorsRange, compiledFilter, cursorLo, cursorHi]);

  const selectedFrame = useMemo(
    () => filteredFrames.find((f) => f.id === selectedFrameId) ?? allFrames.find((f) => f.id === selectedFrameId) ?? filteredFrames[0] ?? null,
    [filteredFrames, allFrames, selectedFrameId]
  );

  // Virtualized slice of filteredFrames so 50k+ decoded frames mount only ~25 DOM <tr> nodes
  const virtualStart = Math.max(0, Math.floor(framesScrollTop / FRAME_ROW_H) - FRAME_OVERSCAN);
  const virtualVisibleCount = Math.ceil(framesViewportH / FRAME_ROW_H) + FRAME_OVERSCAN * 2;
  const virtualEnd = Math.min(filteredFrames.length, virtualStart + virtualVisibleCount);
  const virtualTopPad = virtualStart * FRAME_ROW_H;
  const virtualBottomPad = Math.max(0, (filteredFrames.length - virtualEnd) * FRAME_ROW_H);
  const visibleFrames = useMemo(
    () => filteredFrames.slice(virtualStart, virtualEnd),
    [filteredFrames, virtualStart, virtualEnd]
  );

  // UART Terminal bytes
  const uartBytes = useMemo(() => {
    const uartAnalyzers = tab.analyzers.filter(
      (a) => a.enabled && a.decoderId === "uart"
    );
    const bytes: { sample: number; value: number }[] = [];
    for (const a of uartAnalyzers) {
      for (const f of a.frames) {
        if (f.frameType === "data" && typeof f.fields.value === "number") {
          bytes.push({ sample: f.startSample, value: f.fields.value });
        }
      }
    }
    return bytes.sort((a, b) => a.sample - b.sample);
  }, [tab.analyzers]);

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

  const exportFramesFile = (format: "csv" | "json") => {
    const content =
      format === "json"
        ? JSON.stringify(filteredFrames, null, 2)
        : [
            "time_us,protocol,analyzer,type,label,severity",
            ...filteredFrames.map((f) =>
              [
                formatTimeUs(f.startSample, tab.recordedSampleRate, tab.triggerSample),
                f.protocol,
                `"${f.analyzerName}"`,
                f.frameType,
                `"${f.label.replace(/"/g, '""')}"`,
                f.severity,
              ].join(",")
            ),
          ].join("\n");
    const blob = new Blob([content], {
      type: format === "json" ? "application/json" : "text/csv",
    });
    const url = URL.createObjectURL(blob);
    const a = document.createElement("a");
    a.href = url;
    a.download = `${tab.title.replace(/[^a-z0-9_-]/gi, "_")}_frames.${format}`;
    a.click();
    URL.revokeObjectURL(url);
    onNotify(`Exported ${filteredFrames.length} frames as .${format}`);
  };

  const startResize = (e: React.MouseEvent) => {
    e.preventDefault();
    resizeDragRef.current = { startY: e.clientY, startH: height };
    const onMove = (ev: MouseEvent) => {
      if (!resizeDragRef.current) return;
      const dy = resizeDragRef.current.startY - ev.clientY;
      onResizeHeight(Math.max(150, Math.min(540, resizeDragRef.current.startH + dy)));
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
        className={`bottom-workbench${dock === "right" ? " docked-right" : ""}`}
        style={dock === "bottom" ? { height } : undefined}
        aria-label="Analysis and JS Studio Workbench"
      >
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
            {activeTab === "js_studio" && (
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
                {(["ALL", "UART", "SPI", "I2C", "HLA"] as const).map((p) => (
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
                  className={`filter-chip${onlyCursorsRange ? " active" : ""}`}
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
                  onClick={() => exportFramesFile("csv")}
                >
                  <Download size={11} /> CSV
                </button>
                <button
                  type="button"
                  className="btn-chip"
                  style={{ height: 22, fontSize: 11 }}
                  onClick={() => exportFramesFile("json")}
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
                            {f.label}
                          </td>
                          <td className="mono" style={{ color: "var(--text-muted)" }}>
                            {formatDuration(f.endSample - f.startSample, tab.recordedSampleRate)}
                          </td>
                          <td>
                            {f.severity === "error" ? (
                              <span className="sev-badge err">ERROR</span>
                            ) : f.severity === "warning" ? (
                              <span className="sev-badge warn">WARN</span>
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

              {selectedFrame && dock === "bottom" && (
                <aside className="frame-detail-pane" aria-label="Selected frame details">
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
                    {JSON.stringify(selectedFrame.fields, null, 2)}
                  </pre>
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
                <span className="mono" style={{ fontSize: 11.5, color: "var(--text-secondary)" }}>
                  UART0_TX · 115200 8N1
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
                onClick={() => {
                  const text = uartBytes
                    .map((b) => String.fromCharCode(b.value))
                    .join("");
                  navigator.clipboard?.writeText(text).catch(() => {});
                  onNotify("Copied UART terminal stream");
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
                      : uartBytes.map((b) => String.fromCharCode(b.value)).join("")}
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
                <div className="popover-anchor">
                  <button
                    type="button"
                    className="btn-chip"
                    style={{ height: 23, fontSize: 11 }}
                    onClick={() => {
                      setPromptMenuOpen(false);
                      setTemplateMenuOpen((v) => !v);
                    }}
                  >
                    Templates <ChevronDown size={10} />
                  </button>
                  {templateMenuOpen && (
                    <div className="popover-menu align-right align-top" style={{ minWidth: 215 }}>
                      <div className="popover-section-label">LOAD STARTER TEMPLATE</div>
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
                <div className="popover-anchor">
                  <div className="split-btn">
                    <button
                      type="button"
                      className="btn-chip active"
                      style={{ height: 23, fontSize: 11 }}
                      onClick={() => copyPrompt("cursor_ab")}
                      title="Copy API contract + Cursor A–B upstream frames + script for your LLM"
                    >
                      <Sparkles size={11} /> Copy LLM Prompt (A–B)
                    </button>
                    <button
                      type="button"
                      className="btn-chip active"
                      style={{ height: 23, padding: "0 5px" }}
                      onClick={() => {
                        setTemplateMenuOpen(false);
                        setPromptMenuOpen((v) => !v);
                      }}
                      aria-label="More LLM prompt scopes"
                    >
                      <ChevronDown size={10} />
                    </button>
                  </div>
                  {promptMenuOpen && (
                    <div className="popover-menu align-right align-top" style={{ minWidth: 245 }}>
                      <div className="popover-section-label">LLM CONTEXT SCOPE</div>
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
                      {JSON.stringify(
                        upstreamFrames.slice(0, 20).map((f) => ({
                          start_sample: f.startSample,
                          end_sample: f.endSample,
                          frame_type: f.frameType,
                          label: f.label,
                          fields: f.fields,
                        })),
                        null,
                        2
                      )}
                    </pre>
                  )}
                </div>
              </div>
            </div>
          </>
        )}
      </section>
    </>
  );
}
