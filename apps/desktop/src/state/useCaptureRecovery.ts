import { useCallback, useEffect, useRef, useState } from "react";
import {
  closeSession,
  discardRecoverableCapture,
  listRecoverableCaptures,
  restoreCapture,
  type RecoverableCapture,
} from "../backend/api";
import type { CaptureTab } from "../types/studio";
import { appendWarnings, toastDurationMs } from "../utils/captureMessages";
import { hydrateLoadedSrFromSummary } from "./tabFactory";

interface CaptureRecoveryDeps {
  openTab: (tab: CaptureTab) => void;
  notify: (msg: string, opts?: { reportTelemetry?: boolean; durationMs?: number }) => void;
  onLoadStart: (sessionId: string, title: string) => void;
  onLoadEnd: (sessionId: string) => void;
  scheduleBackgroundGlitchScan: (tab: CaptureTab) => void;
}

/** Offers the unsaved captures an earlier run left behind. */
export function useCaptureRecovery(deps: CaptureRecoveryDeps) {
  const depsRef = useRef(deps);
  depsRef.current = deps;
  const [offered, setOffered] = useState<RecoverableCapture[]>([]);
  const [postponed, setPostponed] = useState(false);
  /** Whether the backend has told what earlier runs, or a UI before this one, left behind. */
  const [listed, setListed] = useState(false);
  const [busy, setBusy] = useState(false);
  const busyRef = useRef(false);

  useEffect(() => {
    let cancelled = false;
    listRecoverableCaptures()
      .then((found) => {
        if (!cancelled) setOffered(found);
      })
      .catch(() => {
        // Logged by the backend; the captures are offered again next time.
      })
      .finally(() => {
        if (!cancelled) setListed(true);
      });
    return () => {
      cancelled = true;
    };
  }, []);

  /** Run `action` on every offered capture; those it fails for stay on offer. */
  const forEachOffered = useCallback(
    async (captures: RecoverableCapture[], action: (c: RecoverableCapture) => Promise<void>) => {
      if (busyRef.current) return null;
      busyRef.current = true;
      setBusy(true);
      const failures: string[] = [];
      for (const capture of captures) {
        try {
          await action(capture);
          setOffered((prev) => prev.filter((c) => c.id !== capture.id));
        } catch (err) {
          failures.push(`${capture.title}: ${String(err)}`);
        }
      }
      busyRef.current = false;
      setBusy(false);
      return failures;
    },
    []
  );

  const restoreAll = useCallback(async () => {
    const warnings: string[] = [];
    const failures = await forEachOffered(offered, async (capture) => {
      const { openTab, onLoadStart, onLoadEnd, scheduleBackgroundGlitchScan } = depsRef.current;
      const id = `tab-file-${Date.now()}-${Math.random().toString(36).slice(2, 6)}`;
      onLoadStart(id, capture.title);
      try {
        const loaded = await restoreCapture(capture.id, id);
        const { tab } = await hydrateLoadedSrFromSummary(id, capture.title, undefined, loaded);
        warnings.push(...(loaded.warnings ?? []).map((w) => `${capture.title}: ${w}`));
        openTab({ ...tab, dirty: true });
        scheduleBackgroundGlitchScan(tab);
      } catch (err) {
        void closeSession(id).catch(() => {});
        throw err;
      } finally {
        onLoadEnd(id);
      }
    });
    if (failures === null) return;
    const restored = offered.length - failures.length;
    const message =
      failures.length > 0
        ? `Could not restore ${failures.join("; ")}`
        : `Restored ${restored} unsaved ${restored === 1 ? "capture" : "captures"} — save to keep`;
    depsRef.current.notify(
      appendWarnings(message, warnings),
      // Titles are the user's own words.
      {
        reportTelemetry: false,
        durationMs: Math.max(failures.length > 0 ? 8_000 : 4_000, toastDurationMs(null, warnings)),
      }
    );
  }, [forEachOffered, offered]);

  const discardAll = useCallback(async () => {
    const failures = await forEachOffered(offered, (c) => discardRecoverableCapture(c.id));
    if (failures !== null && failures.length > 0) {
      depsRef.current.notify(`Could not discard ${failures.join("; ")}`, {
        reportTelemetry: false,
      });
    }
  }, [forEachOffered, offered]);

  return {
    offered: postponed ? [] : offered,
    listed,
    busy,
    restoreAll: useCallback(() => void restoreAll(), [restoreAll]),
    discardAll,
    /** Hide the offer; it is made again the next time the app starts. */
    postpone: useCallback(() => setPostponed(true), []),
  };
}
