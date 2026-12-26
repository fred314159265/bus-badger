import type { CrashReport } from "../backend/api";

interface CrashReportBannerProps {
  crash: CrashReport;
  pendingCount: number;
  canSend: boolean;
  /** Absent while no capture is open: the export needs one. */
  onExport?: () => void;
  onSend: () => void;
  onDismiss: () => void;
}

/** Tells about a crash of an earlier run (non-intrusive, dismissible). */
export function CrashReportBanner({
  crash,
  pendingCount,
  canSend,
  onExport,
  onSend,
  onDismiss,
}: CrashReportBannerProps) {
  return (
    <div className="crash-recovery-banner" role="status">
      <span className="crash-recovery-banner-text">
        <strong style={{ color: "var(--text-primary)" }}>
          Previous crash detected ({pendingCount} pending):
        </strong>{" "}
        {crash.source}: {crash.message.slice(0, 160)}
        {crash.message.length > 160 ? "…" : ""}
      </span>
      {onExport && (
        <button
          type="button"
          className="btn-chip outlined"
          onClick={onExport}
        >
          Export &amp; Report Bug
        </button>
      )}
      {canSend && (
        <button
          type="button"
          className="btn-chip outlined"
          onClick={onSend}
        >
          Send Report
        </button>
      )}
      <button type="button" className="btn-chip" onClick={onDismiss}>
        Dismiss
      </button>
    </div>
  );
}
