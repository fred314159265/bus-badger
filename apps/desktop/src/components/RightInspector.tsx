import { useMemo, useState } from "react";
import {
  Activity,
  Bot,
  ChevronDown,
  Code2,
  Copy,
  Cpu,
  Layers,
  Plus,
  RefreshCw,
  Ruler,
  Settings,
  ShieldAlert,
  Sparkles,
  Trash2,
  X,
  Zap,
} from "lucide-react";
import { getChannelStatsSync, type BackendDeviceInfo } from "../backend/api";
import {
  formatDuration,
  formatFrequency,
  formatSampleCount,
  formatSampleRate,
  formatTimeUs,
  type AnalyzerInstance,
  type CaptureTab,
  type InspectorTab,
  type McpActivityEntry,
  type ThemeMode,
} from "../types/studio";

interface RightInspectorProps {
  tab: CaptureTab;
  tabs: CaptureTab[];
  theme: ThemeMode;
  activePanel: InspectorTab;
  mcpTargetTabId: string;
  mcpAllowLiveCapture: boolean;
  mcpLog: McpActivityEntry[];
  availableDevices: BackendDeviceInfo[];
  compactRows: boolean;
  autoRunJs: boolean;
  onSelectPanel: (panel: InspectorTab) => void;
  onSelectDevice: (device: BackendDeviceInfo) => void;
  onRescanDevices: () => void;
  onToggleAnalyzerEnabled: (id: string) => void;
  onCycleAnalyzerOption: (id: string) => void;
  onAddAnalyzer: (kind: "uart" | "spi" | "i2c" | "can" | "onewire" | "js_hla" | "js_protocol") => void;
  onDeleteAnalyzer: (id: string) => void;
  onEditJsAnalyzer: (id: string) => void;
  onOpenTriggerDrawer: () => void;
  onAddMarkerAtCursorA: () => void;
  onRemoveMarker: (id: string) => void;
  onJumpToSample: (sample: number) => void;
  onChangeMcpTargetTab: (tabId: string) => void;
  onToggleMcpLiveCapture: () => void;
  onSimulateMcpCall: () => void;
  onToggleTheme: () => void;
  onToggleCompactRows: () => void;
  onToggleAutoRunJs: () => void;
  onNotify: (msg: string) => void;
}

function getInlineOptionSummary(a: AnalyzerInstance): string {
  if (a.decoderId === "uart") {
    const baud = a.options.baud_rate ?? 115200;
    return `${baud} 8N1`;
  }
  if (a.decoderId === "spi") {
    const cpol = Number(a.options.cpol ?? 0);
    const cpha = Number(a.options.cpha ?? 0);
    const mode = (cpol << 1) | cpha;
    return `Mode ${mode}`;
  }
  if (a.decoderId === "i2c") {
    return "7-bit Addr";
  }
  if (a.decoderId === "can") {
    const bitrate = Number(a.options.bitrate ?? 500_000);
    return bitrate >= 1_000_000 ? `${bitrate / 1_000_000} Mbps` : `${Math.round(bitrate / 1_000)} kbps`;
  }
  if (a.decoderId === "onewire") {
    return a.options.speed === "overdrive" ? "Overdrive" : "Standard";
  }
  return a.kind === "js_hla" ? "JS HLA" : "JS Proto";
}

