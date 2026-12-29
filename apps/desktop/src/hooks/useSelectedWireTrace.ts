import { useEffect, useMemo, useState } from "react";
import { inspectClockFrame, inspectCanFrame, inspectUartFrame, isTauriRuntime } from "../backend/api";
import type { CaptureTab } from "../types/studio";

/** Keep at most one on-demand trace, outside the saved session and decoder results. */
export function useSelectedWireTrace(tab: CaptureTab | null, selectedId: string | null) {
  const analyzers = tab?.analyzers;
  const session = tab?.id;
  const revision = tab?.dataRevision;
  const selection = useMemo(() => {
    if (!session || !selectedId || !isTauriRuntime()) return null;
    for (const analyzer of analyzers ?? []) {
      if (analyzer.kind !== "native" || !["can", "uart", "i2c", "spi", "onewire", "swd"].includes(analyzer.decoderId) || !analyzer.enabled) continue;
      const index = analyzer.frames.findIndex((frame) => frame.id === selectedId);
      const frame = analyzer.frames[index];
      if (!frame || frame.fields.can_trace || frame.fields.uart_trace || frame.fields.clock_trace) continue;
      const uart = analyzer.decoderId === "uart";
      if (uart && ["unknown_option", "break"].includes(frame.frameType)) continue;
      if (uart && analyzer.channels[frame.row === 1 ? "tx" : "rx"] === undefined) continue;
      const clock = ["i2c","spi","onewire","swd"].includes(analyzer.decoderId) ? analyzer.decoderId : undefined;
      if (clock && !["request", "ack", "rom_command", "address", "data", "transfer", "incomplete_byte", "incomplete_word", "partial_capture"].includes(frame.frameType)) continue;
      let anchor = frame.startSample;
      let requestFields: Record<string, unknown> | undefined;
      if (clock === "swd") {
        // A SELECT or DLCR write may have changed framing since capture start.
        let i = index;
        while (i > 0 && analyzer.frames[i].frameType !== "request" && index - i < 3) i--;
        const request = analyzer.frames[i];
        if (request.frameType !== "request") continue;
        anchor = request.startSample;
        requestFields = request.fields;
      } else if (clock === "onewire") {
        if (frame.fields.bits === 0) continue;
      } else if (clock === "i2c") {
        for (let i = index - 1; i >= 0; i--) {
          if (analyzer.frames[i].frameType === "start") {
            anchor = analyzer.frames[i].startSample;
            break;
          }
        }
      }
      return { analyzer, index, frame, uart, clock, anchor, requestFields };
    }
    return null;
  }, [session, analyzers, selectedId]);

  // Changes to waveform presentation must not discard or re-request wire detail.
  const frame = selection?.frame;
  const uart = selection?.uart;
  const clock = selection?.clock;
  const anchor = selection?.anchor;
  const channels = selection?.analyzer.channels;
  const base = selection?.analyzer.options;
  const requestFields = selection?.requestFields;
  const options = useMemo(() => {
    if (!base) return;
    if (clock === "swd" && requestFields) {
      const overrun = requestFields.overrun_detection;
      return {
        ...base,
        turnaround: requestFields.turnaround_cycles ?? base.turnaround,
        overrun_detection: typeof overrun === "boolean" ? (overrun ? "on" : "off") : base.overrun_detection,
      };
    }
    if (clock === "onewire") return { ...base, speed: frame?.fields.speed ?? base.speed };
    return base;
  }, [base, clock, requestFields, frame]);
  const target = useMemo(
    () => session && frame && channels && options ? { session, revision, frame, channels, options, uart, clock, anchor } : null,
    [session, revision, frame, channels, options, uart, clock, anchor]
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
    const request = target.clock
      ? inspectClockFrame(target.session, target.clock, channels, options, [target.anchor ?? frame.startSample, frame.startSample, frame.endSample])
      : target.uart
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
      : { ...frame.fields, [selection.clock ? "clock_trace" : "can_trace"]: loaded.trace };
    delete fields[selection.clock ? "clock_trace_omitted" : selection.uart ? "uart_trace_omitted" : "can_trace_omitted"];
    frames[index] = { ...frame, fields };
    return analyzers.map((item) => item === analyzer ? { ...item, frames } : item);
  }, [analyzers, selection, target, loaded]);
  return tab && enriched ? { ...tab, analyzers: enriched } : tab;
}
