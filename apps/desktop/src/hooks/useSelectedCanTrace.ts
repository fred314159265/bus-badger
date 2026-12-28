import { useEffect, useMemo, useState } from "react";
import { inspectCanFrame, isTauriRuntime } from "../backend/api";
import type { CaptureTab } from "../types/studio";

/** Keep at most one on-demand trace, outside the saved session and decoder results. */
export function useSelectedCanTrace(tab: CaptureTab | null, selectedId: string | null) {
  const analyzers = tab?.analyzers;
  const session = tab?.id;
  const revision = tab?.dataRevision;
  const selection = useMemo(() => {
    if (!session || !selectedId || !isTauriRuntime()) return null;
    for (const analyzer of analyzers ?? []) {
      if (analyzer.kind !== "native" || analyzer.decoderId !== "can" || !analyzer.enabled) continue;
      const index = analyzer.frames.findIndex((frame) => frame.id === selectedId);
      const frame = analyzer.frames[index];
      if (frame && !frame.fields.can_trace) return { analyzer, index, frame };
    }
    return null;
  }, [session, analyzers, selectedId]);

  // Changes to waveform presentation must not discard or re-request wire detail.
  const frame = selection?.frame;
  const channels = selection?.analyzer.channels;
  const options = selection?.analyzer.options;
  const target = useMemo(
    () => session && frame && channels && options ? { session, revision, frame, channels, options } : null,
    [session, revision, frame, channels, options]
  );

  const [loaded, setLoaded] = useState<{
    target: NonNullable<typeof target>;
    trace: Record<string, unknown>;
  } | null>(null);

  useEffect(() => {
    setLoaded(null);
    if (!target) return;
    const { channels, options, frame } = target;
    let active = true;
    void inspectCanFrame(target.session, channels, options, frame.startSample, frame.endSample)
      .then((trace) => {
        if (active && trace) setLoaded({ target, trace });
      })
      .catch((error) => {
        if (active) console.warn("CAN inspection failed", error);
      });
    return () => { active = false; };
  }, [target]);

  const enriched = useMemo(() => {
    if (!analyzers || !selection || loaded?.target !== target) return null;
    const { frame, analyzer, index } = selection;
    const frames = analyzer.frames.slice();
    const fields: Record<string, unknown> = { ...frame.fields, can_trace: loaded.trace };
    delete fields.can_trace_omitted;
    frames[index] = { ...frame, fields };
    return analyzers.map((item) => item === analyzer ? { ...item, frames } : item);
  }, [analyzers, selection, target, loaded]);
  return tab && enriched ? { ...tab, analyzers: enriched } : tab;
}
