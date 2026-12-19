import { useEffect, useRef, useState } from "react";
import {
  AlertTriangle,
  ChevronDown,
  ChevronLeft,
  ChevronRight,
  Crosshair,
  Eye,
  EyeOff,
  Magnet,
  Maximize2,
  Rows3,
  SlidersHorizontal,
} from "lucide-react";
import type { CaptureTab, GlitchRule, ThemeMode } from "../types/studio";

interface MinimapStripProps {
  tab: CaptureTab;
  theme: ThemeMode;
  gutterWidth: number;
  channelFilter: string;
  compactRows: boolean;
  activeGlitchIndex: number;
  onChannelFilterChange: (v: string) => void;
  onToggleCompactRows: () => void;
  onToggleChannelVisible: (chIndex: number) => void;
  onShowAllChannels: () => void;
  onHideIdleChannels: () => void;
  onViewportChange: (start: number, end: number, recordHistory?: boolean) => void;
  onJumpToTrigger: () => void;
  onZoomFit: () => void;
  onZoomOneToOne: () => void;
  onToggleCursors: () => void;
  onToggleSnap: () => void;
  onStepGlitch: (dir: -1 | 1) => void;
  onUpdateGlitchConfig: (rule: GlitchRule, scope: "all" | "non_clock" | "selected") => void;
}

