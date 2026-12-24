import { useCallback, useEffect, useRef, useState, type MutableRefObject } from "react";
import {
  acknowledgeQuitRequest,
  confirmQuit,
  isTauriRuntime,
  onQuitRequested,
  pickSavePath,
  saveSrFile,
  setUnsavedWork,
} from "../backend/api";
import { getSyntheticCapture } from "../backend/browserFallback";
import type { CaptureTab } from "../types/studio";
import { savedContentKey, serializeSessionJson } from "../utils/sessionFile";
import { buildSrArchiveBytes } from "../utils/srWriter";
import { pathBasename } from "./tabFactory";
import { markSaved } from "./tabsStore";

/**
 * - `saved`: everything on the tab is on disk
 * - `saved_but_changed`: a file was written, but the tab was edited while that happened
 * - `not_saved`: cancelled or failed; the user has been told why
 */
export type SaveResult = "saved" | "saved_but_changed" | "not_saved";

interface SaveControllerDeps {
  tabs: CaptureTab[];
  tabsRef: MutableRefObject<CaptureTab[]>;
  capturingTabId: string | null;
  updateTab: (id: string, updater: (prev: CaptureTab) => CaptureTab) => void;
  notify: (msg: string, opts?: { reportTelemetry?: boolean; durationMs?: number }) => void;
}

/** Same file, as far as can be told from the text (both paths come from native dialogs). */
function isSamePath(a: string, b: string): boolean {
  const norm = (p: string) => p.replace(/\\/g, "/").toLowerCase();
  return norm(a) === norm(b);
}

function downloadBlob(blob: Blob, fileName: string): void {
  const url = URL.createObjectURL(blob);
  const a = document.createElement("a");
  a.href = url;
  a.download = fileName;
  a.click();
  URL.revokeObjectURL(url);
}

