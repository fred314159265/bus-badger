// @vitest-environment jsdom
import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { App } from "../App";
import { BACKUP_DELAY_MS, BACKUP_RETRY_MS } from "../state/useCaptureBackup";
import { installDomStubs } from "./helpers/domStubs";
import { installSrFile, SAVED_SESSION } from "./helpers/appHarness";
import { DEMO_DEVICE, fakeBackend, fakeChannels, setTauriRuntime } from "./helpers/fakeTauri";

vi.mock("@tauri-apps/api/core", async () => (await import("./helpers/fakeTauri")).coreModule);
vi.mock("@tauri-apps/api/event", async () => (await import("./helpers/fakeTauri")).eventModule);
vi.mock(
  "@tauri-apps/api/webview",
  async () => (await import("./helpers/fakeTauri")).webviewModule
);

beforeEach(() => {
  vi.useFakeTimers({ shouldAdvanceTime: true });
  installDomStubs();
  window.localStorage.clear();
  fakeBackend.reset();
  setTauriRuntime(true);
});

afterEach(() => {
  cleanup();
  setTauriRuntime(false);
  vi.useRealTimers();
});

const pass = (ms: number) => act(async () => void (await vi.advanceTimersByTimeAsync(ms)));
const settle = () => pass(BACKUP_DELAY_MS + 50);
const addMarker = () => fireEvent.keyDown(document.body, { key: "m" });
const pressSave = () => fireEvent.keyDown(document.body, { key: "s", ctrlKey: true });
const backups = () => fakeBackend.callsTo("back_up_capture");
const removals = () => fakeBackend.callsTo("delete_capture_backup");
const markersIn = (json: string) => JSON.parse(json).markers.length;

async function openFile(sessionJson = ""): Promise<void> {
  installSrFile(sessionJson);
  render(<App />);
  fireEvent.click(await screen.findByRole("button", { name: /Open \.sr Capture/ }));
  await screen.findByRole("tab", { name: /bench\.sr/ });
  await act(async () => {});
}

describe("backing up unsaved work", () => {
  it("leaves unchanged tabs alone and collects edits into one backup", async () => {
    await openFile();
    await settle();
    expect(backups()).toHaveLength(0);

    addMarker();
    addMarker();
    await settle();
    expect(backups()).toHaveLength(1);
    expect(markersIn(backups()[0].args.sessionJson)).toBe(2);
    expect(backups()[0].args.title).toBe("bench.sr");

    // Looking around is not a change.
    fireEvent.keyDown(document.body, { key: "f" });
    await settle();
    expect(backups()).toHaveLength(1);

    addMarker();
    await settle();
    expect(markersIn(backups()[1].args.sessionJson)).toBe(3);
  });

  it("stores script paths in full, because the backup is somewhere else", async () => {
    await openFile(JSON.stringify(SAVED_SESSION));
    addMarker();
    await settle();
    const { analyzers } = JSON.parse(backups()[0].args.sessionJson);
    expect(analyzers[1].filePath).toBe("/caps/scripts/sensor.js");
  });

  it("removes the backup once the tab is saved", async () => {
    await openFile();
    addMarker();
    await settle();
    expect(removals()).toHaveLength(0);
    pressSave();
    await waitFor(() => expect(removals()).toHaveLength(1));
    expect(removals()[0].args.sessionId).toBe(backups()[0].args.sessionId);
    await settle();
    expect(removals()).toHaveLength(1);
    expect(backups()).toHaveLength(1);
  });

  it("removes the backup of a tab closed without saving, after one still being written", async () => {
    await openFile();
    let finish!: () => void;
    fakeBackend.on("back_up_capture", () => new Promise((resolve) => (finish = () => resolve(null))));
    addMarker();
    await settle();
    expect(backups()).toHaveLength(1);
    fireEvent.click(screen.getByRole("button", { name: /^Close / }));
    fireEvent.click(await screen.findByRole("button", { name: /Without Saving|Discard/ }));
    await settle();
    expect(removals()).toHaveLength(0);
    await act(async () => finish());
    await waitFor(() => expect(removals()).toHaveLength(1));
  });

  it("warns once when it cannot write, and tries again later", async () => {
    await openFile();
    fakeBackend.on("back_up_capture", () => Promise.reject("not enough free disk space"));
    addMarker();
    await settle();
    await screen.findByText(/No backup of bench\.sr: not enough free disk space/);
    addMarker();
    await settle();
    expect(backups()).toHaveLength(1);

    fakeBackend.on("back_up_capture", () => null);
    await pass(BACKUP_RETRY_MS);
    expect(backups()).toHaveLength(2);
    expect(markersIn(backups()[1].args.sessionJson)).toBe(2);
  });

  it("removes the backup right away after a save, but does not hurry when that fails", async () => {
    await openFile();
    fakeBackend.on("back_up_capture", () => Promise.reject("disk full"));
    addMarker();
    await settle();
    fakeBackend.on("delete_capture_backup", () => Promise.reject("in use"));
    pressSave();
    await waitFor(() => expect(removals()).toHaveLength(1));
    // Looking around changes the tabs, which must not try again each time.
    const waveform = screen.getByRole("application", { name: /[Ww]aveform/ });
    for (const key of ["+", "ArrowRight", "ArrowLeft"]) {
      fireEvent.keyDown(waveform, { key });
      await settle();
    }
    expect(removals()).toHaveLength(1);
    fakeBackend.on("delete_capture_backup", () => null);
    await pass(BACKUP_RETRY_MS);
    expect(removals()).toHaveLength(2);
    await pass(BACKUP_RETRY_MS * 2);
    expect(removals()).toHaveLength(2);
  });

  it("waits until the backend knows the channel names it is going to store", async () => {
    await openFile();
    let renamed!: () => void;
    fakeBackend.on("rename_channel", () => new Promise((resolve) => (renamed = () => resolve(null))));
    fireEvent.doubleClick(screen.getByTitle("D1 (double-click to rename)"));
    const field = screen.getByDisplayValue("D1");
    fireEvent.change(field, { target: { value: "SDA" } });
    fireEvent.blur(field);
    await settle();
    expect(fakeBackend.callsTo("rename_channel")).toHaveLength(1);
    expect(backups()).toHaveLength(0);
    await act(async () => renamed());
    await waitFor(() => expect(backups()).toHaveLength(1));
    expect(backups()[0].args.sessionJson).toContain('"SDA"');
  });

  it("leaves the backup behind when the UI goes away", async () => {
    await openFile();
    addMarker();
    await settle();
    addMarker();
    cleanup();
    await settle();
    expect(backups()).toHaveLength(1);
    expect(removals()).toHaveLength(0);
    expect(fakeBackend.lastCall("set_unsaved_work")?.args).toEqual({ unsaved: null });
  });

  it("does nothing in the browser preview", async () => {
    setTauriRuntime(false);
    render(<App />);
    await screen.findByRole("tab", { name: /Demo/ });
    await act(async () => {});
    addMarker();
    await settle();
    expect(fakeBackend.calls).toHaveLength(0);
  });
});

