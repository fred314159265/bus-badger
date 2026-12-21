import { useEffect, useRef, useState } from "react";
import { Bug, Copy, Download, Loader2, X } from "lucide-react";
import {
  exportDiagnosticsBundle,
  getSanitizedDoctorSummary,
  isTauriRuntime,
  openGitHubIssueUrl,
  pickSaveDiagnosticsZipPath,
  type CrashReport,
} from "../backend/api";
import { formatBytes, formatDuration, type CaptureTab } from "../types/studio";
import {
  buildGitHubIssueUrl,
  formatEnvironmentMarkdown,
} from "../utils/diagnostics";
import { serializeSessionJson } from "./ExportModal";

interface DiagnosticsModalProps {
  tab: CaptureTab;
  pendingCrashes: CrashReport[];
  viewportStart: number;
  viewportEnd: number;
  onClose: () => void;
  onNotify: (msg: string) => void;
}

type IssueTemplate = "desktop-crash.yml" | "hardware-usb.yml" | "decoder-bug.yml";

const MAX_SLICE_SAMPLES = 2_000_000;

function countTrue(
  summary: Record<string, unknown> | null,
  key: string,
  flag: string
): { hit: number; total: number } {
  const raw = summary?.[key];
  if (!Array.isArray(raw)) return { hit: 0, total: 0 };
  return {
    hit: raw.filter(
      (it) =>
        typeof it === "object" &&
        it !== null &&
        (it as Record<string, unknown>)[flag] === true
    ).length,
    total: raw.length,
  };
}

function deviceLabel(d: Record<string, unknown>): string {
  const model =
    typeof d.model === "string"
      ? d.model
      : typeof d.name === "string"
        ? d.name
        : "Unknown device";
  const vidPid =
    typeof d.usb_vid_pid === "string"
      ? d.usb_vid_pid
      : typeof d.vid_pid === "string"
        ? d.vid_pid
        : null;
  return vidPid ? `${model} (${vidPid})` : model;
}

