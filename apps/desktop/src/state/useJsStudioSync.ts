import { useCallback, useEffect, useRef, type RefObject } from "react";
import {
  JS_STUDIO_CHANNEL,
  type JsStudioSyncSnapshot,
} from "../components/StandaloneJsStudio";
import { buildLlmDecoderPrompt } from "../templates/jsTemplates";
import type { CaptureTab, ThemeMode } from "../types/studio";

interface JsStudioSyncDeps {
  activeTab: CaptureTab | null;
  activeJsAnalyzerId: string | null;
  autoRunJs: boolean;
  theme: ThemeMode;
  standaloneSourceForcedRef: RefObject<boolean>;
  setWorkbenchOpen: (open: boolean) => void;
  setActiveJsAnalyzerId: (id: string) => void;
  setAutoRunJs: (update: (prev: boolean) => boolean) => void;
  setTheme: (update: (prev: ThemeMode) => ThemeMode) => void;
  handleAddAnalyzer: (kind: "js_hla" | "js_protocol") => Promise<void>;
  executeJsAnalyzer: (tab: CaptureTab, analyzerId: string) => Promise<void>;
  handleLoadJsTemplate: (templateId: string) => void;
  handleUpdateJsSource: (analyzerId: string, source: string) => void;
  jumpToSample: (sample: number, desiredSpan?: number) => void;
  notify: (msg: string) => void;
}