describe("backing up hardware captures", () => {
  const DEVICE = { ...DEMO_DEVICE, id: "dslogic:1", driver_id: "dslogic", model: "DSLogic Plus" };

  it("waits for the capture to finish and keeps the previous backup meanwhile", async () => {
    fakeBackend.on("list_devices", () => [DEMO_DEVICE, DEVICE]);
    let finish!: () => void;
    fakeBackend.on(
      "run_capture",
      (args) =>
        new Promise((resolve) => {
          finish = () =>
            resolve({
              session_id: args.request.session_id,
              sample_rate: 10_000_000,
              sample_count: 20_000,
              trigger_sample: null,
              stop_reason: null,
              memory_bytes: 40_000,
              channels: fakeChannels(16),
            });
        })
    );
    render(<App />);
    fireEvent.click(await screen.findByRole("button", { name: /New Live Hardware Capture/ }));
    await screen.findByRole("tab", { name: /DSLogic Plus/ });
    await act(async () => {});
    const start = () => fireEvent.keyDown(document.body, { key: "F5" });

    start();
    await settle();
    expect(backups()).toHaveLength(0);
    await act(async () => finish());
    await settle();
    expect(backups()).toHaveLength(1);

    // The second capture has the same annotations but other samples.
    start();
    await settle();
    expect(backups()).toHaveLength(1);
    expect(removals()).toHaveLength(0);
    await act(async () => finish());
    await settle();
    expect(backups()).toHaveLength(2);
  });
});

