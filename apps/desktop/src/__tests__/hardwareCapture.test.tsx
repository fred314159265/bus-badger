// @vitest-environment jsdom
import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { App } from "../App";
import { installDomStubs } from "./helpers/domStubs";
import { DEMO_DEVICE, fakeBackend, fakeChannels, setTauriRuntime } from "./helpers/fakeTauri";

vi.mock("@tauri-apps/api/core", async () => (await import("./helpers/fakeTauri")).coreModule);
vi.mock("@tauri-apps/api/event", async () => (await import("./helpers/fakeTauri")).eventModule);
vi.mock(
  "@tauri-apps/api/webview",
  async () => (await import("./helpers/fakeTauri")).webviewModule
);

const HARDWARE = {
  id: "dslogic:1",
  driver_id: "dslogic",
  vendor: "DreamSourceLab",
  model: "DSLogic Plus",
  capabilities: {
    max_channels: 16,
    presets: [
      {
        mode: "stream",
        max_channels: 16,
        max_sample_rate: 100_000_000,
        supported_rates: [1_000_000, 10_000_000, 100_000_000],
      },
    ],
    supports_rle: false,
    supports_external_clock: false,
    supports_glitch_filter: false,
    triggers: { hardware_triggers: true, max_stages: 16, supports_pre_trigger_ratio: true },
  },
};

interface PendingCapture {
  request: Record<string, any>;
  succeed: (sampleCount: number, extra?: Record<string, unknown>) => void;
  fail: (message: string) => void;
}

/** Captures of the current test, so none outlives it. */
let captures: PendingCapture[] = [];

/** `run_capture` stays pending until the test decides how the acquisition ends. */
function installManualCapture(): { pending: PendingCapture[] } {
  const pending: PendingCapture[] = [];
  captures = pending;
  fakeBackend.on("list_devices", () => [DEMO_DEVICE, HARDWARE]);
  fakeBackend.on("pick_save_path", () => "/caps/live.sr");
  fakeBackend.on("save_sr_file", () => null);
  fakeBackend.on(
    "run_capture",
    (args) =>
      new Promise((resolve, reject) => {
        const request = args.request as Record<string, any>;
        pending.push({
          request,
          succeed: (sampleCount, extra = {}) =>
            resolve({
              session_id: request.session_id,
              sample_rate: request.sample_rate,
              sample_count: sampleCount,
              trigger_sample: null,
              stop_reason: null,
              memory_bytes: sampleCount * 2,
              channels: fakeChannels(request.enabled_channels.length, 40),
              ...extra,
            }),
          fail: (message) => reject(new Error(message)),
        });
      })
  );
  return { pending };
}

function startCapture(): void {
  fireEvent.keyDown(document.body, { key: " ", code: "Space" });
}

async function saveAndReadSession(expectedSaves: number): Promise<any> {
  fireEvent.keyDown(document.body, { key: "s", ctrlKey: true });
  await waitFor(() => expect(fakeBackend.callsTo("save_sr_file")).toHaveLength(expectedSaves));
  return JSON.parse(fakeBackend.lastCall("save_sr_file")?.args.sessionJson as string);
}

beforeEach(() => {
  installDomStubs();
  window.localStorage.clear();
  fakeBackend.reset();
  setTauriRuntime(true);
});

afterEach(async () => {
  cleanup();
  // The app keeps stopping a capture that was still armed when it unmounted; those calls
  // would reach the next test.
  await act(async () => captures.forEach((c) => c.fail("Capture cancelled by user")));
  captures = [];
  setTauriRuntime(false);
});

