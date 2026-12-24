import { describe, expect, it } from "vitest";
import { loadSrBytes } from "../backend/api";
import { createDemoCapture } from "../backend/browserFallback";
import { hydrateLoadedSrFromSummary } from "../state/tabFactory";
import {
  assignChannelToGroup,
  createGroup,
  setViewport,
} from "../state/tabsStore";
import {
  parseSessionJson,
  resolveSessionPath,
  serializeSessionJson,
  toSessionRelativePath,
} from "../utils/sessionFile";
import { buildSrArchiveBytes } from "../utils/srWriter";
import { makeNative, makeScript, makeTab } from "./helpers/fixtures";

describe("session sidecar paths", () => {
  it("stores script paths relative to the capture file and resolves them back (POSIX)", () => {
    const capture = "/home/dev/bench/captures/run1.sr";
    expect(toSessionRelativePath("/home/dev/bench/captures/tmp102.js", capture)).toBe("tmp102.js");
    expect(toSessionRelativePath("/home/dev/bench/decoders/tmp102.js", capture)).toBe(
      "../decoders/tmp102.js"
    );
    expect(resolveSessionPath("../decoders/tmp102.js", capture)).toBe(
      "/home/dev/bench/decoders/tmp102.js"
    );
    expect(resolveSessionPath("tmp102.js", capture)).toBe("/home/dev/bench/captures/tmp102.js");
  });

  it("handles Windows drive paths and keeps cross-drive paths absolute", () => {
    const capture = "C:\\Users\\dev\\captures\\run1.sr";
    expect(toSessionRelativePath("C:\\Users\\dev\\decoders\\a.js", capture)).toBe(
      "../decoders/a.js"
    );
    expect(resolveSessionPath("../decoders/a.js", capture)).toBe("C:\\Users\\dev\\decoders\\a.js");
    expect(toSessionRelativePath("D:\\tools\\a.js", capture)).toBe("D:\\tools\\a.js");
  });

  it("keeps the absolute path when there is no capture file or no shared directory", () => {
    expect(toSessionRelativePath("/opt/a.js", undefined)).toBe("/opt/a.js");
    expect(toSessionRelativePath("/opt/a.js", "/home/dev/run.sr")).toBe("/opt/a.js");
    expect(resolveSessionPath("/opt/a.js", "/home/dev/run.sr")).toBe("/opt/a.js");
    // A relative path cannot be resolved without knowing where the capture lives.
    expect(resolveSessionPath("a.js", undefined)).toBe("a.js");
  });

  it("cannot be walked above the filesystem root by a crafted sidecar", () => {
    expect(resolveSessionPath("../../../../../etc/x.js", "/home/run.sr")).toBe("/etc/x.js");
  });
});