/** Saves captures, and keeps the app from quitting or reloading over unsaved ones. */
export function useSaveController({
  tabs,
  tabsRef,
  capturingTabId,
  updateTab,
  notify,
}: SaveControllerDeps) {
  /** `tab` as written has reached the disk: record that, unless the tab has moved on. */
  const finishSave = useCallback(
    (written: CaptureTab, saved: { filePath?: string; title?: string } = {}): SaveResult => {
      const key = savedContentKey(written);
      const sameData = (t: CaptureTab) => t.dataRevision === written.dataRevision;
      const unchanged = (t: CaptureTab) => sameData(t) && savedContentKey(t) === key;
      updateTab(written.id, (t) => {
        // The file holds a capture this tab no longer shows; the next save must not
        // replace it.
        if (!sameData(t)) return t;
        const next = markSaved(t, saved);
        return unchanged(t) ? next : { ...next, dirty: true };
      });
      const latest = tabsRef.current.find((t) => t.id === written.id);
      return !latest || unchanged(latest) ? "saved" : "saved_but_changed";
    },
    [tabsRef, updateTab]
  );

  // Save one tab's capture + session sidecar (a download in the browser preview).
  const saveTab = useCallback(
    async (tabId: string): Promise<SaveResult> => {
      const requested = tabsRef.current.find((t) => t.id === tabId);
      if (!requested) return "not_saved";
      if (!isTauriRuntime()) {
        const sessionJson = serializeSessionJson(requested);
        const safeTitle = requested.title.replace(/[^a-z0-9_-]/gi, "_");
        const cap = getSyntheticCapture(tabId);
        if (cap) {
          const bytes = buildSrArchiveBytes({
            sampleRate: cap.sampleRate || requested.recordedSampleRate,
            sampleCount: cap.sampleCount || requested.recordedSampleCount,
            channelNames:
              cap.channelNames.length > 0
                ? cap.channelNames
                : requested.channels.map((c) => c.name),
            planes: cap.planes,
            sessionJson,
          });
          downloadBlob(new Blob([bytes], { type: "application/zip" }), `${safeTitle}.sr`);
          notify(`Saved ${safeTitle}.sr with embedded bus-badger-session.json`);
        } else {
          downloadBlob(
            new Blob([sessionJson], { type: "application/json" }),
            `${safeTitle}.bus-badger-session.json`
          );
          notify("Exported session JSON (no synthetic capture buffer for this session)");
        }
        return finishSave(requested);
      }
      try {
        const original = requested.partiallyLoaded ? requested.filePath : undefined;
        let targetPath = original ? undefined : requested.filePath;
        if (!targetPath) {
          const base = requested.title.replace(/\.sr$/i, "");
          const defaultName = original
            ? `${base}-logic.sr`
            : requested.title.endsWith(".sr")
              ? requested.title
              : `${requested.title.replace(/[^a-z0-9_-]/gi, "_")}.sr`;
          targetPath = (await pickSavePath(defaultName, "sr")) ?? undefined;
          if (!targetPath) return "not_saved";
        }
        if (original && isSamePath(original, targetPath)) {
          notify(
            `Not saved: ${pathBasename(original)} holds data that was not loaded, and saving over it would delete that data. Choose another name.`,
            { reportTelemetry: false, durationMs: 8000 }
          );
          return "not_saved";
        }
        // Serialized after the destination is known, so edits made while the dialog was
        // open are included and script paths can be stored relative to the capture file.
        const current = tabsRef.current.find((t) => t.id === tabId);
        if (!current) return "not_saved";
        const sessionJson = serializeSessionJson(current, { captureFilePath: targetPath });
        await saveSrFile(tabId, targetPath, sessionJson);
        const result = finishSave(current, {
          filePath: targetPath,
          title: current.kind === "file" ? pathBasename(targetPath) : undefined,
        });
        notify(`Saved ${pathBasename(targetPath)} with embedded bus-badger-session.json`);
        return result;
      } catch (err) {
        notify(`Save .sr failed: ${String(err)}`);
        return "not_saved";
      }
    },
    [finishSave, notify, tabsRef]
  );

  const [quitAsked, setQuitAsked] = useState(false);
  const [quitSaving, setQuitSaving] = useState(false);
  /** The user has decided; nothing may hold the app back any more. */
  const quittingRef = useRef(false);

  const atRisk = tabs.filter((t) => t.dirty || t.id === capturingTabId);
  const hasUnsavedWork = atRisk.length > 0;
  const hasUnsavedWorkRef = useRef(hasUnsavedWork);
  hasUnsavedWorkRef.current = hasUnsavedWork;

  // The backend decides synchronously whether a close request has to ask first. Cleared on
  // unmount: without this component (after a UI crash) nobody could answer.
  useEffect(() => {
    void setUnsavedWork(hasUnsavedWork).catch(() => {});
  }, [hasUnsavedWork]);
  useEffect(
    () => () => {
      void setUnsavedWork(false).catch(() => {});
    },
    []
  );

  const quit = useCallback(async () => {
    quittingRef.current = true;
    try {
      await confirmQuit();
    } catch (err) {
      quittingRef.current = false;
      notify(`Could not quit: ${String(err)}`);
    }
  }, [notify]);

  useEffect(() => {
    let disposed = false;
    let unlisten: (() => void) | null = null;
    onQuitRequested(() => {
      if (disposed) return;
      void acknowledgeQuitRequest().catch(() => {});
      if (hasUnsavedWorkRef.current) setQuitAsked(true);
      else void quit();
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
  }, [quit]);

  // Reloading the page (or closing the browser preview) loses unsaved work as well.
  useEffect(() => {
    const onBeforeUnload = (e: BeforeUnloadEvent) => {
      if (hasUnsavedWorkRef.current && !quittingRef.current) e.preventDefault();
    };
    window.addEventListener("beforeunload", onBeforeUnload);
    return () => window.removeEventListener("beforeunload", onBeforeUnload);
  }, []);

  const saveAllAndQuit = useCallback(async () => {
    setQuitSaving(true);
    try {
      for (const { id } of tabsRef.current.filter((t) => t.dirty)) {
        if ((await saveTab(id)) !== "saved") {
          // Cancelled, failed (the toast says why) or edited meanwhile: stay open.
          setQuitAsked(false);
          return;
        }
      }
      setQuitAsked(false);
      await quit();
    } finally {
      setQuitSaving(false);
    }
  }, [quit, saveTab, tabsRef]);

  return {
    saveTab,
    pendingQuit: quitAsked
      ? {
          saving: quitSaving,
          tabs: atRisk.map((t) => ({
            id: t.id,
            title: t.title,
            capturing: t.id === capturingTabId,
          })),
        }
      : null,
    cancelQuit: useCallback(() => setQuitAsked(false), []),
    quitWithoutSaving: useCallback(() => void quit(), [quit]),
    saveAllAndQuit: useCallback(() => void saveAllAndQuit(), [saveAllAndQuit]),
  };
}