describe("hardware capture", () => {
  it("keeps the previous capture, its markers and view when a new capture fails", async () => {
    const { pending } = installManualCapture();
    render(<App />);
    fireEvent.click(await screen.findByRole("button", { name: "New Live Hardware Capture" }));
    await screen.findByRole("tab", { name: /DSLogic Plus/ });

    // First capture succeeds.
    startCapture();
    await waitFor(() => expect(pending).toHaveLength(1));
    expect(pending[0].request.device).toBe("dslogic:1");
    await act(async () => pending[0].succeed(20_000));
    await screen.findByText(/Captured 20,000 Sa/);

    // The user annotates it.
    fireEvent.keyDown(document.body, { key: "m" });
    const good = await saveAndReadSession(1);
    expect(good.sampleCount).toBe(20_000);
    expect(good.markers).toHaveLength(1);

    // Second capture streams some live samples, then the device fails.
    startCapture();
    await waitFor(() => expect(pending).toHaveLength(2));
    act(() =>
      fakeBackend.emit("capture-progress", {
        session_id: pending[1].request.session_id,
        capture_id: pending[1].request.capture_id,
        phase: "streaming",
        sample_rate: pending[1].request.sample_rate,
        samples_captured: 512,
        target_samples: pending[1].request.sample_count,
        percent: 1,
      })
    );
    await act(async () => pending[1].fail("USB transfer stalled"));

    const toast = await screen.findByText(/Hardware capture failed/);
    expect(toast.textContent).toContain("USB transfer stalled");
    expect(toast.textContent).toContain("previous capture kept");

    const restored = await saveAndReadSession(2);
    expect(restored.sampleCount).toBe(20_000);
    expect(restored.markers).toEqual(good.markers);
    expect(restored.viewport).toEqual(good.viewport);
    expect(restored.cursors).toEqual(good.cursors);
    // The session was never closed or replaced along the way.
    expect(fakeBackend.callsTo("close_session")).toHaveLength(0);
  });

  it("replaces the capture and drops its markers only when the new capture succeeds", async () => {
    const { pending } = installManualCapture();
    render(<App />);
    fireEvent.click(await screen.findByRole("button", { name: "New Live Hardware Capture" }));
    await screen.findByRole("tab", { name: /DSLogic Plus/ });

    startCapture();
    await waitFor(() => expect(pending).toHaveLength(1));
    await act(async () => pending[0].succeed(20_000));
    await screen.findByText(/Captured 20,000 Sa/);
    fireEvent.keyDown(document.body, { key: "m" });

    startCapture();
    await waitFor(() => expect(pending).toHaveLength(2));
    await act(async () => pending[1].succeed(8_000));
    await screen.findByText(/Captured 8,000 Sa/);

    const next = await saveAndReadSession(1);
    expect(next.sampleCount).toBe(8_000);
    expect(next.markers).toEqual([]);
    expect(next.viewport).toEqual({ startSample: 0, endSample: 8_000 });
  });

  it("says when a USB fault cut the capture short, shows the driver's warning, and keeps the data", async () => {
    const { pending } = installManualCapture();
    render(<App />);
    fireEvent.click(await screen.findByRole("button", { name: "New Live Hardware Capture" }));
    await screen.findByRole("tab", { name: /DSLogic Plus/ });

    startCapture();
    await waitFor(() => expect(pending).toHaveLength(1));
    await act(async () =>
      pending[0].succeed(5_000, {
        stop_reason: "device_disconnected",
        warnings: ["DSLogic Bulk IN data transfer failed after 5000 samples: device gone"],
      })
    );
    const toast = await screen.findByText(/Device disconnected mid-capture — kept 5,000 Sa/);
    expect(toast.textContent).toContain("Warning: DSLogic Bulk IN data transfer failed");
    expect(toast.textContent).not.toMatch(/^Captured/);

    // The partial capture is what the tab now holds.
    const saved = await saveAndReadSession(1);
    expect(saved.sampleCount).toBe(5_000);
  });

  it("ignores live progress of a capture that is not running (any more)", async () => {
    const { pending } = installManualCapture();
    render(<App />);
    fireEvent.click(await screen.findByRole("button", { name: "New Live Hardware Capture" }));
    await screen.findByRole("tab", { name: /DSLogic Plus/ });
    startCapture();
    await waitFor(() => expect(pending).toHaveLength(1));
    await act(async () => pending[0].succeed(20_000));
    await screen.findByText(/Captured 20,000 Sa/);

    act(() =>
      fakeBackend.emit("capture-progress", {
        session_id: pending[0].request.session_id,
        capture_id: pending[0].request.capture_id,
        phase: "streaming",
        sample_rate: 1_000_000,
        samples_captured: 77,
        target_samples: 1000,
        percent: 7,
      })
    );
    const session = await saveAndReadSession(1);
    expect(session.sampleCount).toBe(20_000);
  });
});

