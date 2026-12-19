import { useEffect, useRef, useState } from "react";
import {
  ChevronDown,
  Cpu,
  FileCheck2,
  FolderOpen,
  Play,
  RotateCcw,
  Save,
  SlidersHorizontal,
  Square,
  Zap,
} from "lucide-react";
import {
  formatDuration,
  formatSampleCount,
  formatSampleRate,
  type AcquisitionMode,
  type CaptureRunMode,
  type CaptureTab,
  type HardwareAcquisitionSettings,
} from "../types/studio";

interface ContextualBarProps {
  tab: CaptureTab;
  isCapturing: boolean;
  triggerDrawerOpen: boolean;
  onToggleTriggerDrawer: () => void;
  onUpdateHardware: (patch: Partial<HardwareAcquisitionSettings>) => void;
  onToggleTriggerEnabled: () => void;
  onClearTrigger: () => void;
  onStartCapture: (mode?: CaptureRunMode) => void;
  onStopCapture: () => void;
  onForceTrigger: () => void;
  onSaveSr: () => void;
  onOpenSr: () => void;
  onReCaptureLive: () => void;
}

const SAMPLE_RATES = [
  1_000_000,
  10_000_000,
  25_000_000,
  50_000_000,
  100_000_000,
  200_000_000,
  400_000_000,
];

const SAMPLE_COUNTS = [100_000, 1_000_000, 10_000_000, 25_000_000, 50_000_000];

const VTH_PRESETS = [
  { label: "1.2V CMOS", volts: 0.6 },
  { label: "1.8V CMOS", volts: 0.9 },
  { label: "2.5V CMOS", volts: 1.25 },
  { label: "3.3V CMOS", volts: 1.65 },
  { label: "5V TTL", volts: 2.0 },
];

const ACQ_MODES: { id: AcquisitionMode; label: string; desc: string }[] = [
  { id: "buffer_rle", label: "Buffer+RLE", desc: "256 Mbit hardware RAM + RLE compression" },
  { id: "buffer", label: "Buffer Raw", desc: "256 Mbit hardware RAM, uncompressed" },
  { id: "stream", label: "USB Stream", desc: "Continuous host streaming (up to 50 MHz)" },
];

function summarizeTrigger(tab: CaptureTab): string {
  if (!tab.hardware.trigger.enabled) return "Trigger: Off";
  const parts: string[] = [];
  for (const st of tab.hardware.trigger.stages) {
    const entries = Object.entries(st.conditions).filter(([, v]) => v !== "X");
    if (entries.length === 0) continue;
    const glyph: Record<string, string> = { "0": "0", "1": "1", R: "↑", F: "↓", E: "↕" };
    const expr = entries
      .map(([chIdx, cond]) => {
        const ch = tab.channels[Number(chIdx)];
        return `${ch ? ch.name : `D${chIdx}`}${glyph[cond] ?? cond}`;
      })
      .join(st.logic === "AND" ? "&" : "|");
    parts.push(tab.hardware.trigger.stages.length > 1 ? `${st.id}:${expr}` : expr);
  }
  if (parts.length === 0) return "Trigger: Free";
  return `Trigger: ${parts.join(" → ")}`;
}