describe("session sidecar v2", () => {
  const tab = makeTab({
    filePath: "/bench/captures/run1.sr",
    groups: [
      { id: "grp-a", name: "SPI Flash", color: "#34d399", collapsed: true },
      { id: "grp-b", name: "Empty", color: "#fbbf24", collapsed: false },
    ],
    channels: makeTab().channels.map((c) =>
      c.index <= 1 ? { ...c, groupId: "grp-a", name: `SIG${c.index}` } : c
    ),
    analyzers: [
      makeNative("an-i2c"),
      makeScript("an-hla", "js_hla", "an-i2c", { filePath: "/bench/decoders/hla.js" }),
    ],
    markers: [{ id: "m-1", label: "M1", sample: 4030, color: "#0ea5e9" }],
    viewport: { startSample: 1200, endSample: 9000 },
    hardware: {
      ...makeTab().hardware,
      trigger: {
        enabled: true,
        preTriggerPercent: 25,
        stages: [
          { id: "S1", repeatCount: 1, conditions: { 0: "F" } },
          { id: "S2", repeatCount: 3, conditions: { 1: "1", 2: "R" } },
        ],
      },
    },
  });

  it("writes schema v2 with groups, viewport and trigger while keeping every v1 key", () => {
    const json = JSON.parse(serializeSessionJson(tab));
    expect(json.schema).toBe("bus-badger-session/v2");
    expect(json.version).toBe(2);
    // v1 keys the core crate's slice sanitizer reads must stay where they were.
    expect(json.triggerSample).toBe(4000);
    expect(json.sampleCount).toBe(40_000);
    expect(json.cursors).toEqual({ a: 4000, b: 4500 });
    expect(json.markers[0].sample).toBe(4030);
    expect(json.groups).toEqual(tab.groups);
    expect(json.channels[0]).toMatchObject({ index: 0, name: "SIG0", groupId: "grp-a" });
    expect(json.channels[3].groupId).toBeNull();
    expect(json.viewport).toEqual({ startSample: 1200, endSample: 9000 });
    expect(json.trigger.stages[1]).toEqual({
      id: "S2",
      repeatCount: 3,
      conditions: { 1: "1", 2: "R" },
    });
    expect(json.trigger.stages[0]).not.toHaveProperty("logic");
    // Stored relative to the capture file.
    expect(json.analyzers[1].filePath).toBe("../decoders/hla.js");
  });

  it("round-trips groups, markers, decoders, viewport and trigger", () => {
    const parsed = parseSessionJson(serializeSessionJson(tab), {
      captureFilePath: "/moved/captures/run1.sr",
    });
    expect(parsed).not.toBeNull();
    if (!parsed) return;
    expect(parsed.version).toBe(2);
    expect(parsed.groups).toEqual(tab.groups);
    expect(parsed.channels.map((c) => c.groupId)).toEqual(["grp-a", "grp-a", null, null]);
    expect(parsed.markers).toEqual(tab.markers);
    expect(parsed.viewport).toEqual(tab.viewport);
    expect(parsed.trigger).toEqual(tab.hardware.trigger);
    expect(parsed.cursors).toEqual({ a: 4000, b: 4500 });
    expect(parsed.analyzers.map((a) => [a.id, a.kind, a.parentId])).toEqual([
      ["an-i2c", "native", undefined],
      ["an-hla", "js_hla", "an-i2c"],
    ]);
    // The relative script path follows the capture to its new folder.
    expect(parsed.analyzers[1].filePath).toBe("/moved/decoders/hla.js");
  });

  it("still loads v1 sidecars (no groups, viewport or trigger)", () => {
    const v1 = JSON.stringify({
      schema: "bus-badger-session/v1",
      title: "old.sr",
      triggerSample: null,
      channels: [{ index: 0, name: "SCL", color: "#fbbf24", visible: false }],
      analyzers: [
        {
          id: "an-i2c",
          decoderId: "i2c",
          name: "I2C0",
          kind: "native",
          enabled: true,
          radix: "hex",
          channels: { scl: 0, sda: 1 },
          options: {},
        },
        {
          id: "an-hla",
          decoderId: "tmp102-hla",
          name: "TMP102",
          kind: "js_hla",
          parentId: "an-i2c",
          source: "// hla",
          filePath: "/abs/tmp102.js",
        },
      ],
      markers: [{ id: "m-1", label: "M1", sample: 12, color: "#0ea5e9" }],
      cursors: { a: 1, b: 2 },
    });
    const parsed = parseSessionJson(v1, { captureFilePath: "/somewhere/old.sr" });
    expect(parsed).not.toBeNull();
    if (!parsed) return;
    expect(parsed.version).toBe(1);
    expect(parsed.groups).toEqual([]);
    expect(parsed.viewport).toBeNull();
    expect(parsed.trigger).toBeNull();
    expect(parsed.triggerSample).toBeNull();
    expect(parsed.channels[0]).toEqual({
      index: 0,
      name: "SCL",
      color: "#fbbf24",
      visible: false,
      groupId: null,
    });
    expect(parsed.analyzers[1]).toMatchObject({
      id: "an-hla",
      parentId: "an-i2c",
      enabled: true,
      filePath: "/abs/tmp102.js",
    });
    expect(parsed.markers).toHaveLength(1);
  });

  it("tolerates malformed sidecars instead of failing the file open", () => {
    expect(parseSessionJson("not json")).toBeNull();
    expect(parseSessionJson("[1,2,3]")).toBeNull();
    expect(parseSessionJson(null)).toBeNull();
    const parsed = parseSessionJson(
      JSON.stringify({
        schema: "bus-badger-session/v2",
        version: 2,
        channels: "nope",
        groups: [{ id: "g1" }, { id: "g1", name: "dup" }, { name: "no id" }, 7],
        analyzers: [{ id: "x" }, { id: "y", decoderId: "uart", kind: "wat" }, null],
        markers: [{ sample: "soon" }, { sample: 5 }],
        viewport: { startSample: 10, endSample: 2 },
        trigger: { enabled: "yes", stages: [{ conditions: { 3: "Q", 4: "R", x: "1" } }] },
      })
    );
    expect(parsed).not.toBeNull();
    if (!parsed) return;
    expect(parsed.channels).toEqual([]);
    expect(parsed.groups).toEqual([
      { id: "g1", name: "g1", color: "#38bdf8", collapsed: false },
    ]);
    expect(parsed.analyzers).toEqual([]);
    expect(parsed.markers).toEqual([
      { id: "m-restored-1", label: "M2", sample: 5, color: "#0ea5e9" },
    ]);
    expect(parsed.viewport).toBeNull();
    expect(parsed.trigger).toEqual({
      enabled: false,
      preTriggerPercent: 10,
      stages: [{ id: "S1", repeatCount: 1, conditions: { 4: "R" } }],
    });
  });

  it("drops a channel's reference to a group that does not exist", () => {
    const dangling = makeTab({
      channels: makeTab().channels.map((c) => (c.index === 0 ? { ...c, groupId: "ghost" } : c)),
    });
    expect(JSON.parse(serializeSessionJson(dangling)).channels[0].groupId).toBeNull();
  });
});