async function openHardwareTab(): Promise<void> {
  fireEvent.click(await screen.findByRole("button", { name: "New Live Hardware Capture" }));
  await screen.findByRole("tab", { name: /DSLogic Plus/ });
}

describe("ending a capture", () => {
  it("repeats Stop until the backend knows the capture", async () => {
    const { pending } = installManualCapture();
    let known = false;
    fakeBackend.on("stop_capture", () => known);
    render(<App />);
    await openHardwareTab();
    startCapture();
    await waitFor(() => expect(pending).toHaveLength(1));

    startCapture(); // Space again: Stop
    await waitFor(() => expect(fakeBackend.callsTo("stop_capture").length).toBeGreaterThan(1));
    known = true;
    const calls = fakeBackend.callsTo("stop_capture").length;
    await waitFor(() => expect(fakeBackend.callsTo("stop_capture")).toHaveLength(calls + 1));
    await act(async () => pending[0].fail("Capture cancelled by user"));
    await screen.findByText("Capture stopped");
    await new Promise((r) => setTimeout(r, 250));
    expect(fakeBackend.callsTo("stop_capture")).toHaveLength(calls + 1);
  });

  it("never lets a leftover Stop reach the next capture", async () => {
    const { pending } = installManualCapture();
    fakeBackend.on("stop_capture", () => false);
    render(<App />);
    await openHardwareTab();
    startCapture();
    await waitFor(() => expect(pending).toHaveLength(1));
    startCapture(); // Stop
    await waitFor(() => expect(fakeBackend.callsTo("stop_capture")).toHaveLength(1));
    await act(async () => pending[0].succeed(1_000));
    startCapture();
    await waitFor(() => expect(pending).toHaveLength(2));
    const calls = fakeBackend.callsTo("stop_capture").length;
    await new Promise((r) => setTimeout(r, 250));
    expect(fakeBackend.callsTo("stop_capture")).toHaveLength(calls);
  });

  it("names the capture a Stop is meant for", async () => {
    const { pending } = installManualCapture();
    render(<App />);
    await openHardwareTab();
    for (const run of [0, 1]) {
      startCapture();
      await waitFor(() => expect(pending).toHaveLength(run + 1));
      startCapture(); // Stop
      await waitFor(() => expect(fakeBackend.callsTo("stop_capture")).toHaveLength(run + 1));
      expect(fakeBackend.lastCall("stop_capture")?.args.captureId).toBe(
        pending[run].request.capture_id
      );
      await act(async () => pending[run].fail("Capture cancelled by user"));
    }
    expect(pending[0].request.capture_id).toBeTruthy();
    expect(pending[0].request.capture_id).not.toBe(pending[1].request.capture_id);
  });

  it("refuses to save while capturing, when tab and backend hold different captures", async () => {
    const { pending } = installManualCapture();
    render(<App />);
    await openHardwareTab();
    startCapture();
    await waitFor(() => expect(pending).toHaveLength(1));
    await act(async () => pending[0].succeed(1_000));
    fireEvent.keyDown(document.body, { key: "m" });
    startCapture();
    await waitFor(() => expect(pending).toHaveLength(2));
    fireEvent.keyDown(document.body, { key: "s", ctrlKey: true });
    await screen.findByText(/Not saved: .* is still capturing/);
    expect(fakeBackend.callsTo("save_sr_file")).toHaveLength(0);
    await act(async () => pending[1].fail("Capture cancelled by user"));
    expect((await saveAndReadSession(1)).markers).toHaveLength(1);
  });

  async function startRepeatRun(pending: PendingCapture[]): Promise<void> {
    await openHardwareTab();
    fireEvent.click(screen.getByRole("button", { name: "Select capture mode" }));
    fireEvent.click(await screen.findByText("Repeat (Auto-rearm)"));
    await waitFor(() => expect(pending).toHaveLength(1));
    await act(async () => pending[0].succeed(1_000));
  }

  it("keeps repeating, and Stop works in the pause between two captures", async () => {
    const { pending } = installManualCapture();
    render(<App />);
    await startRepeatRun(pending);
    await waitFor(() => expect(pending).toHaveLength(2));
    await act(async () => pending[1].succeed(1_000));

    // A click right after a capture that took no time at all is still a deliberate Stop.
    fireEvent.click(screen.getByRole("button", { name: /Stop/ }), { detail: 1 });
    await screen.findByText("Capture stopped");
    await new Promise((r) => setTimeout(r, 400));
    expect(pending).toHaveLength(2);
  });

  it("stops an armed capture together with the UI", async () => {
    const { pending } = installManualCapture();
    const view = render(<App />);
    await startRepeatRun(pending);
    await waitFor(() => expect(pending).toHaveLength(2));
    view.unmount();
    await waitFor(() => expect(fakeBackend.callsTo("stop_capture")).toHaveLength(1));
    expect(fakeBackend.lastCall("stop_capture")?.args.captureId).toBe(
      pending[1].request.capture_id
    );
    await act(async () => pending[1].succeed(1_000));
    await new Promise((r) => setTimeout(r, 400));
    expect(pending).toHaveLength(2);
  });

  it("does not let the device change under a running capture", async () => {
    const { pending } = installManualCapture();
    render(<App />);
    await openHardwareTab();
    startCapture();
    await waitFor(() => expect(pending).toHaveLength(1));
    fireEvent.click(screen.getByRole("button", { name: "Device and Trigger" }));
    fireEvent.click((await screen.findAllByText(/Demo Simulator/)).at(-1)!);
    await screen.findByText("Stop the capture before switching to another device");
    await act(async () => pending[0].succeed(1_000));
    startCapture();
    await waitFor(() => expect(pending).toHaveLength(2));
    expect(pending[1].request.device).toBe("dslogic:1");
  });

  it("ends a Repeat run together with the UI", async () => {
    const { pending } = installManualCapture();
    const view = render(<App />);
    await startRepeatRun(pending);
    view.unmount();
    await new Promise((r) => setTimeout(r, 400));
    expect(pending).toHaveLength(1);
  });

  it("ignores late progress in the pause between two captures", async () => {
    const { pending } = installManualCapture();
    render(<App />);
    await startRepeatRun(pending);
    act(() =>
      fakeBackend.emit("capture-progress", {
        session_id: pending[0].request.session_id,
        capture_id: pending[0].request.capture_id,
        phase: "streaming",
        sample_rate: 1_000_000,
        samples_captured: 77,
        target_samples: 1000,
        percent: 7,
      })
    );
    fireEvent.click(screen.getByRole("button", { name: /Stop/ }), { detail: 1 });
    await screen.findByText("Capture stopped");
    expect(pending).toHaveLength(1);
    expect((await saveAndReadSession(1)).sampleCount).toBe(1_000);
  });

  it("closing the tab in the pause starts nothing more", async () => {
    const { pending } = installManualCapture();
    render(<App />);
    await startRepeatRun(pending);
    fireEvent.click(screen.getByRole("button", { name: /^Close / }));
    const dialog = await screen.findByRole("alertdialog");
    fireEvent.click(within(dialog).getByRole("button", { name: "Stop & Close" }));
    await waitFor(() => expect(screen.queryAllByRole("tab")).toHaveLength(0));
    await new Promise((r) => setTimeout(r, 400));
    expect(pending).toHaveLength(1);
    expect(fakeBackend.callsTo("close_session")).toHaveLength(1);
  });
});

