import { describe, expect, it, vi } from "vitest";
import {
  analyzerRunOrder,
  buildUpstreamChain,
  descendantsOf,
  eligibleParents,
  rootAnalyzers,
} from "../state/analyzerChain";
import {
  mergeRunResults,
  rerunAnalyzers,
  runAnalyzer,
  withDescendantIds,
  type AnalyzerRuntime,
} from "../state/analyzerRunner";
import { makeFrame, makeNative, makeScript } from "./helpers/fixtures";

function fakeRuntime(overrides: Partial<AnalyzerRuntime> = {}): AnalyzerRuntime & {
  runNative: ReturnType<typeof vi.fn>;
  runScript: ReturnType<typeof vi.fn>;
} {
  const runNative = vi.fn(
    overrides.runNative ??
      (async (_s: string, analyzerId: string) => ({
        frames: [makeFrame(analyzerId, 0), makeFrame(analyzerId, 1)],
        elapsedMs: 1,
      }))
  );
  const runScript = vi.fn(
    overrides.runScript ??
      (async (params: { analyzerId: string; upstreamFrames: { label: string }[] }) => ({
        ok: true,
        // Echo how many upstream frames the script saw so tests can assert the wiring.
        frames: params.upstreamFrames.map((f, i) =>
          makeFrame(params.analyzerId, i, `${params.analyzerId}<${f.label}`)
        ),
        logs: [],
        elapsedMs: 2,
        diagnostic: null,
      }))
  );
  return { runNative, runScript } as never;
}

describe("buildUpstreamChain — the parent chain the UI configured", () => {
  it("describes a native parent with normalized options (regression: HLA must not fall back to meta.input_decoder)", () => {
    const uart = makeNative("an-uart", "uart", {
      channels: { rx: 3 },
      options: { baud_rate: 9600 },
    });
    const hla = makeScript("an-hla", "js_hla", "an-uart");
    const chain = buildUpstreamChain([uart, hla], hla);
    expect(chain).toEqual({
      ok: true,
      parentAnalyzer: uart,
      parent: {
        analyzerId: "an-uart",
        kind: "native",
        decoderId: "uart",
        channels: { rx: 3 },
        // Same normalization as a direct native run, so the backend reuses its cached frames.
        options: { baud: 9600 },
        parent: null,
      },
    });
  });

  it("describes a JS protocol decoder parent by its source and channels", () => {
    const proto = makeScript("an-proto", "js_protocol", undefined, {
      channels: { sig: 2 },
      options: { max_us: 2 },
      source: "export const meta = {id:'p'};",
    });
    const hla = makeScript("an-hla", "js_hla", "an-proto");
    const chain = buildUpstreamChain([proto, hla], hla);
    expect(chain.ok && chain.parent).toEqual({
      analyzerId: "an-proto",
      kind: "script",
      source: "export const meta = {id:'p'};",
      channels: { sig: 2 },
      options: { max_us: 2 },
      parent: null,
    });
  });

  it("nests an HLA stacked on another HLA down to the native root", () => {
    const i2c = makeNative("an-i2c");
    const hla1 = makeScript("an-hla1", "js_hla", "an-i2c");
    const hla2 = makeScript("an-hla2", "js_hla", "an-hla1");
    const chain = buildUpstreamChain([i2c, hla1, hla2], hla2);
    expect(chain.ok).toBe(true);
    if (!chain.ok) return;
    expect(chain.parentAnalyzer?.id).toBe("an-hla1");
    expect(chain.parent?.analyzerId).toBe("an-hla1");
    expect(chain.parent?.kind).toBe("script");
    expect(chain.parent?.parent?.analyzerId).toBe("an-i2c");
    expect(chain.parent?.parent?.kind).toBe("native");
    expect(chain.parent?.parent?.parent).toBeNull();
  });

  it("returns no input for a script without a parent or with a deleted parent", () => {
    const orphan = makeScript("an-hla", "js_hla", "an-gone");
    expect(buildUpstreamChain([orphan], orphan)).toEqual({
      ok: true,
      parent: null,
      parentAnalyzer: null,
    });
  });

  it("rejects cycles instead of recursing forever", () => {
    const a = makeScript("a", "js_hla", "b");
    const b = makeScript("b", "js_hla", "a");
    const self = makeScript("s", "js_hla", "s");
    const res = buildUpstreamChain([a, b], a);
    expect(res.ok).toBe(false);
    if (!res.ok) expect(res.message).toMatch(/stacking cycle/);
    expect(buildUpstreamChain([self], self).ok).toBe(false);
  });

  it("rejects stacks deeper than the backend limit", () => {
    const stack = [makeNative("n0")];
    for (let i = 1; i <= 18; i += 1) {
      stack.push(makeScript(`h${i}`, "js_hla", i === 1 ? "n0" : `h${i - 1}`));
    }
    const res = buildUpstreamChain(stack, stack[stack.length - 1]);
    expect(res.ok).toBe(false);
    if (!res.ok) expect(res.message).toMatch(/deeper than 16/);
  });
});

