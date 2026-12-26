import { useEffect, useRef, useState } from "react";
import {
  isTauriRuntime,
  logFrontendEvent,
  queryBinsBatch,
  queryChannelActivity,
  queryChannelActivitySync,
} from "../../backend/api";
import type { CaptureTab, ChannelActivityBounds } from "../../types/studio";
import {
  isOverscanCacheFresh,
  planOverscanWindow,
  type OverscanBinsCache,
} from "../../utils/waveformCache";
import { isChannelRow, type RenderRow } from "./rows";

/**
 * Loads what the visible channels look like in and around the current view, and where their
 * nearest activity outside of it is. While a request runs, only the newest view is kept
 * waiting, so dragging neither floods the backend nor starves the display.
 */
export function useWaveformData(tab: CaptureTab, rows: RenderRow[], canvasWidth: number) {
  const [binsCache, setBinsCache] = useState<OverscanBinsCache | null>(null);
  const [activityBounds, setActivityBounds] = useState<Record<number, ChannelActivityBounds>>({});
  const binsCacheRef = useRef<OverscanBinsCache | null>(null);
  binsCacheRef.current = binsCache;
  const activeSessionRef = useRef(tab.id);
  activeSessionRef.current = tab.id;
  const binsInFlightRef = useRef(false);
  const binsPendingRef = useRef<{
    sessionId: string;
    channels: number[];
    channelsKey: string;
    startSample: number;
    endSample: number;
    recordedSampleCount: number;
    canvasWidth: number;
  } | null>(null);
  const activityInFlightRef = useRef(false);
  const activityPendingRef = useRef<{
    sessionId: string;
    channels: number[];
    startSample: number;
    endSample: number;
  } | null>(null);
  const lastIpcErrorRef = useRef<string | null>(null);

  // Load 3x-overscanned waveform bins in a single batched binary IPC call
  useEffect(() => {
    if (!isTauriRuntime()) return;
    if (tab.recordedSampleCount <= 0) {
      if (binsCacheRef.current?.sessionId === tab.id) {
        binsCacheRef.current = null;
        setBinsCache(null);
      }
      return;
    }
    const visibleChannelRows = rows.filter(isChannelRow);
    const visibleChannelIndices = visibleChannelRows.map((r) => r.channel.index);
    if (visibleChannelIndices.length === 0) return;

    const edgeSignature = visibleChannelRows.reduce((acc, r) => acc + r.channel.edgeCount, 0);
    // `dataRevision` separates acquisitions that happen to have the same length and
    // edge totals (e.g. a failed re-capture rolled back to the previous capture).
    const channelsKey = `${tab.dataRevision ?? 0}:${tab.recordedSampleCount}:${edgeSignature}:${visibleChannelIndices.join(",")}`;

    const req = {
      sessionId: tab.id,
      channels: visibleChannelIndices,
      channelsKey,
      startSample: tab.viewport.startSample,
      endSample: tab.viewport.endSample,
      recordedSampleCount: tab.recordedSampleCount,
      canvasWidth,
    };

    // Fast path: existing 3x overscan window already covers viewport with headroom & matching zoom resolution
    if (isOverscanCacheFresh(binsCacheRef.current, req)) {
      return;
    }

    const drainNext = (nextReq: typeof req) => {
      // Re-check freshness before issuing IPC in case an in-flight batch already satisfied it
      if (isOverscanCacheFresh(binsCacheRef.current, nextReq)) {
        binsInFlightRef.current = false;
        return;
      }
      binsInFlightRef.current = true;
      const plan = planOverscanWindow({
        startSample: nextReq.startSample,
        endSample: nextReq.endSample,
        recordedSampleCount: nextReq.recordedSampleCount,
        canvasWidth: nextReq.canvasWidth,
      });

      queryBinsBatch(
        nextReq.sessionId,
        nextReq.channels,
        plan.qStart,
        plan.qEnd,
        plan.numBins
      )
        .then((byChannel) => {
          if (activeSessionRef.current === nextReq.sessionId) {
            const nextCache: OverscanBinsCache = {
              sessionId: nextReq.sessionId,
              channelsKey: nextReq.channelsKey,
              qStart: plan.qStart,
              qEnd: plan.qEnd,
              binsPerSample: plan.binsPerSample,
              byChannel,
            };
            binsCacheRef.current = nextCache;
            setBinsCache(nextCache);
          }
        })
        .catch((err) => {
          const msg = err instanceof Error ? err.message : String(err);
          if (lastIpcErrorRef.current !== `bins:${msg}`) {
            lastIpcErrorRef.current = `bins:${msg}`;
            logFrontendEvent("viewport.queryBinsBatch", msg);
          }
        })
        .finally(() => {
          const queued = binsPendingRef.current;
          binsPendingRef.current = null;
          if (queued && activeSessionRef.current === queued.sessionId) {
            drainNext(queued);
          } else {
            binsInFlightRef.current = false;
          }
        });
    };

    if (binsInFlightRef.current) {
      binsPendingRef.current = req;
      return;
    }
    drainNext(req);
  }, [
    tab.id,
    tab.dataRevision,
    tab.recordedSampleCount,
    tab.viewport.startSample,
    tab.viewport.endSample,
    canvasWidth,
    rows,
  ]);

  // Query visible edge endpoints and nearest off-screen activity per visible channel (coalesced, non-starving)
  useEffect(() => {
    const visibleChannelIndices = rows
      .filter(isChannelRow)
      .map((r) => r.channel.index);

    if (visibleChannelIndices.length === 0 || tab.recordedSampleCount <= 0) {
      setActivityBounds({});
      return;
    }

    if (!isTauriRuntime()) {
      const list = queryChannelActivitySync(
        tab.id,
        visibleChannelIndices,
        tab.viewport.startSample,
        tab.viewport.endSample
      );
      const next: Record<number, ChannelActivityBounds> = {};
      for (const b of list) next[b.channel] = b;
      setActivityBounds(next);
      return;
    }

    const req = {
      sessionId: tab.id,
      channels: visibleChannelIndices,
      startSample: tab.viewport.startSample,
      endSample: tab.viewport.endSample,
    };

    const drainActivity = (nextReq: typeof req) => {
      activityInFlightRef.current = true;
      queryChannelActivity(
        nextReq.sessionId,
        nextReq.channels,
        nextReq.startSample,
        nextReq.endSample
      )
        .then((list) => {
          if (activeSessionRef.current === nextReq.sessionId) {
            const next: Record<number, ChannelActivityBounds> = {};
            for (const b of list) next[b.channel] = b;
            setActivityBounds(next);
          }
        })
        .catch((err) => {
          const msg = err instanceof Error ? err.message : String(err);
          if (lastIpcErrorRef.current !== `activity:${msg}`) {
            lastIpcErrorRef.current = `activity:${msg}`;
            logFrontendEvent("viewport.queryChannelActivity", msg);
          }
          if (activeSessionRef.current === nextReq.sessionId) setActivityBounds({});
        })
        .finally(() => {
          const queued = activityPendingRef.current;
          activityPendingRef.current = null;
          if (queued && activeSessionRef.current === queued.sessionId) {
            drainActivity(queued);
          } else {
            activityInFlightRef.current = false;
          }
        });
    };

    if (activityInFlightRef.current) {
      activityPendingRef.current = req;
      return;
    }
    drainActivity(req);
  }, [
    tab.id,
    tab.dataRevision,
    tab.recordedSampleCount,
    tab.viewport.startSample,
    tab.viewport.endSample,
    rows,
  ]);

  return { binsCache, activityBounds };
}
