import { Code2, Copy, Plug, Table2, Terminal } from "lucide-react";
import {
  formatBytes,
  formatDuration,
  formatFrequency,
  formatSampleCount,
  formatSampleRate,
  type CaptureTab,
  type WorkbenchTab,
} from "../types/studio";

interface StatusBarProps {
  tab: CaptureTab;
  workbenchOpen: boolean;
  workbenchTab: WorkbenchTab;
  mcpConnected: boolean;
  onToggleWorkbenchTab: (t: WorkbenchTab) => void;
  onCopyCli: () => void;
  onOpenMcpPanel: () => void;
}

export function StatusBar({
  tab,
  workbenchOpen,
  workbenchTab,
  mcpConnected,
  onToggleWorkbenchTab,
  onCopyCli,
  onOpenMcpPanel,
}: StatusBarProps) {
  const deltaSamples = Math.abs(tab.cursorB.sample - tab.cursorA.sample);
  const deltaSec = deltaSamples / tab.recordedSampleRate;
  const visibleChannels = tab.channels.filter((c) => c.visible).length;

  return (
    <footer className="status-bar" role="contentinfo">
      <div className="status-group mono">
        <span>
          {formatSampleCount(tab.recordedSampleCount)} Sa ·{" "}
          {formatSampleRate(tab.recordedSampleRate)} · {visibleChannels}/{tab.channels.length}ch ·{" "}
          {formatBytes(tab.memoryBytes)}
          {tab.diskBytes && tab.diskBytes > 0 ? ` + ${formatBytes(tab.diskBytes)} disk` : ""}
          {tab.compressionRatio && tab.compressionRatio >= 1.15
            ? ` (${tab.compressionRatio >= 999 ? ">999" : tab.compressionRatio.toFixed(1)}×)`
            : tab.rleRatio
              ? ` (RLE ${tab.rleRatio.toFixed(1)}×)`
              : ""}
        </span>
        {tab.cursorsEnabled && (
          <span style={{ color: "var(--text-primary)" }}>
            | A↔B: {deltaSamples === 0 ? "0.0 ns" : formatDuration(deltaSamples, tab.recordedSampleRate)}
            {deltaSamples > 0 && (
              <> ({formatFrequency(1 / deltaSec)})</>
            )}
          </span>
        )}
      </div>

      <div className="status-group">
        <button
          type="button"
          className={`status-pill-btn${workbenchOpen && workbenchTab === "frames" ? " active" : ""}`}
          onClick={() => onToggleWorkbenchTab("frames")}
          title="Toggle Protocol Frames workbench (Ctrl+J)"
        >
          <Table2 size={11} /> Frames
        </button>
        <button
          type="button"
          className={`status-pill-btn${workbenchOpen && workbenchTab === "terminal" ? " active" : ""}`}
          onClick={() => onToggleWorkbenchTab("terminal")}
          title="Toggle UART Terminal workbench"
        >
          <Terminal size={11} /> Terminal
        </button>
        <button
          type="button"
          className={`status-pill-btn${workbenchOpen && workbenchTab === "js_studio" ? " active" : ""}`}
          onClick={() => onToggleWorkbenchTab("js_studio")}
          title="Toggle JS Studio live decoder IDE"
        >
          <Code2 size={11} /> JS Studio
        </button>

        {/* Single canonical Copy CLI button */}
        <button
          type="button"
          className="status-pill-btn"
          onClick={onCopyCli}
          title="Copy reproducible bus-badger CLI command for this capture and analyzer stack"
        >
          <Copy size={11} /> Copy CLI
        </button>

        <button
          type="button"
          className="status-pill-btn"
          onClick={onOpenMcpPanel}
          title="Open MCP Control Center"
        >
          <Plug size={11} style={{ color: mcpConnected ? "var(--status-ok)" : "var(--text-muted)" }} />
          <span>MCP</span>
        </button>
      </div>
    </footer>
  );
}
