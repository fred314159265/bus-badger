// @vitest-environment jsdom
import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { App } from "../App";
import { installDomStubs } from "./helpers/domStubs";
import { installDemoCapture, installSrFile } from "./helpers/appHarness";
import { fakeBackend, setTauriRuntime } from "./helpers/fakeTauri";

vi.mock("@tauri-apps/api/core", async () => (await import("./helpers/fakeTauri")).coreModule);
vi.mock("@tauri-apps/api/event", async () => (await import("./helpers/fakeTauri")).eventModule);
vi.mock(
  "@tauri-apps/api/webview",
  async () => (await import("./helpers/fakeTauri")).webviewModule
);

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

const addMarker = () => fireEvent.keyDown(document.body, { key: "m" });
const pressSave = () => fireEvent.keyDown(document.body, { key: "s", ctrlKey: true });
const saves = () => fakeBackend.callsTo("save_sr_file");
const isDirty = () => screen.queryByLabelText("Unsaved changes") !== null;

async function openFile(): Promise<void> {
  fireEvent.click(await screen.findByRole("button", { name: /Open \.sr Capture/ }));
  await screen.findByRole("tab", { name: /bench\.sr/ });
  await act(async () => {}); // let the shortcuts of the opened tab register
}

async function openDirtyFile(): Promise<void> {
  await openFile();
  addMarker();
  await screen.findByLabelText("Unsaved changes");
}

/** `save_sr_file` stays pending until the returned function is called. */
function holdSaves(): () => void {
  let release!: () => void;
  fakeBackend.on("save_sr_file", () => new Promise((resolve) => (release = () => resolve(null))));
  return () => release();
}

function installPartialFile(): void {
  installSrFile("");
  const load = {
    sample_rate: 1_000_000,
    sample_count: 40_000,
    trigger_sample: null,
    memory_bytes: 80_000,
    session_json: null,
    warnings: ["2 analog channel(s) were skipped (only logic channels are supported)"],
    channels: [],
  };
  fakeBackend.on("load_sr_file", (args) => ({ ...load, session_id: args.sessionId }));
}

describe("saving a file that was not fully loaded", () => {
  it("asks for another file, then saves there without asking again", async () => {
    installPartialFile();
    fakeBackend.on("pick_save_path", () => "/caps/bench-logic.sr");
    render(<App />);
    await openFile();

    pressSave();
    await waitFor(() => expect(saves()).toHaveLength(1));
    expect(JSON.stringify(fakeBackend.lastCall("pick_save_path")?.args)).toContain(
      "bench-logic.sr"
    );
    expect(saves()[0].args.path).toBe("/caps/bench-logic.sr");

    await screen.findByRole("tab", { name: /bench-logic\.sr/ });
    addMarker();
    pressSave();
    await waitFor(() => expect(saves()).toHaveLength(2));
    expect(saves()[1].args.path).toBe("/caps/bench-logic.sr");
    expect(fakeBackend.callsTo("pick_save_path")).toHaveLength(1);
  });

  it("refuses the original file even when it is picked in the dialog", async () => {
    installPartialFile();
    fakeBackend.on("pick_save_path", () => "/caps/bench.sr");
    render(<App />);
    await openFile();
    pressSave();
    await screen.findByText(/Not saved: bench\.sr holds data that was not loaded/);
    expect(saves()).toHaveLength(0);
  });
});

describe("edits made while a save is running", () => {
  it("stay unsaved, and keep Save & Close from closing the tab", async () => {
    installSrFile("");
    const release = holdSaves();
    render(<App />);
    await openDirtyFile();

    fireEvent.click(screen.getByRole("button", { name: /^Close / }));
    fireEvent.click(await screen.findByRole("button", { name: "Save & Close" }));
    await waitFor(() => expect(saves()).toHaveLength(1));
    // Any edit will do; the add-marker shortcut is blocked behind the dialog.
    fireEvent.click(screen.getByRole("button", { name: "Cancel" }));
    addMarker();
    await act(async () => release());

    await screen.findByText(/the tab changed meanwhile/);
    expect(screen.getAllByRole("tab", { name: /bench\.sr/ })).toHaveLength(1);
    expect(isDirty()).toBe(true);
    expect(JSON.parse(saves()[0].args.sessionJson).markers).toHaveLength(1);
    expect(fakeBackend.callsTo("close_session")).toHaveLength(0);

    pressSave();
    await waitFor(() => expect(saves()).toHaveLength(2));
    expect(JSON.parse(saves()[1].args.sessionJson).markers).toHaveLength(2);
    await act(async () => release());
    await waitFor(() => expect(isDirty()).toBe(false));
  });

  it("do not include moving the view", async () => {
    installSrFile("");
    const release = holdSaves();
    render(<App />);
    await openDirtyFile();
    pressSave();
    await waitFor(() => expect(saves()).toHaveLength(1));
    fireEvent.keyDown(document.body, { key: "f" });
    await act(async () => release());
    await waitFor(() => expect(isDirty()).toBe(false));
  });
});

