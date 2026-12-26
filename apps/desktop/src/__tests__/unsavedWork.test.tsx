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
    // However the path is spelled, the backend recognises the file.
    fakeBackend.on("pick_save_path", () => "/caps/sub/../bench.sr");
    fakeBackend.on("save_sr_file", () =>
      Promise.reject("PARTIAL_SOURCE: '/caps/sub/../bench.sr' holds data that was not loaded")
    );
    render(<App />);
    await openFile();
    addMarker();
    pressSave();
    await screen.findByText(/Not saved: bench\.sr holds data that was not loaded/);
    expect(isDirty()).toBe(true);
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

  it("are written after the save that was already running, never under it", async () => {
    installSrFile("");
    const release = holdSaves();
    render(<App />);
    await openDirtyFile();
    pressSave();
    await waitFor(() => expect(saves()).toHaveLength(1));
    addMarker();
    fireEvent.click(screen.getByRole("button", { name: /^Close / }));
    fireEvent.click(await screen.findByRole("button", { name: "Save & Close" }));
    await new Promise((r) => setTimeout(r, 50));
    expect(saves()).toHaveLength(1);

    await act(async () => release());
    await waitFor(() => expect(saves()).toHaveLength(2));
    expect(JSON.parse(saves()[1].args.sessionJson).markers).toHaveLength(2);
    expect(screen.queryAllByRole("tab")).toHaveLength(1);
    await act(async () => release());
    await waitFor(() => expect(screen.queryAllByRole("tab")).toHaveLength(0));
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
    await waitFor(() => expect(unsavedReports()).toEqual([null, false, true]));
    pressSave();
    await waitFor(() => expect(unsavedReports()).toEqual([null, false, true, false]));
    addMarker();
    await waitFor(() => expect(unsavedReports().at(-1)).toBe(true));
    // After a UI crash nobody could answer the question any more, but nothing was decided.
    view.unmount();
    expect(unsavedReports().at(-1)).toBeNull();
  });

  it("keeps every backup until it knows what an earlier UI left behind", async () => {
    let list!: () => void;
    fakeBackend.on(
      "list_recoverable_captures",
      () => new Promise((resolve) => (list = () => resolve([])))
    );
    render(<App />);
    await act(async () => {});
    expect(unsavedReports()).toEqual([null]);
    await requestQuit();
    expect(fakeBackend.lastCall("confirm_quit")?.args).toEqual({ openTabs: null });
    await act(async () => list());
    expect(unsavedReports()).toEqual([null, false]);
    await requestQuit();
    expect(fakeBackend.lastCall("confirm_quit")?.args).toEqual({ openTabs: [] });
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
    expect(fakeBackend.lastCall("confirm_quit")?.args).toEqual({
      openTabs: [fakeBackend.lastCall("load_sr_file")?.args.sessionId],
    });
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

describe("Save All & Quit", () => {
  it("stays open when an already saved tab changes while another is written", async () => {
    installSrFile("");
    const release = holdSaves();
    render(<App />);
    await openDirtyFile();
    fireEvent.click(screen.getByRole("button", { name: "New tab or open capture" }));
    fireEvent.click(await screen.findByRole("menuitem", { name: /Open .*\.sr/ }));
    await waitFor(() => expect(screen.getAllByRole("tab")).toHaveLength(2));
    await act(async () => {});
    addMarker();
    await waitFor(() => expect(screen.getAllByLabelText("Unsaved changes")).toHaveLength(2));

    await act(async () => fakeBackend.emit("quit-requested", null));
    fireEvent.click(await screen.findByRole("button", { name: "Save All & Quit" }));
    await waitFor(() => expect(saves()).toHaveLength(1));
    await act(async () => release());
    await waitFor(() => expect(saves()).toHaveLength(2));
    // Back to the first tab, whose file is already written, and edit it.
    fireEvent.click(screen.getAllByRole("tab")[0]);
    fireEvent.click(screen.getByRole("button", { name: /cursor A/i }));
    await act(async () => release());

    await screen.findByText(/something changed meanwhile/);
    expect(fakeBackend.callsTo("confirm_quit")).toHaveLength(0);
  });
});

describe("two tabs showing the same file", () => {
  async function openBothAndEdit(): Promise<void> {
    installSrFile("");
    // As the backend does: never replace a file saved from another open tab.
    fakeBackend.on("save_sr_file", (args) =>
      args.otherSavedPaths.includes(args.path)
        ? Promise.reject(`SHARED_TARGET: '${args.path}' was saved from another open tab`)
        : null
    );
    render(<App />);
    await openDirtyFile();
    fireEvent.click(screen.getByRole("button", { name: "New tab or open capture" }));
    fireEvent.click(await screen.findByRole("menuitem", { name: /Open .*\.sr/ }));
    await waitFor(() => expect(screen.getAllByRole("tab")).toHaveLength(2));
    await act(async () => {});
    addMarker();
    addMarker();
    await waitFor(() => expect(screen.getAllByLabelText("Unsaved changes")).toHaveLength(2));
    await act(async () => fakeBackend.emit("quit-requested", null));
    fireEvent.click(await screen.findByRole("button", { name: "Save All & Quit" }));
  }

  it("are saved to different files before quitting", async () => {
    fakeBackend.on("pick_save_path", () => "/caps/bench-2.sr");
    await openBothAndEdit();
    await waitFor(() => expect(fakeBackend.callsTo("confirm_quit")).toHaveLength(1));
    const [first, refused, second] = saves();
    expect(first.args.path).toBe("/caps/bench.sr");
    expect(refused.args).toMatchObject({ path: "/caps/bench.sr" });
    expect(refused.args.otherSavedPaths).toEqual(["/caps/bench.sr"]);
    expect(second.args.path).toBe("/caps/bench-2.sr");
    expect(JSON.parse(second.args.sessionJson).markers.length).toBeGreaterThan(
      JSON.parse(first.args.sessionJson).markers.length
    );
  });

  it("know a file picked for one tab before the next tab is written", async () => {
    installPartialFile();
    const release = holdSaves();
    fakeBackend.on("pick_save_path", () => "/caps/both.sr");
    render(<App />);
    await openDirtyFile();
    pressSave();
    await waitFor(() => expect(saves()).toHaveLength(1));
    fireEvent.click(screen.getByRole("button", { name: "New tab or open capture" }));
    fireEvent.click(await screen.findByRole("menuitem", { name: /Open .*\.sr/ }));
    await waitFor(() => expect(screen.getAllByRole("tab")).toHaveLength(2));
    await act(async () => {});
    addMarker();
    pressSave(); // waits for the first one
    await act(async () => {});
    await act(async () => {
      release();
      for (let i = 0; i < 40; i += 1) await Promise.resolve();
    });
    await waitFor(() => expect(saves()).toHaveLength(2));
    expect(saves()[1].args.otherSavedPaths).toEqual(["/caps/both.sr"]);
    await act(async () => release());
  });

  async function openSecondTab(): Promise<void> {
    fireEvent.click(screen.getByRole("button", { name: "New tab or open capture" }));
    fireEvent.click(await screen.findByRole("menuitem", { name: /Open .*\.sr/ }));
    await waitFor(() => expect(screen.getAllByRole("tab")).toHaveLength(2));
    await act(async () => {});
  }
  async function saveAndCloseFirstTab(): Promise<void> {
    fireEvent.click(screen.getAllByRole("button", { name: /^Close / })[0]);
    fireEvent.click(await screen.findByRole("button", { name: "Save & Close" }));
  }

  it("do not overwrite what was saved from the one that is closed", async () => {
    installSrFile("");
    render(<App />);
    await openDirtyFile();
    await openSecondTab();
    await saveAndCloseFirstTab();
    await waitFor(() => expect(screen.getAllByRole("tab")).toHaveLength(1));
    fakeBackend.on("pick_save_path", () => "/caps/bench.sr");
    fakeBackend.on("save_sr_file", (args) =>
      args.otherSavedPaths.includes(args.path) ? Promise.reject("SHARED_TARGET: taken") : null
    );
    await act(async () => {});
    addMarker();
    pressSave();
    // Refused at first; choosing the same file in the dialog is a deliberate replacement.
    await waitFor(() => expect(saves()).toHaveLength(3));
    expect(saves()[1].args.otherSavedPaths).toEqual(["/caps/bench.sr"]);
    expect(saves()[2].args.otherSavedPaths).toEqual([]);
    await waitFor(() => expect(isDirty()).toBe(false));
    addMarker();
    pressSave();
    await waitFor(() => expect(saves()).toHaveLength(4));
    expect(saves()[3].args.otherSavedPaths).toEqual([]);
  });

  it.each(["while the second one is loading", "before it is drawn"])(
    "notice a save from the other one that ends %s",
    async (when) => {
      installSrFile("");
      render(<App />);
      await openDirtyFile();
      const release = holdSaves();
      pressSave();
      await waitFor(() => expect(saves()).toHaveLength(1));

      let finishLoading!: () => void;
      const summary = {
        sample_rate: 1_000_000,
        sample_count: 40_000,
        trigger_sample: null,
        memory_bytes: 80_000,
        session_json: null,
        channels: [],
      };
      fakeBackend.on(
        "load_sr_file",
        (args) =>
          new Promise((resolve) => {
            finishLoading = () => resolve({ ...summary, session_id: args.sessionId });
          })
      );
      fireEvent.click(screen.getByRole("button", { name: "New tab or open capture" }));
      fireEvent.click(await screen.findByRole("menuitem", { name: /Open .*\.sr/ }));
      await waitFor(() => expect(finishLoading).toBeTruthy());
      if (when.startsWith("while")) {
        await act(async () => release());
        await act(async () => finishLoading());
      } else {
        await act(async () => {
          finishLoading();
          for (let i = 0; i < 40; i += 1) await Promise.resolve();
          release();
        });
      }
      await waitFor(() => expect(screen.getAllByRole("tab")).toHaveLength(2));
      fireEvent.click(screen.getAllByRole("button", { name: /^Close / })[0]);
      await waitFor(() => expect(screen.getAllByRole("tab")).toHaveLength(1));
      await act(async () => {});
      addMarker();
      pressSave();
      await waitFor(() => expect(saves()).toHaveLength(2));
      expect(saves()[1].args.otherSavedPaths).toEqual(["/caps/bench.sr"]);
      await act(async () => release());
    }
  );

  it("notice a file that was written while the save dialog was open", async () => {
    installPartialFile();
    const release = holdSaves();
    fakeBackend.on("pick_save_path", () => "/caps/both.sr");
    render(<App />);
    await openDirtyFile();
    pressSave();
    await waitFor(() => expect(saves()).toHaveLength(1));
    await openSecondTab();
    let pick!: () => void;
    fakeBackend.on(
      "pick_save_path",
      () => new Promise((resolve) => (pick = () => resolve("/caps/both.sr")))
    );
    pressSave();
    await waitFor(() => expect(pick).toBeTruthy());
    await act(async () => release());
    fireEvent.click(screen.getAllByRole("button", { name: /^Close / })[0]);
    await waitFor(() => expect(screen.getAllByRole("tab")).toHaveLength(1));
    await act(async () => pick());
    await waitFor(() => expect(saves()).toHaveLength(2));
    expect(saves()[1].args.otherSavedPaths).toEqual(["/caps/both.sr"]);
    await act(async () => release());
  });

  it("keep the app open when no other file is chosen", async () => {
    fakeBackend.on("pick_save_path", () => null);
    await openBothAndEdit();
    await screen.findByText(/holds what you saved from another tab/);
    await waitFor(() => expect(screen.queryByRole("alertdialog")).toBeNull());
    expect(fakeBackend.callsTo("confirm_quit")).toHaveLength(0);
    expect(isDirty()).toBe(true);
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