/** Keeps the JS Studio in its own window in step with the active tab, both ways. */
export function useJsStudioSync({
  activeTab,
  activeJsAnalyzerId,
  autoRunJs,
  theme,
  standaloneSourceForcedRef,
  setWorkbenchOpen,
  setActiveJsAnalyzerId,
  setAutoRunJs,
  setTheme,
  handleAddAnalyzer,
  executeJsAnalyzer,
  handleLoadJsTemplate,
  handleUpdateJsSource,
  jumpToSample,
  notify,
}: JsStudioSyncDeps) {
  const lastStandaloneRevRef = useRef<number>(0);

  const handlePopOutJsStudio = useCallback(() => {
    const url = `${window.location.origin}${window.location.pathname}?standalone=js_studio`;
    const popup = window.open(
      url,
      "bus-badger-js-studio",
      "width=1120,height=720,menubar=no,toolbar=no,location=no"
    );
    if (popup) {
      setWorkbenchOpen(false);
      notify("Opened JS Studio in a separate synced window");
    } else {
      notify("Pop-up blocked — allow pop-ups to open JS Studio in a separate window");
    }
  }, [notify]);

  const buildJsStudioSnapshot = useCallback((): JsStudioSyncSnapshot | null => {
    if (!activeTab) return null;
    const jsAnalyzers = activeTab.analyzers.filter((a) => a.kind !== "native");
    const current =
      jsAnalyzers.find((a) => a.id === activeJsAnalyzerId) ?? jsAnalyzers[0];
    const parent = current?.parentId
      ? activeTab.analyzers.find((a) => a.id === current.parentId)
      : undefined;
    return {
      tabId: activeTab.id,
      tabTitle: activeTab.title,
      theme,
      sampleRate: activeTab.recordedSampleRate,
      triggerSample: activeTab.triggerSample,
      autoRunJs,
      activeJsId: current?.id ?? "",
      ackedRev: lastStandaloneRevRef.current,
      sourceForced: standaloneSourceForcedRef.current || undefined,
      scripts: jsAnalyzers.map((a) => ({
        id: a.id,
        name: a.name,
        fileName: a.fileName ?? `${a.decoderId}.js`,
        source: a.source ?? "",
        elapsedMs: a.elapsedMs ?? 0,
        logs: a.logs ?? [],
        frames: a.frames,
        diagnostic: a.diagnostic ?? null,
        watching: Boolean(a.watching && a.filePath),
        filePath: a.filePath,
      })),
      upstreamFrames: parent?.frames ?? [],
    };
  }, [activeTab, activeJsAnalyzerId, autoRunJs, theme]);

  // Bidirectional BroadcastChannel sync with popped-out JS Studio window
  useEffect(() => {
    if (typeof BroadcastChannel === "undefined") return;
    const bc = new BroadcastChannel(JS_STUDIO_CHANNEL);
    const postSnapshot = () => {
      const latest = buildJsStudioSnapshot();
      if (latest) {
        bc.postMessage({ type: "state_sync", snapshot: latest });
        standaloneSourceForcedRef.current = false;
      }
    };
    postSnapshot();
    bc.onmessage = (ev) => {
      const msg = ev.data as Record<string, unknown> | undefined;
      if (!msg || typeof msg.type !== "string") return;
      if (msg.type === "ping") {
        bc.postMessage({ type: "pong" });
      } else if (msg.type === "state_request") {
        postSnapshot();
      } else if (
        msg.type === "update_source" &&
        typeof msg.analyzerId === "string" &&
        typeof msg.source === "string"
      ) {
        if (typeof msg.rev === "number") {
          lastStandaloneRevRef.current = msg.rev;
        }
        handleUpdateJsSource(msg.analyzerId, msg.source);
      } else if (
        msg.type === "add_js_analyzer" &&
        (msg.kind === "js_hla" || msg.kind === "js_protocol")
      ) {
        void handleAddAnalyzer(msg.kind);
      } else if (
        msg.type === "run_script" &&
        typeof msg.analyzerId === "string" &&
        activeTab
      ) {
        void executeJsAnalyzer(activeTab, msg.analyzerId);
      } else if (msg.type === "select_js" && typeof msg.analyzerId === "string") {
        setActiveJsAnalyzerId(msg.analyzerId);
      } else if (msg.type === "toggle_autorun") {
        setAutoRunJs((v) => !v);
      } else if (
        msg.type === "load_template" &&
        typeof msg.templateId === "string"
      ) {
        handleLoadJsTemplate(msg.templateId);
      } else if (msg.type === "jump_sample" && typeof msg.sample === "number") {
        jumpToSample(msg.sample, 8000);
      } else if (msg.type === "toggle_theme") {
        setTheme((t) => (t === "dark" ? "light" : "dark"));
      } else if (msg.type === "copy_llm_prompt" && activeTab) {
        const scope =
          msg.scope === "full" || msg.scope === "api_only"
            ? msg.scope
            : "cursor_ab";
        const jsList = activeTab.analyzers.filter((a) => a.kind !== "native");
        const activeJs =
          jsList.find((a) => a.id === activeJsAnalyzerId) ?? jsList[0];
        if (activeJs) {
          const parent = activeJs.parentId
            ? activeTab.analyzers.find((a) => a.id === activeJs.parentId)
            : undefined;
          const prompt = buildLlmDecoderPrompt({
            tab: activeTab,
            source: activeJs.source ?? "",
            upstreamFrames: parent?.frames ?? [],
            logs: activeJs.logs ?? [],
            diagnostic: activeJs.diagnostic ?? null,
            scope,
          });
          navigator.clipboard?.writeText(prompt).catch(() => {});
          notify(`Copied LLM decoder prompt (${scope}) to clipboard`);
        }
      }
    };
    return () => bc.close();
  }, [
    activeTab,
    activeJsAnalyzerId,
    buildJsStudioSnapshot,
    executeJsAnalyzer,
    handleLoadJsTemplate,
    handleUpdateJsSource,
    jumpToSample,
    notify,
  ]);

  // Notify a popped-out JS Studio window when this host window goes away.
  useEffect(() => {
    const onBeforeUnload = () => {
      if (typeof BroadcastChannel === "undefined") return;
      const bc = new BroadcastChannel(JS_STUDIO_CHANNEL);
      bc.postMessage({ type: "host_disconnected" });
      bc.close();
    };
    window.addEventListener("beforeunload", onBeforeUnload);
    return () => window.removeEventListener("beforeunload", onBeforeUnload);
  }, []);

  return { handlePopOutJsStudio };
}
