import { useEffect, useRef } from "react";
import { AlertTriangle, X } from "lucide-react";
import { useFocusTrap } from "../hooks/useFocusTrap";

interface QuitConfirmModalProps {
  /** Tabs that would lose something. */
  tabs: { id: string; title: string; capturing: boolean }[];
  saving: boolean;
  onCancel: () => void;
  onDiscard: () => void;
  onSaveAll: () => void;
}

/** Asks before the app quits with unsaved captures or a capture still running. */
export function QuitConfirmModal({
  tabs,
  saving,
  onCancel,
  onDiscard,
  onSaveAll,
}: QuitConfirmModalProps) {
  const panelRef = useRef<HTMLDivElement>(null);
  useFocusTrap(panelRef);
  const capturing = tabs.some((t) => t.capturing);

  useEffect(() => {
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key !== "Escape" || saving) return;
      e.preventDefault();
      e.stopPropagation();
      onCancel();
    };
    window.addEventListener("keydown", onKeyDown, true);
    return () => window.removeEventListener("keydown", onKeyDown, true);
  }, [onCancel, saving]);

  return (
    <div className="modal-backdrop" role="alertdialog" aria-modal="true" aria-label="Quit Bus Badger?">
      <div className="modal-panel" ref={panelRef} tabIndex={-1} style={{ width: 440 }}>
        <div className="inspector-header">
          <span style={{ display: "inline-flex", alignItems: "center", gap: 6 }}>
            <AlertTriangle size={14} style={{ color: "var(--status-warn)" }} />
            {capturing ? "Stop capture and quit?" : "Quit without saving?"}
          </span>
          <button
            type="button"
            className="btn-icon ghost"
            onClick={onCancel}
            disabled={saving}
            aria-label="Cancel quitting"
          >
            <X size={14} />
          </button>
        </div>

        <div className="analyzer-item" style={{ padding: "12px 14px", borderBottom: "none" }}>
          <div style={{ fontSize: 12, color: "var(--text-secondary)", lineHeight: 1.5 }}>
            {capturing
              ? "A capture is still running. Quitting stops it and loses everything that is not saved:"
              : "These tabs have changes that are not saved:"}
          </div>
          <ul style={{ margin: "8px 0 0", paddingLeft: 18, fontSize: 12.5, overflowWrap: "anywhere" }}>
            {tabs.map((t) => (
              <li key={t.id}>
                {t.title}
                {t.capturing ? " (capturing)" : ""}
              </li>
            ))}
          </ul>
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
          <button
            type="button"
            className="btn-chip outlined"
            onClick={onCancel}
            disabled={saving}
            data-autofocus
          >
            Cancel
          </button>
          <button type="button" className="btn-danger" onClick={onDiscard} disabled={saving}>
            {capturing ? "Stop & Quit" : "Quit Without Saving"}
          </button>
          {!capturing && (
            <button type="button" className="btn-primary" onClick={onSaveAll} disabled={saving}>
              {saving ? "Saving…" : "Save All & Quit"}
            </button>
          )}
        </div>
      </div>
    </div>
  );
}
