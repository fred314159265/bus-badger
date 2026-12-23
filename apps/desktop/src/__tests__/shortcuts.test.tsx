// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { App } from "../App";
import { installDemoCapture, installSrFile, SAVED_SESSION } from "./helpers/appHarness";
import { installDomStubs } from "./helpers/domStubs";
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
  document.documentElement.removeAttribute("data-theme");
  fakeBackend.reset();
  setTauriRuntime(true);
});

afterEach(() => {
  cleanup();
  setTauriRuntime(false);
});

function pressGlobal(init: KeyboardEventInit): boolean {
  // fireEvent returns false when the handler called preventDefault().
  return fireEvent.keyDown(document.body, init);
}

async function openPalette(): Promise<HTMLElement> {
  pressGlobal({ key: "k", ctrlKey: true });
  return screen.findByRole("dialog", { name: "Command palette" });
}

async function openSavedCapture(): Promise<string> {
  installSrFile(JSON.stringify(SAVED_SESSION));
  fireEvent.click(await screen.findByRole("button", { name: /Open \.sr Capture/ }));
  await screen.findByRole("tab", { name: /bench\.sr/ });
  await waitFor(() => expect(fakeBackend.callsTo("run_script_decoder")).toHaveLength(2));
  return fakeBackend.lastCall("load_sr_file")?.args.sessionId as string;
}

function savedSession(): any {
  return JSON.parse(fakeBackend.lastCall("save_sr_file")?.args.sessionJson as string);
}

describe("command palette (Cmd/Ctrl+K)", () => {
  it("opens from the empty workspace, filters as you type and runs the chosen action", async () => {
    installDemoCapture();
    render(<App />);
    await screen.findByText("No capture open");

    const palette = await openPalette();
    const input = within(palette).getByRole("combobox");
    expect(document.activeElement).toBe(input);
    // Nothing is open, so tab-bound actions are not offered.
    expect(within(palette).queryByRole("option", { name: /Save capture/ })).toBeNull();

    fireEvent.change(input, { target: { value: "demo" } });
    const options = within(palette).getAllByRole("option");
    expect(options.map((o) => o.textContent)).toEqual(["Open demo capture"]);
    expect(options[0].getAttribute("aria-selected")).toBe("true");

    fireEvent.keyDown(input, { key: "Enter" });
    await waitFor(() => expect(screen.queryByRole("dialog", { name: "Command palette" })).toBeNull());
    await screen.findByRole("tab");
    expect(fakeBackend.callsTo("run_capture")).toHaveLength(1);
  });

  it("moves with the arrow keys, closes on Escape without running anything", async () => {
    render(<App />);
    await screen.findByText("No capture open");
    const palette = await openPalette();
    const input = within(palette).getByRole("combobox");
    const selected = () =>
      within(palette)
        .getAllByRole("option")
        .find((o) => o.getAttribute("aria-selected") === "true")?.textContent;

    expect(selected()).toBe("Open .sr capture…Ctrl+O");
    fireEvent.keyDown(input, { key: "ArrowDown" });
    expect(selected()).toBe("New live hardware capture");
    fireEvent.keyDown(input, { key: "ArrowUp" });
    fireEvent.keyDown(input, { key: "ArrowUp" });
    expect(selected()).toBe("Switch to light theme");

    fireEvent.keyDown(input, { key: "Escape" });
    await waitFor(() => expect(screen.queryByRole("dialog", { name: "Command palette" })).toBeNull());
    expect(document.documentElement.getAttribute("data-theme")).not.toBe("light");
    expect(fakeBackend.callsTo("pick_open_path")).toHaveLength(0);

    // Cmd/Ctrl+K toggles it.
    await openPalette();
    pressGlobal({ key: "k", metaKey: true });
    await waitFor(() => expect(screen.queryByRole("dialog", { name: "Command palette" })).toBeNull());
  });

  it("jumps to markers and decoded frames of the open capture", async () => {
    fakeBackend.on("run_native_decoder", () => ({
      elapsed_ms: 1,
      frames: [
        {
          start_sample: 30_000,
          end_sample: 30_050,
          frame_type: "address",
          label: "ADDR 0x48 W",
          fields: {},
          row: 0,
          severity: "normal",
        },
      ],
    }));
    render(<App />);
    await openSavedCapture();

    let palette = await openPalette();
    fireEvent.change(within(palette).getByRole("combobox"), { target: { value: "0x48" } });
    const frame = within(palette).getByRole("option", { name: /ADDR 0x48 W/ });
    fireEvent.click(frame);
    await waitFor(() => expect(screen.queryByRole("dialog", { name: "Command palette" })).toBeNull());

    // The view moved to the frame (it was outside the saved 3000–9000 viewport).
    pressGlobal({ key: "s", ctrlKey: true });
    await waitFor(() => expect(fakeBackend.callsTo("save_sr_file")).toHaveLength(1));
    const afterFrame = savedSession().viewport;
    expect(afterFrame.startSample).toBeLessThan(30_000);
    expect(afterFrame.endSample).toBeGreaterThan(30_050);
    expect(afterFrame.startSample).toBeGreaterThan(9_000);

    palette = await openPalette();
    fireEvent.change(within(palette).getByRole("combobox"), { target: { value: "M1" } });
    fireEvent.keyDown(within(palette).getByRole("combobox"), { key: "Enter" });
    pressGlobal({ key: "s", ctrlKey: true });
    await waitFor(() => expect(fakeBackend.callsTo("save_sr_file")).toHaveLength(2));
    const afterMarker = savedSession().viewport;
    expect(afterMarker.startSample).toBeLessThan(4_100);
    expect(afterMarker.endSample).toBeGreaterThan(4_100);
  });
});

