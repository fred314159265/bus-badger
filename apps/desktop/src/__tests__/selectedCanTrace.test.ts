// @vitest-environment jsdom
import { renderHook, waitFor } from "@testing-library/react";
import { expect, it, vi } from "vitest";
import { makeFrame, makeNative, makeTab } from "./helpers/fixtures";
import { useSelectedWireTrace } from "../hooks/useSelectedWireTrace";
import { inspectCanFrame, inspectUartFrame, inspectClockFrame } from "../backend/api";

vi.mock("../backend/api", () => ({ inspectCanFrame: vi.fn(), inspectClockFrame: vi.fn(), inspectUartFrame: vi.fn(), isTauriRuntime: () => true }));

it("adds detail for one selected frame without mutating the capture or keeping stale detail", async () => {
  const frames = [makeFrame("can", 513), makeFrame("can", 514)];
  frames[0].fields.can_trace_omitted = true;
  const analyzer = makeNative("can", "can", { frames });
  const tab = makeTab({ analyzers: [analyzer] });
  const trace = { fields: [{ name: "SOF" }] };
  vi.mocked(inspectCanFrame).mockResolvedValueOnce(trace).mockResolvedValueOnce(null);
  const { result, rerender } = renderHook((selected: string) => useSelectedWireTrace(tab, selected), {
    initialProps: frames[0].id,
  });
  await waitFor(() => expect(result.current?.analyzers[0].frames[0].fields.can_trace).toEqual(trace));
  expect(result.current?.analyzers[0].frames[0].fields.can_trace_omitted).toBeUndefined();
  expect(frames[0].fields.can_trace).toBeUndefined();
  rerender(frames[1].id);
  expect(result.current).toBe(tab);
});

it("preserves on-demand detail when switching the status row", async () => {
  const frame = makeFrame("can", 1);
  const analyzer = makeNative("can", "can", { frames: [frame] });
  const trace = { fields: [{ name: "SOF" }] };
  vi.mocked(inspectCanFrame).mockClear().mockResolvedValue(trace);
  const tab = makeTab({ analyzers: [analyzer] });
  const { result, rerender } = renderHook((capture) => useSelectedWireTrace(capture, frame.id),
    { initialProps: tab }
  );
  await waitFor(() => expect(result.current?.analyzers[0].frames[0].fields.can_trace).toBe(trace));
  rerender({ ...tab, analyzers: [{ ...analyzer, showCanStatusRow: false }] });
  expect(result.current?.analyzers[0].showCanStatusRow).toBe(false);
  expect(result.current?.analyzers[0].frames[0].fields.can_trace).toBe(trace);
  expect(inspectCanFrame).toHaveBeenCalledTimes(1);
});

it("replays a TX word at the resolved rate and preserves capture-wide timing", async () => {
  const frame = { ...makeFrame("uart", 1), row: 1, fields: { baud: 19200, gap_samples: 64, uart_trace_omitted: true } };
  const analyzer = makeNative("uart", "uart", { frames: [frame], channels: { rx: 0, tx: 3 },
    options: { auto_baud: true, baud: 115200, invert_tx: true } });
  const tab = makeTab({ analyzers: [analyzer] });
  const uart_trace = { bits: [] };
  vi.mocked(inspectUartFrame).mockResolvedValueOnce({ uart_trace });
  const { result } = renderHook(() => useSelectedWireTrace(tab, frame.id));
  await waitFor(() => expect(result.current?.analyzers[0].frames[0].fields)
    .toEqual({ uart_trace, baud: 19200, gap_samples: 64 }));
  expect(inspectUartFrame).toHaveBeenCalledWith(tab.id, 3, expect.objectContaining({
    baud: 19200, invert: true,
  }), frame.startSample, frame.endSample);
});

it.each([
  ["on", undefined, "on"],
  ["auto", undefined, "auto"],
  ["on", false, "off"],
  ["auto", true, "on"],
] as const)("replays SWD with analyzer mode %s and recorded overrun %s", (base, recorded, expected) => {
  const request = { ...makeFrame("swd", 1), frameType: "request",
    fields: recorded === undefined ? {} : { overrun_detection: recorded } };
  const data = { ...makeFrame("swd", 2), frameType: "data" };
  const analyzer = makeNative("swd", "swd", {
    frames: [request, data], channels: { swclk: 0, swdio: 1 },
    options: { overrun_detection: base, turnaround: 2 },
  });
  const tab = makeTab({ analyzers: [analyzer] });
  vi.mocked(inspectClockFrame).mockClear().mockResolvedValueOnce(null);
  const { unmount } = renderHook(() => useSelectedWireTrace(tab, data.id));
  expect(inspectClockFrame).toHaveBeenCalledWith(tab.id, "swd", analyzer.channels,
    { turnaround: 2, overrun_detection: expected }, [request.startSample, data.startSample, data.endSample]);
  unmount();
});
