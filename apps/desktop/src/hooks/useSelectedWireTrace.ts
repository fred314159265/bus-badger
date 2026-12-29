import { useEffect, useMemo, useState } from "react";
import { inspectCanFrame, inspectUartFrame, isTauriRuntime } from "../backend/api";
import type { CaptureTab } from "../types/studio";

/** Keep at most one on-demand trace, outside the saved session and decoder results. */
export function useSelectedWireTrace(tab: CaptureTab | null, selectedId: string | null) {
  const analyzers = tab?.analyzers;
  const session = tab?.id;
  const revision = tab?.dataRevision;
  const selection = useMemo(() => {
    if (!session || !selectedId || !isTauriRuntime()) return null;
    for (const analyzer of analyzers ?? []) {
      if (analyzer.kind !== "native" || !["can", "uart"].includes(analyzer.decoderId) || !analyzer.enabled) continue;
      const index = analyzer.frames.findIndex((frame) => frame.id === selectedId);
      const frame = analyzer.frames[index];
      if (!frame || frame.fields.can_trace || frame.fields.uart_trace) continue;
      const uart = analyzer.decoderId === "uart";
      if (uart && ["unknown_option", "break"].includes(frame.frameType)) continue;
      if (uart && analyzer.channels[frame.row === 1 ? "tx" : "rx"] === undefined) continue;
      return { analyzer, index, frame, uart };
    }
    return null;
  }, [session, analyzers, selectedId]);

  // Changes to waveform presentation must not discard or re-request wire detail.
  const frame = selection?.frame;
  const uart = selection?.uart;
  const channels = selection?.analyzer.channels;
  const options = selection?.analyzer.options;
  const target = useMemo(
    () => session && frame && channels && options ? { session, revision, frame, channels, options, uart } : null,
    [session, revision, frame, channels, options, uart]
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
    const request = target.uart
      ? inspectUartFrame(target.session, frame.row === 1 ? channels.tx : channels.rx, {
          ...options,
          baud: frame.fields.baud ?? options.baud ?? options.baud_rate ?? 115200,
          invert: (frame.row === 1 ? options.invert_tx : options.invert) ?? false,
        }, frame.startSample, frame.endSample)
      : inspectCanFrame(target.session, channels, options, frame.startSample, frame.endSample);
    void request
      .then((trace) => {
        if (active && trace) setLoaded({ target, trace });
      })
      .catch((error) => {
        if (active) console.warn("Wire inspection failed", error);
      });
    return () => { active = false; };
  }, [target]);

  const enriched = useMemo(() => {
    if (!analyzers || !selection || loaded?.target !== target) return null;
    const { frame, analyzer, index } = selection;
    const frames = analyzer.frames.slice();
    const fields: Record<string, unknown> = selection.uart
      ? { ...loaded.trace, ...frame.fields }
      : { ...frame.fields, can_trace: loaded.trace };
    delete fields[selection.uart ? "uart_trace_omitted" : "can_trace_omitted"];
    frames[index] = { ...frame, fields };
    return analyzers.map((item) => item === analyzer ? { ...item, frames } : item);
  }, [analyzers, selection, target, loaded]);
  return tab && enriched ? { ...tab, analyzers: enriched } : tab;
}
