import { Activity, FolderOpen, Usb } from "lucide-react";

interface EmptyWorkspaceProps {
  /** Running inside the desktop app (hardware and file dialogs available). */
  isDesktop: boolean;
  /** Models of real analyzers found on the last USB scan. */
  detectedHardware: string[];
  onOpenFile: () => void;
  onNewLive: () => void;
  onOpenDemo: () => void;
}

/**
 * Shown when no capture tab is open. The app never invents a capture: the user
 * opens a file, starts a hardware session, or explicitly asks for the demo.
 */
export function EmptyWorkspace({
  isDesktop,
  detectedHardware,
  onOpenFile,
  onNewLive,
  onOpenDemo,
}: EmptyWorkspaceProps) {
  return (
    <main
      aria-label="No capture open"
      style={{
        flex: 1,
        minHeight: 0,
        display: "flex",
        flexDirection: "column",
        alignItems: "center",
        justifyContent: "center",
        gap: 10,
        padding: 24,
        textAlign: "center",
      }}
    >
      <div style={{ fontSize: 14, fontWeight: 600 }}>No capture open</div>
      <div
        style={{
          fontSize: 12,
          color: "var(--text-secondary)",
          lineHeight: 1.5,
          maxWidth: 440,
        }}
      >
        Open a saved <span className="mono">.sr</span> capture, start a live session on a
        connected logic analyzer, or explore the built-in demo capture (simulated UART, SPI,
        I2C and PWM signals).
      </div>

      <div
        style={{
          display: "flex",
          gap: 8,
          flexWrap: "wrap",
          justifyContent: "center",
          marginTop: 4,
        }}
      >
        <button type="button" className="btn-primary" onClick={onOpenFile}>
          <FolderOpen size={12} /> Open .sr Capture…
        </button>
        <button type="button" className="btn-chip outlined" onClick={onNewLive}>
          <Usb size={13} /> New Live Hardware Capture
        </button>
        <button type="button" className="btn-chip outlined" onClick={onOpenDemo}>
          <Activity size={13} /> Open Demo Capture
        </button>
      </div>

      <div style={{ fontSize: 11, color: "var(--text-muted)", lineHeight: 1.5 }}>
        {detectedHardware.length > 0
          ? `Detected: ${detectedHardware.join(", ")}`
          : isDesktop
            ? "No USB logic analyzer detected. You can also drop a .sr file onto this window."
            : "Browser preview: live hardware needs the desktop app. You can also drop a .sr file here."}
      </div>
    </main>
  );
}
