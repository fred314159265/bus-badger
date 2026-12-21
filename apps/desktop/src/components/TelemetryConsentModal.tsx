import { useEffect, useRef, useState } from "react";
import { ShieldCheck, X } from "lucide-react";
import {
  previewTelemetrySample,
  type TelemetryStatus,
} from "../backend/api";

interface TelemetryConsentModalProps {
  status: TelemetryStatus;
  mode?: "first_run" | "info";
  onDecide: (decision: "enabled" | "disabled") => void;
  onClose?: () => void;
}

export function TelemetryConsentModal({
  status,
  mode = "first_run",
  onDecide,
  onClose,
}: TelemetryConsentModalProps) {
  const panelRef = useRef<HTMLDivElement>(null);
  const [sample, setSample] = useState<string | null>(null);
  const [sampleError, setSampleError] = useState<string | null>(null);
  const sampleRequestedRef = useRef<boolean>(false);

  const decideRef = useRef(onDecide);
  decideRef.current = onDecide;
  const closeRef = useRef(onClose);
  closeRef.current = onClose;
  const modeRef = useRef(mode);
  modeRef.current = mode;

  const dismiss = () => {
    // Escape / backdrop / X must NEVER implicitly enable telemetry.
    if (modeRef.current === "first_run") {
      decideRef.current("disabled");
    } else {
      closeRef.current?.();
    }
  };
  const dismissRef = useRef(dismiss);
  dismissRef.current = dismiss;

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
      if (e.key === "Escape") {
        e.preventDefault();
        e.stopPropagation();
        dismissRef.current();
        return;
      }
      if (e.key === "Tab") {
        const list = focusables();
        if (list.length === 0) {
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
      window.removeEventListener("keydown", onKeyDown, true);
      previouslyFocused?.focus?.();
    };
  }, []);

  const handleSampleToggle = (e: React.SyntheticEvent<HTMLDetailsElement>) => {
    const open = (e.currentTarget as HTMLDetailsElement).open;
    if (!open || sampleRequestedRef.current) return;
    sampleRequestedRef.current = true;
    setSampleError(null);
    previewTelemetrySample()
      .then((text) => setSample(text))
      .catch((err: unknown) => {
        sampleRequestedRef.current = false;
        setSampleError(err instanceof Error ? err.message : String(err));
      });
  };

  return (
    <div
      className="modal-backdrop"
      role="dialog"
      aria-modal="true"
      aria-label="Anonymous crash and error reports"
      onClick={(e) => {
        if (e.target === e.currentTarget) dismiss();
      }}
    >
      <div className="modal-panel" ref={panelRef} tabIndex={-1} style={{ width: 640 }}>
        <div className="inspector-header">
          <span style={{ display: "inline-flex", alignItems: "center", gap: 6 }}>
            <ShieldCheck size={14} style={{ color: "var(--accent)" }} /> Anonymous Crash &amp;
            Error Reports
          </span>
          <button
            type="button"
            className="btn-icon ghost"
            onClick={dismiss}
            aria-label="Close telemetry consent"
          >
            <X size={14} />
          </button>
        </div>

        <div style={{ display: "flex", flexDirection: "column" }}>
          <div className="analyzer-item" style={{ padding: "12px 14px", gap: 8 }}>
            <div style={{ fontSize: 12.5, lineHeight: 1.5, color: "var(--text-primary)" }}>
              <strong>Zero telemetry is sent unless you explicitly opt in.</strong>
            </div>
            <div style={{ fontSize: 11.5, lineHeight: 1.5, color: "var(--text-secondary)" }}>
              Bus Badger works fully offline. If you enable anonymous error reports, only
              scrubbed crash and error diagnostics are sent — never your captures or your
              decoder source. You can change this anytime in Settings.
            </div>

            {status.env_disabled && (
              <div style={{ fontSize: 11.5, color: "var(--text-secondary)" }}>
                Disabled by {status.env_disabled_reason ?? "environment variable"}.
              </div>
            )}

            <div className="telemetry-compare-grid">
              <div className="telemetry-compare-col">
                <h4>What IS sent</h4>
                <div style={{ fontSize: 11, color: "var(--text-muted)", marginTop: 2 }}>
                  Only on errors/crashes, and only if enabled:
                </div>
                <ul>
                  <li>App version</li>
                  <li>OS &amp; architecture</li>
                  <li>Scrubbed error message &amp; stack trace</li>
                  <li>Last 20 sanitized diagnostic log lines</li>
                  <li>Random anonymous install ID (cleared when turned off)</li>
                </ul>
              </div>
              <div className="telemetry-compare-col">
                <h4>What is NEVER sent</h4>
                <ul>
                  <li>Waveforms or `.sr` captures</li>
                  <li>Channel names</li>
                  <li>Decoded bus frames</li>
                  <li>Custom JS decoder source</li>
                  <li>File paths or usernames</li>
                  <li>USB serial numbers</li>
                  <li>Hostnames or tokens</li>
                </ul>
              </div>
            </div>

            {!status.endpoint_configured && (
              <div style={{ fontSize: 11.5, color: "var(--text-secondary)", lineHeight: 1.5 }}>
                Note: This build has no telemetry endpoint configured, so nothing leaves
                your computer even if enabled.
              </div>
            )}

            <details onToggle={handleSampleToggle}>
              <summary style={{ cursor: "pointer", fontSize: 12, fontWeight: 600 }}>
                Inspect exact sample payload
              </summary>
              <pre className="telemetry-sample-pre" aria-live="polite">
                {sampleError
                  ? `Sample payload unavailable: ${sampleError}`
                  : (sample ?? "Loading sample payload…")}
              </pre>
            </details>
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
            {mode === "first_run" ? (
              <>
                <button
                  type="button"
                  className="btn-chip outlined"
                  onClick={() => onDecide("disabled")}
                  data-autofocus
                >
                  No thanks (Keep Offline)
                </button>
                <button
                  type="button"
                  className="btn-primary"
                  onClick={() => onDecide("enabled")}
                >
                  Enable Anonymous Error Reports
                </button>
              </>
            ) : (
              <>
                <span style={{ fontSize: 11, color: "var(--text-muted)" }}>
                  Toggle anonymous reports anytime in Settings → Diagnostics &amp; Privacy.
                </span>
                <button
                  type="button"
                  className="btn-primary"
                  onClick={() => onClose?.()}
                  data-autofocus
                >
                  Close
                </button>
              </>
            )}
          </div>
        </div>
      </div>
    </div>
  );
}