describe("quitting", () => {
  const unsavedReports = () => fakeBackend.callsTo("set_unsaved_work").map((c) => c.args.unsaved);
  const requestQuit = () => act(async () => fakeBackend.emit("quit-requested", null));

  it("tells the backend about unsaved work as it comes and goes", async () => {
    installSrFile("");
    const view = render(<App />);
    await openDirtyFile();
    await waitFor(() => expect(unsavedReports()).toEqual([false, true]));
    pressSave();
    await waitFor(() => expect(unsavedReports()).toEqual([false, true, false]));
    addMarker();
    await waitFor(() => expect(unsavedReports().at(-1)).toBe(true));
    // After a UI crash nobody could answer the question any more.
    view.unmount();
    expect(unsavedReports().at(-1)).toBe(false);
  });

  it("asks first, and quits only on an explicit choice", async () => {
    installSrFile("");
    render(<App />);
    await openDirtyFile();

    await requestQuit();
    let dialog = await screen.findByRole("alertdialog", { name: "Quit Bus Badger?" });
    expect(dialog.textContent).toContain("bench.sr");
    expect(fakeBackend.callsTo("acknowledge_quit_request")).toHaveLength(1);
    fireEvent.click(within(dialog).getByRole("button", { name: "Cancel" }));
    expect(screen.queryByRole("alertdialog")).toBeNull();
    expect(fakeBackend.callsTo("confirm_quit")).toHaveLength(0);

    await requestQuit();
    dialog = await screen.findByRole("alertdialog", { name: "Quit Bus Badger?" });
    fireEvent.click(within(dialog).getByRole("button", { name: "Quit Without Saving" }));
    await waitFor(() => expect(fakeBackend.callsTo("confirm_quit")).toHaveLength(1));
    expect(saves()).toHaveLength(0);
  });

  it("saves everything before quitting, and stays open when a save fails", async () => {
    installSrFile("");
    fakeBackend.on("save_sr_file", () => Promise.reject(new Error("disk full")));
    render(<App />);
    await openDirtyFile();

    await requestQuit();
    fireEvent.click(await screen.findByRole("button", { name: "Save All & Quit" }));
    await screen.findByText(/Save \.sr failed: .*disk full/);
    await waitFor(() => expect(screen.queryByRole("alertdialog")).toBeNull());
    expect(fakeBackend.callsTo("confirm_quit")).toHaveLength(0);
    expect(isDirty()).toBe(true);

    fakeBackend.on("save_sr_file", () => null);
    await requestQuit();
    fireEvent.click(await screen.findByRole("button", { name: "Save All & Quit" }));
    await waitFor(() => expect(fakeBackend.callsTo("confirm_quit")).toHaveLength(1));
    expect(saves()).toHaveLength(2);
  });
});

describe("reloading the page", () => {
  it("is blocked on every reload key, and guarded while something is unsaved", async () => {
    installDemoCapture();
    render(<App />);
    fireEvent.click(await screen.findByRole("button", { name: "Open Demo Capture" }));
    await screen.findByRole("tab");
    for (const init of [
      { key: "F5" },
      { key: "F5", ctrlKey: true },
      { key: "r", ctrlKey: true },
      { key: "R", ctrlKey: true, shiftKey: true },
      { key: "r", metaKey: true },
    ]) {
      // fireEvent returns false when the default action was prevented.
      expect(fireEvent.keyDown(document.body, init), JSON.stringify(init)).toBe(false);
    }
    expect(fireEvent.keyDown(document.body, { key: "r" })).toBe(true);

    const unload = () => window.dispatchEvent(new Event("beforeunload", { cancelable: true }));
    cleanup();
    fakeBackend.reset();
    installSrFile("");
    render(<App />);
    await openFile();
    expect(unload()).toBe(true);
    addMarker();
    await screen.findByLabelText("Unsaved changes");
    expect(unload()).toBe(false);
  });
});
