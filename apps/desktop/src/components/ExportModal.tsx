import { useEffect, useRef, useState } from "react";
import { Camera, Check, Copy, Download, FileCode2, FileSpreadsheet, FileText, Waves, X } from "lucide-react";
import { isTauriRuntime, pickSavePath, writeTextFile } from "../backend/api";
import {
  formatDuration,
  formatSampleRate,
  type CaptureTab,
} from "../types/studio";

export function serializeSessionJson(tab: CaptureTab): string {
  const payload = {
    schema: "bus-badger-session/v1",
    title: tab.title,
    sampleRate: tab.recordedSampleRate,
    sampleCount: tab.recordedSampleCount,
    triggerSample: tab.triggerSample,
    channels: tab.channels.map((c) => ({
      index: c.index,
      name: c.name,
      color: c.color,
      visible: c.visible,
    })),
    analyzers: tab.analyzers.map((a) => ({
      id: a.id,
      decoderId: a.decoderId,
      name: a.name,
      kind: a.kind,
      parentId: a.parentId,
      enabled: a.enabled,
      radix: a.radix,
      channels: a.channels,
      options: a.options,
      source: a.source,
      fileName: a.fileName,
      filePath: a.filePath,
    })),
    markers: tab.markers,
    cursors: { a: tab.cursorA.sample, b: tab.cursorB.sample },
  };
  return JSON.stringify(payload, null, 2);
}

interface ExportModalProps {
  tab: CaptureTab;
  canvasRef: React.RefObject<HTMLCanvasElement | null>;
  cliCommand: string;
  onSaveSr: () => Promise<void> | void;
  onExportCapture: (format: "vcd" | "csv") => Promise<void> | void;
  onClose: () => void;
  onNotify: (msg: string) => void;
}

