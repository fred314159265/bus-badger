import { useRef } from "react";
import { AlertTriangle, X } from "lucide-react";
import { useFocusTrap } from "../hooks/useFocusTrap";

interface CloseTabConfirmModalProps {
  tabTitle: string;
  /** The tab has unsaved work: a hardware capture or edits since the last save. */
  unsaved: boolean;
  /** A capture is still running on the tab. */
  capturing: boolean;
  onCancel: () => void;
  onDiscard: () => void;
  onSaveAndClose: () => void;
}

/** Asks before a tab with unsaved work (or a running capture) is closed. */
export function CloseTabConfirmModal({
  tabTitle,
  unsaved,
  capturing,
  onCancel,
  onDiscard,
  onSaveAndClose,
}: CloseTabConfirmModalProps) {
  const panelRef = useRef<HTMLDivElement>(null);
  useFocusTrap(panelRef);

  const message = capturing
    ? "A capture is still running on this tab. Closing it stops the capture and discards the data acquired so far."
    : "This tab has changes that are not saved: a capture that was never written to disk, or edits to markers, decoders, scripts, channels or groups since the last save.";

  return (
    <div
      className="modal-backdrop"
      role="alertdialog"
      aria-modal="true"
      aria-label={`Close ${tabTitle}?`}
      onClick={(e) => {
        if (e.target === e.currentTarget) onCancel();
      }}
    >
      <div className="modal-panel" ref={panelRef} tabIndex={-1} style={{ width: 440 }}>
        <div className="inspector-header">
          <span style={{ display: "inline-flex", alignItems: "center", gap: 6 }}>
            <AlertTriangle size={14} style={{ color: "var(--status-warn)" }} />
            {capturing ? "Stop capture and close tab?" : "Close without saving?"}
          </span>
          <button
            type="button"
            className="btn-icon ghost"
            onClick={onCancel}
            aria-label="Cancel closing the tab"
          >
            <X size={14} />
          </button>
        </div>

        <div className="analyzer-item" style={{ padding: "12px 14px", borderBottom: "none" }}>
          <div style={{ fontWeight: 600, fontSize: 12.5, overflowWrap: "anywhere" }}>{tabTitle}</div>
          <div style={{ fontSize: 12, color: "var(--text-secondary)", lineHeight: 1.5 }}>
            {message}
          </div>
        </div>

        <div
          style={{
            display: "flex",
            justifyContent: "flex-end",
            gap: 6,
            padding: "10px 14px",
            borderTop: "1px solid var(--border-subtle)",
          }}
        >
          <button type="button" className="btn-chip outlined" onClick={onCancel} data-autofocus>
            Cancel
          </button>
          <button type="button" className="btn-danger" onClick={onDiscard}>
            {capturing ? "Stop & Close" : "Close Without Saving"}
          </button>
          {unsaved && !capturing && (
            <button type="button" className="btn-primary" onClick={onSaveAndClose}>
              Save &amp; Close
            </button>
          )}
        </div>
      </div>
    </div>
  );
}