describe("save and tab shortcuts", () => {
  it("Cmd/Ctrl+S saves the active capture to its file and claims the key", async () => {
    render(<App />);
    const sessionId = await openSavedCapture();

    const notPrevented = pressGlobal({ key: "s", metaKey: true });
    expect(notPrevented).toBe(false);
    await waitFor(() => expect(fakeBackend.callsTo("save_sr_file")).toHaveLength(1));
    const call = fakeBackend.lastCall("save_sr_file");
    expect(call?.args.sessionId).toBe(sessionId);
    expect(call?.args.path).toBe("/caps/bench.sr");
    expect(savedSession().groups).toEqual(SAVED_SESSION.groups);
    // The file was already chosen when it was opened: no dialog.
    expect(fakeBackend.callsTo("pick_save_path")).toHaveLength(0);
  });

  it("does nothing (but still claims the key) when no capture is open", async () => {
    render(<App />);
    await screen.findByText("No capture open");
    expect(pressGlobal({ key: "s", ctrlKey: true })).toBe(false);
    await Promise.resolve();
    expect(fakeBackend.callsTo("save_sr_file")).toHaveLength(0);
    expect(fakeBackend.callsTo("pick_save_path")).toHaveLength(0);
  });

  it("does not save behind a confirmation dialog", async () => {
    render(<App />);
    await openSavedCapture();
    fireEvent.keyDown(document.body, { key: "m" });
    await screen.findByLabelText("Unsaved changes");
    fireEvent.click(screen.getByRole("button", { name: /^Close / }));
    await screen.findByRole("alertdialog");

    pressGlobal({ key: "s", ctrlKey: true });
    pressGlobal({ key: "k", ctrlKey: true });
    await Promise.resolve();
    expect(fakeBackend.callsTo("save_sr_file")).toHaveLength(0);
    expect(screen.queryByRole("dialog", { name: "Command palette" })).toBeNull();
  });

  it("switches tabs with Ctrl+Tab, Ctrl+Shift+Tab and Cmd/Ctrl+number", async () => {
    installDemoCapture();
    render(<App />);
    fireEvent.click(await screen.findByRole("button", { name: "Open Demo Capture" }));
    await screen.findByRole("tab");
    fireEvent.click(screen.getByRole("button", { name: "New tab or open capture" }));
    fireEvent.click(await screen.findByRole("menuitem", { name: /Open Demo Capture/ }));
    await waitFor(() => expect(screen.getAllByRole("tab")).toHaveLength(2));

    const selectedIndex = () =>
      screen.getAllByRole("tab").findIndex((t) => t.getAttribute("aria-selected") === "true");
    await waitFor(() => expect(selectedIndex()).toBe(1));

    pressGlobal({ key: "Tab", ctrlKey: true });
    await waitFor(() => expect(selectedIndex()).toBe(0));
    pressGlobal({ key: "Tab", ctrlKey: true, shiftKey: true });
    await waitFor(() => expect(selectedIndex()).toBe(1));
    pressGlobal({ key: "1", metaKey: true });
    await waitFor(() => expect(selectedIndex()).toBe(0));
    pressGlobal({ key: "2", ctrlKey: true });
    await waitFor(() => expect(selectedIndex()).toBe(1));
    // A number with no tab behind it changes nothing.
    pressGlobal({ key: "7", ctrlKey: true });
    await Promise.resolve();
    expect(selectedIndex()).toBe(1);
  });
});

describe("waveform keyboard navigation", () => {
  it("is focusable and pans, zooms and nudges cursors from the keyboard", async () => {
    render(<App />);
    await openSavedCapture();
    const host = document.querySelector<HTMLElement>(".waveform-canvas-host");
    expect(host).not.toBeNull();
    expect(host!.tabIndex).toBe(0);
    expect(host!.getAttribute("aria-label")).toMatch(/Waveform/);
    host!.focus();
    expect(document.activeElement).toBe(host);

    const save = async (n: number) => {
      pressGlobal({ key: "s", ctrlKey: true });
      await waitFor(() => expect(fakeBackend.callsTo("save_sr_file")).toHaveLength(n));
      return savedSession();
    };

    // Saved viewport is 3000–9000 (6000 samples of 40000); cursors at 4200 / 4800.
    expect(fireEvent.keyDown(host!, { key: "ArrowRight" })).toBe(false);
    expect((await save(1)).viewport).toEqual({ startSample: 3600, endSample: 9600 });

    fireEvent.keyDown(host!, { key: "ArrowUp" });
    expect((await save(2)).viewport).toEqual({ startSample: 5100, endSample: 8100 });

    fireEvent.keyDown(host!, { key: "End" });
    expect((await save(3)).viewport).toEqual({ startSample: 37_000, endSample: 40_000 });

    fireEvent.keyDown(host!, { key: "Home" });
    expect((await save(4)).viewport).toEqual({ startSample: 0, endSample: 3000 });

    fireEvent.keyDown(host!, { key: ".", code: "Period" });
    fireEvent.keyDown(host!, { key: ".", code: "Period" });
    fireEvent.keyDown(host!, { key: "<", code: "Comma", shiftKey: true });
    expect((await save(5)).cursors).toEqual({ a: 4202, b: 4799 });

    // Keys with modifiers are not consumed by the waveform.
    expect(fireEvent.keyDown(host!, { key: "ArrowRight", ctrlKey: true })).toBe(true);
    expect((await save(6)).viewport).toEqual({ startSample: 0, endSample: 3000 });
  });
});