export function ExportModal({
  tab,
  canvasRef,
  cliCommand,
  onSaveSr,
  onExportCapture,
  onClose,
  onNotify,
}: ExportModalProps) {
  const [range, setRange] = useState<"viewport" | "cursor_ab">("viewport");
  const [lightSnapshot, setLightSnapshot] = useState(true);
  const [copied, setCopied] = useState(false);
  const panelRef = useRef<HTMLDivElement>(null);

  // Move focus into the modal on open, trap Tab inside it, restore focus on close.
  useEffect(() => {
    const previouslyFocused = document.activeElement as HTMLElement | null;
    const panel = panelRef.current;
    const focusableSelector =
      'button:not([disabled]), input:not([disabled]), select:not([disabled]), textarea:not([disabled]), [href], [tabIndex]:not([tabIndex="-1"])';
    const focusables = () =>
      panel
        ? Array.from(panel.querySelectorAll<HTMLElement>(focusableSelector)).filter(
            (el) => el.offsetParent !== null || el === document.activeElement
          )
        : [];
    const initial = panel?.querySelector<HTMLElement>("[data-autofocus]") ?? focusables()[0];
    initial?.focus();
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key !== "Tab") return;
      const items = focusables();
      if (items.length === 0) return;
      const first = items[0];
      const last = items[items.length - 1];
      if (e.shiftKey && document.activeElement === first) {
        e.preventDefault();
        last.focus();
      } else if (!e.shiftKey && document.activeElement === last) {
        e.preventDefault();
        first.focus();
      }
    };
    document.addEventListener("keydown", onKeyDown, true);
    return () => {
      document.removeEventListener("keydown", onKeyDown, true);
      previouslyFocused?.focus?.();
    };
  }, []);

  const exportPng = () => {
    const src = canvasRef.current;
    if (!src) {
      onNotify("Waveform canvas is not ready yet");
      return;
    }
    const dpr = window.devicePixelRatio || 1;
    const headerH = 54;
    const footerH = 28;

    // Cursor A–B range: crop strictly to the A–B slice of the current viewport.
    let crop: { srcX0: number; srcX1: number; cropW: number; outWidth: number } | null = null;
    if (range === "cursor_ab") {
      const lo = Math.min(tab.cursorA.sample, tab.cursorB.sample);
      const hi = Math.max(tab.cursorA.sample, tab.cursorB.sample);
      if (hi <= lo) {
        onNotify("Cursors A and B are at the same sample — move one cursor to export an A–B range");
        return;
      }
      const vpStart = tab.viewport.startSample;
      const vpEnd = tab.viewport.endSample;
      if (lo < vpStart || hi > vpEnd) {
        onNotify("Cursor A–B range extends outside the current viewport — click Zoom A–B first");
        return;
      }
      const spanSamples = Math.max(1, vpEnd - vpStart);
      const srcXFor = (sample: number) =>
        Math.round(((sample - vpStart) / spanSamples) * src.width);
      const srcX0 = Math.max(0, Math.min(src.width, srcXFor(lo)));
      const srcX1 = Math.max(0, Math.min(src.width, srcXFor(hi)));
      if (srcX1 - srcX0 < 4) {
        onNotify("Cursor A–B range is outside the current viewport — click Zoom A–B first");
        return;
      }
      const cropW = srcX1 - srcX0;
      crop = {
        srcX0,
        srcX1,
        cropW,
        outWidth: Math.max(Math.round(520 * dpr), Math.round(cropW + 28 * dpr)),
      };
    }

    const out = document.createElement("canvas");
    out.width = crop ? crop.outWidth : src.width;
    out.height = src.height + headerH * dpr + footerH * dpr;
    const ctx = out.getContext("2d");
    if (!ctx) return;

    const w = out.width / dpr;
    const h = out.height / dpr;

    ctx.scale(dpr, dpr);
    ctx.fillStyle = lightSnapshot ? "#f4f4f6" : "#141416";
    ctx.fillRect(0, 0, w, h);

    // Header metadata strip
    ctx.fillStyle = lightSnapshot ? "#18181b" : "#e8e8ec";
    ctx.font = "600 13px 'IBM Plex Sans', sans-serif";
    ctx.fillText(`Bus Badger — ${tab.title}`, 14, 22);
    ctx.fillStyle = lightSnapshot ? "#4a4a54" : "#a2a2ac";
    ctx.font = "500 11px 'JetBrains Mono', monospace";
    const span =
      range === "cursor_ab"
        ? Math.abs(tab.cursorB.sample - tab.cursorA.sample)
        : tab.viewport.endSample - tab.viewport.startSample;
    ctx.fillText(
      `${formatSampleRate(tab.recordedSampleRate)} · ${tab.channels.filter((c) => c.visible).length}ch · Range: ${range === "cursor_ab" ? "Cursor A–B" : "Viewport"} (${formatDuration(span, tab.recordedSampleRate)})`,
      14,
      40
    );

    if (crop) {
      ctx.drawImage(
        src,
        crop.srcX0,
        0,
        crop.cropW,
        src.height,
        Math.round((w - crop.cropW / dpr) / 2),
        headerH,
        crop.cropW / dpr,
        src.height / dpr
      );
    } else {
      ctx.drawImage(src, 0, headerH, w, src.height / dpr);
    }

    // Footer provenance
    ctx.fillStyle = "#64748b";
    ctx.font = "500 10px 'JetBrains Mono', monospace";
    ctx.fillText(
      `Generated by Bus Badger · Analyzers: ${tab.analyzers.filter((a) => a.enabled).map((a) => a.name).join(", ")}`,
      14,
      h - 10
    );

    const url = out.toDataURL("image/png");
    const a = document.createElement("a");
    a.href = url;
    a.download = `${tab.title.replace(/[^a-z0-9_-]/gi, "_")}_snapshot.png`;
    a.click();
    onNotify(`Exported annotated PNG (${lightSnapshot ? "Light for GitHub" : "Current theme"})`);
  };

  const exportSessionJson = async () => {
    const json = serializeSessionJson(tab);
    const defaultName = `${tab.title.replace(/[^a-z0-9_-]/gi, "_")}.bus-badger-session.json`;
    if (isTauriRuntime()) {
      try {
        const dest = await pickSavePath(defaultName, "json");
        if (!dest) return;
        await writeTextFile(dest, json);
        onNotify(`Saved session metadata to ${dest}`);
      } catch (err) {
        onNotify(`Save session JSON failed: ${String(err)}`);
      }
      return;
    }
    const blob = new Blob([json], { type: "application/json" });
    const url = URL.createObjectURL(blob);
    const a = document.createElement("a");
    a.href = url;
    a.download = defaultName;
    a.click();
    URL.revokeObjectURL(url);
    onNotify("Exported lossless Bus Badger session metadata");
  };

  const copyCli = async () => {
    try {
      await navigator.clipboard.writeText(cliCommand);
    } catch {
      onNotify("Clipboard write failed — copy the CLI command manually");
      return;
    }
    setCopied(true);
    onNotify(`Copied CLI: ${cliCommand}`);
    setTimeout(() => setCopied(false), 1800);
  };

  return (
    <div
      className="modal-backdrop"
      role="dialog"
      aria-modal="true"
      aria-label="Export and Share"
      onClick={(e) => {
        if (e.target === e.currentTarget) onClose();
      }}
    >
      <div className="modal-panel" ref={panelRef} tabIndex={-1}>
        <div className="inspector-header">
          <span style={{ display: "inline-flex", alignItems: "center", gap: 6 }}>
            <Camera size={14} style={{ color: "var(--accent)" }} /> Export & Share Capture
          </span>
          <button
            type="button"
            className="btn-icon ghost"
            onClick={onClose}
            aria-label="Close export modal"
            data-autofocus
          >
            <X size={14} />
          </button>
        </div>

        <div style={{ display: "flex", flexDirection: "column" }}>
          {/* Annotated Snapshot */}
          <div className="analyzer-item" style={{ padding: "12px 14px" }}>
            <div style={{ fontWeight: 600, fontSize: 12.5 }}>
              Annotated Waveform Snapshot (GitHub / Docs)
            </div>
            <div style={{ display: "flex", alignItems: "center", gap: 8, flexWrap: "wrap", marginTop: 4 }}>
              <button
                type="button"
                className={`filter-chip${range === "viewport" ? " active" : ""}`}
                onClick={() => setRange("viewport")}
              >
                Current Viewport
              </button>
              <button
                type="button"
                className={`filter-chip${range === "cursor_ab" ? " active" : ""}`}
                onClick={() => setRange("cursor_ab")}
              >
                Cursor A–B Range
              </button>
              <label style={{ display: "inline-flex", alignItems: "center", gap: 6, fontSize: 11.5, marginLeft: "auto" }}>
                <input
                  type="checkbox"
                  checked={lightSnapshot}
                  onChange={(e) => setLightSnapshot(e.target.checked)}
                />
                <span>Light-mode framing for GitHub</span>
              </label>
            </div>
            <div style={{ display: "flex", gap: 8, marginTop: 6 }}>
              <button type="button" className="btn-primary" onClick={exportPng}>
                <Download size={12} /> Download Annotated PNG
              </button>
            </div>
          </div>

          {/* Data / Archive Exports */}
          <div className="analyzer-item" style={{ padding: "12px 14px" }}>
            <div style={{ fontWeight: 600, fontSize: 12.5 }}>Capture & Session Files</div>
            <div style={{ display: "flex", gap: 6, flexWrap: "wrap", marginTop: 4 }}>
              <button type="button" className="btn-chip outlined" onClick={() => void onSaveSr()}>
                <FileText size={12} /> Save .sr Archive
              </button>
              <button type="button" className="btn-chip outlined" onClick={() => void onExportCapture("vcd")}>
                <Waves size={12} /> Export .vcd
              </button>
              <button type="button" className="btn-chip outlined" onClick={() => void onExportCapture("csv")}>
                <FileSpreadsheet size={12} /> Export .csv
              </button>
              <button type="button" className="btn-chip outlined" onClick={() => void exportSessionJson()}>
                <FileCode2 size={12} /> Save Session JSON
              </button>
            </div>
          </div>

          {/* Reproducible CLI Command */}
          <div className="analyzer-item" style={{ padding: "12px 14px", borderBottom: "none" }}>
            <div style={{ display: "flex", justifyContent: "space-between", alignItems: "center" }}>
              <span style={{ fontWeight: 600, fontSize: 12.5 }}>Reproducible CLI Automation</span>
              <button type="button" className="config-inline-chip" onClick={copyCli}>
                {copied ? <Check size={10} /> : <Copy size={10} />} {copied ? "Copied" : "Copy CLI"}
              </button>
            </div>
            <pre className="frame-detail-pre" style={{ marginTop: 6 }}>
              {cliCommand}
            </pre>
          </div>

          <div
            style={{
              display: "flex",
              justifyContent: "flex-end",
              padding: "10px 14px",
              borderTop: "1px solid var(--border-subtle)",
            }}
          >
            <button type="button" className="btn-chip" onClick={onClose}>
              Close
            </button>
          </div>
        </div>
      </div>
    </div>
  );
}
