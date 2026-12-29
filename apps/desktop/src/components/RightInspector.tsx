import { uartSettings } from "../utils/uartTrace";
import { useEffect, useMemo, useRef, useState } from "react";
import {
  Activity,
  ArrowLeftRight,
  Braces,
  ChevronDown,
  Code2,
  Copy,
  Cpu,
  Layers,
  Plug,
  Plus,
  RefreshCw,
  Ruler,
  Settings,
  ShieldAlert,
  SlidersHorizontal,
  Trash2,
  X,
  Zap,
} from "lucide-react";
import {
  isTauriRuntime,
  getChannelStats,
  getDesktopLogPath,
  type BackendDeviceInfo,
  type TelemetryStatus,
} from "../backend/api";
import {
  formatDuration,
  formatFrequency,
  formatSampleCount,
  formatSampleRate,
  formatTimeUs,
  type AnalyzerInstance,
  type CaptureTab,
  type ChannelStatsSummary,
  type InspectorTab,
  type McpActivityEntry,
  type ThemeMode,
} from "../types/studio";
import {
  formatAnalyzerChannelSummary,
  getNativeDecoderSchema,
} from "../utils/decoderConfig";
import { getCanAnalyzerBadges } from "../utils/canTrace";
import { resolveSignalColorForTheme } from "../utils/themeColors";
import { descendantsOf, eligibleParents, rootAnalyzers } from "../state/analyzerChain";

interface RightInspectorProps {
  tab: CaptureTab;
  tabs: CaptureTab[];
  theme: ThemeMode;
  activePanel: InspectorTab;
  mcpTargetTabId: string;
  /** Samples are being acquired for this tab right now (not: a Repeat run is pausing). */
  acquiring?: boolean;
  mcpConnected?: boolean;
  mcpAllowLiveCapture: boolean;
  mcpLog: McpActivityEntry[];
  availableDevices: BackendDeviceInfo[];
  compactRows: boolean;
  autoRunJs: boolean;
  showSampleDots: boolean;
  newlyAddedAnalyzerId?: string | null;
  decodingAnalyzerId?: string | null;
  onSelectPanel: (panel: InspectorTab) => void;
  onSelectDevice: (device: BackendDeviceInfo) => void;
  onRescanDevices: () => void;
  onToggleAnalyzerEnabled: (id: string) => void;
  onSetCanStatusRow: (id: string, show: boolean) => void;
  onUpdateAnalyzerConfig: (
    id: string,
    channels: Record<string, number>,
    options: Record<string, unknown>
  ) => void;
  onAddAnalyzer: (
    kind: "uart" | "spi" | "i2c" | "can" | "onewire" | "i2s" | "swd" | "js_hla" | "js_protocol"
  ) => void;
  onDeleteAnalyzer: (id: string) => void;
  onCancelDecode?: (analyzerId: string) => void;
  /** Re-stack a JS HLA on another decoder (`undefined` = no input decoder). */
  onSetAnalyzerParent: (id: string, parentId: string | undefined) => void;
  onEditJsAnalyzer: (id: string) => void;
  /** Stage limit of the selected device, `null` while its capabilities are unknown. */
  maxTriggerStages: number | null;
  onCreateGroup: () => void;
  onRenameGroup: (groupId: string, name: string) => void;
  onDeleteGroup: (groupId: string) => void;
  onAssignChannelGroup: (channelIndex: number, groupId: string | null) => void;
  onOpenTriggerDrawer: () => void;
  onAddMarkerAtCursorA: () => void;
  onRemoveMarker: (id: string) => void;
  onJumpToSample: (sample: number) => void;
  onMcpJumpToSample?: (sample: number) => void;
  onChangeMcpTargetTab: (tabId: string) => void;
  onToggleMcpLiveCapture: () => void;
  onSimulateMcpCall: () => void;
  onToggleTheme: () => void;
  onToggleCompactRows: () => void;
  onToggleAutoRunJs: () => void;
  onToggleShowSampleDots: () => void;
  onNotify: (msg: string) => void;
  telemetryStatus: TelemetryStatus | null;
  onToggleTelemetry: () => void;
  onOpenDiagnostics: () => void;
  onOpenTelemetryInfo: () => void;
}

function getInlineOptionSummary(a: AnalyzerInstance): string {
  if (a.decoderId === "uart") {
    return uartSettings(a) + (a.options.detail === "bits" ? " · Bits" : "");
  }
  if (a.decoderId === "spi") {
    const cpol = Number(a.options.cpol ?? 0);
    const cpha = Number(a.options.cpha ?? 0);
    const mode = (cpol << 1) | cpha;
    return `Mode ${mode} · ${a.options.word_size ?? 8} bit` + (a.options.detail === "bits" ? " · Bits" : "");
  }
  if (a.decoderId === "i2c") {
    const filt = Number(a.options.glitch_filter_ns ?? 0);
    return [filt > 0 && `${filt}ns filt`, a.options.pec && "PEC", a.options.detail === "bits" && "Bits"].filter(Boolean).join(" · ") || "Pins";
  }
  if (a.decoderId === "can") {
    const fmt = (bps: number) =>
      bps >= 1_000_000 ? `${bps / 1_000_000}M` : `${Math.round(bps / 1_000)}k`;
    const bitrate = Number(a.options.bitrate ?? 500_000);
    const dataBitrate =
      a.options.data_bitrate !== undefined ? Number(a.options.data_bitrate) : null;
    if (dataBitrate !== null && Number.isFinite(dataBitrate) && dataBitrate > 0) {
      return `${fmt(bitrate)}/${fmt(dataBitrate)}`;
    }
    return bitrate >= 1_000_000 ? `${bitrate / 1_000_000} Mbps` : `${Math.round(bitrate / 1_000)} kbps`;
  }
  if (a.decoderId === "onewire") {
    return (a.options.speed === "overdrive" ? "Overdrive" : a.options.speed === "standard" ? "Standard" : "Auto") + (a.options.detail === "bits" ? " · Bits" : "");
  }
  if (a.decoderId === "i2s") {
    const fmt = String(a.options.format ?? "i2s");
    const ws = Number(a.options.word_size ?? 0);
    const label =
      fmt === "left_justified" ? "Left-J" : fmt === "right_justified" ? "Right-J" : "Philips";
    return ws > 0 ? `${label} ${ws}b` : label;
  }
  if (a.decoderId === "swd") {
    return `TA ${Number(a.options.turnaround ?? 1)}c` + (a.options.detail === "bits" ? " · Bits" : "");
  }
  return a.kind === "js_hla" ? "JS HLA" : "JS Proto";
}

function formatEdgeBadge(edgeCount: number): string {
  if (edgeCount === 0) return "idle";
  if (edgeCount >= 1_000_000) return `${(edgeCount / 1_000_000).toFixed(1)}M edges`;
  if (edgeCount >= 1_000) return `${(edgeCount / 1_000).toFixed(1)}k edges`;
  return `${edgeCount} edges`;
}