describe("captures left behind by an earlier run", () => {
  const offer = (...titles: string[]) =>
    fakeBackend.on("list_recoverable_captures", () =>
      titles.map((title, i) => ({
        id: `run-1/${i}`,
        title,
        saved_at_ms: 1_766_000_000_000,
        sample_rate: 1_000_000,
        sample_count: 40_000,
      }))
    );
  const loaded = (args: Record<string, any>) => ({
    session_id: args.sessionId,
    sample_rate: 1_000_000,
    sample_count: 40_000,
    trigger_sample: null,
    memory_bytes: 80_000,
    session_json: JSON.stringify(SAVED_SESSION),
    channels: fakeChannels(4),
  });
  const banner = () => screen.findByRole("region", { name: "Unsaved captures" });
  const noBanner = () =>
    expect(screen.queryByRole("region", { name: "Unsaved captures" })).toBeNull();
  const click = async (name: string) =>
    fireEvent.click(within(await banner()).getByRole("button", { name }));

  it("are restored as unsaved tabs that ask where to save", async () => {
    offer("Boot failure");
    fakeBackend.on("restore_capture", loaded);
    fakeBackend.on("pick_save_path", () => "/caps/boot.sr");
    fakeBackend.on("save_sr_file", () => null);
    render(<App />);
    await click("Restore");
    await screen.findByRole("tab", { name: /Boot failure/ });
    noBanner();
    expect(screen.queryByLabelText("Unsaved changes")).not.toBeNull();
    const sessionId = fakeBackend.lastCall("restore_capture")?.args.sessionId;
    expect(fakeBackend.lastCall("restore_capture")?.args.id).toBe("run-1/0");

    // Saved at once, before this run has written a backup of its own.
    await act(async () => {});
    pressSave();
    await waitFor(() => expect(fakeBackend.callsTo("save_sr_file")).toHaveLength(1));
    expect(fakeBackend.callsTo("pick_save_path")).toHaveLength(1);
    const saved = JSON.parse(fakeBackend.lastCall("save_sr_file")?.args.sessionJson);
    expect(saved.markers).toEqual(SAVED_SESSION.markers);
    expect(saved.groups).toEqual(SAVED_SESSION.groups);
    await waitFor(() => expect(removals().map((c) => c.args.sessionId)).toEqual([sessionId]));
  });

  it("say when the device had cut them short", async () => {
    offer("Boot failure");
    fakeBackend.on("restore_capture", (args) => ({ ...loaded(args), stop_reason: "usb_error" }));
    render(<App />);
    await click("Restore");
    await screen.findByText(
      /Restored 1 unsaved capture .*Warning: Boot failure: This capture is incomplete/
    );
  });

  it("stay on offer when they cannot be restored", async () => {
    offer("Good", "Damaged");
    fakeBackend.on("restore_capture", (args) =>
      args.id === "run-1/1" ? Promise.reject("unexpected end of file") : loaded(args)
    );
    render(<App />);
    await click("Restore");
    await screen.findByRole("tab", { name: /Good/ });
    await screen.findByText(/Could not restore Damaged: unexpected end of file/);
    expect(JSON.stringify(fakeBackend.callsTo("log_frontend_event"))).not.toMatch(/Damaged/);
    expect((await banner()).textContent).toMatch(/1 unsaved capture .*Damaged/);
    expect((await banner()).textContent).not.toMatch(/Good/);
  });

  it("are deleted only after a second click", async () => {
    offer("A", "B");
    fakeBackend.on("discard_recoverable_capture", () => null);
    render(<App />);
    await click("Discard…");
    await click("Keep");
    await click("Discard…");
    expect(fakeBackend.callsTo("discard_recoverable_capture")).toHaveLength(0);
    await click("Delete");
    await waitFor(noBanner);
    expect(fakeBackend.callsTo("discard_recoverable_capture").map((c) => c.args.id)).toEqual([
      "run-1/0",
      "run-1/1",
    ]);
  });

  it("can be deleted with the keyboard, and asks again after a failure", async () => {
    offer("A");
    fakeBackend.on("discard_recoverable_capture", () => Promise.reject("file in use"));
    render(<App />);
    within(await banner()).getByRole("button", { name: "Discard…" }).focus();
    await click("Discard…");
    expect(document.activeElement?.textContent).toBe("Keep");
    fireEvent.keyDown(document.activeElement!, { key: "Escape" });
    expect(document.activeElement?.textContent).toBe("Discard…");
    await click("Discard…");
    await click("Delete");
    await screen.findByText(/Could not discard A: file in use/);
    expect((await banner()).textContent).toMatch(/1 unsaved capture from last time/);
  });

  it("stay on offer when their tab cannot be opened", async () => {
    offer("A");
    fakeBackend.on("restore_capture", (args) => ({ ...loaded(args), channels: null }));
    render(<App />);
    await click("Restore");
    await screen.findByText(/Could not restore A/);
    await banner();
    const failed = fakeBackend.lastCall("restore_capture")?.args.sessionId;
    expect(fakeBackend.callsTo("close_session").map((c) => c.args.sessionId)).toEqual([failed]);
    fakeBackend.on("restore_capture", loaded);
    await click("Restore");
    await screen.findByRole("tab", { name: /A/ });
    noBanner();
  });

  it("can be left for the next start", async () => {
    offer("A");
    render(<App />);
    await click("Later");
    noBanner();
    expect(fakeBackend.callsTo("discard_recoverable_capture")).toHaveLength(0);
  });
});
