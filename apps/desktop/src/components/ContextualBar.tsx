import { useEffect, useMemo, useRef, useState } from "react";
import {
  ChevronDown,
  Cpu,
  FileCheck2,
  FolderOpen,
  Play,
  RefreshCw,
  RotateCcw,
  Save,
  SlidersHorizontal,
  Square,
  Zap,
} from "lucide-react";
import type { BackendDeviceInfo, CaptureProgressEvent } from "../backend/api";
import {
  formatBytes,
  formatDuration,
  formatPresetDuration,
  formatSampleCount,
  formatSampleRate,
  type AcquisitionMode,
  type CaptureRunMode,
  type CaptureTab,
  type HardwareAcquisitionSettings,
} from "../types/studio";
import {
  alignSampleCountUp,
  DEFAULT_STREAM_MEMORY_BUDGET_BYTES,
  estimateCaptureBytes,
  getHardwareMemoryBits,
  getMaxSamplesForConfig,
  getSupportedAcqModes,
  getSupportedChannelTiers,
  getSupportedSampleCounts,
  getSupportedSampleRates,
  getSupportedVthPresets,
  STREAM_DURATION_PRESETS_SEC,
  supportsContinuousStreaming,
  VTH_PRESETS,
} from "../utils/hardwareLimits";

interface ContextualBarProps {
  tab: CaptureTab;
  availableDevices: BackendDeviceInfo[];
  hostMemoryBudgetBytes?: number;
  isCapturing: boolean;
  captureProgress?: CaptureProgressEvent | null;
  triggerDrawerOpen: boolean;
  onToggleTriggerDrawer: () => void;
  onSelectDevice: (device: BackendDeviceInfo) => void;
  onRescanDevices: () => void;
  onUpdateHardware: (patch: Partial<HardwareAcquisitionSettings>) => void;
  onToggleTriggerEnabled: () => void;
  onClearTrigger: () => void;
  onStartCapture: (mode?: CaptureRunMode) => void;
  onStopCapture: (detail?: number) => void;
  onForceTrigger: () => void;
  onSaveSr: () => void;
  onOpenSr: () => void;
  onReCaptureLive: () => void;
}