describe("a re-capture", () => {
  it("gives the new capture the channel names shown on the tab", async () => {
    const { pending } = installManualCapture();
    render(<App />);
    await openHardwareTab();
    startCapture();
    await waitFor(() => expect(pending).toHaveLength(1));
    const channels = fakeChannels(pending[0].request.enabled_channels.length, 40);
    // The first capture reports a named channel; the tab keeps showing "D0".
    channels[0].name = "from-driver";
    await act(async () => pending[0].succeed(1_000, { channels }));
    await waitFor(() =>
      expect(fakeBackend.callsTo("rename_channel").map((c) => c.args)).toEqual([
        { sessionId: pending[0].request.session_id, channel: 0, name: "D0" },
      ])
    );
  });
});

describe("renaming a channel", () => {
  it("while a new capture receives its names is applied last", async () => {
    const { pending } = installManualCapture();
    let releaseFirst!: () => void;
    fakeBackend.on("rename_channel", () =>
      fakeBackend.callsTo("rename_channel").length === 1
        ? new Promise((resolve) => (releaseFirst = () => resolve(null)))
        : null
    );
    render(<App />);
    await openHardwareTab();
    startCapture();
    await waitFor(() => expect(pending).toHaveLength(1));
    const channels = fakeChannels(pending[0].request.enabled_channels.length, 40);
    channels[0].name = "x0";
    channels[1].name = "x1";
    await act(async () => pending[0].succeed(1_000, { channels }));
    await waitFor(() => expect(fakeBackend.callsTo("rename_channel")).toHaveLength(1));

    fireEvent.doubleClick(screen.getByTitle("D1 (double-click to rename)"));
    const input = await screen.findByDisplayValue("D1");
    fireEvent.change(input, { target: { value: "SDA" } });
    fireEvent.keyDown(input, { key: "Enter" });
    await act(async () => releaseFirst());
    await waitFor(() =>
      expect(fakeBackend.lastCall("rename_channel")?.args).toMatchObject({ channel: 1, name: "SDA" })
    );
    // (Enter also blurs the field, which may repeat the same rename.)
    const names = fakeBackend.callsTo("rename_channel").map((c) => c.args.name);
    expect([...new Set(names)]).toEqual(["D0", "D1", "SDA"]);
  });
});