describe("stack helpers", () => {
  const i2c = makeNative("an-i2c");
  const spi = makeNative("an-spi", "spi");
  const hla1 = makeScript("an-hla1", "js_hla", "an-i2c");
  const hla2 = makeScript("an-hla2", "js_hla", "an-hla1");
  const orphan = makeScript("an-orphan", "js_hla", "an-missing");
  // Deliberately listed children-first to prove ordering is derived, not positional.
  const stack = [hla2, orphan, hla1, spi, i2c];

  it("lists descendants at every depth, parents first", () => {
    expect(descendantsOf(stack, "an-i2c").map((d) => [d.analyzer.id, d.depth])).toEqual([
      ["an-hla1", 1],
      ["an-hla2", 2],
    ]);
    expect([...withDescendantIds(stack, "an-hla1")]).toEqual(["an-hla1", "an-hla2"]);
  });

  it("treats analyzers with a missing parent, and cycle members, as visible roots", () => {
    expect(rootAnalyzers(stack).map((a) => a.id)).toEqual(["an-orphan", "an-spi", "an-i2c"]);
    const a = makeScript("a", "js_hla", "b");
    const b = makeScript("b", "js_hla", "a");
    expect(rootAnalyzers([a, b]).map((x) => x.id)).toEqual(["a"]);
    expect(descendantsOf([a, b], "a").map((d) => d.analyzer.id)).toEqual(["b"]);
  });

  it("orders runs so every parent decodes before its children", () => {
    const order = analyzerRunOrder(stack).map((a) => a.id);
    expect(order).toHaveLength(stack.length);
    expect(order.indexOf("an-i2c")).toBeLessThan(order.indexOf("an-hla1"));
    expect(order.indexOf("an-hla1")).toBeLessThan(order.indexOf("an-hla2"));
  });

  it("offers only parents that cannot create a cycle", () => {
    expect(eligibleParents(stack, "an-hla1").map((a) => a.id)).toEqual([
      "an-orphan",
      "an-spi",
      "an-i2c",
    ]);
  });
});

