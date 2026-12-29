import { useCallback, useEffect, useRef, type RefObject } from "react";
import {
  isPathNotAllowedError,
  isTauriRuntime,
  onJsFileChanged,
  pickOpenJsPath,
  pickSavePath,
  unwatchJsFile,
  watchJsFile,
  writeTextFile,
} from "../backend/api";
import { JS_TEMPLATES } from "../templates/jsTemplates";
import type { AnalyzerInstance, CaptureTab } from "../types/studio";
import { rerunAnalyzers, withDescendantIds } from "./analyzerRunner";
import { pathBasename } from "./tabFactory";
import { applyAnalyzerResults, patchAnalyzer } from "./tabsStore";

interface JsScriptsDeps {
  tabsRef: RefObject<CaptureTab[]>;
  activeTab: CaptureTab | null;
  activeJsAnalyzerId: string | null;
  autoRunJs: boolean;
  updateTab: (id: string, update: (tab: CaptureTab) => CaptureTab) => void;
  updateActiveTab: (update: (tab: CaptureTab) => CaptureTab) => void;
  notify: (msg: string) => void;
}

/** Decoder scripts: running and editing them, templates, and the `.js` files behind them. */
export function useJsScripts({
  tabsRef,
  activeTab,
  activeJsAnalyzerId,
  autoRunJs,
  updateTab,
  updateActiveTab,
  notify,
}: JsScriptsDeps) {
  /** Set when a source did not come from the popped-out editor, which must then take it over. */
  const standaloneSourceForcedRef = useRef<boolean>(false);
  const jsDebounceRef = useRef<number | null>(null);
  const jsFileInputRef = useRef<HTMLInputElement | null>(null);
  const pendingJsAnalyzerIdRef = useRef<string | null>(null);

  useEffect(() => () => {
    if (jsDebounceRef.current !== null) window.clearTimeout(jsDebounceRef.current);
  }, []);

  // Run one JS analyzer (and everything stacked on it) on the tab's current capture.
  // The script receives the frames of the parent chain configured in the UI — a native
  // decoder, a JS protocol decoder or another HLA — identically in the desktop backend
  // and the browser preview runtime.
  const executeJsAnalyzer = useCallback(
    async (tabSnapshot: CaptureTab, analyzerId: string, overrideSource?: string) => {
      const stack = tabSnapshot.analyzers.map((a) =>
        a.id === analyzerId && overrideSource !== undefined
          ? { ...a, source: overrideSource }
          : a
      );
      if (!stack.some((a) => a.id === analyzerId)) return;
      const ids = withDescendantIds(stack, analyzerId);
      const { analyzers: results } = await rerunAnalyzers(tabSnapshot.id, stack, {
        freshData: false,
        only: ids,
      });
      updateTab(tabSnapshot.id, (t) => applyAnalyzerResults(t, results, ids));
    },
    [updateTab]
  );

  const handleUpdateJsSource = useCallback(
    (analyzerId: string, source: string) => {
      if (!activeTab) return;
      updateActiveTab((t) => patchAnalyzer(t, analyzerId, { source }));
      if (autoRunJs) {
        if (jsDebounceRef.current) window.clearTimeout(jsDebounceRef.current);
        jsDebounceRef.current = window.setTimeout(() => {
          void executeJsAnalyzer(activeTab, analyzerId, source);
        }, 250);
      }
    },
    [activeTab, autoRunJs, executeJsAnalyzer, updateActiveTab]
  );

  const handleLoadJsTemplate = useCallback(
    (tplId: string) => {
      if (!activeTab) return;
      const tpl = JS_TEMPLATES.find((x) => x.id === tplId);
      const target =
        activeTab.analyzers.find((a) => a.id === activeJsAnalyzerId) ??
        activeTab.analyzers.find((a) => a.kind !== "native");
      if (!tpl || !target) return;
      const targetId = target.id;
      // Retarget the analyzer's metadata to the template kind so cross-type loads
      // (e.g. HLA -> js_protocol) rebind parent/channels/options instead of failing
      // with "Unknown channel 'sig'" or silently producing 0 frames.
      let parentId: string | undefined;
      let channels: Record<string, number> = {};
      let options: Record<string, unknown> = {};
      if (tpl.kind === "js_hla" && tpl.inputDecoder) {
        const parent = activeTab.analyzers.find(
          (a) => a.kind === "native" && a.decoderId === tpl.inputDecoder
        );
        parentId = parent?.id;
        channels = {};
        options = {};
      } else if (tpl.kind === "js_protocol") {
        parentId = undefined;
        channels = {
          sig: Math.min(7, Math.max(0, activeTab.channels.length - 1)),
        };
        options = { max_us: 2.0 };
      }
      const updatedAnalyzer: AnalyzerInstance = {
        ...target,
        kind: tpl.kind,
        name: tpl.name,
        fileName: tpl.fileName,
        rowLabels: [tpl.name],
        source: tpl.source,
        diagnostic: null,
        parentId,
        channels,
        options,
      };
      const updatedTab: CaptureTab = {
        ...activeTab,
        dirty: true,
        analyzers: activeTab.analyzers.map((a) =>
          a.id === targetId ? updatedAnalyzer : a
        ),
      };
      standaloneSourceForcedRef.current = true;
      updateTab(activeTab.id, (t) => patchAnalyzer(t, targetId, updatedAnalyzer));
      void executeJsAnalyzer(updatedTab, targetId, tpl.source);
      notify(`Loaded template: ${tpl.name}`);
    },
    [activeTab, activeJsAnalyzerId, executeJsAnalyzer, notify, updateTab]
  );

  const handleOpenWatchJsFile = useCallback(
    async (analyzerId: string) => {
      if (!activeTab) return;
      if (!isTauriRuntime()) {
        pendingJsAnalyzerIdRef.current = analyzerId;
        jsFileInputRef.current?.click();
        return;
      }
      try {
        const path = await pickOpenJsPath();
        if (!path) return;
        // Watchers belong to the tab's session, so closing the tab stops them.
        const source = await watchJsFile(activeTab.id, analyzerId, path);
        const fileName = pathBasename(path);
        const patch = { filePath: path, fileName, watching: true, source };
        const updatedTab = patchAnalyzer(activeTab, analyzerId, patch);
        updateTab(activeTab.id, (t) => patchAnalyzer(t, analyzerId, patch));
        await executeJsAnalyzer(updatedTab, analyzerId, source);
        notify(`Watching ${fileName} — external IDE saves will live-reload`);
      } catch (err) {
        notify(`Open/watch .js failed: ${String(err)}`);
      }
    },
    [activeTab, executeJsAnalyzer, notify, updateTab]
  );

  const handleUnwatchJsFile = useCallback(
    async (analyzerId: string) => {
      if (!activeTab) return;
      await unwatchJsFile(activeTab.id, analyzerId);
      updateTab(activeTab.id, (t) =>
        patchAnalyzer(t, analyzerId, { watching: false }, { dirty: false })
      );
      notify("Stopped watching external .js file");
    },
    [activeTab, notify, updateTab]
  );

  const handleSaveJsFile = useCallback(
    async (analyzerId: string) => {
      if (!activeTab) return;
      const tabId = activeTab.id;
      const target = activeTab.analyzers.find((a) => a.id === analyzerId);
      if (!target) return;
      const source = target.source ?? "";
      const defaultName = target.fileName ?? `${target.decoderId}.js`;

      if (!isTauriRuntime()) {
        const blob = new Blob([source], { type: "text/javascript" });
        const url = URL.createObjectURL(blob);
        const a = document.createElement("a");
        a.href = url;
        a.download = defaultName;
        a.click();
        URL.revokeObjectURL(url);
        notify(`Downloaded ${defaultName}`);
        return;
      }

      try {
        let dest = target.filePath ?? (await pickSavePath(defaultName, "js"));
        if (!dest) return;
        try {
          await writeTextFile(dest, source);
        } catch (err) {
          // A path remembered from a session file was never picked by the user in this
          // run, so the backend refuses to write it. Ask where to save instead.
          if (!target.filePath || !isPathNotAllowedError(err)) throw err;
          const picked = await pickSavePath(defaultName, "js");
          if (!picked) return;
          dest = picked;
          await writeTextFile(dest, source);
        }
        const fileName = pathBasename(dest);
        const savedPath = dest;
        if (!target.watching || target.filePath !== savedPath) {
          await watchJsFile(tabId, analyzerId, savedPath);
        }
        updateTab(tabId, (t) =>
          patchAnalyzer(t, analyzerId, { filePath: savedPath, fileName, watching: true })
        );
        notify(`Saved & watching ${fileName}`);
      } catch (err) {
        notify(`Save .js failed: ${String(err)}`);
      }
    },
    [activeTab, notify, updateTab]
  );

  // Subscribe to Tauri external JS file watcher hot-reload events
  useEffect(() => {
    let disposed = false;
    let unlisten: (() => void) | null = null;
    onJsFileChanged(({ sessionId, analyzerId, path, source }) => {
      if (disposed) return;
      // Analyzer ids repeat across tabs (every demo tab has `an-tmp102`), so the event
      // is routed by the session that registered the watcher.
      const ownerTab = tabsRef.current.find((t) => t.id === sessionId);
      if (!ownerTab) return;
      const existing = ownerTab.analyzers.find((a) => a.id === analyzerId);
      if (!existing || existing.source === source) return;
      const fileName = pathBasename(path);
      const patch = { filePath: path, fileName, watching: true, source };
      standaloneSourceForcedRef.current = true;
      updateTab(ownerTab.id, (t) => patchAnalyzer(t, analyzerId, patch));
      void executeJsAnalyzer(patchAnalyzer(ownerTab, analyzerId, patch), analyzerId, source);
      notify(`Hot-reloaded ${fileName} from disk`);
    })
      .then((fn) => {
        if (disposed) fn();
        else unlisten = fn;
      })
      .catch(() => {});
    return () => {
      disposed = true;
      if (unlisten) unlisten();
    };
  }, [executeJsAnalyzer, notify, updateTab]);

  /** A script picked in the browser preview, for the analyzer that asked for it. */
  const handlePickedJsFile = (file: File | undefined) => {
    const analyzerId = pendingJsAnalyzerIdRef.current;
    if (file && analyzerId && activeTab) {
        void file.text().then((source) => {
          const patch = { fileName: file.name, source };
          updateTab(activeTab.id, (t) => patchAnalyzer(t, analyzerId, patch));
          void executeJsAnalyzer(patchAnalyzer(activeTab, analyzerId, patch), analyzerId, source);
          notify(`Loaded ${file.name} into JS Studio`);
        });
    }
  };

  return {
    standaloneSourceForcedRef,
    jsFileInputRef,
    executeJsAnalyzer,
    handleUpdateJsSource,
    handleLoadJsTemplate,
    handleOpenWatchJsFile,
    handleUnwatchJsFile,
    handleSaveJsFile,
    handlePickedJsFile,
  };
}
