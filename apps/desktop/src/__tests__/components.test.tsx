// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { App } from "../App";
import { CloseTabConfirmModal } from "../components/CloseTabConfirmModal";
import { TriggerMatrixDrawer } from "../components/TriggerMatrixDrawer";
import type { TriggerPipelineConfig } from "../types/studio";
import { installDomStubs } from "./helpers/domStubs";
import { makeChannel } from "./helpers/fixtures";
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
  setTauriRuntime(false);
});

afterEach(() => {
  cleanup();
});

const channels = [0, 1, 2, 3].map((i) => makeChannel(i));

function twoStages(): TriggerPipelineConfig {
  return {
    enabled: true,
    preTriggerPercent: 10,
    stages: [
      { id: "S1", repeatCount: 1, conditions: { 0: "R" } },
      { id: "S2", repeatCount: 1, conditions: {} },
    ],
  };
}

describe("TriggerMatrixDrawer", () => {
  it("has no AND/OR switch and explains how conditions combine", () => {
    render(
      <TriggerMatrixDrawer
        channels={channels}
        trigger={twoStages()}
        maxStages={16}
        deviceName="DSLogic Plus"
        onChange={() => {}}
        onClose={() => {}}
      />
    );
    const drawer = screen.getByRole("dialog", { name: "Hardware Trigger Matrix" });
    expect(screen.queryByRole("button", { name: /^(AND|OR)$/ })).toBeNull();
    expect(drawer.textContent).not.toMatch(/\bLogic\b/);
    expect(screen.getByRole("note").textContent).toMatch(/all/i);
    expect(drawer.textContent).toContain("2 / 16 Stages");
  });

  it("takes the stage limit from the device and stops adding stages there", () => {
    const onChange = vi.fn();
    const { rerender } = render(
      <TriggerMatrixDrawer
        channels={channels}
        trigger={twoStages()}
        maxStages={2}
        deviceName="Small Analyzer"
        onChange={onChange}
        onClose={() => {}}
      />
    );
    const add = screen.getByRole("button", { name: /Add Stage/ }) as HTMLButtonElement;
    expect(add.disabled).toBe(true);
    fireEvent.click(add);
    expect(onChange).not.toHaveBeenCalled();

    rerender(
      <TriggerMatrixDrawer
        channels={channels}
        trigger={twoStages()}
        maxStages={3}
        deviceName="Small Analyzer"
        onChange={onChange}
        onClose={() => {}}
      />
    );
    const enabled = screen.getByRole("button", { name: /Add Stage/ }) as HTMLButtonElement;
    expect(enabled.disabled).toBe(false);
    fireEvent.click(enabled);
    expect(onChange).toHaveBeenCalledTimes(1);
    const next = onChange.mock.calls[0][0] as TriggerPipelineConfig;
    expect(next.stages.map((s) => s.id)).toEqual(["S1", "S2", "S3"]);
    expect(Object.keys(next.stages[2])).toEqual(["id", "repeatCount", "conditions"]);
  });

  it("says so when the device has no trigger engine", () => {
    render(
      <TriggerMatrixDrawer
        channels={channels}
        trigger={twoStages()}
        maxStages={0}
        deviceName="Demo Simulator"
        onChange={() => {}}
        onClose={() => {}}
      />
    );
    expect(screen.getByRole("note").textContent).toContain("Demo Simulator");
    expect((screen.getByRole("button", { name: /Add Stage/ }) as HTMLButtonElement).disabled).toBe(
      true
    );
  });

  it("traps keyboard focus while open and gives it back on close", () => {
    const opener = document.createElement("button");
    opener.textContent = "open";
    document.body.appendChild(opener);
    opener.focus();

    const { unmount } = render(
      <TriggerMatrixDrawer
        channels={channels}
        trigger={twoStages()}
        maxStages={16}
        deviceName="DSLogic Plus"
        onChange={() => {}}
        onClose={() => {}}
      />
    );
    const drawer = screen.getByRole("dialog", { name: "Hardware Trigger Matrix" });
    expect(drawer.contains(document.activeElement)).toBe(true);

    const focusable = Array.from(
      drawer.querySelectorAll<HTMLElement>("button:not([disabled]), input:not([disabled])")
    );
    const first = focusable[0];
    const last = focusable[focusable.length - 1];

    last.focus();
    fireEvent.keyDown(document, { key: "Tab" });
    expect(document.activeElement).toBe(first);

    fireEvent.keyDown(document, { key: "Tab", shiftKey: true });
    expect(document.activeElement).toBe(last);

    // Focus that escaped (e.g. by a click on the page) is pulled back in on Tab.
    opener.focus();
    fireEvent.keyDown(document, { key: "Tab" });
    expect(drawer.contains(document.activeElement)).toBe(true);

    unmount();
    expect(document.activeElement).toBe(opener);
    opener.remove();
  });
});

describe("CloseTabConfirmModal", () => {
  it("offers Save & Close only when there is something to save and no capture is running", () => {
    const onSave = vi.fn();
    const onDiscard = vi.fn();
    const onCancel = vi.fn();
    const { rerender } = render(
      <CloseTabConfirmModal
        tabTitle="bench.sr"
        unsaved
        capturing={false}
        onCancel={onCancel}
        onDiscard={onDiscard}
        onSaveAndClose={onSave}
      />
    );
    const dialog = screen.getByRole("alertdialog");
    expect(dialog.textContent).toContain("bench.sr");
    fireEvent.click(screen.getByRole("button", { name: "Save & Close" }));
    fireEvent.click(screen.getByRole("button", { name: "Close Without Saving" }));
    fireEvent.click(screen.getByRole("button", { name: "Cancel" }));
    expect([onSave, onDiscard, onCancel].map((f) => f.mock.calls.length)).toEqual([1, 1, 1]);

    rerender(
      <CloseTabConfirmModal
        tabTitle="DSLogic — Live"
        unsaved
        capturing
        onCancel={onCancel}
        onDiscard={onDiscard}
        onSaveAndClose={onSave}
      />
    );
    expect(screen.queryByRole("button", { name: "Save & Close" })).toBeNull();
    expect(screen.getByRole("button", { name: "Stop & Close" })).toBeTruthy();
  });
});

describe("browser-only preview", () => {
  it("opens one clearly labelled demo capture and never talks to a desktop backend", async () => {
    render(<App />);
    const tab = await screen.findByRole("tab", {}, { timeout: 10_000 });
    expect(screen.getAllByRole("tab")).toHaveLength(1);
    expect(tab.textContent).toContain("Demo");
    expect(tab.getAttribute("title") ?? "").toContain("simulated");
    expect(document.body.textContent).not.toContain("demo_mixed.sr");
    expect(fakeBackend.calls).toEqual([]);
  });
});
