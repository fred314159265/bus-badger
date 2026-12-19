import { lazy, Suspense, useEffect, useState } from "react";
import {
  AlertCircle,
  Check,
  ChevronDown,
  Copy,
  ExternalLink,
  Moon,
  Play,
  Sparkles,
  Sun,
} from "lucide-react";
import { JS_TEMPLATES } from "../templates/jsTemplates";
import type {
  DecodedFrame,
  ScriptDiagnostic,
  ThemeMode,
} from "../types/studio";
import { BadgerMark } from "./BadgerMark";

const LazyCodeEditor = lazy(() =>
  import("./CodeEditor").then((m) => ({ default: m.CodeEditor }))
);

export interface JsStudioSyncSnapshot {
  tabId: string;
  tabTitle: string;
  theme: ThemeMode;
  sampleRate: number;
  triggerSample: number;
  autoRunJs: boolean;
  activeJsId: string;
  scripts: {
    id: string;
    name: string;
    fileName: string;
    source: string;
    elapsedMs: number;
    logs: string[];
    frames: DecodedFrame[];
    diagnostic: ScriptDiagnostic | null;
  }[];
  upstreamFrames: DecodedFrame[];
}

export const JS_STUDIO_CHANNEL = "bus-badger-js-studio";

export function StandaloneJsStudio() {
  const [snapshot, setSnapshot] = useState<JsStudioSyncSnapshot | null>(null);
  const [debugTab, setDebugTab] = useState<"console" | "output" | "input">("console");
  const [templateMenuOpen, setTemplateMenuOpen] = useState(false);
  const [toast, setToast] = useState<string | null>(null);

  const notify = (msg: string) => {
    setToast(msg);
    window.setTimeout(() => setToast(null), 2200);
  };

  useEffect(() => {
    document.title = "Bus Badger — JS Studio";
    const bc = new BroadcastChannel(JS_STUDIO_CHANNEL);
    bc.onmessage = (ev) => {
      if (ev.data?.type === "state_sync" && ev.data.snapshot) {
        const snap = ev.data.snapshot as JsStudioSyncSnapshot;
        setSnapshot(snap);
        document.documentElement.setAttribute("data-theme", snap.theme);
      }
    };
    bc.postMessage({ type: "state_request" });
    return () => bc.close();
  }, []);

  const post = (payload: Record<string, unknown>) => {
    const bc = new BroadcastChannel(JS_STUDIO_CHANNEL);
    bc.postMessage(payload);
    bc.close();
  };

  if (!snapshot) {
    return (
      <div
        className="app-shell"
        style={{ alignItems: "center", justifyContent: "center", gap: 10 }}
      >
        <BadgerMark size={28} />
        <div style={{ fontSize: 13, fontWeight: 600 }}>Connecting to main Bus Badger window…</div>
        <div style={{ fontSize: 12, color: "var(--text-secondary)" }}>
          Keep the main waveform window open for live hot-reload sync.
        </div>
      </div>
    );
  }

  const active =
    snapshot.scripts.find((s) => s.id === snapshot.activeJsId) ?? snapshot.scripts[0];

  const renderLogLine = (line: string, idx: number) => {
    const match = line.match(/^@(\d+)\s+(.*)$/);
    if (!match) {
      return (
        <div key={idx} style={{ padding: "2px 0", color: "var(--text-primary)" }}>
          {line}
        </div>
      );
    }
    const sample = Number(match[1]);
    const rest = match[2];
    const isWarn = /WARN|ERR|NACK|GLITCH/i.test(rest);
    return (
      <div
        key={idx}
        style={{
          padding: "3px 0",
          display: "flex",
          gap: 8,
          alignItems: "baseline",
          borderBottom: "1px solid var(--row-divider)",
        }}
      >
        <button
          type="button"
          className="log-sample-link"
          onClick={() => {
            post({ type: "jump_sample", sample });
            notify(`Jumped main waveform to @${sample}`);
          }}
        >
          @{sample}
        </button>
        <span style={{ color: isWarn ? "var(--status-warn)" : "var(--text-primary)" }}>{rest}</span>
      </div>
    );
  };

  return (
    <div className="app-shell">
      <header className="top-tab-bar">
        <div className="brand-lockup">
          <BadgerMark size={19} />
          <span className="brand-name">JS Studio</span>
        </div>
        <span className="provenance-badge mono" style={{ height: 22 }}>
          <span className="status-dot ok" /> Linked to: {snapshot.tabTitle}
        </span>

        <div style={{ flex: 1 }} />

        <button
          type="button"
          className="btn-chip"
          onClick={() => {
            post({ type: "copy_llm_prompt", scope: "cursor_ab" });
            notify("Requested LLM prompt copy from main window");
          }}
        >
          <Sparkles size={12} /> Copy LLM Prompt (A–B)
        </button>
        <button
          type="button"
          className="btn-icon"
          onClick={() => post({ type: "toggle_theme" })}
          title="Toggle Dark / Light theme"
          aria-label="Toggle theme"
        >
          {snapshot.theme === "dark" ? <Sun size={14} /> : <Moon size={14} />}
        </button>
      </header>

      {active && (
        <>
          <div className="workbench-tier-b" style={{ padding: "5px 10px" }}>
            <div style={{ display: "flex", alignItems: "center", gap: 6, flexWrap: "wrap" }}>
              <select
                className="config-inline-chip"
                style={{ height: 25, fontSize: 12 }}
                value={active.id}
                onChange={(e) => post({ type: "select_js", analyzerId: e.target.value })}
              >
                {snapshot.scripts.map((s) => (
                  <option key={s.id} value={s.id}>
                    {s.fileName} ({s.name})
                  </option>
                ))}
              </select>

              <button
                type="button"
                className="btn-primary"
                style={{ height: 25 }}
                onClick={() => post({ type: "run_script", analyzerId: active.id })}
              >
                <Play size={11} fill="currentColor" /> Run Ctrl+S
              </button>

              <button
                type="button"
                className={`filter-chip${snapshot.autoRunJs ? " active" : ""}`}
                onClick={() => post({ type: "toggle_autorun" })}
              >
                {snapshot.autoRunJs && <Check size={10} />} Auto-run
              </button>

              <span className="mono" style={{ fontSize: 11.5, color: "var(--text-secondary)" }}>
                {active.diagnostic ? (
                  <span style={{ color: "var(--status-err)" }}>Error</span>
                ) : (
                  <>
                    <span style={{ color: "var(--status-ok)" }}>●</span> {active.elapsedMs} ms ·{" "}
                    {active.frames.length} frames
                  </>
                )}
              </span>

              <span className="filter-chip">
                <ExternalLink size={10} /> Watching File
              </span>
            </div>

            <div className="popover-anchor">
              <button
                type="button"
                className="btn-chip"
                style={{ height: 24 }}
                onClick={() => setTemplateMenuOpen((v) => !v)}
              >
                Templates <ChevronDown size={11} />
              </button>
              {templateMenuOpen && (
                <div className="popover-menu align-right" style={{ minWidth: 215 }}>
                  <div className="popover-section-label">LOAD STARTER TEMPLATE</div>
                  {JS_TEMPLATES.map((tpl) => (
                    <button
                      key={tpl.id}
                      type="button"
                      className="popover-item"
                      onClick={() => {
                        setTemplateMenuOpen(false);
                        post({ type: "load_template", templateId: tpl.id });
                      }}
                    >
                      <span>{tpl.name}</span>
                      <span className="kbd-hint">{tpl.inputDecoder ?? "raw"}</span>
                    </button>
                  ))}
                </div>
              )}
            </div>
          </div>

          <div className="js-studio-body">
            <div className="js-editor-pane">
              <Suspense
                fallback={
                  <div style={{ padding: 14, fontSize: 12, color: "var(--text-muted)" }}>
                    Loading code editor…
                  </div>
                }
              >
                <LazyCodeEditor
                  value={active.source}
                  theme={snapshot.theme}
                  errorLine={active.diagnostic?.line ?? null}
                  onChange={(source) =>
                    post({ type: "update_source", analyzerId: active.id, source })
                  }
                  onRun={() => post({ type: "run_script", analyzerId: active.id })}
                />
              </Suspense>

              {active.diagnostic && (
                <div className="js-error-banner" role="alert">
                  <span style={{ display: "inline-flex", alignItems: "center", gap: 6 }}>
                    <AlertCircle size={13} />
                    <span className="mono">
                      {active.diagnostic.line ? `Line ${active.diagnostic.line}: ` : ""}
                      {active.diagnostic.message}
                    </span>
                  </span>
                  <button
                    type="button"
                    className="btn-chip"
                    style={{ height: 21, fontSize: 10.5 }}
                    onClick={() => post({ type: "copy_llm_prompt", scope: "full" })}
                  >
                    <Copy size={10} /> Copy Error for LLM
                  </button>
                </div>
              )}
            </div>

            <div className="js-debug-pane">
              <div className="js-debug-tabs" role="tablist">
                <button
                  type="button"
                  role="tab"
                  aria-selected={debugTab === "console"}
                  className={`wb-tab${debugTab === "console" ? " active" : ""}`}
                  style={{ fontSize: 11.5 }}
                  onClick={() => setDebugTab("console")}
                >
                  Console (ctx.log) <span className="wb-count">{active.logs.length}</span>
                </button>
                <button
                  type="button"
                  role="tab"
                  aria-selected={debugTab === "output"}
                  className={`wb-tab${debugTab === "output" ? " active" : ""}`}
                  style={{ fontSize: 11.5 }}
                  onClick={() => setDebugTab("output")}
                >
                  Output <span className="wb-count">{active.frames.length}</span>
                </button>
                <button
                  type="button"
                  role="tab"
                  aria-selected={debugTab === "input"}
                  className={`wb-tab${debugTab === "input" ? " active" : ""}`}
                  style={{ fontSize: 11.5 }}
                  onClick={() => setDebugTab("input")}
                >
                  Input (ctx.frames) <span className="wb-count">{snapshot.upstreamFrames.length}</span>
                </button>
              </div>
              <div className="js-debug-content">
                {debugTab === "console" &&
                  (active.logs.length === 0 ? (
                    <div style={{ color: "var(--text-muted)" }}>No ctx.log() output yet.</div>
                  ) : (
                    active.logs.map((line, i) => renderLogLine(line, i))
                  ))}
                {debugTab === "output" &&
                  active.frames.map((f) => (
                    <div
                      key={f.id}
                      style={{
                        padding: "4px 6px",
                        borderBottom: "1px solid var(--row-divider)",
                        display: "flex",
                        justifyContent: "space-between",
                        cursor: "pointer",
                      }}
                      onClick={() => post({ type: "jump_sample", sample: f.startSample })}
                    >
                      <span style={{ color: "var(--accent)", fontWeight: 600 }}>{f.label}</span>
                      <span style={{ color: "var(--text-muted)" }}>@{f.startSample}</span>
                    </div>
                  ))}
                {debugTab === "input" && (
                  <pre style={{ margin: 0, whiteSpace: "pre-wrap", color: "var(--text-secondary)" }}>
                    {JSON.stringify(snapshot.upstreamFrames.slice(0, 24), null, 2)}
                  </pre>
                )}
              </div>
            </div>
          </div>
        </>
      )}

      {toast && (
        <div className="toast-banner" role="status">
          <span className="status-dot ok" />
          <span>{toast}</span>
        </div>
      )}
    </div>
  );
}