export function ContextualBar({
  tab,
  isCapturing,
  triggerDrawerOpen,
  onToggleTriggerDrawer,
  onUpdateHardware,
  onToggleTriggerEnabled,
  onClearTrigger,
  onStartCapture,
  onStopCapture,
  onForceTrigger,
  onSaveSr,
  onOpenSr,
  onReCaptureLive,
}: ContextualBarProps) {
  const [openMenu, setOpenMenu] = useState<string | null>(null);
  const barRef = useRef<HTMLDivElement>(null);

  useEffect(() => {
    if (!openMenu) return;
    const onDown = (e: MouseEvent) => {
      if (barRef.current && !barRef.current.contains(e.target as Node)) {
        setOpenMenu(null);
      }
    };
    window.addEventListener("mousedown", onDown);
    return () => window.removeEventListener("mousedown", onDown);
  }, [openMenu]);

  if (tab.kind === "file") {
    return (
      <div className="contextual-bar" ref={barRef}>
        <div className="contextual-left">
          <span className="provenance-badge" title="Read-only provenance of loaded .sr archive">
            <FileCheck2 size={13} style={{ color: "var(--text-secondary)" }} />
            <strong style={{ color: "var(--text-primary)", fontWeight: 600 }}>
              {tab.title}
            </strong>
          </span>
          <span className="toolbar-sep" aria-hidden="true" />
          <span className="provenance-badge tabular">
            <span className="mono">{formatSampleRate(tab.recordedSampleRate)}</span>
            <span>·</span>
            <span className="mono">
              {formatDuration(tab.recordedSampleCount, tab.recordedSampleRate)}
            </span>
            <span className="mono" style={{ color: "var(--text-muted)" }}>
              ({formatSampleCount(tab.recordedSampleCount)})
            </span>
            <span>·</span>
            <span className="mono">{tab.channels.length}ch</span>
            <span>·</span>
            <span style={{ color: "var(--text-muted)" }}>Read-only archive</span>
          </span>
        </div>

        <div className="contextual-right">
          <button type="button" className="btn-chip" onClick={onOpenSr}>
            <FolderOpen size={13} /> Open .sr…
          </button>
          <button
            type="button"
            className={tab.dirty ? "btn-primary" : "btn-chip"}
            onClick={onSaveSr}
            title="Save .sr with embedded bus-badger-session.json annotations"
          >
            <Save size={13} /> {tab.dirty ? "Save .sr *" : "Save .sr"}
          </button>
          <button
            type="button"
            className="btn-chip"
            onClick={onReCaptureLive}
            title="Start a new live capture tab inheriting these decoders"
          >
            <Play size={12} /> New Live Capture
          </button>
        </div>
      </div>
    );
  }

  const hw = tab.hardware;
  const ratePending = hw.sampleRateHz !== tab.recordedSampleRate;
  const depthPending = hw.sampleCount !== tab.recordedSampleCount;
  const durationStr = formatDuration(hw.sampleCount, hw.sampleRateHz);
  const triggerText = summarizeTrigger(tab);
  const hasAnyTriggerCond = hw.trigger.stages.some(
    (s) => Object.keys(s.conditions).length > 0
  );

  return (
    <div className="contextual-bar" ref={barRef}>
      <div className="contextual-left">
        {/* Compact <1000px summary button */}
        <div className="popover-anchor acq-compact-summary">
          <button
            type="button"
            className={`btn-chip${ratePending || depthPending ? " pending" : ""}`}
            onClick={() => setOpenMenu(openMenu === "compact" ? null : "compact")}
          >
            <SlidersHorizontal size={12} />
            <span className="mono">
              {hw.channelTier}ch · {formatSampleRate(hw.sampleRateHz)} · {durationStr} ·{" "}
              {hw.vthVolts}V
            </span>
            <ChevronDown size={11} />
          </button>
          {openMenu === "compact" && (
            <div className="popover-menu" style={{ minWidth: 260, padding: 8 }}>
              <div className="popover-section-label">Acquisition setup</div>
              <div style={{ display: "flex", flexDirection: "column", gap: 6, padding: "4px 6px" }}>
                <label style={{ display: "flex", justifyContent: "space-between", fontSize: 12 }}>
                  <span>Sample Rate</span>
                  <select
                    value={hw.sampleRateHz}
                    onChange={(e) => onUpdateHardware({ sampleRateHz: Number(e.target.value) })}
                    className="config-inline-chip"
                  >
                    {SAMPLE_RATES.map((r) => (
                      <option key={r} value={r}>
                        {formatSampleRate(r)}
                      </option>
                    ))}
                  </select>
                </label>
                <label style={{ display: "flex", justifyContent: "space-between", fontSize: 12 }}>
                  <span>Samples</span>
                  <select
                    value={hw.sampleCount}
                    onChange={(e) => onUpdateHardware({ sampleCount: Number(e.target.value) })}
                    className="config-inline-chip"
                  >
                    {SAMPLE_COUNTS.map((c) => (
                      <option key={c} value={c}>
                        {formatSampleCount(c)}
                      </option>
                    ))}
                  </select>
                </label>
                <label style={{ display: "flex", justifyContent: "space-between", fontSize: 12 }}>
                  <span>VTH Threshold</span>
                  <select
                    value={hw.vthVolts}
                    onChange={(e) => {
                      const preset = VTH_PRESETS.find((p) => p.volts === Number(e.target.value));
                      onUpdateHardware({
                        vthVolts: Number(e.target.value),
                        vthLabel: preset ? preset.label : `${e.target.value}V`,
                      });
                    }}
                    className="config-inline-chip"
                  >
                    {VTH_PRESETS.map((p) => (
                      <option key={p.label} value={p.volts}>
                        {p.volts}V ({p.label})
                      </option>
                    ))}
                  </select>
                </label>
              </div>
            </div>
          )}
        </div>

        {/* Full Desktop Hardware Acquisition Pills */}
        <div className="acq-desktop-group">
          {/* Device & Channel Tier */}
          <div className="popover-anchor">
            <button
              type="button"
              className="btn-chip"
              onClick={() => setOpenMenu(openMenu === "device" ? null : "device")}
              title="Select hardware device and channel tier (controls max sample rate)"
            >
              <Cpu size={12} style={{ color: "var(--text-secondary)" }} />
              <span>{hw.deviceName}</span>
              <span className="mono" style={{ color: "var(--text-muted)", fontSize: 11 }}>
                {hw.channelTier}ch
              </span>
              <ChevronDown size={11} style={{ color: "var(--text-muted)" }} />
            </button>
            {openMenu === "device" && (
              <div className="popover-menu">
                <div className="popover-section-label">Device</div>
                <button
                  type="button"
                  className={`popover-item${hw.deviceId === "dslogic-plus" ? " selected" : ""}`}
                  onClick={() => {
                    onUpdateHardware({ deviceId: "dslogic-plus", deviceName: "DSLogic Plus" });
                    setOpenMenu(null);
                  }}
                >
                  <span>DSLogic Plus (USB 2.0)</span>
                  <span className="kbd-hint">256Mb</span>
                </button>
                <button
                  type="button"
                  className={`popover-item${hw.deviceId === "demo" ? " selected" : ""}`}
                  onClick={() => {
                    onUpdateHardware({ deviceId: "demo", deviceName: "Demo Simulator" });
                    setOpenMenu(null);
                  }}
                >
                  <span>Demo Mixed-Bus Generator</span>
                  <span className="kbd-hint">Built-in</span>
                </button>
                <div className="popover-divider" />
                <div className="popover-section-label">Channel tier (max rate)</div>
                {([16, 8, 4] as const).map((tier) => (
                  <button
                    key={tier}
                    type="button"
                    className={`popover-item${hw.channelTier === tier ? " selected" : ""}`}
                    onClick={() => {
                      const maxRate = tier === 16 ? 100_000_000 : tier === 8 ? 200_000_000 : 400_000_000;
                      onUpdateHardware({
                        channelTier: tier,
                        sampleRateHz: Math.min(hw.sampleRateHz, maxRate),
                      });
                      setOpenMenu(null);
                    }}
                  >
                    <span>{tier} Channels</span>
                    <span className="kbd-hint">
                      ≤ {tier === 16 ? "100" : tier === 8 ? "200" : "400"} MHz
                    </span>
                  </button>
                ))}
              </div>
            )}
          </div>

          <span className="toolbar-sep" aria-hidden="true" />

          {/* Sample Rate */}
          <div className="popover-anchor">
            <button
              type="button"
              className={`btn-chip${ratePending ? " pending" : ""}`}
              onClick={() => setOpenMenu(openMenu === "rate" ? null : "rate")}
              title={
                ratePending
                  ? `Pending next capture (current data recorded at ${formatSampleRate(tab.recordedSampleRate)})`
                  : "Sample rate"
              }
            >
              <span className="mono">{formatSampleRate(hw.sampleRateHz)}</span>
              {ratePending && <span style={{ color: "var(--status-warn)" }}>•</span>}
              <ChevronDown size={11} style={{ color: "var(--text-muted)" }} />
            </button>
            {openMenu === "rate" && (
              <div className="popover-menu" style={{ minWidth: 160 }}>
                <div className="popover-section-label">Sample rate</div>
                {SAMPLE_RATES.map((r) => (
                  <button
                    key={r}
                    type="button"
                    className={`popover-item mono${hw.sampleRateHz === r ? " selected" : ""}`}
                    onClick={() => {
                      onUpdateHardware({ sampleRateHz: r });
                      setOpenMenu(null);
                    }}
                  >
                    <span>{formatSampleRate(r)}</span>
                    {r === tab.recordedSampleRate && <span className="kbd-hint">cur</span>}
                  </button>
                ))}
              </div>
            )}
          </div>

          {/* Capture Duration / Depth */}
          <div className="popover-anchor">
            <button
              type="button"
              className={`btn-chip${depthPending ? " pending" : ""}`}
              onClick={() => setOpenMenu(openMenu === "depth" ? null : "depth")}
              title={
                depthPending
                  ? `Pending next capture (current data has ${formatSampleCount(tab.recordedSampleCount)} samples)`
                  : "Capture duration & sample depth"
              }
            >
              <span className="mono">
                {durationStr} ({formatSampleCount(hw.sampleCount)})
              </span>
              {depthPending && <span style={{ color: "var(--status-warn)" }}>•</span>}
              <ChevronDown size={11} style={{ color: "var(--text-muted)" }} />
            </button>
            {openMenu === "depth" && (
              <div className="popover-menu" style={{ minWidth: 200 }}>
                <div className="popover-section-label">Capture depth</div>
                {SAMPLE_COUNTS.map((c) => (
                  <button
                    key={c}
                    type="button"
                    className={`popover-item mono${hw.sampleCount === c ? " selected" : ""}`}
                    onClick={() => {
                      onUpdateHardware({ sampleCount: c });
                      setOpenMenu(null);
                    }}
                  >
                    <span>{formatDuration(c, hw.sampleRateHz)}</span>
                    <span className="kbd-hint">{formatSampleCount(c)} Sa</span>
                  </button>
                ))}
              </div>
            )}
          </div>

          <span className="toolbar-sep" aria-hidden="true" />

          {/* VTH Threshold */}
          <div className="popover-anchor">
            <button
              type="button"
              className="btn-chip"
              onClick={() => setOpenMenu(openMenu === "vth" ? null : "vth")}
              title="Adjustable DSLogic logic input threshold voltage (VTH)"
            >
              <span style={{ color: "var(--text-muted)" }}>VTH</span>
              <span className="mono">{hw.vthVolts}V</span>
              <span style={{ color: "var(--text-secondary)", fontSize: 11 }}>
                {hw.vthLabel.split(" ")[0]}
              </span>
              <ChevronDown size={11} style={{ color: "var(--text-muted)" }} />
            </button>
            {openMenu === "vth" && (
              <div className="popover-menu" style={{ minWidth: 200 }}>
                <div className="popover-section-label">Logic family VTH</div>
                {VTH_PRESETS.map((p) => (
                  <button
                    key={p.label}
                    type="button"
                    className={`popover-item${hw.vthVolts === p.volts ? " selected" : ""}`}
                    onClick={() => {
                      onUpdateHardware({ vthVolts: p.volts, vthLabel: p.label });
                      setOpenMenu(null);
                    }}
                  >
                    <span>{p.label}</span>
                    <span className="kbd-hint">{p.volts.toFixed(2)} V</span>
                  </button>
                ))}
              </div>
            )}
          </div>

          {/* Acquisition Mode */}
          <div className="popover-anchor">
            <button
              type="button"
              className="btn-chip"
              onClick={() => setOpenMenu(openMenu === "acq" ? null : "acq")}
              title="Acquisition memory mode"
            >
              <span>{ACQ_MODES.find((m) => m.id === hw.acqMode)?.label ?? "Buffer+RLE"}</span>
              <ChevronDown size={11} style={{ color: "var(--text-muted)" }} />
            </button>
            {openMenu === "acq" && (
              <div className="popover-menu" style={{ minWidth: 250 }}>
                <div className="popover-section-label">Memory mode</div>
                {ACQ_MODES.map((m) => (
                  <button
                    key={m.id}
                    type="button"
                    className={`popover-item${hw.acqMode === m.id ? " selected" : ""}`}
                    onClick={() => {
                      onUpdateHardware({ acqMode: m.id });
                      setOpenMenu(null);
                    }}
                    style={{ flexDirection: "column", alignItems: "flex-start", gap: 2 }}
                  >
                    <span style={{ fontWeight: 600 }}>{m.label}</span>
                    <span style={{ fontSize: 11, color: "var(--text-muted)" }}>{m.desc}</span>
                  </button>
                ))}
              </div>
            )}
          </div>
        </div>

        <span className="toolbar-sep" aria-hidden="true" />

        {/* Trigger Summary + ON/OFF + Clear */}
        <div className="trigger-pill-group">
          <button
            type="button"
            className={`btn-chip${triggerDrawerOpen || hw.trigger.enabled ? " active" : ""}`}
            onClick={onToggleTriggerDrawer}
            title="Expand 16-stage hardware trigger matrix"
          >
            <Zap size={12} />
            <span>{triggerText}</span>
            <ChevronDown size={11} style={{ color: "var(--text-muted)" }} />
          </button>
          <button
            type="button"
            className={`btn-chip${hw.trigger.enabled ? " active" : " ghost"}`}
            style={{ padding: "0 6px", fontSize: 11 }}
            onClick={onToggleTriggerEnabled}
            title="Toggle trigger armed / free-run"
          >
            {hw.trigger.enabled ? "ON" : "OFF"}
          </button>
          {hasAnyTriggerCond && (
            <button
              type="button"
              className="btn-icon ghost"
              style={{ width: 22 }}
              onClick={onClearTrigger}
              title="Clear all trigger conditions"
              aria-label="Clear all trigger conditions"
            >
              <RotateCcw size={11} />
            </button>
          )}
        </div>
      </div>

      {/* Right side: Save (when dirty) + Morphing Run / Stop / Force */}
      <div className="contextual-right">
        {tab.dirty && (
          <button
            type="button"
            className="btn-chip"
            onClick={onSaveSr}
            title="Save capture and session annotations to .sr"
          >
            <Save size={12} /> Save
          </button>
        )}

        {isCapturing ? (
          <>
            <span className="armed-pill mono">
              <span className="status-dot warn" /> Armed · Waiting
            </span>
            <button type="button" className="btn-chip" onClick={onForceTrigger}>
              <Zap size={12} /> Force
            </button>
            <button type="button" className="btn-danger" onClick={onStopCapture}>
              <Square size={11} fill="currentColor" /> Stop
            </button>
          </>
        ) : (
          <div className="popover-anchor">
            <div className="split-btn">
              <button
                type="button"
                className="btn-primary"
                onClick={() => onStartCapture(hw.runMode)}
                title="Start capture (Space / F5)"
              >
                <Play size={12} fill="currentColor" />
                <span>
                  {hw.runMode === "single"
                    ? "Single"
                    : hw.runMode === "repeat"
                      ? "Repeat"
                      : "Immediate"}
                </span>
              </button>
              <button
                type="button"
                className="btn-primary"
                aria-label="Select capture mode"
                onClick={() => setOpenMenu(openMenu === "run" ? null : "run")}
              >
                <ChevronDown size={12} />
              </button>
            </div>
            {openMenu === "run" && (
              <div className="popover-menu align-right" style={{ minWidth: 195 }}>
                <div className="popover-section-label">Capture mode</div>
                {(
                  [
                    ["single", "Single (Wait for Trigger)", "F5"],
                    ["repeat", "Repeat (Auto-rearm)", "Shift+F5"],
                    ["immediate", "Immediate (Free-run)", "Ctrl+F5"],
                  ] as const
                ).map(([mode, label, kbd]) => (
                  <button
                    key={mode}
                    type="button"
                    className={`popover-item${hw.runMode === mode ? " selected" : ""}`}
                    onClick={() => {
                      onUpdateHardware({ runMode: mode });
                      setOpenMenu(null);
                      onStartCapture(mode);
                    }}
                  >
                    <span>{label}</span>
                    <span className="kbd-hint">{kbd}</span>
                  </button>
                ))}
              </div>
            )}
          </div>
        )}
      </div>
    </div>
  );
}
