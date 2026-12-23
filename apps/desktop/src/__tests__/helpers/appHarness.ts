import { fakeBackend, fakeChannels } from "./fakeTauri";

/** Make the fake backend answer `run_capture` the way the demo driver would. */
export function installDemoCapture(): void {
  fakeBackend.on("run_capture", (args) => ({
    session_id: args.request.session_id,
    sample_rate: args.request.sample_rate,
    sample_count: 20_000,
    trigger_sample: null,
    stop_reason: null,
    memory_bytes: 40_000,
    channels: fakeChannels(8),
  }));
}

/** A v2 session sidecar as the app writes it, with a three-deep decoder stack. */
export const SAVED_SESSION = {
  schema: "bus-badger-session/v2",
  version: 2,
  title: "bench.sr",
  sampleRate: 1_000_000,
  sampleCount: 40_000,
  triggerSample: 4_000,
  channels: [
    { index: 0, name: "SCL", color: "#38bdf8", visible: true, groupId: "grp-i2c" },
    { index: 1, name: "SDA", color: "#f472b6", visible: true, groupId: "grp-i2c" },
    { index: 2, name: "IRQ", color: "#a3e635", visible: false, groupId: null },
    { index: 3, name: "D3", color: "#facc15", visible: true, groupId: null },
  ],
  groups: [{ id: "grp-i2c", name: "Sensor bus", color: "#38bdf8", collapsed: false }],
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
      id: "an-hla1",
      decoderId: "sensor-hla",
      name: "Sensor",
      kind: "js_hla",
      parentId: "an-i2c",
      enabled: true,
      radix: "hex",
      channels: {},
      options: {},
      source: "// sensor hla",
      fileName: "sensor.js",
      filePath: "scripts/sensor.js",
    },
    {
      id: "an-hla2",
      decoderId: "report-hla",
      name: "Report",
      kind: "js_hla",
      parentId: "an-hla1",
      enabled: true,
      radix: "hex",
      channels: {},
      options: {},
      source: "// report hla",
      fileName: "report.js",
    },
  ],
  markers: [{ id: "m-1", label: "M1", sample: 4100, color: "#0ea5e9" }],
  cursors: { a: 4200, b: 4800 },
  viewport: { startSample: 3000, endSample: 9000 },
  trigger: {
    enabled: true,
    preTriggerPercent: 25,
    stages: [{ id: "S1", repeatCount: 2, conditions: { "0": "F", "1": "1" } }],
  },
};

/** Serve `/caps/bench.sr` (with the given sidecar) from the file dialog and loader. */
export function installSrFile(sessionJson: string): void {
  fakeBackend.on("pick_open_path", () => "/caps/bench.sr");
  fakeBackend.on("load_sr_file", (args) => ({
    session_id: args.sessionId,
    sample_rate: 1_000_000,
    sample_count: 40_000,
    trigger_sample: 4_000,
    memory_bytes: 80_000,
    session_json: sessionJson,
    channels: fakeChannels(4),
  }));
  fakeBackend.on("save_sr_file", () => null);
}