export function RightInspector({
  tab,
  tabs,
  theme,
  activePanel,
  mcpTargetTabId,
  acquiring = false,
  mcpConnected,
  mcpAllowLiveCapture,
  mcpLog,
  availableDevices,
  compactRows,
  autoRunJs,
  showSampleDots,
  newlyAddedAnalyzerId,
  decodingAnalyzerId,
  onSelectPanel,
  onSelectDevice,
  onRescanDevices,
  onToggleAnalyzerEnabled,
  onSetCanStatusRow,
  onUpdateAnalyzerConfig,
  onAddAnalyzer,
  onDeleteAnalyzer,
  onCancelDecode,
  onSetAnalyzerParent,
  onEditJsAnalyzer,
  maxTriggerStages,
  onCreateGroup,
  onRenameGroup,
  onDeleteGroup,
  onAssignChannelGroup,
  onOpenTriggerDrawer,
  onAddMarkerAtCursorA,
  onRemoveMarker,
  onJumpToSample,
  onMcpJumpToSample,
  onChangeMcpTargetTab,
  onToggleMcpLiveCapture,
  onSimulateMcpCall,
  onToggleTheme,
  onToggleCompactRows,
  onToggleAutoRunJs,
  onToggleShowSampleDots,
  onNotify,
  telemetryStatus,
  onToggleTelemetry,
  onOpenDiagnostics,
  onOpenTelemetryInfo,
}: RightInspectorProps) {
  const [addMenuOpen, setAddMenuOpen] = useState(false);
  const [expandedConfigs, setExpandedConfigs] = useState<Record<string, boolean>>({});
  const addMenuRef = useRef<HTMLDivElement>(null);

  useEffect(() => {
    if (!addMenuOpen) return;
    const onDown = (e: MouseEvent) => {
      if (addMenuRef.current && !addMenuRef.current.contains(e.target as Node)) {
        setAddMenuOpen(false);
      }
    };
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === "Escape") setAddMenuOpen(false);
    };
    window.addEventListener("mousedown", onDown);
    window.addEventListener("keydown", onKeyDown);
    return () => {
      window.removeEventListener("mousedown", onDown);
      window.removeEventListener("keydown", onKeyDown);
    };
  }, [addMenuOpen]);

  // Auto-expand the inline pin/option configuration drawer whenever the user adds an analyzer
  useEffect(() => {
    if (!newlyAddedAnalyzerId) return;
    setExpandedConfigs((prev) => ({ ...prev, [newlyAddedAnalyzerId]: true }));
  }, [newlyAddedAnalyzerId]);

  const toggleConfigExpanded = (id: string) => {
    setExpandedConfigs((prev) => ({ ...prev, [id]: !prev[id] }));
  };

  const hasAnalyzerError = tab.analyzers.some(
    (a) => a.diagnostic !== null && a.diagnostic !== undefined
  );

  const stackRoots = useMemo(() => rootAnalyzers(tab.analyzers), [tab.analyzers]);

  // Input-decoder picker for a stacked JS HLA: any decoder that would not create a cycle.
  const renderInputPicker = (hla: AnalyzerInstance, indent: number) => {
    const choices = eligibleParents(tab.analyzers, hla.id);
    const current =
      hla.parentId !== undefined && choices.some((c) => c.id === hla.parentId)
        ? hla.parentId
        : "";
    return (
      <label
        className="analyzer-config-field"
        style={indent > 0 ? { marginLeft: indent, paddingLeft: 8 } : undefined}
      >
        <span className="analyzer-config-label">Input</span>
        <select
          className="analyzer-config-select mono"
          value={current}
          aria-label={`Input decoder for ${hla.name}`}
          title="Decoder whose frames this HLA receives"
          onChange={(e) => onSetAnalyzerParent(hla.id, e.target.value || undefined)}
        >
          <option value="">— None —</option>
          {choices.map((c) => (
            <option key={c.id} value={c.id}>
              {c.name}
            </option>
          ))}
        </select>
      </label>
    );
  };

  // Statistics come from the backend and are reloaded when the capture is replaced, not
  // on every edit. While a new one is acquired, the numbers of the last one stay (dimmed).
  const statsChannels = tab.channels.filter((c) => c.visible).slice(0, 12);
  const statsRequest =
    activePanel === "timing" && !acquiring
      ? JSON.stringify([
          tab.id,
          tab.dataRevision ?? 0,
          tab.recordedSampleCount,
          statsChannels.map((c) => c.index),
        ])
      : null;
  const [channelStats, setChannelStats] = useState<{
    request: string;
    sessionId: string;
    seq: number;
    byChannel: Map<number, ChannelStatsSummary>;
  } | null>(null);
  const latestStatsRequestRef = useRef<string | null>(null);
  const statsSeqRef = useRef(0);
  const statsTabIdRef = useRef(tab.id);
  statsTabIdRef.current = tab.id;
  useEffect(() => {
    if (statsRequest === null || latestStatsRequestRef.current === statsRequest) return;
    latestStatsRequestRef.current = statsRequest;
    const seq = ++statsSeqRef.current;
    const [sessionId, , , indices] = JSON.parse(statsRequest) as [string, number, number, number[]];
    void Promise.allSettled(indices.map((index) => getChannelStats(sessionId, index))).then(
      (results) => {
        // Repeat may replace the capture faster than statistics are computed. Show the
        // newest ones there are (dimmed) rather than none until the run ends.
        if (statsTabIdRef.current !== sessionId) {
          if (latestStatsRequestRef.current === statsRequest) latestStatsRequestRef.current = null;
          return;
        }
        const byChannel = new Map<number, ChannelStatsSummary>();
        results.forEach((r, i) => {
          if (r.status === "fulfilled") byChannel.set(indices[i], r.value);
        });
        setChannelStats((shown) =>
          shown?.sessionId === sessionId && shown.seq > seq
            ? shown
            : { request: statsRequest, sessionId, seq, byChannel }
        );
      }
    );
  }, [statsRequest]);

  const copyMcpConfig = async () => {
    const cfg = JSON.stringify(
      {
        mcpServers: {
          "bus-badger": {
            command: "bus-badger-cli",
            args: ["mcp"],
          },
        },
      },
      null,
      2
    );
    try {
      await navigator.clipboard.writeText(cfg);
      onNotify("Copied MCP server JSON config for Claude / Cursor / Codex");
    } catch {
      onNotify("MCP config ready (clipboard blocked in headless browser)");
    }
  };

  const toggleRail = (target: Exclude<InspectorTab, null>) => {
    onSelectPanel(activePanel === target ? null : target);
  };

  const deltaSamples = Math.abs(tab.cursorB.sample - tab.cursorA.sample);
  const deltaSec = deltaSamples / tab.recordedSampleRate;

  return (
    <>
      {activePanel !== null && (
        <aside className="right-inspector" aria-label="Right inspector drawer">
          <div className="inspector-header">
            <span>
              {activePanel === "analyzers"
                ? "Protocol Analyzers"
                : activePanel === "device"
                  ? "Device & Trigger"
                  : activePanel === "timing"
                    ? "Timing & Markers"
                    : activePanel === "mcp"
                      ? "MCP Control Center"
                      : "Studio Settings"}
            </span>
            <button
              type="button"
              className="btn-icon ghost"
              style={{ width: 22, height: 22 }}
              onClick={() => onSelectPanel(null)}
              title="Collapse inspector (])"
              aria-label="Collapse right inspector"
            >
              <X size={13} />
            </button>
          </div>

          <div className="inspector-body">
            {/* PANEL 1: ANALYZERS */}
            {activePanel === "analyzers" && (
              <>
                <div className="inspector-toolbar">
                  <div className="popover-anchor" style={{ width: "100%" }} ref={addMenuRef}>
                    <button
                      type="button"
                      className="btn-chip outlined"
                      style={{ width: "100%", justifyContent: "center", height: 26, fontWeight: 600 }}
                      onClick={() => setAddMenuOpen((v) => !v)}
                    >
                      <Plus size={13} />
                      <span>Add Analyzer</span>
                      <ChevronDown size={11} style={{ color: "var(--text-muted)" }} />
                    </button>
                    {addMenuOpen && (
                      <div className="popover-menu" style={{ width: "100%" }}>
                        <div className="popover-section-label">Native decoders</div>
                      <button
                        type="button"
                        className="popover-item"
                        onClick={() => {
                          setAddMenuOpen(false);
                          onAddAnalyzer("uart");
                        }}
                      >
                        <span>UART Serial</span>
                        <span className="kbd-hint">Rust</span>
                      </button>
                      <button
                        type="button"
                        className="popover-item"
                        onClick={() => {
                          setAddMenuOpen(false);
                          onAddAnalyzer("spi");
                        }}
                      >
                        <span>SPI Bus</span>
                        <span className="kbd-hint">Rust</span>
                      </button>
                      <button
                        type="button"
                        className="popover-item"
                        onClick={() => {
                          setAddMenuOpen(false);
                          onAddAnalyzer("i2c");
                        }}
                      >
                        <span>I2C Bus</span>
                        <span className="kbd-hint">Rust</span>
                      </button>
                      <button
                        type="button"
                        className="popover-item"
                        onClick={() => {
                          setAddMenuOpen(false);
                          onAddAnalyzer("can");
                        }}
                      >
                        <span>CAN / CAN FD</span>
                        <span className="kbd-hint">Rust</span>
                      </button>
                      <button
                        type="button"
                        className="popover-item"
                        onClick={() => {
                          setAddMenuOpen(false);
                          onAddAnalyzer("onewire");
                        }}
                      >
                        <span>1-Wire Bus</span>
                        <span className="kbd-hint">Rust</span>
                      </button>
                      <button
                        type="button"
                        className="popover-item"
                        onClick={() => {
                          setAddMenuOpen(false);
                          onAddAnalyzer("i2s");
                        }}
                      >
                        <span>I2S Audio</span>
                        <span className="kbd-hint">Rust</span>
                      </button>
                      <button
                        type="button"
                        className="popover-item"
                        onClick={() => {
                          setAddMenuOpen(false);
                          onAddAnalyzer("swd");
                        }}
                      >
                        <span>ARM SWD</span>
                        <span className="kbd-hint">Rust</span>
                      </button>
                      <div className="popover-divider" />
                      <div className="popover-section-label">JavaScript decoders</div>
                      <button
                        type="button"
                        className="popover-item"
                        onClick={() => {
                          setAddMenuOpen(false);
                          onAddAnalyzer("js_hla");
                        }}
                      >
                        <span style={{ display: "inline-flex", alignItems: "center", gap: 6 }}>
                          <Braces size={12} style={{ color: "var(--text-secondary)" }} /> New JS HLA
                        </span>
                        <span className="kbd-hint">Boa</span>
                      </button>
                      <button
                        type="button"
                        className="popover-item"
                        onClick={() => {
                          setAddMenuOpen(false);
                          onAddAnalyzer("js_protocol");
                        }}
                      >
                        <span style={{ display: "inline-flex", alignItems: "center", gap: 6 }}>
                          <Code2 size={12} /> New JS Protocol Decoder
                        </span>
                        <span className="kbd-hint">Edges</span>
                      </button>
                    </div>
                  )}
                </div>
                </div>

                {stackRoots.length === 0 && (
                  <div
                    className="analyzer-item"
                    style={{
                      fontSize: 11.5,
                      color: "var(--text-muted)",
                      lineHeight: 1.5,
                      textAlign: "center",
                      padding: "12px 10px",
                    }}
                  >
                    No protocol decoders active on this capture. Click{" "}
                    <strong style={{ color: "var(--text-primary)" }}>Add Analyzer</strong> above to
                    decode I2C, SPI, UART, CAN / CAN FD, 1-Wire, I2S, SWD, or a custom JS decoder.
                  </div>
                )}

                {stackRoots.map((a) => {
                  const children = descendantsOf(tab.analyzers, a.id);
                  const schema = a.kind === "native" ? getNativeDecoderSchema(a.decoderId) : null;
                  const isExpanded = Boolean(expandedConfigs[a.id]);
                  const isDecoding = decodingAnalyzerId === a.id;
                  const pinSummary = formatAnalyzerChannelSummary(a, tab.channels);
                  const canBadges = a.kind === "native" ? getCanAnalyzerBadges(a) : [];

                  return (
                    <div key={a.id} className="analyzer-item">
                      <div className="analyzer-row">
                        <div style={{ minWidth: 0, flex: 1 }}>
                          <div style={{ fontWeight: 600, fontSize: 12, display: "flex", alignItems: "center", gap: 5 }}>
                            <span style={{ overflow: "hidden", textOverflow: "ellipsis", whiteSpace: "nowrap" }}>
                              {a.name}
                            </span>
                            {a.kind !== "native" && (
                              <span
                                className="mono"
                                style={{
                                  fontSize: 9.5,
                                  padding: "0 4px",
                                  borderRadius: 3,
                                  background: "var(--accent-soft)",
                                  color: "var(--accent)",
                                }}
                              >
                                JS
                              </span>
                            )}
                          </div>
                          <div
                            className="mono"
                            style={{
                              fontSize: 10.5,
                              color: "var(--text-muted)",
                              display: "flex",
                              alignItems: "center",
                              gap: 6,
                            }}
                          >
                            {isDecoding ? (
                              <>
                                <span>Decoding…</span>
                                {onCancelDecode && (
                                  <button
                                    type="button"
                                    className="config-inline-chip"
                                    style={{ height: 16, fontSize: 9.5, padding: "0 5px" }}
                                    onClick={() => onCancelDecode(a.id)}
                                    aria-label={`Cancel decoding ${a.name}`}
                                  >
                                    Cancel
                                  </button>
                                )}
                              </>
                            ) : (
                              <span>
                                {a.frames.length.toLocaleString()}
                                {a.truncated ? "+ (capped)" : ""} frames · {a.elapsedMs ?? 0} ms
                              </span>
                            )}
                          </div>
                          {pinSummary && (
                            <div
                              className="mono"
                              style={{
                                fontSize: 10,
                                color: "var(--text-secondary)",
                                marginTop: 1,
                                overflow: "hidden",
                                textOverflow: "ellipsis",
                                whiteSpace: "nowrap",
                              }}
                              title={pinSummary}
                            >
                              {pinSummary}
                            </div>
                          )}
                          {canBadges.length > 0 && (
                            <div className="can-analyzer-badges" data-testid="can-analyzer-badges">
                              {canBadges.map((b) => (
                                <span
                                  key={b.label}
                                  className={`can-badge tone-${b.tone}`}
                                  title={b.title}
                                >
                                  {b.label}
                                </span>
                              ))}
                            </div>
                          )}
                        </div>

                        <div style={{ display: "inline-flex", alignItems: "center", gap: 4, flexShrink: 0 }}>
                          {a.kind === "native" && schema ? (
                            <button
                              type="button"
                              className={`config-inline-chip${isExpanded ? " active" : ""}`}
                              onClick={() => toggleConfigExpanded(a.id)}
                              aria-expanded={isExpanded}
                              title="Configure pins and decoder options"
                            >
                              <SlidersHorizontal size={10} />
                              <span>{getInlineOptionSummary(a)}</span>
                            </button>
                          ) : (
                            <button
                              type="button"
                              className="config-inline-chip"
                              onClick={() => onEditJsAnalyzer(a.id)}
                            >
                              Edit JS
                            </button>
                          )}

                          <button
                            type="button"
                            role="switch"
                            aria-checked={a.enabled}
                            className={`toggle-switch${a.enabled ? " on" : ""}`}
                            onClick={() => onToggleAnalyzerEnabled(a.id)}
                            title={a.enabled ? "Disable analyzer" : "Enable analyzer"}
                          >
                            <span className="toggle-thumb" />
                          </button>

                          <button
                            type="button"
                            className="btn-icon ghost"
                            style={{ width: 20, height: 20 }}
                            onClick={() => onDeleteAnalyzer(a.id)}
                            title={`Remove ${a.name}`}
                            aria-label={`Remove ${a.name}`}
                          >
                            <Trash2 size={11} />
                          </button>
                        </div>
                      </div>

                      {/* Expandable Native Decoder Pin & Option Configuration */}
                      {schema && isExpanded && (
                        <div className="analyzer-config-panel">
                          <div className="analyzer-config-header">
                            <span>Channel mapping</span>
                            {schema.swappablePair && (a.decoderId !== "uart" || a.channels.tx !== undefined) && (
                              <button
                                type="button"
                                className="config-inline-chip"
                                style={{ height: 18, fontSize: 10 }}
                                title={`Swap ${schema.swappablePair[0].toUpperCase()} and ${schema.swappablePair[1].toUpperCase()}`}
                                onClick={() => {
                                  const [kA, kB] = schema.swappablePair!;
                                  const nextCh = { ...a.channels };
                                  const tmp = nextCh[kA];
                                  if (nextCh[kB] !== undefined) nextCh[kA] = nextCh[kB];
                                  if (tmp !== undefined) nextCh[kB] = tmp;
                                  onUpdateAnalyzerConfig(a.id, nextCh, a.options);
                                }}
                              >
                                <ArrowLeftRight size={10} /> Swap
                              </button>
                            )}
                          </div>

                          <div className="analyzer-config-grid">
                            {schema.channels.map((slot) => {
                              const currentVal = a.channels[slot.id];
                              return (
                                <label key={slot.id} className="analyzer-config-field">
                                  <span className="analyzer-config-label">{slot.label}</span>
                                  <select
                                    className="analyzer-config-select mono"
                                    value={currentVal === undefined ? "" : String(currentVal)}
                                    onChange={(e) => {
                                      const nextCh = { ...a.channels };
                                      if (e.target.value === "") {
                                        delete nextCh[slot.id];
                                      } else {
                                        nextCh[slot.id] = Number(e.target.value);
                                      }
                                      onUpdateAnalyzerConfig(a.id, nextCh, a.options);
                                    }}
                                  >
                                    {slot.required && currentVal === undefined && <option value="" disabled>Select channel</option>}
                                    {!slot.required && <option value="">— None —</option>}
                                    {tab.channels.map((c) => {
                                      const displayName =
                                        c.name === `D${c.index}`
                                          ? `D${c.index}`
                                          : `D${c.index} · ${c.name}`;
                                      return (
                                        <option key={c.index} value={String(c.index)}>
                                          {displayName} ({formatEdgeBadge(c.edgeCount)})
                                        </option>
                                      );
                                    })}
                                  </select>
                                </label>
                              );
                            })}
                          </div>

                          {schema.options.length > 0 && (
                            <>
                              <div className="analyzer-config-header" style={{ marginTop: 4 }}>
                                <span>Decoder options</span>
                              </div>
                              <div className="analyzer-config-grid">
                                {["i2c", "spi"].includes(a.decoderId) && <small style={{gridColumn:"1 / -1"}}>
                                  {isTauriRuntime() ? "Timing limits use a ±1 sample margin. Zero disables a limit." :
                                    "Browser preview · use desktop for timing checks, filtering and PEC."}
                                </small>}
                                {["swd","onewire"].includes(a.decoderId) && <small style={{gridColumn:"1 / -1"}}>
                                  {!isTauriRuntime() ? "Use the desktop app to decode this bus." :
                                    "Select a phase or word to inspect bits. Choose Wire bits to plot up to 512 words or phases."}
                                </small>}
                                {schema.options.map((opt) => {
                                  if (opt.id === "trace_start_sample" && a.options.detail !== "bits") return null;
                                  if (["i2c","spi"].includes(a.decoderId) && !isTauriRuntime() &&
                                      (opt.id.endsWith("_ns") || opt.id === "pec")) return null;
                                  if (a.decoderId === "uart" && (
                                    (opt.id === "baud" && a.options.auto_baud) ||
                                    (opt.id === "invert_tx" && a.channels.tx === undefined)
                                  )) return null;
                                  const rawVal =
                                    opt.id === "baud"
                                      ? (a.options.baud ?? a.options.baud_rate ?? opt.defaultValue)
                                      : (a.options[opt.id] ?? opt.defaultValue);

                                  if (opt.kind === "boolean") {
                                    const checked = Boolean(rawVal);
                                    return (
                                      <label
                                        key={opt.id}
                                        className="analyzer-config-field analyzer-config-bool"
                                      >
                                        <span className="analyzer-config-label">{opt.label}</span>
                                        <button
                                          type="button"
                                          role="switch"
                                          aria-checked={checked}
                                          className={`toggle-switch${checked ? " on" : ""}`}
                                          onClick={() => {
                                            const nextOpts = { ...a.options, [opt.id]: !checked };
                                            onUpdateAnalyzerConfig(a.id, a.channels, nextOpts);
                                          }}
                                        >
                                          <span className="toggle-thumb" />
                                        </button>
                                      </label>
                                    );
                                  }

                                  if (opt.kind === "number" && opt.choices && opt.choices.length > 0) {
                                    const numVal = Number(rawVal);
                                    const isPreset = opt.choices.some((c) => Number(c.value) === numVal);
                                    return (
                                      <div key={opt.id} className="analyzer-config-field">
                                        <span className="analyzer-config-label">{opt.label}</span>
                                        <div style={{ display: "flex", gap: 4 }}>
                                          <select
                                            className="analyzer-config-select mono"
                                            style={{ flex: 1, minWidth: 0 }}
                                            value={isPreset ? String(numVal) : "__custom__"}
                                            onChange={(e) => {
                                              if (e.target.value === "__custom__") return;
                                              const nextOpts = {
                                                ...a.options,
                                                [opt.id]: Number(e.target.value),
                                              };
                                              if (opt.id === "baud") delete nextOpts.baud_rate;
                                              onUpdateAnalyzerConfig(a.id, a.channels, nextOpts);
                                            }}
                                          >
                                            {opt.choices.map((c) => (
                                              <option key={String(c.value)} value={String(c.value)}>
                                                {c.label}
                                              </option>
                                            ))}
                                            {!isPreset && (
                                              <option value="__custom__">{numVal} (custom)</option>
                                            )}
                                          </select>
                                          <input
                                            type="number"
                                            className="analyzer-config-input mono"
                                            style={{ width: 72 }}
                                            min={opt.min}
                                            max={opt.max}
                                            step={opt.step}
                                            defaultValue={numVal}
                                            key={`${a.id}-${opt.id}-${numVal}`}
                                            aria-label={`${opt.label} custom value`}
                                            onBlur={(e) => {
                                              const parsed = Number(e.target.value);
                                              if (
                                                Number.isFinite(parsed) &&
                                                parsed >= (opt.min ?? 1) &&
                                                (opt.max === undefined || parsed <= opt.max) &&
                                                parsed !== numVal
                                              ) {
                                                const nextOpts = { ...a.options, [opt.id]: parsed };
                                                if (opt.id === "baud") delete nextOpts.baud_rate;
                                                onUpdateAnalyzerConfig(a.id, a.channels, nextOpts);
                                              }
                                            }}
                                            onKeyDown={(e) => {
                                              if (e.key === "Enter") {
                                                (e.currentTarget as HTMLInputElement).blur();
                                              }
                                            }}
                                          />
                                        </div>
                                      </div>
                                    );
                                  }

                                  if (opt.kind === "number") {
                                    const numVal = Number(rawVal);
                                    return (
                                      <label key={opt.id} className="analyzer-config-field">
                                        <span className="analyzer-config-label">{opt.label}</span>
                                        <input
                                          type="number"
                                          className="analyzer-config-input mono"
                                          min={opt.min}
                                          max={opt.max}
                                          step={opt.step}
                                          defaultValue={numVal}
                                          key={`${a.id}-${opt.id}-${numVal}`}
                                          aria-label={opt.label}
                                          onBlur={(e) => {
                                            const parsed = Number(e.target.value);
                                            if (opt.step === 1 && !Number.isInteger(parsed)) {
                                              e.currentTarget.value = String(numVal);
                                              return;
                                            }
                                            if (
                                              Number.isFinite(parsed) &&
                                              parsed >= (opt.min ?? 0) &&
                                              (opt.max === undefined || parsed <= opt.max) &&
                                              parsed !== numVal
                                            ) {
                                              const nextOpts = { ...a.options, [opt.id]: parsed };
                                              onUpdateAnalyzerConfig(a.id, a.channels, nextOpts);
                                            }
                                          }}
                                          onKeyDown={(e) => {
                                            if (e.key === "Enter") {
                                              (e.currentTarget as HTMLInputElement).blur();
                                            }
                                          }}
                                        />
                                      </label>
                                    );
                                  }

                                  return (
                                    <label key={opt.id} className="analyzer-config-field">
                                      <span className="analyzer-config-label">{opt.label}</span>
                                      <select
                                        className="analyzer-config-select mono"
                                        value={String(rawVal)}
                                        onChange={(e) => {
                                          const choice = opt.choices?.find(
                                            (c) => String(c.value) === e.target.value
                                          );
                                          const nextVal = choice ? choice.value : e.target.value;
                                          const nextOpts = { ...a.options, [opt.id]: nextVal };
                                          onUpdateAnalyzerConfig(a.id, a.channels, nextOpts);
                                        }}
                                      >
                                        {(opt.choices ?? []).map((c) => (
                                          <option key={String(c.value)} value={String(c.value)}>
                                            {c.label}
                                          </option>
                                        ))}
                                      </select>
                                    </label>
                                  );
                                })}
                                {a.decoderId === "can" && (
                                  <label
                                    className="analyzer-config-field analyzer-config-bool"
                                    title="Show a separate row only when this capture contains errors, warnings or ESI. Turn off to keep colour markers only."
                                  >
                                    <span className="analyzer-config-label">Error &amp; status row</span>
                                    <button
                                      type="button"
                                      role="switch"
                                      aria-checked={a.showCanStatusRow !== false}
                                      className={`toggle-switch${a.showCanStatusRow !== false ? " on" : ""}`}
                                      onClick={() => onSetCanStatusRow(a.id, a.showCanStatusRow === false)}
                                    >
                                      <span className="toggle-thumb" />
                                    </button>
                                  </label>
                                )}
                              </div>
                            </>
                          )}
                        </div>
                      )}

                      {a.kind === "js_hla" && renderInputPicker(a, 0)}

                      {/* Nested Child HLAs (any depth: HLA on native, on a JS decoder, or on another HLA) */}
                      {children.map(({ analyzer: child, depth }) => (
                        <div key={child.id} style={{ display: "flex", flexDirection: "column", gap: 3 }}>
                        <div
                          className="analyzer-child"
                          style={depth > 1 ? { marginLeft: 12 * depth } : undefined}
                        >
                          <div style={{ minWidth: 0 }}>
                            <div
                              style={{
                                fontSize: 12,
                                fontWeight: 600,
                                color: "var(--text-primary)",
                                display: "flex",
                                alignItems: "center",
                                gap: 5,
                              }}
                            >
                              <Braces size={11} style={{ color: "var(--text-secondary)" }} />
                              <span style={{ overflow: "hidden", textOverflow: "ellipsis", whiteSpace: "nowrap" }}>
                                {child.name}
                              </span>
                            </div>
                            <div className="mono" style={{ fontSize: 10, color: "var(--text-muted)" }}>
                              {child.diagnostic ? (
                                <span style={{ color: "var(--status-err)" }}>Script Error</span>
                              ) : (
                                `${child.frames.length} frames · ${child.elapsedMs ?? 0} ms`
                              )}
                            </div>
                          </div>

                          <div style={{ display: "inline-flex", alignItems: "center", gap: 4 }}>
                            <button
                              type="button"
                              className="config-inline-chip"
                              onClick={() => onEditJsAnalyzer(child.id)}
                              title="Open this HLA script in JS Studio"
                            >
                              Edit JS
                            </button>
                            <button
                              type="button"
                              role="switch"
                              aria-checked={child.enabled}
                              className={`toggle-switch${child.enabled ? " on" : ""}`}
                              onClick={() => onToggleAnalyzerEnabled(child.id)}
                              title={child.enabled ? "Disable HLA" : "Enable HLA"}
                            >
                              <span className="toggle-thumb" />
                            </button>
                            <button
                              type="button"
                              className="btn-icon ghost"
                              style={{ width: 20, height: 20 }}
                              onClick={() => onDeleteAnalyzer(child.id)}
                              title="Remove analyzer"
                              aria-label={`Remove ${child.name}`}
                            >
                              <Trash2 size={11} />
                            </button>
                          </div>
                        </div>
                        {child.kind === "js_hla" && renderInputPicker(child, 12 * depth)}
                        </div>
                      ))}
                    </div>
                  );
                })}
              </>
            )}

            {/* PANEL 2: DEVICE & TRIGGER */}
            {activePanel === "device" && (
              <>
                <div className="analyzer-item">
                  <div
                    style={{
                      display: "flex",
                      alignItems: "center",
                      justifyContent: "space-between",
                      marginBottom: 6,
                    }}
                  >
                    <span style={{ fontWeight: 600, fontSize: 12 }}>
                      Connected Analyzers ({availableDevices.length})
                    </span>
                    <button
                      type="button"
                      className="config-inline-chip"
                      onClick={onRescanDevices}
                      title="Rescan USB bus for DSLogic / FX2LAFW devices"
                      style={{ display: "inline-flex", alignItems: "center", gap: 4 }}
                    >
                      <RefreshCw size={10} /> Rescan
                    </button>
                  </div>
                  <div style={{ display: "flex", flexDirection: "column", gap: 5 }}>
                    {availableDevices.map((dev) => {
                      const active = tab.hardware.deviceId === dev.id;
                      return (
                        <button
                          key={dev.id}
                          type="button"
                          onClick={() => onSelectDevice(dev)}
                          style={{
                            textAlign: "left",
                            padding: "6px 8px",
                            borderRadius: 2,
                            border: `1px solid ${active ? "var(--accent-border)" : "var(--border-subtle)"}`,
                            background: active ? "var(--accent-soft)" : "var(--bg-surface)",
                            cursor: "pointer",
                          }}
                        >
                          <div
                            style={{
                              display: "flex",
                              justifyContent: "space-between",
                              alignItems: "center",
                              fontSize: 11.5,
                              fontWeight: 600,
                              color: "var(--text-primary)",
                            }}
                          >
                            <span>{dev.model}</span>
                            <span className="mono" style={{ fontSize: 10, color: "var(--text-muted)" }}>
                              {dev.capabilities.max_channels}ch
                            </span>
                          </div>
                          <div
                            className="mono"
                            style={{
                              fontSize: 10,
                              color: "var(--text-secondary)",
                              marginTop: 2,
                              display: "flex",
                              gap: 6,
                              flexWrap: "wrap",
                            }}
                          >
                            <span>{dev.driver_id}</span>
                            {dev.usb_vid_pid && <span>USB {dev.usb_vid_pid}</span>}
                            {dev.capabilities.voltage_threshold && <span>VTH</span>}
                            {dev.capabilities.supports_rle && <span>RLE</span>}
                            {dev.capabilities.triggers.hardware_triggers && <span>HW Trig</span>}
                            {dev.capabilities.triggers.software_triggers && <span>SW Trig</span>}
                          </div>
                        </button>
                      );
                    })}
                  </div>
                </div>

                <div className="analyzer-item">
                  <div style={{ fontWeight: 600, fontSize: 12 }}>Hardware Acquisition</div>
                  <div style={{ fontSize: 11.5, color: "var(--text-secondary)", display: "flex", flexDirection: "column", gap: 3 }}>
                    <div style={{ display: "flex", justifyContent: "space-between" }}>
                      <span>Device</span>
                      <span style={{ color: "var(--text-primary)" }}>{tab.hardware.deviceName}</span>
                    </div>
                    <div style={{ display: "flex", justifyContent: "space-between" }}>
                      <span>Channel tier</span>
                      <span className="mono">{tab.hardware.channelTier}ch</span>
                    </div>
                    <div style={{ display: "flex", justifyContent: "space-between" }}>
                      <span>Configured rate</span>
                      <span className="mono">{formatSampleRate(tab.hardware.sampleRateHz)}</span>
                    </div>
                    <div style={{ display: "flex", justifyContent: "space-between" }}>
                      <span>Recorded rate</span>
                      <span className="mono">{formatSampleRate(tab.recordedSampleRate)}</span>
                    </div>
                    <div style={{ display: "flex", justifyContent: "space-between" }}>
                      <span>Depth</span>
                      <span className="mono">
                        {tab.hardware.continuous
                          ? "∞ Continuous (RAM-limited)"
                          : `${formatSampleCount(tab.hardware.sampleCount)} Sa`}
                      </span>
                    </div>
                    <div style={{ display: "flex", justifyContent: "space-between" }}>
                      <span>Threshold VTH</span>
                      <span className="mono">{tab.hardware.vthVolts}V ({tab.hardware.vthLabel})</span>
                    </div>
                  </div>
                </div>

                <div className="analyzer-item">
                  <div style={{ fontWeight: 600, fontSize: 12 }}>Trigger Pipeline</div>
                  <div style={{ fontSize: 11.5, color: "var(--text-secondary)" }}>
                    {tab.hardware.trigger.stages.length} stage(s) · Pre-trigger{" "}
                    <span className="mono">{tab.hardware.trigger.preTriggerPercent}%</span>
                  </div>
                  <button
                    type="button"
                    className="btn-chip"
                    style={{ justifyContent: "center", marginTop: 4 }}
                    onClick={onOpenTriggerDrawer}
                  >
                    <Zap size={12} />{" "}
                    {maxTriggerStages !== null && maxTriggerStages > 1
                      ? `Open ${maxTriggerStages}-Stage Trigger Matrix`
                      : "Open Trigger Matrix"}
                  </button>
                </div>

                <div className="analyzer-item">
                  <div style={{ display: "flex", justifyContent: "space-between", alignItems: "center" }}>
                    <span style={{ fontWeight: 600, fontSize: 12 }}>
                      Channel Groups ({tab.groups.length})
                    </span>
                    <button
                      type="button"
                      className="config-inline-chip"
                      onClick={onCreateGroup}
                      title="Create a channel group"
                    >
                      <Plus size={10} /> Group
                    </button>
                  </div>
                  {tab.groups.length === 0 ? (
                    <div style={{ fontSize: 11, color: "var(--text-muted)", lineHeight: 1.5 }}>
                      No groups yet. A group bundles related channels under one collapsible
                      header and is saved with the capture.
                    </div>
                  ) : (
                    <>
                      {tab.groups.map((g) => {
                        const memberCount = tab.channels.filter((c) => c.groupId === g.id).length;
                        return (
                          <div
                            key={g.id}
                            style={{ display: "flex", alignItems: "center", gap: 6 }}
                          >
                            <span
                              aria-hidden="true"
                              style={{
                                width: 6,
                                height: 6,
                                borderRadius: "50%",
                                flexShrink: 0,
                                background: resolveSignalColorForTheme(g.color, theme),
                              }}
                            />
                            <input
                              type="text"
                              className="analyzer-config-input mono"
                              style={{ maxWidth: "none" }}
                              defaultValue={g.name}
                              key={`${g.id}-${g.name}`}
                              aria-label={`Name of channel group ${g.name}`}
                              maxLength={40}
                              spellCheck={false}
                              onBlur={(e) => {
                                const next = e.target.value.trim();
                                if (next.length === 0) {
                                  e.target.value = g.name;
                                } else if (next !== g.name) {
                                  onRenameGroup(g.id, next);
                                }
                              }}
                              onKeyDown={(e) => {
                                if (e.key === "Enter") {
                                  (e.currentTarget as HTMLInputElement).blur();
                                } else if (e.key === "Escape") {
                                  e.currentTarget.value = g.name;
                                  (e.currentTarget as HTMLInputElement).blur();
                                }
                              }}
                            />
                            <span
                              className="mono"
                              style={{ fontSize: 10, color: "var(--text-muted)", flexShrink: 0 }}
                            >
                              {memberCount}ch
                            </span>
                            <button
                              type="button"
                              className="btn-icon ghost"
                              style={{ width: 20, height: 20, flexShrink: 0 }}
                              onClick={() => onDeleteGroup(g.id)}
                              title={`Delete group ${g.name} (its channels stay, ungrouped)`}
                              aria-label={`Delete channel group ${g.name}`}
                            >
                              <Trash2 size={11} />
                            </button>
                          </div>
                        );
                      })}

                      <div className="analyzer-config-header" style={{ marginTop: 2 }}>
                        <span>Channel assignment</span>
                      </div>
                      <div className="analyzer-config-grid">
                        {tab.channels.map((c) => (
                          <label key={c.index} className="analyzer-config-field">
                            <span
                              className="analyzer-config-label mono"
                              style={{ overflow: "hidden", textOverflow: "ellipsis", flexShrink: 1, minWidth: 0 }}
                            >
                              {c.name === `D${c.index}` ? `D${c.index}` : `D${c.index} · ${c.name}`}
                            </span>
                            <select
                              className="analyzer-config-select mono"
                              value={c.groupId !== null && tab.groups.some((g) => g.id === c.groupId) ? c.groupId : ""}
                              aria-label={`Group for channel D${c.index} ${c.name}`}
                              onChange={(e) => onAssignChannelGroup(c.index, e.target.value || null)}
                            >
                              <option value="">— Ungrouped —</option>
                              {tab.groups.map((g) => (
                                <option key={g.id} value={g.id}>
                                  {g.name}
                                </option>
                              ))}
                            </select>
                          </label>
                        ))}
                      </div>
                    </>
                  )}
                </div>
              </>
            )}

            {/* PANEL 3: TIMING & MARKERS */}
            {activePanel === "timing" && (
              <>
                <div className="analyzer-item">
                  <div style={{ fontWeight: 600, fontSize: 12 }}>Active Cursor Pair</div>
                  <div className="mono" style={{ fontSize: 11.5, display: "flex", flexDirection: "column", gap: 4 }}>
                    <div style={{ display: "flex", justifyContent: "space-between" }}>
                      <span style={{ color: "var(--cursor-a)", fontWeight: 600 }}>Cursor A</span>
                      <span>{formatTimeUs(tab.cursorA.sample, tab.recordedSampleRate, tab.triggerSample)}</span>
                    </div>
                    <div style={{ display: "flex", justifyContent: "space-between" }}>
                      <span style={{ color: "var(--cursor-b)", fontWeight: 600 }}>Cursor B</span>
                      <span>{formatTimeUs(tab.cursorB.sample, tab.recordedSampleRate, tab.triggerSample)}</span>
                    </div>
                    <div className="popover-divider" />
                    <div style={{ display: "flex", justifyContent: "space-between", fontWeight: 600 }}>
                      <span>Δt (|B − A|)</span>
                      <span>{formatDuration(deltaSamples, tab.recordedSampleRate)}</span>
                    </div>
                    <div style={{ display: "flex", justifyContent: "space-between", color: "var(--text-secondary)" }}>
                      <span>Freq (1 / Δt)</span>
                      <span>{deltaSec > 0 ? formatFrequency(1 / deltaSec) : "—"}</span>
                    </div>
                  </div>
                </div>

                <div className="analyzer-item">
                  <div style={{ display: "flex", justifyContent: "space-between", alignItems: "center" }}>
                    <span style={{ fontWeight: 600, fontSize: 12 }}>Persistent Markers ({tab.markers.length})</span>
                    <button
                      type="button"
                      className="config-inline-chip"
                      onClick={onAddMarkerAtCursorA}
                    >
                      + At A
                    </button>
                  </div>
                  {tab.markers.length === 0 ? (
                    <div style={{ fontSize: 11, color: "var(--text-muted)" }}>
                      Press M or click +M on the cursor span pill to pin markers.
                    </div>
                  ) : (
                    tab.markers.map((m, idx) => {
                      const prev = idx > 0 ? tab.markers[idx - 1] : null;
                      return (
                        <div
                          key={m.id}
                          style={{
                            display: "flex",
                            alignItems: "center",
                            justifyContent: "space-between",
                            fontSize: 11.5,
                            padding: "3px 0",
                            borderBottom: "1px solid var(--row-divider)",
                          }}
                        >
                          <button
                            type="button"
                            className="log-sample-link"
                            style={{ color: resolveSignalColorForTheme(m.color, theme), fontWeight: 700, textDecoration: "none" }}
                            onClick={() => onJumpToSample(m.sample)}
                          >
                            {m.label} · {formatTimeUs(m.sample, tab.recordedSampleRate, tab.triggerSample)}
                          </button>
                          <span className="mono" style={{ fontSize: 10, color: "var(--text-muted)" }}>
                            {prev
                              ? `Δ ${formatDuration(m.sample - prev.sample, tab.recordedSampleRate)}`
                              : ""}
                          </span>
                          <button
                            type="button"
                            className="btn-icon ghost"
                            style={{ width: 18, height: 18 }}
                            onClick={() => onRemoveMarker(m.id)}
                            aria-label={`Delete marker ${m.label}`}
                          >
                            <X size={10} />
                          </button>
                        </div>
                      );
                    })
                  )}
                </div>

                <div className="analyzer-item">
                  <div style={{ fontWeight: 600, fontSize: 12 }}>Channel Statistics</div>
                  <div style={{ display: "flex", flexDirection: "column", gap: 4 }}>
                    {statsChannels.map((ch) => {
                      const loaded = channelStats?.sessionId === tab.id ? channelStats : null;
                      const st = loaded?.byChannel.get(ch.index);
                      return (
                        <div
                          key={ch.index}
                          className="mono"
                          style={{
                            fontSize: 10.5,
                            display: "flex",
                            justifyContent: "space-between",
                            padding: "2px 0",
                            borderBottom: "1px solid var(--row-divider)",
                          }}
                        >
                          <span style={{ color: "var(--text-primary)", fontWeight: 500 }}>
                            D{ch.index} {ch.name}
                          </span>
                          <span
                            style={{
                              color: "var(--text-secondary)",
                              opacity: loaded?.request === statsRequest ? 1 : 0.5,
                            }}
                          >
                            {st
                              ? `${st.edgeCount}e · ${(st.dutyCycle * 100).toFixed(0)}%${
                                  st.estimatedFreqHz ? ` · ${formatFrequency(st.estimatedFreqHz)}` : ""
                                }`
                              : loaded
                                ? "no data"
                                : "…"}
                          </span>
                        </div>
                      );
                    })}
                  </div>
                </div>
              </>
            )}

            {/* PANEL 4: MCP CONTROL CENTER */}
            {activePanel === "mcp" && (
              <>
                <div className="analyzer-item">
                  <div style={{ display: "flex", justifyContent: "space-between", alignItems: "center" }}>
                    <span style={{ display: "inline-flex", alignItems: "center", gap: 6, fontWeight: 600, fontSize: 12 }}>
                      <span className={`status-dot ${mcpConnected ? "ok" : "muted"}`} />{" "}
                      {mcpConnected ? "MCP Bridge Active" : "Browser Preview (No Live Tail)"}
                    </span>
                    <button type="button" className="config-inline-chip" onClick={copyMcpConfig}>
                      <Copy size={10} style={{ marginRight: 3 }} /> Copy Config
                    </button>
                  </div>
                  <div style={{ fontSize: 11, color: "var(--text-secondary)", lineHeight: 1.5 }}>
                    Exposes 17 tools (`list_devices`, `doctor`, `capture`, `load_capture`, `save_capture`, `get_capture_info`, `inspect_edges`, `query_waveform_bins`, `inspect_bus`, `measure_timing`, `find_glitches`, `list_decoders`, `run_decoder`, `export_decoded`, `load_script_decoder`, `delete_script_decoder`, `manage_session`) plus MCP resources &amp; prompts to Claude, Cursor, or Codex.
                  </div>
                </div>

                <div className="analyzer-item">
                  <label style={{ fontSize: 11.5, display: "flex", flexDirection: "column", gap: 4 }}>
                    <span style={{ fontWeight: 600 }}>Target Session Tab</span>
                    <select
                      className="config-inline-chip"
                      style={{ height: 26, fontSize: 11.5 }}
                      value={mcpTargetTabId}
                      onChange={(e) => onChangeMcpTargetTab(e.target.value)}
                    >
                      {tabs.map((t) => (
                        <option key={t.id} value={t.id}>
                          {t.title} ({t.kind})
                        </option>
                      ))}
                    </select>
                  </label>

                  <div
                    style={{
                      display: "flex",
                      alignItems: "center",
                      justifyContent: "space-between",
                      gap: 8,
                      paddingTop: 6,
                      borderTop: "1px solid var(--row-divider)",
                    }}
                  >
                    <div style={{ display: "flex", alignItems: "center", gap: 6, fontSize: 11.5 }}>
                      <ShieldAlert
                        size={14}
                        style={{
                          color: mcpAllowLiveCapture ? "var(--status-warn)" : "var(--text-muted)",
                          flexShrink: 0,
                        }}
                      />
                      <div>
                        <div style={{ fontWeight: 600 }}>Allow Live Hardware Capture</div>
                        <div style={{ fontSize: 10.5, color: "var(--text-muted)" }}>
                          Controls live USB hardware arming via shared MCP policy (demo always allowed)
                        </div>
                      </div>
                    </div>
                    <button
                      type="button"
                      role="switch"
                      aria-checked={mcpAllowLiveCapture}
                      className={`toggle-switch${mcpAllowLiveCapture ? " on" : ""}`}
                      onClick={onToggleMcpLiveCapture}
                    >
                      <span className="toggle-thumb" />
                    </button>
                  </div>
                </div>

                <div className="analyzer-item">
                  <div style={{ display: "flex", justifyContent: "space-between", alignItems: "center" }}>
                    <span style={{ fontWeight: 600, fontSize: 12 }}>Agent Activity Log</span>
                    <button
                      type="button"
                      className="config-inline-chip"
                      onClick={onSimulateMcpCall}
                      disabled={!mcpConnected}
                      title={
                        mcpConnected
                          ? "Write a labelled self-test entry through the real activity log"
                          : "The MCP activity log is only available in the desktop app"
                      }
                    >
                      Test Log
                    </button>
                  </div>
                  {mcpLog.length === 0 && (
                    <div style={{ fontSize: 11, color: "var(--text-muted)", lineHeight: 1.5 }}>
                      {mcpConnected
                        ? "No MCP tool calls recorded yet. Calls made by a connected agent appear here."
                        : "MCP activity is recorded by the desktop app; nothing is shown in the browser preview."}
                    </div>
                  )}
                  <div style={{ display: "flex", flexDirection: "column", gap: 6 }}>
                    {mcpLog.map((entry) => (
                      <div
                        key={entry.id}
                        style={{
                          padding: "5px 0",
                          borderBottom: "1px solid var(--row-divider)",
                          fontSize: 11.5,
                        }}
                      >
                        <div style={{ display: "flex", justifyContent: "space-between", alignItems: "center" }}>
                          <span
                            className="mono"
                            style={{
                              fontWeight: 600,
                              color: entry.status === "error" ? "var(--status-err)" : "var(--accent)",
                            }}
                          >
                            {entry.tool}
                          </span>
                          <span className="mono" style={{ fontSize: 10, color: "var(--text-muted)" }}>
                            {entry.elapsedMs}ms · {entry.timestamp}
                          </span>
                        </div>
                        <div style={{ color: "var(--text-secondary)", marginTop: 2 }}>{entry.summary}</div>
                        <div style={{ display: "flex", gap: 6, marginTop: 4 }}>
                          {entry.scriptId && (
                            <button
                              type="button"
                              className="config-inline-chip"
                              onClick={() => onEditJsAnalyzer(entry.scriptId!)}
                            >
                              Open in JS Studio
                            </button>
                          )}
                          {entry.jumpSample !== undefined && (
                            <button
                              type="button"
                              className="config-inline-chip"
                              onClick={() => (onMcpJumpToSample ?? onJumpToSample)(entry.jumpSample!)}
                            >
                              Jump @{entry.jumpSample}
                            </button>
                          )}
                        </div>
                      </div>
                    ))}
                  </div>
                </div>
              </>
            )}

            {/* PANEL 5: SETTINGS */}
            {activePanel === "settings" && (
              <>
                <div className="analyzer-item">
                  <div style={{ fontWeight: 600, fontSize: 12 }}>Appearance & Ergonomics</div>
                  <div className="analyzer-row" style={{ fontSize: 12 }}>
                    <span>Theme</span>
                    <button type="button" className="config-inline-chip" onClick={onToggleTheme}>
                      {theme === "dark" ? "Charcoal (Dark)" : "Lab Paper (Light)"}
                    </button>
                  </div>
                  <div className="analyzer-row" style={{ fontSize: 12 }}>
                    <span>Compact 16-ch Rows</span>
                    <button
                      type="button"
                      role="switch"
                      aria-checked={compactRows}
                      className={`toggle-switch${compactRows ? " on" : ""}`}
                      onClick={onToggleCompactRows}
                    >
                      <span className="toggle-thumb" />
                    </button>
                  </div>
                  <div className="analyzer-row" style={{ fontSize: 12 }}>
                    <span>Auto-run JS Studio (250ms)</span>
                    <button
                      type="button"
                      role="switch"
                      aria-checked={autoRunJs}
                      className={`toggle-switch${autoRunJs ? " on" : ""}`}
                      onClick={onToggleAutoRunJs}
                    >
                      <span className="toggle-thumb" />
                    </button>
                  </div>
                  <div className="analyzer-row" style={{ fontSize: 12 }}>
                    <div>
                      <div>Sample point dots</div>
                      <div style={{ fontSize: 10.5, color: "var(--text-muted)" }}>
                        Show sample markers on traces when zoomed in
                      </div>
                    </div>
                    <button
                      type="button"
                      role="switch"
                      aria-checked={showSampleDots}
                      className={`toggle-switch${showSampleDots ? " on" : ""}`}
                      onClick={onToggleShowSampleDots}
                    >
                      <span className="toggle-thumb" />
                    </button>
                  </div>
                </div>

                <div className="analyzer-item">
                  <div style={{ fontWeight: 600, fontSize: 12 }}>Diagnostics &amp; Privacy</div>
                  <div className="analyzer-row" style={{ fontSize: 12 }}>
                    <div>
                      <div>Anonymous Crash &amp; Error Reports</div>
                      <div style={{ fontSize: 10.5, color: "var(--text-muted)" }}>
                        {!telemetryStatus
                          ? "Loading…"
                          : telemetryStatus.env_disabled
                            ? `Disabled by ${telemetryStatus.env_disabled_reason ?? "environment"}`
                            : !telemetryStatus.endpoint_configured
                              ? "Opt-in saved; no endpoint in this build"
                              : "Sends scrubbed errors only (never captures)"}
                      </div>
                    </div>
                    <button
                      type="button"
                      role="switch"
                      aria-checked={telemetryStatus?.decision === "enabled"}
                      aria-label="Anonymous Crash and Error Reports"
                      className={`toggle-switch${telemetryStatus?.decision === "enabled" ? " on" : ""}`}
                      onClick={onToggleTelemetry}
                      disabled={!telemetryStatus || telemetryStatus.env_disabled}
                    >
                      <span className="toggle-thumb" />
                    </button>
                  </div>
                  <div style={{ display: "flex", gap: 4, flexWrap: "wrap", marginTop: 4 }}>
                    <button
                      type="button"
                      className="config-inline-chip"
                      onClick={onOpenDiagnostics}
                    >
                      Export Diagnostics / Report Bug…
                    </button>
                    <button
                      type="button"
                      className="config-inline-chip"
                      onClick={onOpenTelemetryInfo}
                    >
                      Inspect Sample Payload
                    </button>
                    <button
                      type="button"
                      className="config-inline-chip"
                      onClick={() => {
                        void (async () => {
                          try {
                            const path = await getDesktopLogPath();
                            if (!path) {
                              onNotify(
                                "Desktop log path unavailable in browser preview"
                              );
                              return;
                            }
                            await navigator.clipboard.writeText(path);
                            onNotify(`Copied log path: ${path}`);
                          } catch {
                            onNotify("Clipboard write failed — could not copy log path");
                          }
                        })();
                      }}
                    >
                      Copy Log Path
                    </button>
                  </div>
                </div>

                <div className="analyzer-item">
                  <div style={{ fontWeight: 600, fontSize: 12 }}>Keyboard &amp; Wheel Shortcuts</div>
                  <div className="mono" style={{ fontSize: 11, color: "var(--text-secondary)", lineHeight: 1.8 }}>
                    <div>Space / F5 — Start / Stop Capture</div>
                    <div>Wheel (Canvas) — Zoom at Cursor</div>
                    <div>Shift+Wheel / Drag — Pan Horizontally</div>
                    <div>Wheel (Gutter) / Alt+Wheel — Scroll Tracks</div>
                    <div>Ctrl+J — Toggle Bottom Workbench</div>
                    <div>] — Toggle Right Inspector</div>
                    <div>F — Zoom Fit Full Capture</div>
                    <div>T — Jump to Trigger</div>
                    <div>M — Drop Marker at Cursor A</div>
                    <div>Alt+← / Alt+→ — Zoom History</div>
                    <div>Ctrl+K — Command Palette</div>
                    <div>Ctrl+S — Save Capture (.sr)</div>
                    <div>Ctrl+S (Script Editor) — Run JS Decoder</div>
                    <div>Ctrl+Tab / Ctrl+1…9 — Switch Tabs</div>
                    <div>← / → (Waveform) — Pan</div>
                    <div>↑ / ↓ (Waveform) — Zoom In / Out</div>
                    <div>Home / End (Waveform) — Start / End</div>
                    <div>, / . (Waveform) — Nudge Cursor A</div>
                    <div>Shift+, / . (Waveform) — Nudge Cursor B</div>
                  </div>
                </div>
              </>
            )}
          </div>
        </aside>
      )}

      {/* CANONICAL FAR-RIGHT SLIM ICON RAIL: EXACTLY 4 VIEW ICONS + 1 PINNED BOTTOM SETTINGS GEAR */}
      <nav className="icon-rail" aria-label="Inspector navigation rail">
        <div className="rail-group">
          <button
            type="button"
            className={`rail-btn${activePanel === "analyzers" ? " active" : ""}`}
            onClick={() => toggleRail("analyzers")}
            title="Protocol Analyzers & HLAs"
            aria-label="Protocol Analyzers"
          >
            <Layers size={16} />
            {hasAnalyzerError && <span className="rail-badge-dot" />}
          </button>

          <button
            type="button"
            className={`rail-btn${activePanel === "device" ? " active" : ""}`}
            onClick={() => toggleRail("device")}
            title="Device & Hardware Trigger"
            aria-label="Device and Trigger"
          >
            <Cpu size={16} />
          </button>

          <button
            type="button"
            className={`rail-btn${activePanel === "timing" ? " active" : ""}`}
            onClick={() => toggleRail("timing")}
            title="Timing, Markers & Channel Stats"
            aria-label="Timing and Markers"
          >
            <Ruler size={16} />
          </button>

          <button
            type="button"
            className={`rail-btn${activePanel === "mcp" ? " active" : ""}`}
            onClick={() => toggleRail("mcp")}
            title="MCP Control Center & Agent Log"
            aria-label="MCP Activity"
          >
            <Plug size={15} />
          </button>
        </div>

        <div className="rail-group">
          <button
            type="button"
            className={`rail-btn${activePanel === "settings" ? " active" : ""}`}
            onClick={() => toggleRail("settings")}
            title="Studio Settings & Shortcuts"
            aria-label="Settings"
          >
            <Settings size={16} />
          </button>
        </div>
        <Activity size={0} style={{ display: "none" }} />
      </nav>
    </>
  );
}