describe("trigger wait", () => {
  it("has no limit unless one is chosen", async () => {
    const { pending } = installManualCapture();
    render(<App />);
    await openHardwareTab();
    startCapture();
    await waitFor(() => expect(pending).toHaveLength(1));
    expect(pending[0].request.trigger_timeout_ms).toBe(0);
  });
});

describe("channel statistics", () => {
  it("come from the backend and are reloaded for a new capture", async () => {
    const { pending } = installManualCapture();
    let edges = 41;
    fakeBackend.on("channel_stats", (args) => ({
      channel: args.channel,
      name: "x",
      edge_count: edges,
      duty_cycle: 0.25,
      min_pulse_us: null,
      max_pulse_us: null,
      estimated_freq_hz: null,
    }));
    render(<App />);
    await openHardwareTab();
    startCapture();
    await waitFor(() => expect(pending).toHaveLength(1));
    await act(async () => pending[0].succeed(1_000));
    fireEvent.click(screen.getByRole("button", { name: "Timing and Markers" }));
    expect((await screen.findAllByText("41e · 25%")).length).toBeGreaterThan(0);

    edges = 97;
    startCapture();
    await waitFor(() => expect(pending).toHaveLength(2));
    await act(async () => pending[1].succeed(1_000));
    expect((await screen.findAllByText("97e · 25%")).length).toBeGreaterThan(0);
    expect(screen.queryByText("41e · 25%")).toBeNull();
  });

  it("follow every capture of a Repeat run", async () => {
    const { pending } = installManualCapture();
    let edges = 0;
    fakeBackend.on("channel_stats", (args) => ({
      channel: args.channel,
      name: "x",
      edge_count: edges,
      duty_cycle: 0.5,
      min_pulse_us: null,
      max_pulse_us: null,
      estimated_freq_hz: null,
    }));
    render(<App />);
    await openHardwareTab();
    fireEvent.click(screen.getByRole("button", { name: "Timing and Markers" }));
    fireEvent.click(screen.getByRole("button", { name: "Select capture mode" }));
    fireEvent.click(await screen.findByText("Repeat (Auto-rearm)"));
    for (const run of [1, 2]) {
      await waitFor(() => expect(pending).toHaveLength(run));
      edges = run * 100;
      await act(async () => pending[run - 1].succeed(1_000));
      expect((await screen.findAllByText(`${run * 100}e · 50%`)).length).toBeGreaterThan(0);
    }
  });

  it("show the newest results there are while Repeat outruns them", async () => {
    const { pending } = installManualCapture();
    const answers: ((edges: number) => void)[] = [];
    fakeBackend.on(
      "channel_stats",
      (args) =>
        new Promise((resolve) => {
          if (args.channel !== 0) return resolve(null);
          answers.push((edge_count) =>
            resolve({
              channel: 0,
              name: "x",
              edge_count,
              duty_cycle: 0.5,
              min_pulse_us: null,
              max_pulse_us: null,
              estimated_freq_hz: null,
            })
          );
        })
    );
    render(<App />);
    await openHardwareTab();
    fireEvent.click(screen.getByRole("button", { name: "Select capture mode" }));
    fireEvent.click(await screen.findByText("Repeat (Auto-rearm)"));
    await waitFor(() => expect(pending).toHaveLength(1));
    await act(async () => pending[0].succeed(1_000));
    fireEvent.click(screen.getByRole("button", { name: "Timing and Markers" }));
    await waitFor(() => expect(answers).toHaveLength(1));
    await waitFor(() => expect(pending).toHaveLength(2));
    await act(async () => pending[1].succeed(2_000));
    await waitFor(() => expect(answers).toHaveLength(2));

    await act(async () => answers[0](100));
    await screen.findByText("100e · 50%");
    await waitFor(() => expect(pending).toHaveLength(3));
    await act(async () => pending[2].succeed(3_000));
    await waitFor(() => expect(answers).toHaveLength(3));
    // Answers out of order: the older one must not replace the newer one.
    await act(async () => answers[2](300));
    await act(async () => answers[1](200));
    await screen.findByText("300e · 50%");
    expect(screen.queryByText("200e · 50%")).toBeNull();
  });
});

