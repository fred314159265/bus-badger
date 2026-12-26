import { useCallback, useEffect, useRef, useState } from "react";
import {
  closeSession,
  isTauriRuntime,
  onNativeFileDrop,
  onSrLoadProgress,
  pickOpenSrPath,
  type SrLoadProgressEvent,
} from "../backend/api";
import type { CaptureTab } from "../types/studio";
import { appendWarnings, toastDurationMs } from "../utils/captureMessages";
import { SavedFiles } from "./savedFiles";
import { hydrateLoadedSrBytes, hydrateLoadedSrTab, pathBasename } from "./tabFactory";

export interface SrLoadingState {
  sessionId: string;
  fileName: string;
  phase: SrLoadProgressEvent["phase"];
  chunksDone: number;
  chunksTotal: number;
  percent: number;
}

interface SrFilesDeps {
  openTab: (tab: CaptureTab) => void;
  notify: (msg: string, opts?: { reportTelemetry?: boolean; durationMs?: number }) => void;
  scheduleBackgroundGlitchScan: (tab: CaptureTab) => void;
}

/** Opening `.sr` archives: file dialog, drag and drop, load progress. */
export function useSrFiles({ openTab, notify, scheduleBackgroundGlitchScan }: SrFilesDeps) {
  const [dragOverFile, setDragOverFile] = useState<boolean>(false);
  const [loadingSr, setLoadingSr] = useState<SrLoadingState | null>(null);
  const fileInputRef = useRef<HTMLInputElement | null>(null);

  const applyProgress = useCallback((sessionId: string, ev: SrLoadProgressEvent) => {
    setLoadingSr((prev) => {
      if (!prev || prev.sessionId !== sessionId) return prev;
      return {
        ...prev,
        phase: ev.phase,
        chunksDone: ev.chunksDone,
        chunksTotal: ev.chunksTotal,
        percent: Math.max(prev.percent, ev.percent),
      };
    });
  }, []);

  // Subscribe to Tauri .sr archive decompression & pyramid indexing progress events
  useEffect(() => {
    if (!isTauriRuntime()) return;
    let disposed = false;
    let unlisten: (() => void) | null = null;
    onSrLoadProgress((ev) => {
      if (disposed) return;
      applyProgress(ev.sessionId, ev);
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
  }, [applyProgress]);

  const startSrLoad = useCallback((sessionId: string, fileName: string) => {
    setLoadingSr({
      sessionId,
      fileName,
      phase: "opening",
      chunksDone: 0,
      chunksTotal: 0,
      percent: 2,
    });
  }, []);
  const endSrLoad = useCallback((sessionId: string) => {
    setLoadingSr((prev) => (prev?.sessionId === sessionId ? null : prev));
  }, []);

  const [savedFiles] = useState(() => new SavedFiles());
  const showOpened = useCallback(
    ({ tab, restoredSession, warnings }: Awaited<ReturnType<typeof hydrateLoadedSrTab>>) => {
      openTab(tab);
      // File problems (assumed sample rate, skipped analog channels, ...) describe the
      // user's own file, so they are shown but never forwarded as app errors.
      notify(
        appendWarnings(
          restoredSession
            ? `Opened ${tab.title} (restored bus-badger-session.json)`
            : `Opened ${tab.title} (${tab.recordedSampleCount.toLocaleString()} samples, ${tab.channels.length} ch)`,
          warnings
        ),
        { reportTelemetry: false, durationMs: toastDurationMs(null, warnings) }
      );
      scheduleBackgroundGlitchScan(tab);
    },
    [notify, openTab, scheduleBackgroundGlitchScan]
  );

  const openSrFromPath = useCallback(
    async (path: string) => {
      const fileName = pathBasename(path);
      const id = `tab-file-${Date.now()}-${Math.random().toString(36).slice(2, 6)}`;
      startSrLoad(id, fileName);
      try {
        savedFiles.opening(id);
        const loaded = await hydrateLoadedSrTab(id, path);
        showOpened(loaded);
      } catch (err) {
        void closeSession(id).catch(() => {});
        notify(`Open .sr failed: ${String(err)}`);
      } finally {
        endSrLoad(id);
      }
    },
    [endSrLoad, notify, savedFiles, showOpened, startSrLoad]
  );

  const handleOpenSrFileObject = useCallback(
    async (file: File) => {
      const id = `tab-file-${Date.now()}-${Math.random().toString(36).slice(2, 6)}`;
      startSrLoad(id, file.name);
      try {
        const bytes = new Uint8Array(await file.arrayBuffer());
        const loaded = await hydrateLoadedSrBytes(id, file.name, bytes, (ev) => {
          applyProgress(id, ev);
        });
        showOpened(loaded);
      } catch (err) {
        void closeSession(id).catch(() => {});
        notify(`Open ${file.name} failed: ${String(err)}`);
      } finally {
        endSrLoad(id);
      }
    },
    [applyProgress, endSrLoad, notify, showOpened, startSrLoad]
  );

  const handleOpenSrFile = useCallback(async () => {
    if (!isTauriRuntime()) {
      fileInputRef.current?.click();
      return;
    }
    try {
      const path = await pickOpenSrPath();
      if (!path) return;
      await openSrFromPath(path);
    } catch (err) {
      notify(`Open .sr failed: ${String(err)}`);
    }
  }, [notify, openSrFromPath]);

  // Support native OS drag-and-drop of .sr archives in Tauri desktop runtime
  useEffect(() => {
    if (!isTauriRuntime()) return;
    let disposed = false;
    let unlisten: (() => void) | null = null;
    onNativeFileDrop((ev) => {
      if (disposed) return;
      if (ev.kind === "enter" || ev.kind === "over") {
        setDragOverFile(true);
      } else if (ev.kind === "leave") {
        setDragOverFile(false);
      } else if (ev.kind === "drop") {
        setDragOverFile(false);
        const srPaths = ev.paths.filter((p) => p.toLowerCase().endsWith(".sr"));
        for (const p of srPaths) {
          void openSrFromPath(p);
        }
        if (ev.paths.length > 0 && srPaths.length === 0) {
          notify("Drop a .sr capture archive to open it in a new tab");
        }
      }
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
  }, [notify, openSrFromPath]);

  return {
    savedFiles,
    loadingSr,
    startSrLoad,
    endSrLoad,
    dragOverFile,
    setDragOverFile,
    fileInputRef,
    handleOpenSrFileObject,
    handleOpenSrFile,
  };
}
