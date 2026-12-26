import { Component, type ErrorInfo, type ReactNode } from "react";
import { AlertTriangle, Bug, Copy, Download, RotateCcw } from "lucide-react";
import {
  exportDiagnosticsBundle,
  isTauriRuntime,
  openGitHubIssueUrl,
  pickSaveDiagnosticsZipPath,
  reportFrontendCrash,
} from "../backend/api";
import {
  buildGitHubIssueUrl,
  readCrashRecoverySnapshot,
  type CrashRecoveryScript,
} from "../utils/diagnostics";

interface ErrorBoundaryProps {
  children: ReactNode;
  boundaryName?: string;
}

interface ErrorBoundaryState {
  hasError: boolean;
  error: Error | null;
  recoveryScripts: CrashRecoveryScript[];
  statusNote: string | null;
}

export class ErrorBoundary extends Component<ErrorBoundaryProps, ErrorBoundaryState> {
  state: ErrorBoundaryState = {
    hasError: false,
    error: null,
    recoveryScripts: [],
    statusNote: null,
  };

  static getDerivedStateFromError(error: Error): Partial<ErrorBoundaryState> {
    return { hasError: true, error };
  }

  componentDidCatch(error: Error, errorInfo: ErrorInfo): void {
    const source = `react.${this.props.boundaryName ?? "ErrorBoundary"}`;
    void reportFrontendCrash(
      "react_error",
      source,
      error.message,
      error.stack ?? errorInfo.componentStack ?? null
    );
    let scripts: CrashRecoveryScript[] = [];
    try {
      scripts = readCrashRecoverySnapshot();
    } catch {
      scripts = [];
    }
    this.setState({ recoveryScripts: scripts });
  }

  private copyText = async (text: string, note: string) => {
    try {
      await navigator.clipboard.writeText(text);
      this.setState({ statusNote: note });
    } catch {
      this.setState({
        statusNote: "Clipboard unavailable — copy the crash details manually.",
      });
    }
  };

  private handleCopyScripts = () => {
    const text = this.state.recoveryScripts
      .map(
        (s) =>
          `// ${s.analyzerName} — tab: ${s.tabTitle}${s.fileName ? ` — file: ${s.fileName}` : ""} (${s.kind})\n${s.source}`
      )
      .join("\n\n");
    void this.copyText(text, "Copied saved JS decoder scripts to clipboard.");
  };

  private handleCopyCrashReport = () => {
    const err = this.state.error;
    const source = `react.${this.props.boundaryName ?? "ErrorBoundary"}`;
    const text = [
      "Bus Badger crash report",
      `Source: ${source}`,
      `Message: ${err?.message ?? "Unknown error"}`,
      err?.stack ? `\nStack:\n${err.stack}` : "",
      this.state.recoveryScripts.length > 0
        ? `\nRecovery: ${this.state.recoveryScripts.length} unsaved JS script(s) preserved in local recovery storage.`
        : "",
    ]
      .filter(Boolean)
      .join("\n");
    void this.copyText(text, "Copied crash report to clipboard.");
  };

  private handleExportDiagnostics = async () => {
    try {
      const date = new Date().toISOString().slice(0, 10);
      const dest = await pickSaveDiagnosticsZipPath(
        `bus-badger-diagnostics-${date}.zip`
      );
      if (!dest) return;
      const result = await exportDiagnosticsBundle({
        dest_path: dest,
        session_id: null,
        slice_start: null,
        slice_end: null,
        session_json: null,
        include_js_source: false,
      });
      this.setState({
        statusNote: `Exported diagnostics bundle (${result.entries.length} entries) to ${result.path}`,
      });
    } catch (err) {
      this.setState({
        statusNote: `Diagnostics export failed: ${String(err)}`,
      });
    }
  };