describe("a demo re-capture", () => {
  it("stays capturing until the tab has the new samples, even after Stop", async () => {
    const { pending } = installManualCapture();
    render(<App />);
    fireEvent.click(await screen.findByRole("button", { name: "Open Demo Capture" }));
    await waitFor(() => expect(pending).toHaveLength(1));
    await act(async () => pending[0].succeed(20_000));
    await screen.findByRole("tab");
    await act(async () => {});

    let finishDecoding!: () => void;
    startCapture();
    await waitFor(() => expect(pending).toHaveLength(2));
    fakeBackend.on(
      "find_glitches",
      () => new Promise((resolve) => (finishDecoding = () => resolve([])))
    );
    await act(async () => pending[1].succeed(7_000));
    startCapture(); // Stop: too late, the backend has the new samples already
    await screen.findByText("Finishing the demo capture…");
    fireEvent.keyDown(document.body, { key: "s", ctrlKey: true });
    await screen.findByText(/Not saved: .* is still capturing/);
    expect(fakeBackend.callsTo("save_sr_file")).toHaveLength(0);

    await waitFor(() => expect(finishDecoding).toBeTruthy());
    await act(async () => finishDecoding());
    await screen.findByText(/Captured 7,000 samples/);
    expect((await saveAndReadSession(1)).sampleCount).toBe(7_000);
  });
});

