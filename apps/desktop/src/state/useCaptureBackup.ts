import { useEffect, useRef, type MutableRefObject } from "react";
import { backUpCapture, deleteCaptureBackup, isTauriRuntime } from "../backend/api";
import type { CaptureTab } from "../types/studio";
import { savedContentKey, serializeSessionJson } from "../utils/sessionFile";

/** Changes are collected this long before they are written. */
export const BACKUP_DELAY_MS = 1_500;
/** A tab whose backup failed is left alone this long. */
export const BACKUP_RETRY_MS = 60_000;

interface CaptureBackupDeps {
  tabs: CaptureTab[];
  tabsRef: MutableRefObject<CaptureTab[]>;
  capturingTabId: string | null;
  /** Current as of the call, not of the last render. */
  isTabCapturing: (tabId: string) => boolean;
  /** The backend stores the channel names it has, so it must have the latest. */
  renamesDone: () => Promise<void>;
  notify: (msg: string, opts?: { reportTelemetry?: boolean; durationMs?: number }) => void;
}

interface BackupStatus {
  /** What the backup holds, or `null` when that is not known. */
  key: string | null;
  /** Not to be tried again before this time (ms since the epoch). */
  retryAt: number;
  /** The same for removing it, once that has failed. */
  removeAt?: number;
}

/**
 * Keeps a backup of every tab with unsaved work, so that a crash or a power cut does not lose
 * it. The backup goes away once the tab is saved or closed. A tab that is capturing is left
 * alone until the run ends; the backup of its previous capture stays until then.
 */
export function useCaptureBackup(deps: CaptureBackupDeps): void {
  const depsRef = useRef(deps);
  depsRef.current = deps;
  /** Tabs the backend may hold a backup of. */
  const statusRef = useRef(new Map<string, BackupStatus>());
  /** Backups and their removal run one after another, in order. */
  const queueRef = useRef<Promise<void>>(Promise.resolve());
  const timerRef = useRef<{ id: number; due: number } | null>(null);
  const warnedRef = useRef(false);
  const unmountedRef = useRef(false);

  const schedule = (delayMs: number) => {
    const due = Date.now() + delayMs;
    if (timerRef.current) {
      if (timerRef.current.due <= due) return;
      window.clearTimeout(timerRef.current.id);
    }
    const id = window.setTimeout(() => {
      timerRef.current = null;
      queueRef.current = queueRef.current.then(sync);
    }, delayMs);
    timerRef.current = { id, due };
  };

  const sync = async (): Promise<void> => {
    const { tabsRef, notify } = depsRef.current;
    const status = statusRef.current;
    const current = (id: string) => tabsRef.current.find((t) => t.id === id);
    if (unmountedRef.current) return;
    for (const [id, { removeAt = 0 }] of [...status]) {
      if (current(id)?.dirty) continue;
      if (removeAt > Date.now()) {
        schedule(removeAt - Date.now());
        continue;
      }
      try {
        await deleteCaptureBackup(id);
        // The tab may have been edited again meanwhile.
        if (!current(id)?.dirty) status.delete(id);
        else status.set(id, { key: null, retryAt: 0 });
      } catch {
        status.set(id, { key: null, retryAt: 0, removeAt: Date.now() + BACKUP_RETRY_MS });
        schedule(BACKUP_RETRY_MS);
      }
    }
    for (const { id } of tabsRef.current) {
      await depsRef.current.renamesDone();
      if (unmountedRef.current) return;
      const tab = current(id);
      if (!tab?.dirty || tab.recordedSampleCount === 0) continue;
      if (depsRef.current.isTabCapturing(id)) continue;
      const known = status.get(id);
      const key = `${tab.dataRevision ?? 0}|${savedContentKey(tab)}`;
      if (known?.key === key) continue;
      if (known && known.retryAt > Date.now()) {
        schedule(known.retryAt - Date.now());
        continue;
      }
      try {
        // Without the capture's own path, so that script paths are stored in full: the
        // backup is somewhere else.
        await backUpCapture(id, tab.title, serializeSessionJson({ ...tab, filePath: undefined }));
        status.set(id, { key, retryAt: 0 });
        warnedRef.current = false;
      } catch (err) {
        if (!current(id)) continue; // closed meanwhile, and its capture with it
        status.set(id, { key: null, retryAt: Date.now() + BACKUP_RETRY_MS });
        schedule(BACKUP_RETRY_MS);
        if (!warnedRef.current) {
          warnedRef.current = true;
          notify(`No backup of ${tab.title}: ${String(err)}. Save it to keep it safe.`, {
            reportTelemetry: false,
            durationMs: 8_000,
          });
        }
      }
    }
  };

  const { tabs, capturingTabId } = deps;
  useEffect(() => {
    if (!isTauriRuntime()) return;
    const status = statusRef.current;
    const dirty = new Set(tabs.filter((t) => t.dirty).map((t) => t.id));
    // A restored tab has a backup before this hook ever wrote one.
    for (const id of dirty) if (!status.has(id)) status.set(id, { key: null, retryAt: 0 });
    if ([...status.keys()].some((id) => !dirty.has(id))) schedule(0);
    else if (dirty.size > 0) schedule(BACKUP_DELAY_MS);
  }, [tabs, capturingTabId]);

  // The backups themselves stay: without this component (after a UI crash) they are what is
  // left of the captures.
  useEffect(() => {
    unmountedRef.current = false;
    return () => {
      unmountedRef.current = true;
      if (timerRef.current) window.clearTimeout(timerRef.current.id);
      timerRef.current = null;
    };
  }, []);
}