  private handleOpenGitHubIssue = async () => {
    const err = this.state.error;
    const url = buildGitHubIssueUrl({
      template: "desktop-crash.yml",
      title: `Crash: ${(err?.message ?? "Unexpected UI error").slice(0, 120)}`,
      environment:
        typeof navigator !== "undefined" ? navigator.userAgent.slice(0, 300) : undefined,
      summary: (err?.stack ?? err?.message ?? "Unexpected UI error").slice(0, 1200),
      steps: `1. Bus Badger hit an unexpected UI error (${this.props.boundaryName ?? "ErrorBoundary"})\n2. Error boundary caught the render error`,
    });
    try {
      await openGitHubIssueUrl(url);
      this.setState({ statusNote: "Opened pre-filled GitHub issue form in your browser." });
    } catch (e) {
      this.setState({ statusNote: `Could not open GitHub issue: ${String(e)}` });
    }
  };

  render(): ReactNode {
    if (!this.state.hasError) return this.props.children;

    const messagePreview = (this.state.error?.message ?? "Unknown error").slice(0, 400);
    const tauri = isTauriRuntime();

    return (
      <div className="error-boundary-screen">
        <div className="error-boundary-card" role="alert">
          <div
            style={{
              display: "inline-flex",
              alignItems: "center",
              gap: 8,
              fontSize: 15,
              fontWeight: 600,
              color: "var(--text-primary)",
            }}
          >
            <AlertTriangle size={18} style={{ color: "var(--status-warn)" }} />
            Bus Badger encountered an unexpected UI error
          </div>
          <div
            style={{
              fontSize: 12,
              lineHeight: 1.5,
              color: "var(--text-secondary)",
            }}
          >
            Your captures on disk are safe. Unsaved ones that were backed up are offered after
            reloading; changes from the last moments may be missing. The error details below were scrubbed of file
            paths, usernames, and serial numbers before being saved locally.
          </div>
          <pre
            className="telemetry-sample-pre"
            style={{ margin: 0, maxHeight: 140 }}
            aria-label="Error message preview"
          >
            {messagePreview}
          </pre>

          {this.state.recoveryScripts.length > 0 && (
            <div
              style={{
                display: "flex",
                flexDirection: "column",
                gap: 8,
                padding: "10px 12px",
                borderRadius: 6,
                background: "var(--bg-elevated)",
                border: "1px solid var(--border-subtle)",
                fontSize: 12,
                color: "var(--text-secondary)",
                lineHeight: 1.5,
              }}
            >
              <span>
                <strong style={{ color: "var(--text-primary)" }}>
                  Unsaved JS scripts preserved.
                </strong>{" "}
                {this.state.recoveryScripts.length} unsaved JS decoder script(s) were
                saved to local recovery storage before the crash and can be copied below.
              </span>
              <div>
                <button
                  type="button"
                  className="btn-chip outlined"
                  onClick={this.handleCopyScripts}
                >
                  <Copy size={12} /> Copy Saved JS Scripts
                </button>
              </div>
            </div>
          )}

          {this.state.statusNote && (
            <div role="status" aria-live="polite" style={{ fontSize: 12, color: "var(--status-ok)" }}>
              {this.state.statusNote}
            </div>
          )}

          <div style={{ display: "flex", alignItems: "center", gap: 8, flexWrap: "wrap" }}>
            <button
              type="button"
              className="btn-chip outlined"
              onClick={this.handleCopyCrashReport}
            >
              <Copy size={12} /> Copy Crash Report
            </button>
            {tauri && (
              <button
                type="button"
                className="btn-chip outlined"
                onClick={() => void this.handleExportDiagnostics()}
              >
                <Download size={12} /> Export Diagnostics (.zip)
              </button>
            )}
            <button
              type="button"
              className="btn-chip outlined"
              onClick={() => void this.handleOpenGitHubIssue()}
            >
              <Bug size={12} /> Open GitHub Issue
            </button>
            <button
              type="button"
              className="btn-primary"
              onClick={() => {
                if (typeof window !== "undefined") window.location.reload();
              }}
              data-autofocus
            >
              <RotateCcw size={12} /> Reload Bus Badger
            </button>
          </div>
        </div>
      </div>
    );
  }
}