describe("a save that waits for an earlier one", () => {
  it("asks again when a new capture replaced the one it was meant for", async () => {
    const { pending } = installManualCapture();
    render(<App />);
    await openHardwareTab();
    startCapture();
    await waitFor(() => expect(pending).toHaveLength(1));
    await act(async () => pending[0].succeed(1_000));
    await saveAndReadSession(1);
    await act(async () => {});

    let release!: () => void;
    fakeBackend.on("save_sr_file", () => new Promise((r) => (release = () => r(null))));
    fakeBackend.on("pick_save_path", () => "/caps/second.sr");
    await saveAndReadSession(2);
    fireEvent.keyDown(document.body, { key: "s", ctrlKey: true }); // waits for the one above
    startCapture();
    await waitFor(() => expect(pending).toHaveLength(2));
    await act(async () => pending[1].succeed(2_000));
    await act(async () => release());

    await waitFor(() => expect(fakeBackend.callsTo("save_sr_file")).toHaveLength(3));
    const paths = fakeBackend.callsTo("save_sr_file").map((c) => c.args.path);
    expect(paths).toEqual(["/caps/live.sr", "/caps/live.sr", "/caps/second.sr"]);
    await act(async () => release());
  });

  it("is not fooled when it runs before the new capture is drawn", async () => {
    const { pending } = installManualCapture();
    render(<App />);
    await openHardwareTab();
    startCapture();
    await waitFor(() => expect(pending).toHaveLength(1));
    await act(async () => pending[0].succeed(1_000));
    await saveAndReadSession(1);
    await act(async () => {});

    let release!: () => void;
    fakeBackend.on("save_sr_file", () => new Promise((r) => (release = () => r(null))));
    fakeBackend.on("pick_save_path", () => "/caps/second.sr");
    await saveAndReadSession(2);
    fireEvent.keyDown(document.body, { key: "s", ctrlKey: true });
    startCapture();
    await waitFor(() => expect(pending).toHaveLength(2));
    // Both end in the same act(), so nothing is rendered in between.
    await act(async () => {
      pending[1].succeed(2_000);
      for (let i = 0; i < 40; i += 1) await Promise.resolve();
      release();
      for (let i = 0; i < 40; i += 1) await Promise.resolve();
    });
    await waitFor(() => expect(fakeBackend.callsTo("save_sr_file")).toHaveLength(3));
    const last = fakeBackend.lastCall("save_sr_file")!.args;
    expect(last.path).toBe("/caps/second.sr");
    expect(JSON.parse(last.sessionJson).sampleCount).toBe(2_000);
    await act(async () => release());
  });

  it("still protects its file from other tabs when its tab is captured anew", async () => {
    const { pending } = installManualCapture();
    fakeBackend.on("pick_save_path", () => "/caps/both.sr");
    render(<App />);
    await openHardwareTab();
    startCapture();
    await waitFor(() => expect(pending).toHaveLength(1));
    await act(async () => pending[0].succeed(1_000));
    fireEvent.click(screen.getByRole("button", { name: "New tab or open capture" }));
    fireEvent.click(await screen.findByRole("menuitem", { name: /Hardware/ }));
    await waitFor(() => expect(screen.getAllByRole("tab")).toHaveLength(2));
    await act(async () => {});
    startCapture();
    await waitFor(() => expect(pending).toHaveLength(2));
    await act(async () => pending[1].succeed(2_000));

    let release!: () => void;
    fakeBackend.on("save_sr_file", () => new Promise((r) => (release = () => r(null))));
    fireEvent.click(screen.getAllByRole("tab")[0]);
    await act(async () => {});
    await saveAndReadSession(1);
    fireEvent.click(screen.getAllByRole("tab")[1]);
    await act(async () => {});
    fireEvent.keyDown(document.body, { key: "s", ctrlKey: true }); // waits for the first
    await act(async () => {});
    fireEvent.click(screen.getAllByRole("tab")[0]);
    await act(async () => {});
    startCapture();
    await waitFor(() => expect(pending).toHaveLength(3));
    await act(async () => release());

    await waitFor(() => expect(fakeBackend.callsTo("save_sr_file")).toHaveLength(2));
    const [first, second] = fakeBackend.callsTo("save_sr_file").map((c) => c.args);
    expect(second.sessionId).not.toBe(first.sessionId);
    expect(second.otherSavedPaths).toEqual(["/caps/both.sr"]);
    await act(async () => release());
  });

  it("never mixes two captures when the UI goes away under a demo re-capture", async () => {
    const { pending } = installManualCapture();
    const view = render(<App />);
    fireEvent.click(await screen.findByRole("button", { name: "Open Demo Capture" }));
    await waitFor(() => expect(pending).toHaveLength(1));
    await act(async () => pending[0].succeed(1_000));
    await screen.findByRole("tab");
    await act(async () => {});
    let release!: () => void;
    fakeBackend.on("save_sr_file", () => new Promise((r) => (release = () => r(null))));
    await saveAndReadSession(1);
    fireEvent.keyDown(document.body, { key: "s", ctrlKey: true }); // waits for the first
    fakeBackend.on("find_glitches", () => new Promise(() => {}));
    startCapture();
    await waitFor(() => expect(pending).toHaveLength(2));
    await act(async () => pending[1].succeed(3_000));
    view.unmount();
    await act(async () => release());
    await new Promise((r) => setTimeout(r, 50));
    expect(fakeBackend.callsTo("save_sr_file")).toHaveLength(1);
  });
});