describe("save → reload round trip through the capture loader", () => {
  it("restores groups, markers, decoders, viewport and trigger from an .sr archive", async () => {
    const demo = createDemoCapture("vitest-roundtrip-src", 8, 1_000_000, 40_000);
    let tab = makeTab({
      id: "vitest-roundtrip-src",
      title: "roundtrip.sr",
      recordedSampleCount: demo.sampleCount,
      triggerSample: null,
      channels: demo.channelNames.map((name, index) => ({
        index,
        name,
        color: "#60a5fa",
        visible: index !== 7,
        groupId: null,
        initialLevel: 0 as const,
        finalLevel: 0 as const,
        edgeCount: 0,
        stuckLevel: null,
      })),
      analyzers: [
        makeNative("an-i2c", "i2c", { name: "I2C0", channels: { scl: 5, sda: 6 } }),
        makeScript("an-hla", "js_hla", "an-i2c", {
          name: "Count frames",
          source: `export const meta = { id: "count", name: "Count", kind: "hla", input_decoder: "uart" };
export function decode(ctx) {
  if (ctx.frames.length === 0) return;
  ctx.emit({ start: ctx.frames[0].start_sample, end: ctx.frames[ctx.frames.length - 1].end_sample, type: "summary", label: "n=" + ctx.frames.length });
}`,
        }),
      ],
      markers: [{ id: "m-9", label: "M9", sample: 1234, color: "#10b981" }],
      cursorA: { sample: 100 },
      cursorB: { sample: 900 },
      hardware: {
        ...makeTab().hardware,
        trigger: {
          enabled: true,
          preTriggerPercent: 40,
          stages: [{ id: "S1", repeatCount: 2, conditions: { 4: "F" } }],
        },
      },
    });
    tab = createGroup(tab, { id: "grp-i2c", name: "Sensor bus" });
    tab = assignChannelToGroup(tab, 5, "grp-i2c");
    tab = assignChannelToGroup(tab, 6, "grp-i2c");
    tab = setViewport(tab, 2000, 12_000, false);

    const bytes = buildSrArchiveBytes({
      sampleRate: demo.sampleRate,
      sampleCount: demo.sampleCount,
      channelNames: demo.channelNames,
      planes: demo.planes,
      sessionJson: serializeSessionJson(tab),
    });

    const summary = await loadSrBytes("vitest-roundtrip-dst", bytes);
    const { tab: reloaded, restoredSession } = await hydrateLoadedSrFromSummary(
      "vitest-roundtrip-dst",
      "roundtrip.sr",
      undefined,
      summary
    );

    expect(restoredSession).toBe(true);
    expect(reloaded.kind).toBe("file");
    expect(reloaded.dirty).toBe(false);
    expect(reloaded.groups).toEqual(tab.groups);
    expect(reloaded.channels.filter((c) => c.groupId === "grp-i2c").map((c) => c.index)).toEqual([
      5, 6,
    ]);
    expect(reloaded.channels[7].visible).toBe(false);
    expect(reloaded.markers).toEqual(tab.markers);
    expect(reloaded.viewport).toEqual({ startSample: 2000, endSample: 12_000 });
    expect(reloaded.hardware.trigger).toEqual(tab.hardware.trigger);
    expect(reloaded.cursorA.sample).toBe(100);
    expect(reloaded.cursorB.sample).toBe(900);

    // Decoders are re-run on the loaded data; the HLA runs on its configured parent
    // (I2C), not on the `input_decoder` its meta happens to name (uart).
    const i2c = reloaded.analyzers.find((a) => a.id === "an-i2c");
    const hla = reloaded.analyzers.find((a) => a.id === "an-hla");
    expect(i2c?.frames.length).toBeGreaterThan(0);
    expect(hla?.parentId).toBe("an-i2c");
    expect(hla?.diagnostic ?? null).toBeNull();
    expect(hla?.frames.map((f) => f.label)).toEqual([`n=${i2c?.frames.length}`]);
    expect(hla?.watching).toBe(false);
  });

  it("opens a capture with no sidecar as an ungrouped, full-span tab", async () => {
    const demo = createDemoCapture("vitest-plain-src", 8, 1_000_000, 20_000);
    const bytes = buildSrArchiveBytes({
      sampleRate: demo.sampleRate,
      sampleCount: demo.sampleCount,
      channelNames: demo.channelNames,
      planes: demo.planes,
    });
    const summary = await loadSrBytes("vitest-plain-dst", bytes);
    const { tab, restoredSession } = await hydrateLoadedSrFromSummary(
      "vitest-plain-dst",
      "plain.sr",
      undefined,
      summary
    );
    expect(restoredSession).toBe(false);
    expect(tab.groups).toEqual([]);
    expect(tab.analyzers).toEqual([]);
    expect(tab.markers).toEqual([]);
    expect(tab.viewport).toEqual({ startSample: 0, endSample: demo.sampleCount });
  });
});

describe("trigger time limit", () => {
  const roundTrip = (timeoutSeconds: unknown) =>
    parseSessionJson(
      JSON.stringify({
        schema: "bus-badger-session/v2",
        version: 2,
        trigger: { enabled: true, preTriggerPercent: 10, timeoutSeconds, stages: [] },
      })
    )?.trigger?.timeoutSeconds;

  it("is read back, and anything that is not a limit means none", () => {
    expect(roundTrip(60)).toBe(60);
    for (const none of [undefined, 0, -5, "60", null]) expect(roundTrip(none)).toBeUndefined();
  });
});
