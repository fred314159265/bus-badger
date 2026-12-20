import { useEffect, useRef, useState } from "react";
import { AlertCircle, Cpu, Download, FolderOpen, Loader2, ShieldCheck, X } from "lucide-react";
import {
  importFx2FirmwareFile,
  installFx2Firmware,
  pickOpenFirmwarePath,
  type FirmwareRequiredPayload,
  type Fx2FirmwareInstallResult,
} from "../backend/api";

interface FirmwareInstallModalProps {
  payload: FirmwareRequiredPayload;
  onInstalled: (result: Fx2FirmwareInstallResult) => void;
  onClose: () => void;
}

export function FirmwareInstallModal({
  payload,
  onInstalled,
  onClose,
}: FirmwareInstallModalProps) {
  const [busyMode, setBusyMode] = useState<"download" | "import" | null>(null);
  const [errorMsg, setErrorMsg] = useState<string | null>(null);
  const panelRef = useRef<HTMLDivElement>(null);
  const busyRef = useRef<boolean>(false);
  const mountedRef = useRef<boolean>(true);
  const onCloseRef = useRef(onClose);
  onCloseRef.current = onClose;

  useEffect(() => {
    mountedRef.current = true;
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
      if (e.key === "Escape") {
        e.preventDefault();
        e.stopPropagation();
        if (!busyRef.current) {
          onCloseRef.current();
        }
        return;
      }
      if (e.key === "Tab") {
        const list = focusables();
        if (list.length === 0) {
          // While busy (all buttons disabled), keep focus contained on the modal panel itself.
          e.preventDefault();
          panel?.focus();
          return;
        }
        const first = list[0];
        const last = list[list.length - 1];
        if (e.shiftKey && document.activeElement === first) {
          e.preventDefault();
          last.focus();
        } else if (!e.shiftKey && document.activeElement === last) {
          e.preventDefault();
          first.focus();
        }
      }
    };

    window.addEventListener("keydown", onKeyDown, true);
    return () => {
      mountedRef.current = false;
      window.removeEventListener("keydown", onKeyDown, true);
      previouslyFocused?.focus?.();
    };
  }, []);

  // Keep focus inside the dialog panel while all action buttons are disabled.
  useEffect(() => {
    if (busyMode !== null) {
      panelRef.current?.focus();
    }
  }, [busyMode]);

  const handleDownload = async () => {
    if (busyRef.current) return;
    busyRef.current = true;
    setBusyMode("download");
    setErrorMsg(null);
    try {
      const result = await installFx2Firmware();
      if (!mountedRef.current) return;
      onInstalled(result);
    } catch (err) {
      if (!mountedRef.current) return;
      setErrorMsg(err instanceof Error ? err.message : String(err));
      busyRef.current = false;
      setBusyMode(null);
    }
  };

  const handleImportLocal = async () => {
    if (busyRef.current) return;
    busyRef.current = true;
    setBusyMode("import");
    setErrorMsg(null);
    try {
      const selected = await pickOpenFirmwarePath();
      if (!mountedRef.current) return;
      if (!selected) {
        busyRef.current = false;
        setBusyMode(null);
        return;
      }
      const result = await importFx2FirmwareFile(selected, payload.filename);
      if (!mountedRef.current) return;
      onInstalled(result);
    } catch (err) {
      if (!mountedRef.current) return;
      setErrorMsg(err instanceof Error ? err.message : String(err));
      busyRef.current = false;
      setBusyMode(null);
    }
  };

  const isChecksumError = errorMsg !== null && /sha-?256|checksum|unsafe|duplicate/i.test(errorMsg);
  const cleanError = errorMsg ? errorMsg.replace(/\.+$/, "") : null;

  return (
    <div
      className="modal-backdrop"
      role="dialog"
      aria-modal="true"
      aria-label="Install FX2LP Firmware"
      onClick={(e) => {
        if (e.target === e.currentTarget && !busyRef.current) onClose();
      }}
    >
      <div className="modal-panel" ref={panelRef} tabIndex={-1} style={{ width: 490 }}>
        <div className="inspector-header">
          <span style={{ display: "inline-flex", alignItems: "center", gap: 6 }}>
            <Cpu size={14} style={{ color: "var(--accent)" }} /> FX2LP Firmware Required
          </span>
          <button
            type="button"
            className="btn-icon ghost"
            onClick={onClose}
            disabled={busyMode !== null}
            aria-label="Close firmware prompt"
          >
            <X size={14} />
          </button>
        </div>

        <div style={{ display: "flex", flexDirection: "column" }}>
          <div className="analyzer-item" style={{ padding: "12px 14px", gap: 8 }}>
            <div style={{ fontSize: 12.5, lineHeight: 1.5, color: "var(--text-primary)" }}>
              <strong>{payload.model}</strong> boots with empty RAM and needs{" "}
              <code className="mono">{payload.filename}</code> uploaded over USB before capturing.
            </div>
            <div style={{ fontSize: 11.5, lineHeight: 1.5, color: "var(--text-secondary)" }}>
              Bus Badger can download the official{" "}
              <code className="mono">sigrok-firmware-fx2lafw v{payload.releaseVersion}</code>{" "}
              package (~55 KB, <code className="mono">{payload.license}</code>) from{" "}
              <code className="mono">sigrok.org</code> once and cache it locally so future
              captures upload automatically.
            </div>

            <div
              style={{
                display: "flex",
                flexDirection: "column",
                gap: 4,
                padding: "8px 10px",
                borderRadius: 6,
                background: "var(--bg-elevated)",
                border: "1px solid var(--border-subtle)",
                fontSize: 11,
                color: "var(--text-secondary)",
              }}
            >
              <div style={{ display: "inline-flex", alignItems: "center", gap: 6 }}>
                <ShieldCheck size={12} style={{ color: "var(--status-ok)", flexShrink: 0 }} />
                <span>SHA-256 checksum verified before installation</span>
              </div>
              {payload.installDir && (
                <div style={{ wordBreak: "break-all" }}>
                  Cache folder: <code className="mono">{payload.installDir}</code>
                </div>
              )}
            </div>

            {cleanError && (
              <div
                role="alert"
                style={{
                  display: "flex",
                  alignItems: "flex-start",
                  gap: 6,
                  padding: "8px 10px",
                  borderRadius: 6,
                  background: "rgba(239, 68, 68, 0.12)",
                  border: "1px solid rgba(239, 68, 68, 0.35)",
                  color: "var(--status-error, #f87171)",
                  fontSize: 11.5,
                  lineHeight: 1.45,
                }}
              >
                <AlertCircle size={13} style={{ flexShrink: 0, marginTop: 2 }} />
                <div style={{ display: "flex", flexDirection: "column", gap: 4 }}>
                  <span>{cleanError}.</span>
                  {!isChecksumError && (
                    <span style={{ color: "var(--text-secondary)", fontSize: 11 }}>
                      Offline? Download manually from{" "}
                      <code className="mono" style={{ wordBreak: "break-all" }}>
                        {payload.releaseUrl}
                      </code>{" "}
                      and import it with <strong>Choose Local File…</strong>
                    </span>
                  )}
                </div>
              </div>
            )}
          </div>

          <div
            style={{
              display: "flex",
              alignItems: "center",
              justifyContent: "space-between",
              gap: 8,
              padding: "10px 14px",
              borderTop: "1px solid var(--border-subtle)",
              flexWrap: "wrap",
            }}
          >
            <button
              type="button"
              className="btn-chip outlined"
              onClick={() => void handleImportLocal()}
              disabled={busyMode !== null}
            >
              {busyMode === "import" ? (
                <Loader2 size={12} className="spin" />
              ) : (
                <FolderOpen size={12} />
              )}{" "}
              Choose Local File…
            </button>

            <div style={{ display: "flex", alignItems: "center", gap: 8 }}>
              <button
                type="button"
                className="btn-chip"
                onClick={onClose}
                disabled={busyMode !== null}
              >
                Cancel
              </button>
              <button
                type="button"
                className="btn-primary"
                onClick={() => void handleDownload()}
                disabled={busyMode !== null}
                data-autofocus
              >
                {busyMode === "download" ? (
                  <>
                    <Loader2 size={12} className="spin" /> Downloading…
                  </>
                ) : (
                  <>
                    <Download size={12} /> Download & Install
                  </>
                )}
              </button>
            </div>
          </div>
        </div>
      </div>
    </div>
  );
}
