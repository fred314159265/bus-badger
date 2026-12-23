// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { App } from "../App";
import { installDomStubs } from "./helpers/domStubs";
import { fakeBackend, fakeChannels, setTauriRuntime } from "./helpers/fakeTauri";

vi.mock("@tauri-apps/api/core", async () => (await import("./helpers/fakeTauri")).coreModule);
vi.mock("@tauri-apps/api/event", async () => (await import("./helpers/fakeTauri")).eventModule);
vi.mock(
  "@tauri-apps/api/webview",
  async () => (await import("./helpers/fakeTauri")).webviewModule
);

function installDemoCapture(): void {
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

async function openDemoCapture(): Promise<string> {
  fireEvent.click(await screen.findByRole("button", { name: "Open Demo Capture" }));
  await screen.findByRole("tab");
  const request = fakeBackend.lastCall("run_capture")?.args.request as { session_id: string };
  return request.session_id;
}

function tabs(): HTMLElement[] {
  return screen.queryAllByRole("tab");
}

beforeEach(() => {
  installDomStubs();
  window.localStorage.clear();
  fakeBackend.reset();
  setTauriRuntime(true);
});

afterEach(() => {
  cleanup();
  setTauriRuntime(false);
});

describe("desktop app start-up", () => {
  it("starts with an honest empty workspace: no demo tabs, no capture, no invented MCP activity", async () => {
    render(<App />);
    expect(await screen.findByText("No capture open")).toBeTruthy();
    expect(tabs()).toHaveLength(0);
    expect(screen.getByRole("button", { name: /Open \.sr Capture/ })).toBeTruthy();
    expect(screen.getByRole("button", { name: "New Live Hardware Capture" })).toBeTruthy();
    expect(screen.getByRole("button", { name: "Open Demo Capture" })).toBeTruthy();

    await waitFor(() => expect(fakeBackend.callsTo("list_devices").length).toBeGreaterThan(0));
    const issued = new Set(fakeBackend.calls.map((c) => c.cmd));
    for (const cmd of [
      "run_capture",
      "load_sr_file",
      "load_sr_bytes",
      "run_native_decoder",
      "run_script_decoder",
      "watch_js_file",
      "record_test_mcp_activity",
    ]) {
      expect(issued.has(cmd), `${cmd} must not run at start-up`).toBe(false);
    }
    expect(document.body.textContent).not.toContain("demo_mixed.sr");
  });
});

describe("tab lifecycle", () => {
  it("closing a tab releases its backend session and returns to the empty workspace", async () => {
    installDemoCapture();
    render(<App />);
    const sessionId = await openDemoCapture();
    expect(tabs()).toHaveLength(1);
    expect(fakeBackend.callsTo("close_session")).toHaveLength(0);

    fireEvent.click(screen.getByRole("button", { name: /^Close / }));

    await waitFor(() =>
      expect(fakeBackend.callsTo("close_session").map((c) => c.args)).toEqual([{ sessionId }])
    );
    expect(tabs()).toHaveLength(0);
    expect(await screen.findByText("No capture open")).toBeTruthy();
    expect(screen.queryByRole("alertdialog")).toBeNull();
  });

  it("gives every tab its own session and closes only the one that was asked for", async () => {
    installDemoCapture();
    render(<App />);
    const first = await openDemoCapture();
    fireEvent.click(screen.getByRole("button", { name: "New tab or open capture" }));
    fireEvent.click(await screen.findByRole("menuitem", { name: /Open Demo Capture/ }));
    await waitFor(() => expect(tabs()).toHaveLength(2));
    const second = (fakeBackend.lastCall("run_capture")?.args.request as { session_id: string })
      .session_id;
    expect(second).not.toBe(first);

    const closeButtons = screen.getAllByRole("button", { name: /^Close / });
    fireEvent.click(closeButtons[0]);

    await waitFor(() => expect(tabs()).toHaveLength(1));
    expect(fakeBackend.callsTo("close_session").map((c) => c.args)).toEqual([
      { sessionId: first },
    ]);
  });

  it("asks before closing a tab with unsaved changes", async () => {
    installDemoCapture();
    render(<App />);
    const sessionId = await openDemoCapture();

    // Add a marker: an edit that is lost if the tab closes unsaved.
    fireEvent.keyDown(window, { key: "m" });
    await screen.findByLabelText("Unsaved changes");

    fireEvent.click(screen.getByRole("button", { name: /^Close / }));
    const dialog = await screen.findByRole("alertdialog");
    expect(fakeBackend.callsTo("close_session")).toHaveLength(0);

    fireEvent.click(within(dialog).getByRole("button", { name: "Cancel" }));
    await waitFor(() => expect(screen.queryByRole("alertdialog")).toBeNull());
    expect(tabs()).toHaveLength(1);
    expect(fakeBackend.callsTo("close_session")).toHaveLength(0);

    fireEvent.click(screen.getByRole("button", { name: /^Close / }));
    const again = await screen.findByRole("alertdialog");
    fireEvent.click(within(again).getByRole("button", { name: "Close Without Saving" }));
    await waitFor(() =>
      expect(fakeBackend.callsTo("close_session").map((c) => c.args)).toEqual([{ sessionId }])
    );
    expect(tabs()).toHaveLength(0);
    expect(fakeBackend.callsTo("save_sr_file")).toHaveLength(0);
  });
});

const SAVED_SESSION = {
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

function installSrFile(sessionJson: string): void {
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

/** Open the file, make one edit, and "Save & Close"; returns the session JSON that was written. */
async function openEditSaveClose(): Promise<{ sessionId: string; saved: any }> {
  const savesBefore = fakeBackend.callsTo("save_sr_file").length;
  fireEvent.click(await screen.findByRole("button", { name: /Open \.sr Capture/ }));
  await screen.findByRole("tab", { name: /bench\.sr/ });
  const sessionId = fakeBackend.lastCall("load_sr_file")?.args.sessionId as string;
  // Decoders restored from the session run before the tab appears; wait for the stack.
  await waitFor(() =>
    expect(
      fakeBackend.callsTo("run_script_decoder").filter((c) => c.args.request.session_id === sessionId)
        .length
    ).toBeGreaterThanOrEqual(2)
  );

  fireEvent.keyDown(window, { key: "m" });
  await screen.findByLabelText("Unsaved changes");
  fireEvent.click(screen.getByRole("button", { name: /^Close / }));
  const dialog = await screen.findByRole("alertdialog");
  fireEvent.click(within(dialog).getByRole("button", { name: "Save & Close" }));
  await waitFor(() =>
    expect(fakeBackend.callsTo("save_sr_file")).toHaveLength(savesBefore + 1)
  );
  await waitFor(() => expect(tabs()).toHaveLength(0));
  const call = fakeBackend.lastCall("save_sr_file");
  expect(call?.args.sessionId).toBe(sessionId);
  expect(call?.args.path).toBe("/caps/bench.sr");
  return { sessionId, saved: JSON.parse(call?.args.sessionJson as string) };
}

describe("opening a saved capture", () => {
  it("runs each HLA on the parent chain stored in the session", async () => {
    installSrFile(JSON.stringify(SAVED_SESSION));
    render(<App />);
    fireEvent.click(await screen.findByRole("button", { name: /Open \.sr Capture/ }));
    await screen.findByRole("tab", { name: /bench\.sr/ });
    const sessionId = fakeBackend.lastCall("load_sr_file")?.args.sessionId as string;
    expect(fakeBackend.lastCall("load_sr_file")?.args.path).toBe("/caps/bench.sr");

    await waitFor(() => expect(fakeBackend.callsTo("run_script_decoder")).toHaveLength(2));
    expect(fakeBackend.callsTo("run_native_decoder").map((c) => c.args)).toEqual([
      { sessionId, decoderId: "i2c", channels: { scl: 0, sda: 1 }, options: expect.any(Object) },
    ]);

    const [first, second] = fakeBackend.callsTo("run_script_decoder").map((c) => c.args.request);
    const nativeNode = {
      analyzer_id: "an-i2c",
      kind: "native",
      decoder_id: "i2c",
      source: null,
      channels: { scl: 0, sda: 1 },
      options: expect.any(Object),
      parent: null,
    };
    expect(first).toEqual({
      session_id: sessionId,
      analyzer_id: "an-hla1",
      source: "// sensor hla",
      channels: {},
      options: {},
      parent: nativeNode,
    });
    expect(second).toEqual({
      session_id: sessionId,
      analyzer_id: "an-hla2",
      source: "// report hla",
      channels: {},
      options: {},
      parent: {
        analyzer_id: "an-hla1",
        kind: "script",
        decoder_id: null,
        source: "// sensor hla",
        channels: {},
        options: {},
        parent: nativeNode,
      },
    });
    // A restored script is not being watched until the user asks for it.
    expect(fakeBackend.callsTo("watch_js_file")).toHaveLength(0);
  });

  it("round-trips groups, markers, decoders, viewport and trigger through save and reload", async () => {
    installSrFile(JSON.stringify(SAVED_SESSION));
    render(<App />);

    const first = await openEditSaveClose();
    expect(fakeBackend.callsTo("close_session").map((c) => c.args)).toEqual([
      { sessionId: first.sessionId },
    ]);
    expect(first.saved.schema).toBe("bus-badger-session/v2");
    expect(first.saved.version).toBe(2);
    expect(first.saved.groups).toEqual(SAVED_SESSION.groups);
    expect(first.saved.channels).toEqual(SAVED_SESSION.channels);
    expect(first.saved.viewport).toEqual(SAVED_SESSION.viewport);
    expect(first.saved.trigger).toEqual(SAVED_SESSION.trigger);
    expect(first.saved.cursors).toEqual(SAVED_SESSION.cursors);
    expect(first.saved.triggerSample).toBe(4_000);
    expect(
      first.saved.analyzers.map((a: any) => [a.id, a.kind, a.parentId ?? null, a.filePath ?? null])
    ).toEqual([
      ["an-i2c", "native", null, null],
      ["an-hla1", "js_hla", "an-i2c", "scripts/sensor.js"],
      ["an-hla2", "js_hla", "an-hla1", null],
    ]);
    // The marker added with "M" (at cursor A) was saved next to the loaded one.
    expect(first.saved.markers.map((m: any) => [m.label, m.sample])).toEqual([
      ["M1", 4100],
      ["M2", 4200],
    ]);

    // Reload exactly what was written, edit again, save again: nothing else may drift.
    installSrFile(JSON.stringify(first.saved));
    const second = await openEditSaveClose();
    expect(second.sessionId).not.toBe(first.sessionId);
    expect(second.saved.markers.map((m: any) => [m.label, m.sample])).toEqual([
      ["M1", 4100],
      ["M2", 4200],
      ["M3", 4200],
    ]);
    expect({ ...second.saved, markers: [] }).toEqual({ ...first.saved, markers: [] });
  });
});