describe("rerunAnalyzers — the single decode path for a stack", () => {
  it("feeds each script the frames of its configured parent, at any depth", async () => {
    const i2c = makeNative("an-i2c");
    const proto = makeScript("an-proto", "js_protocol");
    const onNative = makeScript("an-on-native", "js_hla", "an-i2c");
    const onProto = makeScript("an-on-proto", "js_hla", "an-proto");
    const onHla = makeScript("an-on-hla", "js_hla", "an-on-native");
    const rt = fakeRuntime({
      runScript: async (params) => ({
        ok: true,
        frames:
          params.analyzerId === "an-proto"
            ? [makeFrame("an-proto", 0, "edge")]
            : params.upstreamFrames.map((f, i) =>
                makeFrame(params.analyzerId, i, `${params.analyzerId}<${f.label}`)
              ),
        logs: [],
        elapsedMs: 2,
        diagnostic: null,
      }),
    });

    const { analyzers, errors } = await rerunAnalyzers(
      "sess",
      [onHla, onProto, onNative, proto, i2c],
      { freshData: true, runtime: rt }
    );
    expect(errors).toEqual([]);
    const byId = new Map(analyzers.map((a) => [a.id, a]));
    expect(byId.get("an-on-native")?.frames.map((f) => f.label)).toEqual([
      "an-on-native<f0",
      "an-on-native<f1",
    ]);
    expect(byId.get("an-on-proto")?.frames.map((f) => f.label)).toEqual(["an-on-proto<edge"]);
    expect(byId.get("an-on-hla")?.frames.map((f) => f.label)).toEqual([
      "an-on-hla<an-on-native<f0",
      "an-on-hla<an-on-native<f1",
    ]);
    // Result keeps the caller's ordering.
    expect(analyzers.map((a) => a.id)).toEqual([
      "an-on-hla",
      "an-on-proto",
      "an-on-native",
      "an-proto",
      "an-i2c",
    ]);

    // The backend request carries the same chain the UI shows.
    const hlaOnHlaCall = rt.runScript.mock.calls
      .map((c) => c[0])
      .find((p) => p.analyzerId === "an-on-hla");
    expect(hlaOnHlaCall.parent.analyzerId).toBe("an-on-native");
    expect(hlaOnHlaCall.parent.parent.analyzerId).toBe("an-i2c");
    const hlaOnProtoCall = rt.runScript.mock.calls
      .map((c) => c[0])
      .find((p) => p.analyzerId === "an-on-proto");
    expect(hlaOnProtoCall.parent).toMatchObject({ analyzerId: "an-proto", kind: "script" });
    expect(hlaOnProtoCall.parent.parent).toBeNull();
  });

  it("never keeps frames from the previous capture when a script fails on fresh data", async () => {
    const stale = [makeFrame("an-hla", 0, "old")];
    const hla = makeScript("an-hla", "js_hla", undefined, {
      frames: stale,
      lastGoodFrames: stale,
    });
    const rt = fakeRuntime({
      runScript: async () => ({
        ok: false,
        frames: [],
        logs: ["boom"],
        elapsedMs: 1,
        diagnostic: { kind: "runtime", message: "boom", line: 3, column: null },
      }),
    });
    const fresh = await rerunAnalyzers("sess", [hla], { freshData: true, runtime: rt });
    expect(fresh.analyzers[0].frames).toEqual([]);
    expect(fresh.analyzers[0].lastGoodFrames).toEqual([]);
    expect(fresh.analyzers[0].diagnostic?.message).toBe("boom");

    // Editing a script on the same data keeps showing the last good frames.
    const same = await rerunAnalyzers("sess", [hla], { freshData: false, runtime: rt });
    expect(same.analyzers[0].frames).toEqual(stale);
    expect(same.analyzers[0].lastGoodFrames).toEqual(stale);
  });

  it("reports a stacking diagnostic for cycles without calling the runtime", async () => {
    const a = makeScript("a", "js_hla", "b");
    const b = makeScript("b", "js_hla", "a");
    const rt = fakeRuntime();
    const { analyzers } = await rerunAnalyzers("sess", [a, b], { freshData: true, runtime: rt });
    expect(rt.runScript).not.toHaveBeenCalled();
    expect(analyzers.map((x) => x.diagnostic?.kind)).toEqual(["stacking", "stacking"]);
  });

  it("skips disabled analyzers on fresh data but still decodes a disabled parent of an enabled HLA", async () => {
    const old = [makeFrame("x", 0, "old")];
    const disabledAlone = makeNative("an-off", "uart", { enabled: false, frames: old });
    const disabledParent = makeNative("an-parent", "i2c", { enabled: false, frames: old });
    const child = makeScript("an-child", "js_hla", "an-parent");
    const rt = fakeRuntime();
    const { analyzers } = await rerunAnalyzers(
      "sess",
      [disabledAlone, disabledParent, child],
      { freshData: true, runtime: rt }
    );
    expect(rt.runNative.mock.calls.map((c) => c[1])).toEqual(["an-parent"]);
    expect(analyzers[0].frames).toEqual([]); // stale frames cleared, not kept
    expect(analyzers[1].frames).toHaveLength(2);
    expect(analyzers[2].frames).toHaveLength(2);
  });

  it("does not run scripts stacked on a native decoder that failed", async () => {
    const parent = makeNative("an-parent");
    const child = makeScript("an-child", "js_hla", "an-parent", {
      frames: [makeFrame("an-child", 0, "old")],
    });
    const rt = fakeRuntime({
      runNative: async () => {
        throw new Error("channel 9 out of range");
      },
    });
    const { analyzers, errors } = await rerunAnalyzers("sess", [parent, child], {
      freshData: true,
      runtime: rt,
    });
    expect(errors).toEqual([
      { analyzerId: "an-parent", name: "an-parent", message: "channel 9 out of range" },
    ]);
    expect(rt.runScript).not.toHaveBeenCalled();
    expect(analyzers[1].frames).toEqual([]);
    expect(analyzers[1].diagnostic).toEqual({
      kind: "upstream",
      message: "upstream decoder 'an-parent' failed: channel 9 out of range",
      line: null,
      column: null,
    });
  });

  it("with `only`, runs exactly the edited analyzer and its descendants (even when disabled)", async () => {
    const i2c = makeNative("an-i2c", "i2c", { frames: [makeFrame("an-i2c", 0, "kept")] });
    const hla = makeScript("an-hla", "js_hla", "an-i2c", { enabled: false });
    const other = makeNative("an-uart", "uart");
    const rt = fakeRuntime();
    const { analyzers } = await rerunAnalyzers("sess", [i2c, hla, other], {
      freshData: false,
      only: withDescendantIds([i2c, hla, other], "an-hla"),
      runtime: rt,
    });
    expect(rt.runNative).not.toHaveBeenCalled();
    expect(rt.runScript).toHaveBeenCalledTimes(1);
    expect(analyzers[1].frames.map((f) => f.label)).toEqual(["an-hla<kept"]);
    expect(analyzers[0]).toBe(i2c);
    expect(analyzers[2]).toBe(other);
  });

  it("runAnalyzer turns a rejected script call into a diagnostic", async () => {
    const hla = makeScript("an-hla", "js_hla");
    const rt = fakeRuntime({
      runScript: async () => {
        throw new Error("ipc closed");
      },
    });
    const outcome = await runAnalyzer("sess", [hla], hla, { freshData: true, runtime: rt });
    expect(outcome.analyzer.diagnostic).toEqual({
      kind: "core",
      message: "ipc closed",
      line: null,
      column: null,
    });
  });

  it("mergeRunResults copies only run output, preserving edits made meanwhile", () => {
    const before = makeScript("an-hla", "js_hla", undefined, { source: "v1" });
    const result = { ...before, frames: [makeFrame("an-hla", 0)], elapsedMs: 4, logs: ["l"] };
    const editedMeanwhile = { ...before, source: "v2", name: "renamed" };
    const [merged] = mergeRunResults([editedMeanwhile], [result]);
    expect(merged.source).toBe("v2");
    expect(merged.name).toBe("renamed");
    expect(merged.frames).toHaveLength(1);
    expect(merged.logs).toEqual(["l"]);
    // Analyzers deleted while decoding are not resurrected.
    expect(mergeRunResults([], [result])).toEqual([]);
  });
});
