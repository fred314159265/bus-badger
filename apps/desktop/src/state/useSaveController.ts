import { useCallback, useEffect, useRef, useState, type MutableRefObject } from "react";
import {
  acknowledgeQuitRequest,
  confirmQuit,
  isPartialSourceError,
  isSharedTargetError,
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
  /** Current as of the call, not of the last render. */
  isTabCapturing: (tabId: string) => boolean;
  updateTab: (id: string, updater: (prev: CaptureTab) => CaptureTab) => void;
  notify: (msg: string, opts?: { reportTelemetry?: boolean; durationMs?: number }) => void;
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
  isTabCapturing,
  updateTab,
  notify,
}: SaveControllerDeps) {
  const isTabCapturingRef = useRef(isTabCapturing);
  isTabCapturingRef.current = isTabCapturing;
  /** Writes run one after another, so an older one can never land on top of a newer one. */
  const lastWriteRef = useRef<Promise<unknown>>(Promise.resolve());
  /** Every file written so far, and the tab it was saved from. */
  const writesRef = useRef<{ tabId: string; path: string }[]>([]);
  /** How many writes there had been when each tab was opened. */
  const openedAtRef = useRef(new Map<string, number>());
  useEffect(() => {
    for (const { id } of tabs) {
      if (!openedAtRef.current.has(id)) openedAtRef.current.set(id, writesRef.current.length);
    }
  }, [tabs]);

  /**
   * Files holding what was saved from other tabs; replacing one would lose that. Files of
   * tabs closed since count only if written after `since` (a length of `writesRef`): the user
   * cannot have known about those when choosing the destination.
   */
  const savedFromOtherTabs = useCallback(
    (tabId: string, since: number): string[] => [
      ...new Set(
        writesRef.current
          .filter(
            (w, i) =>
              w.tabId !== tabId && (i >= since || tabsRef.current.some((t) => t.id === w.tabId))
          )
          .map((w) => w.path)
      ),
    ],
    [tabsRef]
  );

  /** `tab` as written has reached the disk: record that, unless the tab has moved on. */
  const finishSave = useCallback(
    (written: CaptureTab, saved: { filePath?: string; title?: string } = {}): SaveResult => {
      const key = savedContentKey(written);
      const sameData = (t: CaptureTab) => t.dataRevision === written.dataRevision;
      const unchanged = (t: CaptureTab) => sameData(t) && savedContentKey(t) === key;
      const latest = tabsRef.current.find((t) => t.id === written.id);
      if (saved.filePath !== undefined) {
        writesRef.current.push({ tabId: written.id, path: saved.filePath });
      }
      updateTab(written.id, (t) => {
        // The file holds a capture this tab no longer shows; the next save must not
        // replace it.
        if (!sameData(t)) return t;
        const next = markSaved(t, saved);
        return unchanged(t) ? next : { ...next, dirty: true };
      });
      return !latest || unchanged(latest) ? "saved" : "saved_but_changed";
    },
    [tabsRef, updateTab]
  );

  // Save one tab's capture + session sidecar (a download in the browser preview).
  const saveTab = useCallback(
    async (tabId: string, askForPath = false): Promise<SaveResult> => {
      const requested = tabsRef.current.find((t) => t.id === tabId);
      if (!requested) return "not_saved";
      // During a capture the tab shows the new acquisition while the backend still holds
      // the previous one: a file written now would mix the two.
      const refuseWhileCapturing = () => {
        if (!isTabCapturingRef.current(tabId)) return false;
        notify(`Not saved: ${requested.title} is still capturing. Stop it first.`);
        return true;
      };
      if (refuseWhileCapturing()) return "not_saved";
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
        let targetPath = original || askForPath ? undefined : requested.filePath;
        // Without a dialog, the choice dates from when the tab was opened or last saved.
        const chosenAt = targetPath
          ? Math.max(
              openedAtRef.current.get(tabId) ?? 0,
              writesRef.current.map((w) => w.tabId).lastIndexOf(tabId) + 1
            )
          : writesRef.current.length;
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
        const destination = targetPath;
        const picked = destination !== requested.filePath;
        const write = lastWriteRef.current.then(async (): Promise<SaveResult | "ask_again"> => {
          // Serialized only now, so edits made while the dialog was open or an earlier
          // write was running are included and script paths can be stored relative to the
          // capture file.
          const current = tabsRef.current.find((t) => t.id === tabId);
          if (!current || refuseWhileCapturing()) return "not_saved";
          // A capture that replaced the requested one meanwhile must not go to the file
          // chosen for the old one.
          const stillMeant = picked
            ? current.dataRevision === requested.dataRevision
            : current.filePath === destination;
          if (!stillMeant) return "ask_again";
          const sessionJson = serializeSessionJson(current, { captureFilePath: destination });
          try {
            await saveSrFile(tabId, destination, sessionJson, savedFromOtherTabs(tabId, chosenAt));
          } catch (err) {
            if (!isSharedTargetError(err)) throw err;
            notify(
              `${pathBasename(destination)} holds what you saved from another tab. Choose another name for ${current.title}.`,
              { reportTelemetry: false, durationMs: 8000 }
            );
            return "ask_again";
          }
          const result = finishSave(current, {
            filePath: destination,
            title: current.kind === "file" ? pathBasename(destination) : undefined,
          });
          notify(`Saved ${pathBasename(destination)} with embedded bus-badger-session.json`);
          return result;
        });
        lastWriteRef.current = write.catch(() => {});
        const result = await write;
        return result === "ask_again" ? await saveTab(tabId, true) : result;
      } catch (err) {
        if (isPartialSourceError(err)) {
          notify(
            `Not saved: ${pathBasename(requested.filePath ?? requested.title)} holds data that was not loaded, and saving over it would delete that data. Choose another name.`,
            { reportTelemetry: false, durationMs: 8000 }
          );
          return "not_saved";
        }
        notify(`Save .sr failed: ${String(err)}`);
        return "not_saved";
      }
    },
    [finishSave, notify, savedFromOtherTabs, tabsRef]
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
      // Tabs saved first may have been edited (a watched script reloading, say) while the
      // later ones were written.
      const atRiskNow = tabsRef.current.some((t) => t.dirty || isTabCapturingRef.current(t.id));
      if (atRiskNow) {
        notify("Saved, but something changed meanwhile — staying open so nothing is lost");
        return;
      }
      await quit();
    } finally {
      setQuitSaving(false);
    }
  }, [notify, quit, saveTab, tabsRef]);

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
