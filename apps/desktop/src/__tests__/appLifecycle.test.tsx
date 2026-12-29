// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { App } from "../App";
import { installDomStubs } from "./helpers/domStubs";
import { installDemoCapture, installSrFile, SAVED_SESSION } from "./helpers/appHarness";
import { fakeBackend, setTauriRuntime } from "./helpers/fakeTauri";

vi.mock("@tauri-apps/api/core", async () => (await import("./helpers/fakeTauri")).coreModule);
vi.mock("@tauri-apps/api/event", async () => (await import("./helpers/fakeTauri")).eventModule);
vi.mock(
  "@tauri-apps/api/webview",
  async () => (await import("./helpers/fakeTauri")).webviewModule
);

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
  it("saves the CAN status row switch per decoder without rerunning the decoder", async () => {
    installSrFile(JSON.stringify({
      ...SAVED_SESSION,
      analyzers: [0, 1].map((rx) => ({
        ...SAVED_SESSION.analyzers[0], id: `can${rx}`, name: `CAN${rx}`, decoderId: "can", channels: { rx },
      })),
    }));
    fakeBackend.on("run_native_decoder", () => ({
      elapsed_ms: 1,
      frames: [{
        start_sample: 5000, end_sample: 7000, frame_type: "crc_error", label: "CRC ERR",
        fields: { crc_ok: false }, row: 0, severity: "error",
      }],
    }));
    const view = render(<App />);
    fireEvent.click(await screen.findByRole("button", { name: /Open \.sr Capture/ }));
    await screen.findByRole("tab", { name: /bench\.sr/ });
    fireEvent.click(screen.getByRole("button", { name: "Protocol Analyzers" }));
    const openSettings = () => {
      for (const button of screen.getAllByTitle("Configure pins and decoder options")) {
        fireEvent.click(button);
      }
      return screen.getAllByRole("switch", { name: "Error & status row" });
    };
    const heights = () => Array.from(view.container.querySelectorAll<HTMLElement>(".decoder-row-gutter"), r => r.style.height);
    const switches = openSettings();
    expect(heights()).toEqual(["40px", "40px"]);
    fireEvent.click(switches[0]);
    expect(heights()).toEqual(["25px", "40px"]);
    expect(fakeBackend.callsTo("run_native_decoder")).toHaveLength(2);
    fireEvent.keyDown(document.body, { key: "s", ctrlKey: true });
    await waitFor(() => expect(fakeBackend.callsTo("save_sr_file")).toHaveLength(1));
    const saved = fakeBackend.lastCall("save_sr_file")!.args.sessionJson;
    expect(JSON.parse(saved).analyzers[0].options).not.toHaveProperty("showCanStatusRow");
    view.unmount();
    installSrFile(saved);
    render(<App />);
    fireEvent.click(await screen.findByRole("button", { name: /Open \.sr Capture/ }));
    await screen.findByRole("tab", { name: /bench\.sr/ });
    fireEvent.click(screen.getByRole("button", { name: "Protocol Analyzers" }));
    expect(openSettings().map(el => el.getAttribute("aria-checked"))).toEqual(["false", "true"]);
  });

  it("selects a partly visible CAN frame in place and still navigates from the frames list", async () => {
    const viewport = { startSample: 6000, endSample: 6500 };
    installSrFile(JSON.stringify({
      ...SAVED_SESSION,
      channels: SAVED_SESSION.channels.map((c) => ({ ...c, groupId: null, visible: c.index === 0 })),
      groups: [],
      analyzers: [{
        ...SAVED_SESSION.analyzers[0], id: "can0", name: "CAN", decoderId: "can", channels: { rx: 0 },
      }],
      viewport,
    }));
    fakeBackend.on("run_native_decoder", () => ({
      elapsed_ms: 1,
      frames: [5500, 25000].map((start, i) => ({
        start_sample: start, end_sample: start + 5000, frame_type: "can_fd_frame",
        label: i ? "0x456 FD" : "0x123 FD", fields: { fd: true }, row: 0, severity: "normal",
      })),
    }));
    fakeBackend.on("inspect_can_frame", () => null);
    render(<App />);
    fireEvent.click(await screen.findByRole("button", { name: /Open \.sr Capture/ }));
    const waveform = await screen.findByRole("application", { name: /Waveform/ });
    fireEvent.mouseDown(waveform, { clientX: 120, clientY: 48 });
    await waitFor(() => expect(fakeBackend.lastCall("inspect_can_frame")?.args.start).toBe(5500));
    const saveView = async () => {
      const before = fakeBackend.callsTo("save_sr_file").length;
      fireEvent.keyDown(document.body, { key: "s", ctrlKey: true });
      await waitFor(() => expect(fakeBackend.callsTo("save_sr_file")).toHaveLength(before + 1));
      return JSON.parse(fakeBackend.lastCall("save_sr_file")!.args.sessionJson).viewport;
    };
    expect(await saveView()).toEqual(viewport);
    fireEvent.click(screen.getByTitle(/Toggle Protocol Frames/));
    fireEvent.click(await screen.findByRole("row", { name: /0x123 FD/ }));
    expect(await saveView()).toEqual(viewport);
    fireEvent.click(await screen.findByRole("row", { name: /0x456 FD/ }));
    const moved = await saveView();
    expect(moved.startSample).toBeLessThan(27500);
    expect(moved.endSample).toBeGreaterThan(27500);
  });

  it("shows what the loader could not take from the file", async () => {
    installSrFile("");
    fakeBackend.on("load_sr_file", (args) => ({
      session_id: args.sessionId,
      sample_rate: 1_000_000,
      sample_count: 40_000,
      trigger_sample: null,
      memory_bytes: 80_000,
      session_json: null,
      warnings: [
        "file does not state its sample rate; assuming 1 MHz",
        "2 analog channels were not loaded",
      ],
      channels: [0, 1].map((index) => ({
        index,
        name: `D${index}`,
        initial_level: 0,
        final_level: 0,
        edge_count: 4,
        stuck_level: null,
      })),
    }));
    render(<App />);
    fireEvent.click(await screen.findByRole("button", { name: /Open \.sr Capture/ }));
    await screen.findByRole("tab", { name: /bench\.sr/ });
    const toast = await screen.findByText(/Opened bench\.sr/);
    expect(toast.textContent).toContain(
      "Warning: file does not state its sample rate; assuming 1 MHz · 2 analog channels were not loaded"
    );
  });

  it("runs each HLA on the parent chain stored in the session", async () => {
    installSrFile(JSON.stringify(SAVED_SESSION));
    render(<App />);
    fireEvent.click(await screen.findByRole("button", { name: /Open \.sr Capture/ }));
    await screen.findByRole("tab", { name: /bench\.sr/ });
    const sessionId = fakeBackend.lastCall("load_sr_file")?.args.sessionId as string;
    expect(fakeBackend.lastCall("load_sr_file")?.args.path).toBe("/caps/bench.sr");

    await waitFor(() => expect(fakeBackend.callsTo("run_script_decoder")).toHaveLength(2));
    expect(fakeBackend.callsTo("run_native_decoder").map((c) => c.args)).toEqual([
      {
        sessionId,
        analyzerId: "an-i2c",
        decoderId: "i2c",
        channels: { scl: 0, sda: 1 },
        options: expect.any(Object),
      },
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

  it("adds I2S and SWD with expected defaults", async () => {
    installDemoCapture();
    render(<App />);
    const sessionId = await openDemoCapture();

    fireEvent.click(screen.getByRole("button", { name: "Protocol Analyzers" }));
    await screen.findByText("Protocol Analyzers");
    fireEvent.click(screen.getByRole("button", { name: /Add Analyzer/i }));
    fireEvent.click(screen.getByRole("button", { name: /I2S Audio/i }));

    await waitFor(() =>
      expect(fakeBackend.callsTo("run_native_decoder").some((c) => c.args.decoderId === "i2s")).toBe(
        true
      )
    );
    const i2sCall = fakeBackend.callsTo("run_native_decoder").find((c) => c.args.decoderId === "i2s")!;
    expect(i2sCall.args.sessionId).toBe(sessionId);
    expect(i2sCall.args.options).toEqual({
      format: "i2s",
      word_size: 0,
      bit_order: "msb",
      ws_left: "low",
      sample_edge: "rising",
    });
    expect(Object.keys(i2sCall.args.channels as Record<string, number>).sort()).toEqual([
      "sck",
      "sd",
      "ws",
    ]);

    fireEvent.click(screen.getByRole("button", { name: /Add Analyzer/i }));
    fireEvent.click(screen.getByRole("button", { name: /ARM SWD/i }));

    await waitFor(() =>
      expect(fakeBackend.callsTo("run_native_decoder").some((c) => c.args.decoderId === "swd")).toBe(
        true
      )
    );
    const swdCall = fakeBackend.callsTo("run_native_decoder").find((c) => c.args.decoderId === "swd")!;
    expect(swdCall.args.options).toEqual({
      turnaround: 1,
      overrun_detection: "auto",
      strict_start: false,
      no_reply_data: false,
      target_sample: "falling",
      detail: "summary",
      trace_start_sample: 0,
    });
    expect(Object.keys(swdCall.args.channels as Record<string, number>).sort()).toEqual([
      "swclk",
      "swdio",
    ]);
  });

  it("allows setting I2C glitch_filter_ns to 50 and back to 0", async () => {
    installSrFile(JSON.stringify(SAVED_SESSION));
    render(<App />);
    fireEvent.click(await screen.findByRole("button", { name: /Open \.sr Capture/ }));
    await screen.findByRole("tab", { name: /bench\.sr/ });
    await waitFor(() => expect(fakeBackend.callsTo("run_native_decoder")).toHaveLength(1));

    fireEvent.click(screen.getByRole("button", { name: "Protocol Analyzers" }));
    await screen.findByText("Protocol Analyzers");
    // Expand the I2C analyzer config drawer
    fireEvent.click(screen.getByTitle("Configure pins and decoder options"));
    const input50 = (await screen.findByLabelText("Glitch Filter (ns) custom value")) as HTMLInputElement;
    fireEvent.change(input50, { target: { value: "50" } });
    fireEvent.blur(input50);

    await waitFor(() =>
      expect(
        fakeBackend
          .callsTo("run_native_decoder")
          .some((c) => (c.args.options as Record<string, unknown>).glitch_filter_ns === 50)
      ).toBe(true)
    );

    const input0 = (await screen.findByLabelText("Glitch Filter (ns) custom value")) as HTMLInputElement;
    fireEvent.change(input0, { target: { value: "0" } });
    fireEvent.blur(input0);

    await waitFor(() => {
      const i2cCalls = fakeBackend
        .callsTo("run_native_decoder")
        .filter((c) => c.args.decoderId === "i2c");
      const last = i2cCalls[i2cCalls.length - 1];
      expect((last.args.options as Record<string, unknown>).glitch_filter_ns).toBe(0);
    });
  });

  it("cancels an in-flight decode and preserves previously decoded frames", async () => {
    installSrFile(JSON.stringify(SAVED_SESSION));
    let callCount = 0;
    let resolveSecond!: (value: unknown) => void;
    fakeBackend.on("run_native_decoder", () => {
      callCount += 1;
      if (callCount === 1) {
        return {
          elapsed_ms: 1.5,
          truncated: false,
          stop_reason: null,
          cancelled: false,
          frames: [
            {
              start_sample: 10,
              end_sample: 20,
              frame_type: "address",
              label: "0x48 W ACK",
              fields: { address: 0x48, rw: "write", ack: true },
              row: 0,
              severity: "normal",
            },
          ],
        };
      }
      return new Promise((resolve) => {
        resolveSecond = resolve;
      });
    });

    render(<App />);
    fireEvent.click(await screen.findByRole("button", { name: /Open \.sr Capture/ }));
    await screen.findByRole("tab", { name: /bench\.sr/ });
    const sessionId = fakeBackend.lastCall("load_sr_file")?.args.sessionId as string;
    fireEvent.click(screen.getByRole("button", { name: "Protocol Analyzers" }));
    await screen.findByText(/1 frames/);

    fireEvent.click(screen.getByTitle("Configure pins and decoder options"));
    const input = (await screen.findByLabelText("Glitch Filter (ns) custom value")) as HTMLInputElement;
    fireEvent.change(input, { target: { value: "50" } });
    fireEvent.blur(input);

    const cancelBtn = await screen.findByRole("button", { name: /Cancel decoding I2C0/i });
    fireEvent.click(cancelBtn);

    expect(fakeBackend.callsTo("cancel_decode").map((c) => c.args)).toContainEqual({
      sessionId,
      analyzerId: "an-i2c",
    });

    resolveSecond({
      elapsed_ms: 5,
      truncated: true,
      stop_reason: "cancelled",
      cancelled: true,
      frames: [],
    });

    await waitFor(() => expect(screen.queryByText("Decoding…")).toBeNull());
    expect(screen.getByText(/1 frames/)).toBeTruthy();
  });
});
