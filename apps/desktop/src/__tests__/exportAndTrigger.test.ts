import { describe, expect, it } from "vitest";
import { listDevices, type BackendDeviceInfo } from "../backend/api";
import type { TriggerPipelineConfig } from "../types/studio";
import {
  FRAME_CSV_HEADER,
  csvCell,
  framesToCsv,
  framesToJson,
  type ExportableFrame,
} from "../utils/frameExport";
import { getMaxTriggerStages, toBackendTriggerSpec } from "../utils/triggerSpec";
import { makeFrame } from "./helpers/fixtures";

function exportable(idx: number, overrides: Partial<ExportableFrame> = {}): ExportableFrame {
  return { ...makeFrame("an-i2c", idx), analyzerName: "I2C0", ...overrides };
}

describe("decoded frame export", () => {
  it("includes end time, exact sample range and decoded fields (regression: CSV dropped them)", () => {
    const csv = framesToCsv(
      [
        exportable(1, {
          protocol: "I2C",
          frameType: "data",
          label: "0x48",
          startSample: 4_100,
          endSample: 4_190,
          fields: { data: 72, ack: true },
        }),
      ],
      1_000_000,
      4_000
    );
    const [header, row] = csv.split("\n");
    expect(header).toBe(FRAME_CSV_HEADER);
    expect(header.split(",")).toEqual([
      "time_us",
      "protocol",
      "analyzer",
      "type",
      "label",
      "severity",
      "end_time_us",
      "start_sample",
      "end_sample",
      "fields",
    ]);
    expect(row).toBe(
      '+100.0 µs,I2C,I2C0,data,0x48,normal,+190.0 µs,4100,4190,"{""data"":72,""ack"":true}"'
    );
  });

  it("quotes cells containing commas, quotes or newlines so columns never shift", () => {
    expect(csvCell('say "hi", ok')).toBe('"say ""hi"", ok"');
    expect(csvCell("plain")).toBe("plain");
    expect(csvCell("line\nbreak")).toBe('"line\nbreak"');
    const csv = framesToCsv(
      [exportable(0, { analyzerName: "UART, debug", label: 'He said "x"' })],
      1_000_000,
      null
    );
    expect(csv.split("\n")[1]).toContain('"UART, debug"');
    expect(csv.split("\n")[1]).toContain('"He said ""x"""');
  });

  it("exports the same frames as JSON with their fields intact", () => {
    const frames = [exportable(0), exportable(1)];
    const parsed = JSON.parse(framesToJson(frames)) as ExportableFrame[];
    expect(parsed).toHaveLength(2);
    expect(parsed[1]).toMatchObject({ analyzerName: "I2C0", endSample: 15, fields: { value: 1 } });
  });
});

function device(maxStages: number): BackendDeviceInfo {
  return {
    id: "dslogic:1",
    driver_id: "dslogic",
    vendor: "DreamSourceLab",
    model: "DSLogic Plus",
    capabilities: {
      max_channels: 16,
      presets: [],
      supports_rle: true,
      supports_external_clock: false,
      supports_glitch_filter: false,
      triggers: {
        hardware_triggers: true,
        max_stages: maxStages,
        supports_pre_trigger_ratio: true,
      },
    },
  };
}

describe("trigger spec sent to the backend", () => {
  const trigger: TriggerPipelineConfig = {
    enabled: true,
    preTriggerPercent: 25,
    stages: [
      { id: "S1", repeatCount: 1, conditions: { 0: "F", 1: "1" } },
      { id: "S2", repeatCount: 0, conditions: {} },
      { id: "S3", repeatCount: 4, conditions: { 2: "E", 40: "R" } },
      { id: "S4", repeatCount: 1, conditions: { 3: "0" } },
    ],
  };

  it("sends every condition of a stage together — there is no per-stage AND/OR switch", () => {
    const spec = toBackendTriggerSpec(trigger, "single", 8);
    expect(spec).toEqual({
      pre_trigger_ratio: 0.25,
      stages: [
        { conditions: { 0: "falling", 1: "high" }, repeat_count: 1 },
        // S2 has no conditions and is dropped; channel 40 is outside the 8-channel tier.
        { conditions: { 2: "either_edge" }, repeat_count: 4 },
        { conditions: { 3: "low" }, repeat_count: 1 },
      ],
    });
    expect(JSON.stringify(spec)).not.toMatch(/logic|AND|OR/);
  });

  it("never sends more stages than the device reports in capabilities.triggers.max_stages", () => {
    expect(getMaxTriggerStages(device(16))).toBe(16);
    expect(getMaxTriggerStages(device(2))).toBe(2);
    expect(getMaxTriggerStages(null)).toBeNull();
    expect(toBackendTriggerSpec(trigger, "single", 8, 2)?.stages).toHaveLength(2);
    expect(toBackendTriggerSpec(trigger, "single", 8, 1)?.stages).toEqual([
      { conditions: { 0: "falling", 1: "high" }, repeat_count: 1 },
    ]);
    // A device with no trigger engine gets no trigger at all.
    expect(toBackendTriggerSpec(trigger, "single", 8, 0)).toBeNull();
  });

  it("sends nothing when the trigger is off or the run is immediate", () => {
    expect(toBackendTriggerSpec({ ...trigger, enabled: false }, "single", 8)).toBeNull();
    expect(toBackendTriggerSpec(trigger, "immediate", 8)).toBeNull();
  });

  it("the browser preview's demo device matches the real demo driver: no trigger engine", async () => {
    const [demo] = await listDevices();
    expect(demo.driver_id).toBe("demo");
    expect(demo.capabilities.triggers).toEqual({
      hardware_triggers: false,
      max_stages: 0,
      supports_pre_trigger_ratio: false,
    });
    expect(getMaxTriggerStages(demo)).toBe(0);
  });
});
