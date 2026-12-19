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
  availableDevices: BackendDeviceInfo[];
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
  onStopCapture: () => void;
  onForceTrigger: () => void;
  onSaveSr: () => void;
  onOpenSr: () => void;
  onReCaptureLive: () => void;
}

const DEFAULT_SAMPLE_RATES = [
  100_000,
  500_000,
  1_000_000,
  2_000_000,
  5_000_000,
  10_000_000,
  20_000_000,
  25_000_000,
  50_000_000,
  100_000_000,
];

const DURATION_PRESETS_SEC = [
  0.001,
  0.005,
  0.01,
  0.02,
  0.05,
  0.1,
  0.25,
  0.5,
  1,
  2,
  5,
  10,
  30,
  60,
];

const MAX_HOST_SAMPLES = 250_000_000;

const VTH_PRESETS = [
  { label: "1.2V CMOS", volts: 0.6 },
  { label: "1.8V CMOS", volts: 0.9 },
  { label: "2.5V CMOS", volts: 1.25 },
  { label: "3.3V CMOS", volts: 1.65 },
  { label: "5V TTL", volts: 2.0 },
];

const ACQ_MODES: { id: AcquisitionMode; label: string; desc: string }[] = [
  { id: "buffer_rle", label: "Buffer+RLE", desc: "On-board hardware SDRAM + RLE compression" },
  { id: "buffer", label: "Buffer Raw", desc: "On-board hardware SDRAM, uncompressed" },
  { id: "stream", label: "USB Stream", desc: "Continuous host USB streaming" },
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

  // Derive valid sample rates for the selected device & mode (buffer vs stream)
  const supportedSampleRates = useMemo(() => {
    if (!activeDevice || activeDevice.capabilities.presets.length === 0) {
      return DEFAULT_SAMPLE_RATES;
    }
    const wantMode = tab.hardware.acqMode === "stream" ? "stream" : "buffer";
    const matchingPresets = activeDevice.capabilities.presets.filter(
      (p) => p.mode === wantMode && p.max_channels >= tab.hardware.channelTier
    );
    const pool = matchingPresets.length > 0 ? matchingPresets : activeDevice.capabilities.presets;
    const rateSet = new Set<number>();
    for (const p of pool) {
      for (const r of p.supported_rates) {
        if (r >= 50_000 && r <= p.max_sample_rate) rateSet.add(r);
      }
    }
    const sorted = Array.from(rateSet).sort((a, b) => a - b);
    return sorted.length > 0 ? sorted : DEFAULT_SAMPLE_RATES;
  }, [activeDevice, tab.hardware.acqMode, tab.hardware.channelTier]);

  const supportedAcqModes = useMemo(() => {
    if (!activeDevice) return ACQ_MODES;
    const hasBuffer = activeDevice.capabilities.presets.some((p) => p.mode === "buffer");
    const hasStream = activeDevice.capabilities.presets.some((p) => p.mode === "stream");
    const memMbit = activeDevice.capabilities.presets.find((p) => p.hardware_memory_bits)?.hardware_memory_bits;
    const memLabel = memMbit ? `${Math.round(memMbit / (1024 * 1024))} Mbit` : "Hardware";
    return ACQ_MODES.filter((m) => {
      if (m.id === "buffer_rle") return hasBuffer && activeDevice.capabilities.supports_rle;
      if (m.id === "buffer") return hasBuffer;
      return hasStream;
    }).map((m) => {
      if (m.id === "buffer_rle") return { ...m, desc: `${memLabel} hardware RAM + RLE compression` };
      if (m.id === "buffer") return { ...m, desc: `${memLabel} hardware RAM, uncompressed` };
      return m;
    });
  }, [activeDevice]);

  const supportedVthPresets = useMemo(() => {
    const maxV = activeDevice?.capabilities.voltage_threshold?.max_volts ?? 5.0;
    return VTH_PRESETS.filter((p) => p.volts <= maxV + 1e-6);
  }, [activeDevice]);

  const supportedTiers = useMemo(() => {
    const maxCh = activeDevice?.capabilities.max_channels ?? 16;
    const tiers: (4 | 8 | 16)[] = [];
    if (maxCh >= 16) tiers.push(16);
    if (maxCh >= 8) tiers.push(8);
    if (maxCh >= 4) tiers.push(4);
    return tiers;
  }, [activeDevice]);

  // Build duration-based capture depth options (1 ms .. 60 s) scaled to the active sample rate,
  // respecting hardware SDRAM limits in Buffer Raw mode while allowing multi-second captures in Stream/RLE.
  const supportedSampleCounts = useMemo(() => {
    const rate = Math.max(1_000, tab.hardware.sampleRateHz);
    const chCount = Math.max(1, tab.hardware.channelTier);
    const memBits = activeDevice?.capabilities.presets.find(
      (p) => p.hardware_memory_bits
    )?.hardware_memory_bits;
    const maxRawBufferSamples =
      tab.hardware.acqMode === "buffer" && memBits
        ? Math.floor(memBits / chCount) & ~1023
        : MAX_HOST_SAMPLES;
    const ceiling = Math.min(MAX_HOST_SAMPLES, Math.max(16_384, maxRawBufferSamples));

    const seen = new Set<number>();
    const out: number[] = [];
    for (const sec of DURATION_PRESETS_SEC) {
      const raw = Math.round(sec * rate);
      const aligned = Math.max(1024, (raw + 1023) & ~1023);
      if (aligned > ceiling) continue;
      if (!seen.has(aligned)) {
        seen.add(aligned);
        out.push(aligned);
      }
    }
    if (tab.hardware.acqMode === "buffer" && memBits && !seen.has(ceiling)) {
      out.push(ceiling);
    }
    if (!seen.has(tab.hardware.sampleCount) && tab.hardware.sampleCount <= ceiling) {
      out.push(tab.hardware.sampleCount);
      out.sort((a, b) => a - b);
    }
    return out.length > 0 ? out : [16_384, 65_536, 1_000_000];
  }, [activeDevice, tab.hardware.sampleRateHz, tab.hardware.channelTier, tab.hardware.acqMode, tab.hardware.sampleCount]);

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
                    value={hw.sampleCount}
                    onChange={(e) => onUpdateHardware({ sampleCount: Number(e.target.value) })}
                    className="config-inline-chip"
                  >
                    {supportedSampleCounts.map((c) => (
                      <option key={c} value={c}>
                        {formatDuration(c, hw.sampleRateHz)} ({formatSampleCount(c)})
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
                    {supportedVthPresets.map((p) => (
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
                    onRescanDevices();
                  }}
                >
                  <span style={{ display: "inline-flex", alignItems: "center", gap: 6, color: "var(--text-secondary)" }}>
                    <RefreshCw size={11} /> Rescan USB devices
                  </span>
                </button>
                <div className="popover-divider" />
                <div className="popover-section-label">Channel tier</div>
                {supportedTiers.map((tier) => {
                  const matchingRate = activeDevice?.capabilities.presets
                    .filter((p) => p.max_channels >= tier)
                    .reduce((acc, p) => Math.max(acc, p.max_sample_rate), 0);
                  const maxRate = matchingRate || (tier === 16 ? 100_000_000 : tier === 8 ? 200_000_000 : 400_000_000);
                  return (
                    <button
                      key={tier}
                      type="button"
                      className={`popover-item${hw.channelTier === tier ? " selected" : ""}`}
                      onClick={() => {
                        onUpdateHardware({
                          channelTier: tier,
                          sampleRateHz: Math.min(hw.sampleRateHz, maxRate),
                        });
                        setOpenMenu(null);
                      }}
                    >
                      <span>{tier} Channels</span>
                      <span className="kbd-hint">≤ {formatSampleRate(maxRate)}</span>
                    </button>
                  );
                })}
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
              <div className="popover-menu" style={{ minWidth: 210, maxHeight: 300, overflowY: "auto" }}>
                <div className="popover-section-label">Capture range</div>
                {supportedSampleCounts.map((c) => (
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
                      // Clamp sample rate to max supported by chosen mode so hardware arm never fails unexpectedly
                      const wantMode = m.id === "stream" ? "stream" : "buffer";
                      const maxForMode = activeDevice?.capabilities.presets
                        .filter((p) => p.mode === wantMode && p.max_channels >= hw.channelTier)
                        .reduce((acc, p) => Math.max(acc, p.max_sample_rate), 0);
                      onUpdateHardware({
                        acqMode: m.id,
                        sampleRateHz:
                          maxForMode && hw.sampleRateHz > maxForMode ? maxForMode : hw.sampleRateHz,
                      });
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
              <span className="status-dot warn" />
              {captureProgress && captureProgress.phase === "streaming"
                ? `Streaming ${formatSampleCount(captureProgress.samplesCaptured)} / ${formatSampleCount(captureProgress.targetSamples)} (${captureProgress.percent}%)`
                : captureProgress && captureProgress.phase === "downloading"
                  ? `Downloading ${captureProgress.percent}%`
                  : captureProgress && captureProgress.phase === "finalizing"
                    ? "Indexing…"
                    : captureProgress && captureProgress.phase === "arming"
                      ? "Arming FPGA…"
                      : "Waiting for trigger…"}
            </span>
            <button type="button" className="btn-chip" onClick={onForceTrigger}>
              <Zap size={12} /> Force
            </button>
            <button
              type="button"
              className="btn-danger"
              onClick={onStopCapture}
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
