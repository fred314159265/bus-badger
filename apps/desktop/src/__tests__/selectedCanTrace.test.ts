// @vitest-environment jsdom
import { renderHook, waitFor } from "@testing-library/react";
import { expect, it, vi } from "vitest";
import { makeFrame, makeNative, makeTab } from "./helpers/fixtures";
import { useSelectedCanTrace } from "../hooks/useSelectedCanTrace";
import { inspectCanFrame } from "../backend/api";

vi.mock("../backend/api", () => ({ inspectCanFrame: vi.fn(), isTauriRuntime: () => true }));

it("adds detail for one selected frame without mutating the capture or keeping stale detail", async () => {
  const frames = [makeFrame("can", 513), makeFrame("can", 514)];
  frames[0].fields.can_trace_omitted = true;
  const analyzer = makeNative("can", "can", { frames });
  const tab = makeTab({ analyzers: [analyzer] });
  const trace = { fields: [{ name: "SOF" }] };
  vi.mocked(inspectCanFrame).mockResolvedValueOnce(trace).mockResolvedValueOnce(null);
  const { result, rerender } = renderHook((selected: string) => useSelectedCanTrace(tab, selected), {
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
  const { result, rerender } = renderHook((capture) => useSelectedCanTrace(capture, frame.id),
    { initialProps: tab }
  );
  await waitFor(() => expect(result.current?.analyzers[0].frames[0].fields.can_trace).toBe(trace));
  rerender({ ...tab, analyzers: [{ ...analyzer, showCanStatusRow: false }] });
  expect(result.current?.analyzers[0].showCanStatusRow).toBe(false);
  expect(result.current?.analyzers[0].frames[0].fields.can_trace).toBe(trace);
  expect(inspectCanFrame).toHaveBeenCalledTimes(1);
});