export function RightInspector({
  tab,
  tabs,
  theme,
  activePanel,
  mcpTargetTabId,
  mcpAllowLiveCapture,
  mcpLog,
  availableDevices,
  compactRows,
  autoRunJs,
  onSelectPanel,
  onSelectDevice,
  onRescanDevices,
  onToggleAnalyzerEnabled,
  onCycleAnalyzerOption,
  onAddAnalyzer,
  onDeleteAnalyzer,
  onEditJsAnalyzer,
  onOpenTriggerDrawer,
  onAddMarkerAtCursorA,
  onRemoveMarker,
  onJumpToSample,
  onChangeMcpTargetTab,
  onToggleMcpLiveCapture,
  onSimulateMcpCall,
  onToggleTheme,
  onToggleCompactRows,
  onToggleAutoRunJs,
  onNotify,
}: RightInspectorProps) {
  const [addMenuOpen, setAddMenuOpen] = useState(false);

  const hasAnalyzerError = tab.analyzers.some(
    (a) => a.diagnostic !== null && a.diagnostic !== undefined
  );

  const rootAnalyzers = useMemo(
    () => tab.analyzers.filter((a) => !a.parentId),
    [tab.analyzers]
  );

  const channelStats = useMemo(() => {
    if (activePanel !== "timing") return [];
    return tab.channels
      .filter((c) => c.visible)
      .slice(0, 12)
      .map((c) => getChannelStatsSync(tab.id, c.index));
  }, [activePanel, tab.id, tab.channels]);

  const copyMcpConfig = async () => {
    const cfg = JSON.stringify(
      {
        mcpServers: {
          "bus-badger": {
            command: "bus-badger",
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
                <div className="popover-anchor" style={{ width: "100%" }}>
                  <button
                    type="button"
                    className="btn-primary"
                    style={{ width: "100%", justifyContent: "center" }}
                    onClick={() => setAddMenuOpen((v) => !v)}
                  >
                    <Plus size={13} />
                    <span>Add Analyzer</span>
                    <ChevronDown size={11} />
                  </button>
                  {addMenuOpen && (
                    <div className="popover-menu" style={{ width: "100%" }}>
                      <div className="popover-section-label">NATIVE RUST DECODERS</div>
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
                        <span>CAN 2.0A/B</span>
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
                      <div className="popover-divider" />
                      <div className="popover-section-label">HOT-RELOAD JAVASCRIPT</div>
                      <button
                        type="button"
                        className="popover-item"
                        onClick={() => {
                          setAddMenuOpen(false);
                          onAddAnalyzer("js_hla");
                        }}
                      >
                        <span style={{ display: "inline-flex", alignItems: "center", gap: 6 }}>
                          <Sparkles size={12} style={{ color: "var(--accent)" }} /> New JS HLA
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

                {rootAnalyzers.map((a) => {
                  const children = tab.analyzers.filter((c) => c.parentId === a.id);
                  return (
                    <div key={a.id} className="analyzer-item">
                      <div className="analyzer-row">
                        <div style={{ minWidth: 0 }}>
                          <div style={{ fontWeight: 600, fontSize: 12, display: "flex", alignItems: "center", gap: 5 }}>
                            <span>{a.name}</span>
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
                          <div className="mono" style={{ fontSize: 10.5, color: "var(--text-muted)" }}>
                            {a.frames.length} frames · {a.elapsedMs ?? 0.4} ms
                          </div>
                        </div>

                        <div style={{ display: "inline-flex", alignItems: "center", gap: 5 }}>
                          {a.kind === "native" ? (
                            <button
                              type="button"
                              className="config-inline-chip"
                              onClick={() => onCycleAnalyzerOption(a.id)}
                              title="Click to cycle decoder preset"
                            >
                              {getInlineOptionSummary(a)}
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
                        </div>
                      </div>

                      {/* Nested Child HLAs */}
                      {children.map((child) => (
                        <div key={child.id} className="analyzer-child">
                          <div style={{ minWidth: 0 }}>
                            <div
                              style={{
                                fontSize: 11.5,
                                fontWeight: 600,
                                color: "var(--accent)",
                                display: "flex",
                                alignItems: "center",
                                gap: 4,
                              }}
                            >
                              <Sparkles size={11} />
                              <span style={{ overflow: "hidden", textOverflow: "ellipsis", whiteSpace: "nowrap" }}>
                                {child.name}
                              </span>
                            </div>
                            <div className="mono" style={{ fontSize: 10, color: "var(--text-muted)" }}>
                              {child.diagnostic ? (
                                <span style={{ color: "var(--status-err)" }}>Script Error</span>
                              ) : (
                                `${child.frames.length} frames · ${child.elapsedMs ?? 1.2} ms`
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
                            borderRadius: 6,
                            border: `1px solid ${active ? "var(--accent)" : "var(--border-subtle)"}`,
                            background: active ? "var(--accent-soft)" : "var(--bg-canvas)",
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
                          </div>
                        </button>
                      );
                    })}
                  </div>
                </div>

                <div className="analyzer-item">
                  <div style={{ fontWeight: 600, fontSize: 12 }}>Hardware Acquisition</div>
                  <div className="mono" style={{ fontSize: 11, color: "var(--text-secondary)", lineHeight: 1.7 }}>
                    <div>Device: {tab.hardware.deviceName}</div>
                    <div>Channel Tier: {tab.hardware.channelTier}ch</div>
                    <div>
                      Configured Rate: {formatSampleRate(tab.hardware.sampleRateHz)}
                    </div>
                    <div>
                      Recorded Rate: {formatSampleRate(tab.recordedSampleRate)}
                    </div>
                    <div>
                      Depth: {formatSampleCount(tab.hardware.sampleCount)} Sa
                    </div>
                    <div>
                      Threshold VTH: {tab.hardware.vthVolts}V ({tab.hardware.vthLabel})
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
                    <Zap size={12} /> Open 16-Stage Trigger Matrix
                  </button>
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
                            style={{ color: m.color, fontWeight: 700, textDecoration: "none" }}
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
                    {channelStats.map((st) => (
                      <div
                        key={st.channel}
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
                          D{st.channel} {st.name}
                        </span>
                        <span style={{ color: "var(--text-secondary)" }}>
                          {st.edgeCount}e · {(st.dutyCycle * 100).toFixed(0)}%
                          {st.estimatedFreqHz ? ` · ${formatFrequency(st.estimatedFreqHz)}` : ""}
                        </span>
                      </div>
                    ))}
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
                      <span className="status-dot ok" /> MCP Stdio Ready
                    </span>
                    <button type="button" className="config-inline-chip" onClick={copyMcpConfig}>
                      <Copy size={10} style={{ marginRight: 3 }} /> Copy Config
                    </button>
                  </div>
                  <div style={{ fontSize: 11, color: "var(--text-secondary)", lineHeight: 1.5 }}>
                    Exposes 9 deterministic tools (`capture`, `load_capture`, `decode`, `eval_js_decoder`, `find_edges`, `channel_stats`, `list_devices`, `list_decoders`, `export`) to Claude, Cursor, or Codex.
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
                          Off by default — prevents headless re-arming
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
                    <button type="button" className="config-inline-chip" onClick={onSimulateMcpCall}>
                      Test Tool Call
                    </button>
                  </div>
                  <div style={{ display: "flex", flexDirection: "column", gap: 6 }}>
                    {mcpLog.map((entry) => (
                      <div
                        key={entry.id}
                        style={{
                          padding: "5px 6px",
                          borderRadius: 5,
                          background: "var(--bg-surface)",
                          border: "1px solid var(--border-subtle)",
                          fontSize: 11,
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
                              onClick={() => onJumpToSample(entry.jumpSample!)}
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
                      {theme === "dark" ? "Midnight Bench (Dark)" : "Daylight Lab (Light)"}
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
                </div>

                <div className="analyzer-item">
                  <div style={{ fontWeight: 600, fontSize: 12 }}>Keyboard &amp; Wheel Shortcuts</div>
                  <div className="mono" style={{ fontSize: 11, color: "var(--text-secondary)", lineHeight: 1.8 }}>
                    <div>Wheel (Canvas) — Zoom at Cursor</div>
                    <div>Shift+Wheel / Drag — Pan Horizontally</div>
                    <div>Wheel (Gutter) / Alt+Wheel — Scroll Tracks</div>
                    <div>Ctrl+J — Toggle Bottom Workbench</div>
                    <div>] — Toggle Right Inspector</div>
                    <div>F — Zoom Fit Full Capture</div>
                    <div>T — Jump to Trigger</div>
                    <div>M — Drop Marker at Cursor A</div>
                    <div>Alt+← / Alt+→ — Zoom History</div>
                    <div>Ctrl+S — Run JS Decoder</div>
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
            <Bot size={16} />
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
