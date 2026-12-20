import { lazy, Suspense, useEffect, useRef, useState } from "react";
import {
  AlertCircle,
  Check,
  ChevronDown,
  Copy,
  ExternalLink,
  Moon,
  Play,
  Braces,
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
  triggerSample: number | null;
  autoRunJs: boolean;
  activeJsId: string;
  ackedRev?: number;
  sourceForced?: boolean;
  scripts: {
    id: string;
    name: string;
    fileName: string;
    source: string;
    elapsedMs: number;
    logs: string[];
    frames: DecodedFrame[];
    diagnostic: ScriptDiagnostic | null;
    watching: boolean;
    filePath?: string;
  }[];
  upstreamFrames: DecodedFrame[];
}

export const JS_STUDIO_CHANNEL = "bus-badger-js-studio";

function safeStringify(val: unknown, space?: number): string {
  try {
    return JSON.stringify(val, null, space) ?? "[Unserializable]";
  } catch {
    return "[Unserializable]";
  }
}

export function StandaloneJsStudio() {
  const [snapshot, setSnapshot] = useState<JsStudioSyncSnapshot | null>(null);
  const [debugTab, setDebugTab] = useState<"console" | "output" | "input">("console");
  const [templateMenuOpen, setTemplateMenuOpen] = useState(false);
  const [toast, setToast] = useState<string | null>(null);
  const [connected, setConnected] = useState(false);
  const [localSource, setLocalSource] = useState<{ key: string; source: string }>({
    key: "",
    source: "",
  });
  const localRevRef = useRef(0);
  const prevSyncKeyRef = useRef("");
  const bcRef = useRef<BroadcastChannel | null>(null);
  const lastSeenRef = useRef(0);
  const templateAnchorRef = useRef<HTMLDivElement>(null);

  const notify = (msg: string) => {
    setToast(msg);
    window.setTimeout(() => setToast(null), 2200);
  };

  useEffect(() => {
    if (!templateMenuOpen) return;
    const onDown = (e: MouseEvent) => {
      if (templateAnchorRef.current && !templateAnchorRef.current.contains(e.target as Node)) {
        setTemplateMenuOpen(false);
      }
    };
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === "Escape") setTemplateMenuOpen(false);
    };
    window.addEventListener("mousedown", onDown);
    window.addEventListener("keydown", onKeyDown);
    return () => {
      window.removeEventListener("mousedown", onDown);
      window.removeEventListener("keydown", onKeyDown);
    };
  }, [templateMenuOpen]);

  useEffect(() => {
    document.title = "Bus Badger — JS Studio";
    const bc = new BroadcastChannel(JS_STUDIO_CHANNEL);
    bcRef.current = bc;
    bc.onmessage = (ev) => {
      const data = ev.data as Record<string, unknown> | undefined;
      if (!data || typeof data.type !== "string") return;
      if (data.type === "pong") {
        lastSeenRef.current = Date.now();
        setConnected(true);
        return;
      }
      if (data.type === "host_disconnected") {
        setConnected(false);
        return;
      }
      if (data.type === "state_sync" && data.snapshot) {
        const snap = data.snapshot as JsStudioSyncSnapshot;
        lastSeenRef.current = Date.now();
        setConnected(true);
        const activeSnap =
          snap.scripts.find((s) => s.id === snap.activeJsId) ?? snap.scripts[0];
        const key = `${snap.tabId}:${activeSnap?.id ?? ""}`;
        const changed = prevSyncKeyRef.current !== key;
        const shouldSync =
          changed ||
          snap.sourceForced === true ||
          (snap.ackedRev ?? 0) >= localRevRef.current;
        if (shouldSync && activeSnap) {
          setLocalSource({ key, source: activeSnap.source });
        }
        prevSyncKeyRef.current = key;
        setSnapshot(snap);
        document.documentElement.setAttribute("data-theme", snap.theme);
      }
    };
    bc.postMessage({ type: "state_request" });
    bc.postMessage({ type: "ping" });

    const heartbeat = window.setInterval(() => {
      const sentAt = Date.now();
      bc.postMessage({ type: "ping" });
      window.setTimeout(() => {
        if (lastSeenRef.current < sentAt) {
          setConnected(false);
        }
      }, 1500);
    }, 2500);

    return () => {
      window.clearInterval(heartbeat);
      bcRef.current = null;
      bc.close();
    };
  }, []);

  const post = (payload: Record<string, unknown>) => {
    if (bcRef.current) {
      bcRef.current.postMessage(payload);
      return;
    }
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

        {!connected && (
          <>
            <span
              className="provenance-badge mono"
              style={{ height: 22, color: "var(--status-err)", borderColor: "var(--status-err)" }}
              role="alert"
            >
              Disconnected from main window
            </span>
            <button
              type="button"
              className="btn-chip"
              style={{ height: 24 }}
              onClick={() => {
                post({ type: "state_request" });
                post({ type: "ping" });
              }}
            >
              Reconnect
            </button>
          </>
        )}
        <button
          type="button"
          className="btn-chip"
          disabled={!active || !connected}
          title={!active ? "No active JS decoder script" : !connected ? "Disconnected from main window" : undefined}
          onClick={() => {
            post({ type: "copy_llm_prompt", scope: "cursor_ab" });
            notify("Requested LLM prompt copy from main window");
          }}
        >
          <Braces size={12} /> Copy LLM Prompt (A–B)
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

      {!active && (
        <div
          style={{
            flex: 1,
            display: "flex",
            flexDirection: "column",
            alignItems: "center",
            justifyContent: "center",
            gap: 10,
            padding: 20,
            color: "var(--text-secondary)",
            fontSize: 12.5,
          }}
        >
          <span>No JavaScript decoder scripts in the active capture tab</span>
          <button
            type="button"
            className="btn-chip"
            disabled={!connected}
            title={!connected ? "Disconnected from main window" : undefined}
            onClick={() => post({ type: "add_js_analyzer", kind: "js_hla" })}
          >
            + Add JS HLA
          </button>
        </div>
      )}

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
                disabled={!connected}
                title={!connected ? "Disconnected from main window" : undefined}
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

              {active.watching && (
                <span className="filter-chip" title={active.filePath}>
                  <ExternalLink size={10} /> Watching File
                </span>
              )}
            </div>

            <div className="popover-anchor" ref={templateAnchorRef}>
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
                  value={
                    localSource.key === `${snapshot.tabId}:${active.id}`
                      ? localSource.source
                      : active.source
                  }
                  theme={snapshot.theme}
                  errorLine={active.diagnostic?.line ?? null}
                  onChange={(source) => {
                    setLocalSource({ key: `${snapshot.tabId}:${active.id}`, source });
                    const rev = ++localRevRef.current;
                    post({ type: "update_source", analyzerId: active.id, source, rev });
                  }}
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
                    {safeStringify(snapshot.upstreamFrames.slice(0, 24), 2)}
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