const ACQ_MODES: { id: AcquisitionMode; label: string; desc: string }[] = [
  { id: "stream", label: "USB Stream", desc: "Continuous live USB streaming (host RAM)" },
  { id: "buffer_rle", label: "Buffer+RLE", desc: "On-board hardware SDRAM + RLE compression" },
  { id: "buffer", label: "Buffer Raw", desc: "On-board hardware SDRAM, uncompressed" },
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
  availableDevices,
  hostMemoryBudgetBytes,
  isCapturing,
  captureProgress,
  triggerDrawerOpen,
  onToggleTriggerDrawer,
  onSelectDevice,
  onRescanDevices,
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

  const activeDevice = useMemo(
    () =>
      availableDevices.find((d) => d.id === tab.hardware.deviceId) ??
      availableDevices.find((d) => d.driver_id === "demo") ??
      null,
    [availableDevices, tab.hardware.deviceId]
  );

  // Derive strictly valid sample rates, modes, channel tiers, VTH, and capture depths
  // from the active device's hardware capabilities so no invalid combination is offered.
  const supportedSampleRates = useMemo(
    () => getSupportedSampleRates(activeDevice, tab.hardware.acqMode, tab.hardware.channelTier),
    [activeDevice, tab.hardware.acqMode, tab.hardware.channelTier]
  );

  const supportedAcqModes = useMemo(() => {
    const allowed = new Set(getSupportedAcqModes(activeDevice));
    const memMbit = getHardwareMemoryBits(activeDevice);
    const memLabel = memMbit ? `${Math.round(memMbit / (1024 * 1024))} Mbit` : "Hardware";
    return ACQ_MODES.filter((m) => allowed.has(m.id)).map((m) => {
      if (m.id === "buffer_rle") return { ...m, desc: `${memLabel} SDRAM + RLE (full sample rate)` };
      if (m.id === "buffer") return { ...m, desc: `${memLabel} SDRAM, raw uncompressed` };
      return m;
    });
  }, [activeDevice]);

  const supportedVthPresets = useMemo(
    () => getSupportedVthPresets(activeDevice),
    [activeDevice]
  );

  const supportedTiers = useMemo(
    () => getSupportedChannelTiers(activeDevice, tab.hardware.acqMode),
    [activeDevice, tab.hardware.acqMode]
  );

  const canContinuous = useMemo(
    () => supportsContinuousStreaming(activeDevice, tab.hardware.acqMode, tab.hardware.channelTier),
    [activeDevice, tab.hardware.acqMode, tab.hardware.channelTier]
  );

  const supportedSampleCounts = useMemo(
    () =>
      getSupportedSampleCounts(
        activeDevice,
        tab.hardware.acqMode,
        tab.hardware.channelTier,
        tab.hardware.sampleRateHz,
        hostMemoryBudgetBytes
      ),
    [
      activeDevice,
      tab.hardware.acqMode,
      tab.hardware.channelTier,
      tab.hardware.sampleRateHz,
      hostMemoryBudgetBytes,
    ]
  );

  const maxConfigSamples = useMemo(
    () =>
      getMaxSamplesForConfig(
        activeDevice,
        tab.hardware.acqMode,
        tab.hardware.channelTier,
        hostMemoryBudgetBytes
      ),
    [activeDevice, tab.hardware.acqMode, tab.hardware.channelTier, hostMemoryBudgetBytes]
  );

  useEffect(() => {
    if (!openMenu) return;
    const onDown = (e: MouseEvent) => {
      if (barRef.current && !barRef.current.contains(e.target as Node)) {
        setOpenMenu(null);
      }
    };
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === "Escape") setOpenMenu(null);
    };
    window.addEventListener("mousedown", onDown);
    window.addEventListener("keydown", onKeyDown);
    return () => {
      window.removeEventListener("mousedown", onDown);
      window.removeEventListener("keydown", onKeyDown);
    };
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
  const isContinuous = Boolean(hw.continuous && canContinuous);
  const ratePending = hw.sampleRateHz !== tab.recordedSampleRate;
  const depthPending = !isContinuous && hw.sampleCount !== tab.recordedSampleCount;
  const durationStr = isContinuous
    ? "∞ Continuous"
    : formatPresetDuration(hw.sampleCount, hw.sampleRateHz);
  const thirtyMinSamples = alignSampleCountUp(
    STREAM_DURATION_PRESETS_SEC[STREAM_DURATION_PRESETS_SEC.length - 1] * hw.sampleRateHz
  );
  const thirtyMinCappedByRam = canContinuous && thirtyMinSamples > maxConfigSamples;
  const effectiveBudgetBytes = hostMemoryBudgetBytes ?? DEFAULT_STREAM_MEMORY_BUDGET_BYTES;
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
              {hw.channelTier}ch · {formatSampleRate(hw.sampleRateHz)} · {durationStr}
              {activeDevice?.capabilities.voltage_threshold ? ` · ${hw.vthVolts}V` : ""}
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
                    {supportedSampleRates.map((r) => (
                      <option key={r} value={r}>
                        {formatSampleRate(r)}
                      </option>
                    ))}
                  </select>
                </label>
                <label style={{ display: "flex", justifyContent: "space-between", fontSize: 12 }}>
                  <span>Samples</span>
                  <select
                    value={isContinuous ? "continuous" : String(hw.sampleCount)}
                    onChange={(e) => {
                      if (e.target.value === "continuous") {
                        onUpdateHardware({ continuous: true });
                      } else {
                        onUpdateHardware({
                          sampleCount: Number(e.target.value),
                          continuous: false,
                        });
                      }
                    }}
                    className="config-inline-chip"
                  >
                    {[...new Set([...supportedSampleCounts, hw.sampleCount])]
                      .sort((a, b) => a - b)
                      .map((c) => (
                        <option key={c} value={String(c)}>
                          {formatPresetDuration(c, hw.sampleRateHz)} ({formatSampleCount(c)})
                        </option>
                      ))}
                    {canContinuous && (
                      <option value="continuous">∞ Continuous (Until Stop / RAM)</option>
                    )}
                  </select>
                </label>
                {activeDevice?.capabilities.voltage_threshold && (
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
                      {supportedVthPresets.map((p) => (
                        <option key={p.label} value={p.volts}>
                          {p.volts}V ({p.label})
                        </option>
                      ))}
                    </select>
                  </label>
                )}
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
              <div className="popover-menu" style={{ minWidth: 256 }}>
                <div className="popover-section-label">Detected devices</div>
                {availableDevices.map((dev) => {
                  const selected = hw.deviceId === dev.id;
                  const isReal = dev.driver_id !== "demo";
                  return (
                    <button
                      key={dev.id}
                      type="button"
                      className={`popover-item${selected ? " selected" : ""}`}
                      onClick={() => {
                        onSelectDevice(dev);
                        setOpenMenu(null);
                      }}
                    >
                      <span style={{ display: "flex", flexDirection: "column", minWidth: 0 }}>
                        <span style={{ fontWeight: isReal ? 600 : 500, overflow: "hidden", textOverflow: "ellipsis" }}>
                          {dev.model}
                        </span>
                        <span style={{ fontSize: 10.5, color: "var(--text-muted)" }}>
                          {isReal ? `${dev.vendor} · USB ${dev.usb_vid_pid ?? dev.driver_id}` : "Built-in simulator"}
                        </span>
                      </span>
                      <span className="kbd-hint">{dev.capabilities.max_channels}ch</span>
                    </button>
                  );
                })}
                <button
                  type="button"
                  className="popover-item"
                  onClick={() => {
                    setOpenMenu(null);
                    onRescanDevices();
                  }}
                >
                  <span style={{ display: "inline-flex", alignItems: "center", gap: 6, color: "var(--text-secondary)" }}>
                    <RefreshCw size={11} /> Rescan USB devices
                  </span>
                </button>
                <div className="popover-divider" />
                <div className="popover-section-label">
                  Channel tier ({hw.acqMode === "stream" ? "USB Stream" : "Buffer"})
                </div>
                {supportedTiers.map((opt) => (
                  <button
                    key={opt.tier}
                    type="button"
                    className={`popover-item${hw.channelTier === opt.tier ? " selected" : ""}`}
                    onClick={() => {
                      onUpdateHardware({ channelTier: opt.tier });
                      setOpenMenu(null);
                    }}
                  >
                    <span>{opt.tier} Channels</span>
                    <span className="kbd-hint">≤ {formatSampleRate(opt.maxSampleRate)}</span>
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
              <div className="popover-menu" style={{ minWidth: 160, maxHeight: 280, overflowY: "auto" }}>
                <div className="popover-section-label">Sample rate</div>
                {supportedSampleRates.map((r) => (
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
                isContinuous
                  ? "Continuous streaming until Stop is pressed or host RAM guard triggers"
                  : depthPending
                    ? `Pending next capture (current data has ${formatSampleCount(tab.recordedSampleCount)} samples)`
                    : "Capture duration & sample depth"
              }
            >
              <span className="mono">
                {isContinuous
                  ? "∞ Continuous"
                  : `${durationStr} (${formatSampleCount(hw.sampleCount)})`}
              </span>
              {depthPending && <span style={{ color: "var(--status-warn)" }}>•</span>}
              <ChevronDown size={11} style={{ color: "var(--text-muted)" }} />
            </button>
            {openMenu === "depth" && (
              <div className="popover-menu" style={{ minWidth: 256 }}>
                <div className="popover-section-label">Capture range</div>
                <div style={{ maxHeight: 270, overflowY: "auto" }}>
                  {supportedSampleCounts.map((c) => {
                    const estBytes = estimateCaptureBytes(c, hw.channelTier);
                    const showRam = estBytes >= 64 * 1024 * 1024;
                    return (
                      <button
                        key={c}
                        type="button"
                        className={`popover-item mono${!isContinuous && hw.sampleCount === c ? " selected" : ""}`}
                        onClick={() => {
                          onUpdateHardware({ sampleCount: c, continuous: false });
                          setOpenMenu(null);
                        }}
                      >
                        <span>{formatPresetDuration(c, hw.sampleRateHz)}</span>
                        <span className="kbd-hint">
                          {formatSampleCount(c)} Sa
                          {showRam ? ` · ${formatBytes(estBytes)}` : ""}
                        </span>
                      </button>
                    );
                  })}
                </div>
                {thirtyMinCappedByRam && (
                  <div
                    style={{
                      fontSize: 10.5,
                      color: "var(--text-muted)",
                      padding: "4px 7px",
                      lineHeight: 1.35,
                    }}
                  >
                    Limited to ~{formatBytes(effectiveBudgetBytes)} RAM + disk budget — lower sample rate for 30 min.
                  </div>
                )}
                {canContinuous && (
                  <>
                    <div className="popover-divider" />
                    <button
                      type="button"
                      className={`popover-item mono${isContinuous ? " selected" : ""}`}
                      onClick={() => {
                        onUpdateHardware({ continuous: true });
                        setOpenMenu(null);
                      }}
                    >
                      <span>∞ Continuous</span>
                      <span className="kbd-hint">Until Stop / RAM+Disk</span>
                    </button>
                  </>
                )}
              </div>
            )}
          </div>

          <span className="toolbar-sep" aria-hidden="true" />

          {/* VTH Threshold (only shown for hardware with programmable VTH DAC, e.g. DSLogic) */}
          {activeDevice?.capabilities.voltage_threshold && (
            <div className="popover-anchor">
              <button
                type="button"
                className="btn-chip"
                onClick={() => setOpenMenu(openMenu === "vth" ? null : "vth")}
                title="Adjustable logic input threshold voltage (VTH)"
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
                  {supportedVthPresets.map((p) => (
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
          )}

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
                {supportedAcqModes.map((m) => (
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
            aria-label={hw.trigger.enabled ? "Trigger ON — click to disable trigger" : "Trigger OFF — click to enable trigger"}
            aria-pressed={hw.trigger.enabled}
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
              <span className="status-dot warn" />
              {captureProgress && captureProgress.phase === "streaming"
                ? captureProgress.continuous
                  ? (() => {
                      const memPct =
                        captureProgress.memoryLimitBytes > 0
                          ? Math.round(
                              (captureProgress.memoryBytes / captureProgress.memoryLimitBytes) * 100
                            )
                          : 0;
                      const rate = captureProgress.sampleRate || hw.sampleRateHz;
                      const diskPart =
                        captureProgress.diskBytes > 0
                          ? ` + ${formatBytes(captureProgress.diskBytes)} disk`
                          : "";
                      const ratio = captureProgress.compressionRatio;
                      const ratioPart =
                        ratio >= 1.15
                          ? ` (${ratio >= 999 ? ">999" : ratio.toFixed(1)}×)`
                          : "";
                      return `Streaming ${formatDuration(captureProgress.samplesCaptured, rate)} · ${formatSampleCount(captureProgress.samplesCaptured)} Sa · ${formatBytes(captureProgress.memoryBytes)}${diskPart}${ratioPart}${memPct >= 80 ? ` · ${memPct}% RAM` : ""}`;
                    })()
                  : (() => {
                      const rate = captureProgress.sampleRate || hw.sampleRateHz;
                      const diskPart =
                        captureProgress.diskBytes > 0
                          ? ` · ${formatBytes(captureProgress.diskBytes)} disk`
                          : "";
                      return `Streaming ${formatDuration(captureProgress.samplesCaptured, rate)} / ${formatDuration(captureProgress.targetSamples, rate)} (${captureProgress.percent}%)${diskPart}`;
                    })()
                : captureProgress && captureProgress.phase === "acquiring"
                  ? `Acquiring ${captureProgress.percent}%`
                  : captureProgress && captureProgress.phase === "downloading"
                    ? `Downloading ${captureProgress.percent}%`
                    : captureProgress && captureProgress.phase === "finalizing"
                      ? "Indexing…"
                      : captureProgress && captureProgress.phase === "arming"
                        ? "Arming hardware…"
                        : "Waiting for trigger…"}
            </span>
            <button type="button" className="btn-chip" onClick={onForceTrigger}>
              <Zap size={12} /> Force
            </button>
            <button
              type="button"
              className="btn-danger"
              onClick={(e) => {
                if (e.detail > 1) return;
                onStopCapture(e.detail);
              }}
              title="Stop capture and keep captured samples (Space)"
            >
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
                  {isContinuous
                    ? "Stream"
                    : hw.runMode === "single"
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