export function MinimapStrip({
  tab,
  theme,
  gutterWidth,
  channelFilter,
  compactRows,
  activeGlitchIndex,
  onChannelFilterChange,
  onToggleCompactRows,
  onToggleChannelVisible,
  onShowAllChannels,
  onHideIdleChannels,
  onViewportChange,
  onJumpToTrigger,
  onZoomFit,
  onZoomOneToOne,
  onToggleCursors,
  onToggleSnap,
  onStepGlitch,
  onUpdateGlitchConfig,
}: MinimapStripProps) {
  const [visOpen, setVisOpen] = useState(false);
  const [glitchOpen, setGlitchOpen] = useState(false);
  const stripRef = useRef<HTMLDivElement>(null);
  const canvasRef = useRef<HTMLCanvasElement>(null);
  const draggingRef = useRef(false);

  const visibleCount = tab.channels.filter((c) => c.visible).length;

  useEffect(() => {
    if (!visOpen && !glitchOpen) return;
    const onDown = (e: MouseEvent) => {
      if (stripRef.current && !stripRef.current.contains(e.target as Node)) {
        setVisOpen(false);
        setGlitchOpen(false);
      }
    };
    window.addEventListener("mousedown", onDown);
    return () => window.removeEventListener("mousedown", onDown);
  }, [visOpen, glitchOpen]);

  // Render interactive overview minimap
  useEffect(() => {
    const canvas = canvasRef.current;
    if (!canvas) return;
    const parent = canvas.parentElement;
    if (!parent) return;

    const draw = () => {
      const rect = parent.getBoundingClientRect();
      const dpr = window.devicePixelRatio || 1;
      const w = Math.max(100, Math.floor(rect.width));
      const h = Math.max(32, Math.floor(rect.height));
      if (canvas.width !== Math.floor(w * dpr) || canvas.height !== Math.floor(h * dpr)) {
        canvas.width = Math.floor(w * dpr);
        canvas.height = Math.floor(h * dpr);
      }
      const ctx = canvas.getContext("2d");
      if (!ctx) return;
      ctx.setTransform(dpr, 0, 0, dpr, 0, 0);

      const cs = getComputedStyle(document.documentElement);
      const bg = cs.getPropertyValue("--bg-canvas").trim() || "#0b111b";
      const accent = cs.getPropertyValue("--accent").trim() || "#14b8a6";
      const trigColor = cs.getPropertyValue("--trigger-line").trim() || "#f59e0b";
      const errColor = cs.getPropertyValue("--status-err-strong").trim() || "#ef4444";
      const textMuted = cs.getPropertyValue("--text-muted").trim() || "#64748b";

      ctx.fillStyle = bg;
      ctx.fillRect(0, 0, w, h);

      const total = Math.max(1, tab.recordedSampleCount);

      // Subtle activity density bars per active channel band
      const activeChs = tab.channels.filter((c) => c.visible && c.edgeCount > 0);
      const bandH = Math.max(1.5, (h - 10) / Math.max(1, activeChs.length));
      activeChs.forEach((ch, idx) => {
        const y = 5 + idx * bandH;
        ctx.fillStyle = ch.color;
        ctx.globalAlpha = 0.28;
        ctx.fillRect(0, y, w, Math.max(1, bandH - 1));
      });
      ctx.globalAlpha = 1;

      // Decoded frame activity blocks along bottom
      for (const a of tab.analyzers) {
        if (!a.enabled) continue;
        for (const f of a.frames) {
          const x1 = (f.startSample / total) * w;
          const x2 = Math.max(x1 + 1.5, (f.endSample / total) * w);
          if (f.severity === "warning" || f.severity === "error") {
            ctx.fillStyle = errColor;
            ctx.fillRect(x1, h - 7, Math.max(2, x2 - x1), 5);
          } else {
            ctx.fillStyle = accent;
            ctx.globalAlpha = 0.45;
            ctx.fillRect(x1, h - 4, x2 - x1, 2.5);
            ctx.globalAlpha = 1;
          }
        }
      }

      // Glitch diamond markers along top (pixel-deduplicated for dense glitch lists)
      let lastGlitchPx = -Infinity;
      let activeGlitchGx: number | null = null;
      ctx.fillStyle = errColor;
      ctx.strokeStyle = errColor;
      ctx.lineWidth = 1.2;
      for (let i = 0; i < tab.glitches.length; i++) {
        const g = tab.glitches[i];
        const gx = (g.startSample / total) * w;
        if (i === activeGlitchIndex) {
          activeGlitchGx = gx;
          continue;
        }
        if (gx - lastGlitchPx < 3) continue;
        lastGlitchPx = gx;
        ctx.beginPath();
        ctx.moveTo(gx, 2);
        ctx.lineTo(gx + 3.5, 5.5);
        ctx.lineTo(gx, 9);
        ctx.lineTo(gx - 3.5, 5.5);
        ctx.closePath();
        ctx.fill();
        ctx.stroke();
      }
      if (activeGlitchGx !== null) {
        ctx.fillStyle = "#ffffff";
        ctx.strokeStyle = errColor;
        ctx.lineWidth = 1.4;
        ctx.beginPath();
        ctx.moveTo(activeGlitchGx, 2);
        ctx.lineTo(activeGlitchGx + 3.5, 5.5);
        ctx.lineTo(activeGlitchGx, 9);
        ctx.lineTo(activeGlitchGx - 3.5, 5.5);
        ctx.closePath();
        ctx.fill();
        ctx.stroke();
      }

      // Trigger T marker (truthfully positioned at tab.triggerSample)
      const tx = (tab.triggerSample / total) * w;
      ctx.strokeStyle = trigColor;
      ctx.lineWidth = 1.25;
      ctx.beginPath();
      ctx.moveTo(tx, 0);
      ctx.lineTo(tx, h);
      ctx.stroke();
      ctx.fillStyle = trigColor;
      ctx.font = "600 9px 'JetBrains Mono', monospace";
      ctx.fillText("T", Math.min(w - 9, tx + 2), 9);

      // Viewport reticle (always >= 6px wide with centered vertical indicator)
      const vx1 = (tab.viewport.startSample / total) * w;
      const vx2 = (tab.viewport.endSample / total) * w;
      const rawW = vx2 - vx1;
      const rectW = Math.max(6, rawW);
      const rectX = Math.max(0, Math.min(w - rectW, vx1 - (rectW - rawW) / 2));

      ctx.fillStyle = theme === "dark" ? "rgba(20, 184, 166, 0.22)" : "rgba(13, 148, 136, 0.20)";
      ctx.fillRect(rectX, 1, rectW, h - 2);
      ctx.strokeStyle = accent;
      ctx.lineWidth = 1.5;
      ctx.strokeRect(rectX + 0.5, 1.5, rectW - 1, h - 3);

      if (rawW < 10) {
        const cx = (vx1 + vx2) / 2;
        ctx.strokeStyle = accent;
        ctx.lineWidth = 1;
        ctx.beginPath();
        ctx.moveTo(cx, 0);
        ctx.lineTo(cx, h);
        ctx.stroke();
      }

      // Subtle right-edge total span label
      ctx.fillStyle = textMuted;
      ctx.font = "500 9px 'JetBrains Mono', monospace";
      ctx.textAlign = "right";
      ctx.fillText("100%", w - 4, h - 3);
      ctx.textAlign = "left";
    };

    draw();
    const ro = new ResizeObserver(draw);
    ro.observe(parent);
    return () => ro.disconnect();
  }, [tab, theme, activeGlitchIndex]);

  const panToClientX = (clientX: number) => {
    const canvas = canvasRef.current;
    if (!canvas) return;
    const rect = canvas.getBoundingClientRect();
    const ratio = Math.max(0, Math.min(1, (clientX - rect.left) / Math.max(1, rect.width)));
    const span = tab.viewport.endSample - tab.viewport.startSample;
    const center = ratio * tab.recordedSampleCount;
    let start = center - span / 2;
    let end = center + span / 2;
    if (start < 0) {
      end -= start;
      start = 0;
    }
    if (end > tab.recordedSampleCount) {
      start -= end - tab.recordedSampleCount;
      end = tab.recordedSampleCount;
    }
    onViewportChange(Math.max(0, start), Math.min(tab.recordedSampleCount, end), false);
  };

  return (
    <div className="minimap-strip" ref={stripRef}>
      {/* Left Channel Control Strip (matches gutterWidth) */}
      <div className="channel-controls-cell" style={{ width: gutterWidth }}>
        <input
          type="text"
          className="channel-filter-input"
          placeholder="Filter channels…"
          value={channelFilter}
          onChange={(e) => onChannelFilterChange(e.target.value)}
          aria-label="Filter channels by name"
        />

        <button
          type="button"
          className={`btn-icon${compactRows ? " active" : ""}`}
          style={{ width: 24, height: 24 }}
          onClick={onToggleCompactRows}
          title={compactRows ? "Switch to Normal row density" : "Switch to Compact 16-ch density"}
          aria-label="Toggle compact channel row density"
        >
          <Rows3 size={12} />
        </button>

        <div className="popover-anchor">
          <button
            type="button"
            className="btn-chip mono"
            style={{ height: 24, padding: "0 6px", fontSize: 11 }}
            onClick={() => {
              setGlitchOpen(false);
              setVisOpen((v) => !v);
            }}
            title="Show/hide individual channels or hide idle channels"
          >
            <span>
              {visibleCount}/{tab.channels.length}
            </span>
            <ChevronDown size={10} />
          </button>

          {visOpen && (
            <div className="popover-menu" style={{ minWidth: 230, maxHeight: 320, overflowY: "auto" }}>
              <div style={{ display: "flex", gap: 4, padding: "2px 4px 4px" }}>
                <button
                  type="button"
                  className="btn-chip"
                  style={{ flex: 1, justifyContent: "center", height: 22, fontSize: 11 }}
                  onClick={onShowAllChannels}
                >
                  <Eye size={11} /> Show All
                </button>
                <button
                  type="button"
                  className="btn-chip"
                  style={{ flex: 1, justifyContent: "center", height: 22, fontSize: 11 }}
                  onClick={onHideIdleChannels}
                >
                  <EyeOff size={11} /> Hide Idle
                </button>
              </div>
              <div className="popover-divider" />
              {tab.channels.map((ch) => (
                <button
                  key={ch.index}
                  type="button"
                  className={`popover-item${ch.visible ? " selected" : ""}`}
                  onClick={() => onToggleChannelVisible(ch.index)}
                >
                  <span style={{ display: "inline-flex", alignItems: "center", gap: 6 }}>
                    <span
                      style={{
                        width: 7,
                        height: 7,
                        borderRadius: "50%",
                        background: ch.color,
                        opacity: ch.visible ? 1 : 0.3,
                      }}
                    />
                    <span className="mono" style={{ width: 22 }}>
                      D{ch.index}
                    </span>
                    <span>{ch.name}</span>
                  </span>
                  <span className="kbd-hint">
                    {ch.edgeCount === 0 ? "flat" : `${ch.edgeCount}e`}
                  </span>
                </button>
              ))}
            </div>
          )}
        </div>
      </div>

      {/* Center Interactive Overview Minimap */}
      <div
        className="minimap-canvas-wrap"
        onMouseDown={(e) => {
          draggingRef.current = true;
          panToClientX(e.clientX);
        }}
        onMouseMove={(e) => {
          if (draggingRef.current) panToClientX(e.clientX);
        }}
        onMouseUp={() => {
          draggingRef.current = false;
        }}
        onMouseLeave={() => {
          draggingRef.current = false;
        }}
        title="Overview minimap — click or drag to scrub capture viewport"
      >
        <canvas ref={canvasRef} className="minimap-canvas" />
      </div>

      {/* Right Glitch Navigator + Glitch Criteria Popover + Viewport Controls */}
      <div className="minimap-right-controls">
        <div className="popover-anchor">
          <div style={{ display: "inline-flex", alignItems: "center", gap: 2 }}>
            <button
              type="button"
              className="btn-chip"
              style={{
                height: 24,
                padding: "0 7px",
                fontSize: 11,
                borderColor: tab.glitches.length > 0 ? "var(--status-err-strong)" : undefined,
                color: tab.glitches.length > 0 ? "var(--status-err)" : undefined,
                background: tab.glitches.length > 0 ? "var(--status-err-bg)" : undefined,
              }}
              onClick={() => {
                setVisOpen(false);
                setGlitchOpen((v) => !v);
              }}
              title="Configure glitch detection rule (available on live and offline .sr captures)"
            >
              <AlertTriangle size={11} />
              <span className="mono">
                {tab.glitches.length > 0
                  ? `Glitches: ${tab.glitches.length}`
                  : "Glitches: 0"}
              </span>
              <ChevronDown size={10} />
            </button>
            <button
              type="button"
              className="btn-icon"
              style={{ width: 22, height: 24 }}
              disabled={tab.glitches.length === 0}
              onClick={() => onStepGlitch(-1)}
              title="Previous glitch"
              aria-label="Previous glitch"
            >
              <ChevronLeft size={12} />
            </button>
            <button
              type="button"
              className="btn-icon"
              style={{ width: 22, height: 24 }}
              disabled={tab.glitches.length === 0}
              onClick={() => onStepGlitch(1)}
              title="Next glitch"
              aria-label="Next glitch"
            >
              <ChevronRight size={12} />
            </button>
          </div>

          {glitchOpen && (
            <div className="popover-menu align-right" style={{ minWidth: 250, padding: 8 }}>
              <div className="popover-section-label">GLITCH CRITERIA</div>
              <button
                type="button"
                className={`popover-item${tab.glitchRule.mode === "runt_ratio" ? " selected" : ""}`}
                onClick={() =>
                  onUpdateGlitchConfig({ mode: "runt_ratio", ratio: 0.2 }, tab.glitchScope)
                }
              >
                <span>Runt Pulse (&lt; 20% median)</span>
                <span className="kbd-hint">Smart</span>
              </button>
              <button
                type="button"
                className={`popover-item${tab.glitchRule.mode === "single_sample" ? " selected" : ""}`}
                onClick={() =>
                  onUpdateGlitchConfig({ mode: "single_sample" }, tab.glitchScope)
                }
              >
                <span>1-Sample Spike (10 ns)</span>
                <span className="kbd-hint">Strict</span>
              </button>
              <button
                type="button"
                className={`popover-item${tab.glitchRule.mode === "max_width_ns" ? " selected" : ""}`}
                onClick={() =>
                  onUpdateGlitchConfig({ mode: "max_width_ns", maxNs: 1500 }, tab.glitchScope)
                }
              >
                <span>Pulse &lt; 1.5 µs (Explicit)</span>
                <span className="kbd-hint">Width</span>
              </button>

              <div className="popover-divider" />
              <div className="popover-section-label">CHANNEL SCOPE</div>
              {(
                [
                  ["non_clock", "Non-Clock Channels (Recommended)"],
                  ["all", "All Visible Channels"],
                  ["selected", "PWM / GPIO Only"],
                ] as const
              ).map(([sc, label]) => (
                <button
                  key={sc}
                  type="button"
                  className={`popover-item${tab.glitchScope === sc ? " selected" : ""}`}
                  onClick={() => onUpdateGlitchConfig(tab.glitchRule, sc)}
                >
                  <span>{label}</span>
                </button>
              ))}
            </div>
          )}
        </div>

        <button
          type="button"
          className="btn-chip mono"
          style={{ height: 24, padding: "0 6px", fontSize: 11 }}
          onClick={onJumpToTrigger}
          title="Center viewport on Trigger T (Shortcut: T)"
        >
          T
        </button>
        <button
          type="button"
          className="btn-chip"
          style={{ height: 24, padding: "0 6px", fontSize: 11 }}
          onClick={onZoomFit}
          title="Zoom to fit entire capture (Shortcut: F)"
        >
          <Maximize2 size={11} />
          <span className="minimap-control-label">Fit</span>
        </button>
        <button
          type="button"
          className="btn-chip mono"
          style={{ height: 24, padding: "0 6px", fontSize: 11 }}
          onClick={onZoomOneToOne}
          title="Zoom to 1:1 sample detail around center"
        >
          1:1
        </button>
        <button
          type="button"
          className={`btn-chip${tab.cursorsEnabled ? " active" : ""}`}
          style={{ height: 24, padding: "0 6px", fontSize: 11 }}
          onClick={onToggleCursors}
          title="Toggle dual A/B measurement cursors"
        >
          <Crosshair size={11} />
          <span className="minimap-control-label">Cursors</span>
        </button>
        <button
          type="button"
          className={`btn-chip${tab.snapEnabled ? " active" : ""}`}
          style={{ height: 24, padding: "0 6px", fontSize: 11 }}
          onClick={onToggleSnap}
          title="Toggle magnetic edge snapping for cursors"
        >
          <Magnet size={11} />
          <span className="minimap-control-label">Snap</span>
        </button>
        <SlidersHorizontal size={0} style={{ display: "none" }} />
      </div>
    </div>
  );
}