export function DiagnosticsModal({
  tab,
  pendingCrashes,
  viewportStart,
  viewportEnd,
  onClose,
  onNotify,
}: DiagnosticsModalProps) {
  const panelRef = useRef<HTMLDivElement>(null);
  const busyRef = useRef<boolean>(false);
  const mountedRef = useRef<boolean>(true);
  const onCloseRef = useRef(onClose);
  onCloseRef.current = onClose;

  const [summary, setSummary] = useState<Record<string, unknown> | null>(null);
  const [summaryError, setSummaryError] = useState<string | null>(null);
  const [includeReproducer, setIncludeReproducer] = useState<boolean>(false);
  const [includeJsSource, setIncludeJsSource] = useState<boolean>(false);
  const [rangeChoice, setRangeChoice] = useState<"viewport" | "cursor">("viewport");
  const [issueTemplate, setIssueTemplate] =
    useState<IssueTemplate>("desktop-crash.yml");
  const [busy, setBusy] = useState<boolean>(false);
  const [exportNote, setExportNote] = useState<string | null>(null);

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
        if (!busyRef.current) onCloseRef.current();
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
      mountedRef.current = false;
      window.removeEventListener("keydown", onKeyDown, true);
      previouslyFocused?.focus?.();
    };
  }, []);

  useEffect(() => {
    let cancelled = false;
    getSanitizedDoctorSummary()
      .then((s) => {
        if (!cancelled) setSummary(s);
      })
      .catch((err: unknown) => {
        if (!cancelled) {
          setSummaryError(err instanceof Error ? err.message : String(err));
        }
      });
    return () => {
      cancelled = true;
    };
  }, []);

  const version =
    typeof summary?.version === "string" ? summary.version : "unknown";
  const osArch =
    summary === null
      ? "—"
      : `${typeof summary.os === "string" ? summary.os : "unknown"} / ${
          typeof summary.arch === "string" ? summary.arch : "unknown"
        }`;
  const devices: Record<string, unknown>[] = Array.isArray(summary?.detected_devices)
    ? summary.detected_devices.filter(
        (d): d is Record<string, unknown> =>
          typeof d === "object" && d !== null
      )
    : [];
  const fx2 = countTrue(summary, "fx2lafw_profiles", "installed");
  const dslogic = countTrue(summary, "dslogic_bitstreams", "available");

  const cursorLo = Math.min(tab.cursorA.sample, tab.cursorB.sample);
  const cursorHi = Math.max(tab.cursorA.sample, tab.cursorB.sample);
  const cursorAvailable = tab.cursorsEnabled && cursorHi !== cursorLo;

  const viewportSpan = Math.max(0, viewportEnd - viewportStart);
  const cursorSpan = Math.max(0, cursorHi - cursorLo);
  const activeSpan = rangeChoice === "cursor" ? cursorSpan : viewportSpan;
  const activeCapped = activeSpan > MAX_SLICE_SAMPLES;

  const handleExport = async () => {
    if (busyRef.current) return;
    if (!isTauriRuntime()) {
      onNotify(
        "Diagnostics bundle export requires the desktop app (browser preview mode)."
      );
      return;
    }
    busyRef.current = true;
    setBusy(true);
    setExportNote(null);
    try {
      const date = new Date().toISOString().slice(0, 10);
      const dest = await pickSaveDiagnosticsZipPath(
        `bus-badger-diagnostics-${date}.zip`
      );
      if (!dest) return;
      let sliceStart: number | null = null;
      let sliceEnd: number | null = null;
      if (includeReproducer) {
        if (rangeChoice === "cursor") {
          sliceStart = cursorLo;
          sliceEnd = cursorLo + Math.min(cursorSpan, MAX_SLICE_SAMPLES);
        } else {
          sliceStart = viewportStart;
          sliceEnd = viewportStart + Math.min(viewportSpan, MAX_SLICE_SAMPLES);
        }
      }
      const result = await exportDiagnosticsBundle({
        dest_path: dest,
        session_id: includeReproducer ? tab.id : null,
        slice_start: sliceStart,
        slice_end: sliceEnd,
        session_json: includeReproducer ? serializeSessionJson(tab) : null,
        include_js_source: includeReproducer ? includeJsSource : false,
      });
      if (!mountedRef.current) return;
      const msg = `Exported diagnostics bundle (${result.entries.length} entr${result.entries.length === 1 ? "y" : "ies"}, ${formatBytes(result.size_bytes)}) to ${result.path}`;
      setExportNote(msg);
      onNotify(msg);
    } catch (err) {
      if (!mountedRef.current) return;
      onNotify(`Diagnostics export failed: ${String(err)}`);
    } finally {
      busyRef.current = false;
      if (mountedRef.current) setBusy(false);
    }
  };

  const handleCopySummary = async () => {
    try {
      await navigator.clipboard.writeText(
        formatEnvironmentMarkdown(summary ?? {})
      );
      onNotify("Copied environment summary to clipboard");
    } catch {
      onNotify("Clipboard write failed — copy the environment summary manually");
    }
  };

  const handleOpenGitHubIssue = async () => {
    const latest = pendingCrashes[0];
    const url = buildGitHubIssueUrl({
      template: issueTemplate,
      title:
        issueTemplate === "hardware-usb.yml"
          ? "Hardware / USB issue"
          : issueTemplate === "decoder-bug.yml"
            ? "Protocol decoder issue"
            : latest
              ? `Crash report: ${latest.message.slice(0, 120)}`
              : "Bus Badger bug report",
      version: typeof summary?.version === "string" ? summary.version : undefined,
      environment: formatEnvironmentMarkdown(summary ?? {}),
      summary: latest
        ? `${latest.source}: ${latest.message.slice(0, 600)}`
        : `Reported from Bus Badger diagnostics (${tab.channels.length} channels, ${tab.recordedSampleCount.toLocaleString()} samples).`,
      steps: "1. Opened Diagnostics from Bus Badger\n2. Attached environment summary / exported bundle as needed.",
    });
    try {
      await openGitHubIssueUrl(url);
      onNotify("Opened pre-filled GitHub issue form in your browser");
    } catch (err) {
      onNotify(`Could not open GitHub issue: ${String(err)}`);
    }
  };

  return (
    <div
      className="modal-backdrop"
      role="dialog"
      aria-modal="true"
      aria-label="Report bug and export diagnostics"
      onClick={(e) => {
        if (e.target === e.currentTarget && !busyRef.current) onClose();
      }}
    >
      <div className="modal-panel" ref={panelRef} tabIndex={-1} style={{ width: 600 }}>
        <div className="inspector-header">
          <span style={{ display: "inline-flex", alignItems: "center", gap: 6 }}>
            <Bug size={14} style={{ color: "var(--accent)" }} /> Report Bug &amp; Export
            Diagnostics
          </span>
          <button
            type="button"
            className="btn-icon ghost"
            onClick={onClose}
            disabled={busy}
            aria-label="Close diagnostics"
          >
            <X size={14} />
          </button>
        </div>

        <div style={{ display: "flex", flexDirection: "column" }}>
          <div className="analyzer-item" style={{ padding: "12px 14px", gap: 8 }}>
            <div className="diagnostics-summary-box" aria-live="polite">
              <div style={{ display: "flex", justifyContent: "space-between", gap: 8 }}>
                <span>Bus Badger version</span>
                <span className="mono" style={{ color: "var(--text-primary)" }}>
                  {summary === null && !summaryError ? "Loading…" : version}
                </span>
              </div>
              <div style={{ display: "flex", justifyContent: "space-between", gap: 8 }}>
                <span>OS / arch</span>
                <span className="mono" style={{ color: "var(--text-primary)" }}>
                  {osArch}
                </span>
              </div>
              <div>
                <span>
                  Detected USB devices ({devices.length}) — model + VID:PID only, no serials
                </span>
                {devices.length > 0 && (
                  <ul style={{ margin: "4px 0 0", paddingLeft: 16 }}>
                    {devices.map((d, i) => (
                      <li key={i} className="mono" style={{ fontSize: 11 }}>
                        {deviceLabel(d)}
                      </li>
                    ))}
                  </ul>
                )}
              </div>
              <div style={{ display: "flex", justifyContent: "space-between", gap: 8 }}>
                <span>FX2LAFW firmware installed</span>
                <span className="mono" style={{ color: "var(--status-ok)" }}>
                  {fx2.hit}/{fx2.total}
                </span>
              </div>
              <div style={{ display: "flex", justifyContent: "space-between", gap: 8 }}>
                <span>DSLogic bitstreams available</span>
                <span className="mono" style={{ color: "var(--status-ok)" }}>
                  {dslogic.hit}/{dslogic.total}
                </span>
              </div>
              <div style={{ display: "flex", justifyContent: "space-between", gap: 8 }}>
                <span>Pending crash reports</span>
                <span className="mono" style={{ color: "var(--text-primary)" }}>
                  {pendingCrashes.length}
                </span>
              </div>
              {summaryError && (
                <div role="alert" style={{ color: "var(--status-err)" }}>
                  Environment summary unavailable: {summaryError}
                </div>
              )}
            </div>

            <div className="diagnostics-option-card">
              <label
                style={{
                  display: "inline-flex",
                  alignItems: "flex-start",
                  gap: 8,
                  fontSize: 12,
                  fontWeight: 600,
                  cursor: "pointer",
                }}
              >
                <input
                  type="checkbox"
                  checked={includeReproducer}
                  onChange={(e) => setIncludeReproducer(e.target.checked)}
                />
                <span>Include trimmed `.sr` reproducer slice</span>
              </label>
              <div style={{ fontSize: 11, color: "var(--text-secondary)", marginTop: 4 }}>
                Off by default. When on, only the selected sample range is packed into the
                bundle — never the full capture.
              </div>

              {includeReproducer && (
                <div style={{ display: "flex", flexDirection: "column", gap: 6, marginTop: 8 }}>
                  <label style={{ display: "inline-flex", alignItems: "center", gap: 8, fontSize: 12 }}>
                    <input
                      type="radio"
                      name="diagnostics-slice-range"
                      checked={rangeChoice === "viewport"}
                      onChange={() => setRangeChoice("viewport")}
                    />
                    <span>
                      Active Viewport ({viewportStart.toLocaleString()}..
                      {viewportEnd.toLocaleString()})
                    </span>
                  </label>
                  <label
                    style={{
                      display: "inline-flex",
                      alignItems: "center",
                      gap: 8,
                      fontSize: 12,
                      opacity: cursorAvailable ? 1 : 0.5,
                    }}
                  >
                    <input
                      type="radio"
                      name="diagnostics-slice-range"
                      checked={rangeChoice === "cursor"}
                      disabled={!cursorAvailable}
                      onChange={() => setRangeChoice("cursor")}
                    />
                    <span>
                      Cursor A–B Range ({cursorLo.toLocaleString()}..
                      {cursorHi.toLocaleString()})
                    </span>
                  </label>
                  {!cursorAvailable && (
                    <div style={{ fontSize: 11, color: "var(--text-muted)" }}>
                      Enable cursors and move A and B apart to use the cursor range.
                    </div>
                  )}
                  <div className="mono" style={{ fontSize: 11, color: "var(--text-secondary)" }}>
                    {Math.min(activeSpan, MAX_SLICE_SAMPLES).toLocaleString()} samples ·{" "}
                    {formatDuration(
                      Math.min(activeSpan, MAX_SLICE_SAMPLES),
                      tab.recordedSampleRate
                    )}
                    {activeCapped &&
                      ` — capped to ${MAX_SLICE_SAMPLES.toLocaleString()} samples`}
                  </div>

                  <label
                    style={{
                      display: "inline-flex",
                      alignItems: "flex-start",
                      gap: 8,
                      fontSize: 12,
                      cursor: "pointer",
                      marginTop: 4,
                    }}
                  >
                    <input
                      type="checkbox"
                      checked={includeJsSource}
                      onChange={(e) => setIncludeJsSource(e.target.checked)}
                    />
                    <span>Include custom JS decoder source</span>
                  </label>
                  <div style={{ fontSize: 11, color: "var(--text-secondary)" }}>
                    Off by default — custom JS decoder source is stripped from diagnostics
                    bundles unless you explicitly opt in here.
                  </div>
                </div>
              )}
            </div>

            <label style={{ display: "flex", flexDirection: "column", gap: 4, fontSize: 12 }}>
              <span style={{ fontWeight: 600 }}>GitHub issue type</span>
              <select
                className="analyzer-config-select"
                style={{ height: 28 }}
                value={issueTemplate}
                onChange={(e) => setIssueTemplate(e.target.value as IssueTemplate)}
              >
                <option value="desktop-crash.yml">Crash / UI Bug</option>
                <option value="hardware-usb.yml">Hardware / USB</option>
                <option value="decoder-bug.yml">Protocol Decoder</option>
              </select>
            </label>

            {exportNote && (
              <div
                role="status"
                style={{
                  padding: "8px 10px",
                  borderRadius: 6,
                  background: "var(--bg-elevated)",
                  border: "1px solid var(--border-subtle)",
                  fontSize: 11.5,
                  color: "var(--status-ok)",
                  wordBreak: "break-all",
                }}
              >
                {exportNote}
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
            <div style={{ display: "flex", alignItems: "center", gap: 8, flexWrap: "wrap" }}>
              <button
                type="button"
                className="btn-chip outlined"
                onClick={handleCopySummary}
                disabled={busy}
              >
                <Copy size={12} /> Copy Environment Summary
              </button>
              <button
                type="button"
                className="btn-chip outlined"
                onClick={() => void handleOpenGitHubIssue()}
                disabled={busy}
              >
                <Bug size={12} /> Open GitHub Issue
              </button>
            </div>
            <div style={{ display: "flex", alignItems: "center", gap: 8 }}>
              <button type="button" className="btn-chip" onClick={onClose} disabled={busy}>
                Close
              </button>
              <button
                type="button"
                className="btn-primary"
                onClick={() => void handleExport()}
                disabled={busy}
                data-autofocus
              >
                {busy ? <Loader2 size={12} className="spin" /> : <Download size={12} />}{" "}
                Export Diagnostics (.zip)
              </button>
            </div>
          </div>
        </div>
      </div>
    </div>
  );
}
