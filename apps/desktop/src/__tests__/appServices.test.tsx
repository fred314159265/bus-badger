// @vitest-environment jsdom
/**
 * What the app does around the captures: opening files, watching scripts, the popped-out
 * JS Studio, devices, the MCP log, telemetry and crash reports. Everything is driven
 * through the rendered <App />, so the tests do not care how the code behind it is split.
 */
import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { App } from "../App";
import { buildSrArchiveBytes } from "../utils/srWriter";
import { installDomStubs } from "./helpers/domStubs";
import { installDemoCapture, installSrFile, SAVED_SESSION } from "./helpers/appHarness";
import { DEMO_DEVICE, fakeBackend, setTauriRuntime } from "./helpers/fakeTauri";

vi.mock("@tauri-apps/api/core", async () => (await import("./helpers/fakeTauri")).coreModule);
vi.mock("@tauri-apps/api/event", async () => (await import("./helpers/fakeTauri")).eventModule);
vi.mock(
  "@tauri-apps/api/webview",
  async () => (await import("./helpers/fakeTauri")).webviewModule
);

/** An in-process BroadcastChannel; `peer` plays the popped-out window. */
class FakeBroadcastChannel {
  static open = new Set<FakeBroadcastChannel>();
  onmessage: ((ev: { data: unknown }) => void) | null = null;
  constructor(readonly name: string) {
    FakeBroadcastChannel.open.add(this);
  }
  postMessage(data: unknown): void {
    for (const other of [...FakeBroadcastChannel.open]) {
      if (other !== this && other.name === this.name) other.onmessage?.({ data });
    }
  }
  close(): void {
    FakeBroadcastChannel.open.delete(this);
  }
}

beforeEach(() => {
  installDomStubs();
  window.localStorage.clear();
  fakeBackend.reset();
  FakeBroadcastChannel.open.clear();
  vi.stubGlobal("BroadcastChannel", FakeBroadcastChannel);
  setTauriRuntime(true);
});

afterEach(() => {
  cleanup();
  vi.useRealTimers();
  setTauriRuntime(false);
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

const button = (name: string | RegExp) => screen.getByRole("button", { name });
const click = (name: string | RegExp) => fireEvent.click(button(name));
const settle = () => act(async () => {});
const emit = (event: string, payload: unknown) =>
  act(async () => fakeBackend.emit(event, payload));

/** Opens bench.sr with its I2C → Sensor → Report decoder stack and returns the session id. */
async function openSession(): Promise<string> {
  installSrFile(JSON.stringify(SAVED_SESSION));
  render(<App />);
  fireEvent.click(await screen.findByRole("button", { name: /Open \.sr Capture/ }));
  await screen.findByRole("tab", { name: /bench\.sr/ });
  // At least: a debounced second pass may already have run on a slow machine.
  await waitFor(() =>
    expect(fakeBackend.callsTo("run_script_decoder").length).toBeGreaterThanOrEqual(2)
  );
  await settle();
  return fakeBackend.lastCall("load_sr_file")!.args.sessionId;
}

const scriptRuns = () => fakeBackend.callsTo("run_script_decoder").map((c) => c.args.request);

describe("telemetry", () => {
  const status = (decision: string, extra = {}) => ({
    decision,
    effective_enabled: decision === "enabled",
    endpoint_configured: true,
    env_disabled: false,
    env_disabled_reason: null,
    events_sent_this_session: 0,
    events_dropped_rate_limit: 0,
    ...extra,
  });

  it("asks once while undecided and stores the answer", async () => {
    fakeBackend.on("get_telemetry_status", () => status("undecided"));
    fakeBackend.on("set_telemetry_decision", (a) => status(a.decision));
    render(<App />);
    fireEvent.click(await screen.findByRole("button", { name: /No thanks/ }));
    await waitFor(() => expect(screen.queryByRole("button", { name: /No thanks/ })).toBeNull());
    expect(fakeBackend.callsTo("set_telemetry_decision").map((c) => c.args)).toEqual([
      { decision: "disabled" },
    ]);
  });

  it("does not ask when the environment already turned it off", async () => {
    fakeBackend.on("get_telemetry_status", () => status("undecided", { env_disabled: true }));
    render(<App />);
    await settle();
    expect(screen.queryByRole("button", { name: /No thanks/ })).toBeNull();
  });

  it("closes the question and says so when the answer cannot be stored", async () => {
    fakeBackend.on("get_telemetry_status", () => status("undecided"));
    fakeBackend.on("set_telemetry_decision", () => Promise.reject("disk full"));
    render(<App />);
    fireEvent.click(await screen.findByRole("button", { name: /Enable Anonymous/ }));
    await screen.findByText("Failed to save telemetry preference: disk full");
    expect(screen.queryByRole("button", { name: /Enable Anonymous/ })).toBeNull();
  });
});

describe("the telemetry switch in the settings", () => {
  it("turns reports on and off, and stays where it was when that fails", async () => {
    let decision = "disabled";
    const answer = () => ({
      decision,
      effective_enabled: false,
      endpoint_configured: true,
      env_disabled: false,
      env_disabled_reason: null,
      events_sent_this_session: 0,
      events_dropped_rate_limit: 0,
    });
    fakeBackend.on("get_telemetry_status", answer);
    fakeBackend.on("set_telemetry_decision", (a) => ((decision = a.decision), answer()));
    await openSession();
    fireEvent.click(screen.getByRole("button", { name: /Settings/ }));
    const toggle = () => screen.getByRole("switch", { name: "Anonymous Crash and Error Reports" });
    fireEvent.click(toggle());
    await screen.findByText(/reports enabled/);
    expect(toggle().getAttribute("aria-checked")).toBe("true");
    fireEvent.click(toggle());
    await screen.findByText(/reports disabled/);
    fakeBackend.on("set_telemetry_decision", () => Promise.reject("disk full"));
    fireEvent.click(toggle());
    await screen.findByText("Failed to save telemetry preference: disk full");
    expect(toggle().getAttribute("aria-checked")).toBe("false");
  });
});

describe("crash reports of an earlier run", () => {
  const crash = (id: string, timestamp_ms: number, message: string) => ({
    schema: "x",
    id,
    timestamp_ms,
    app: "bus-badger",
    version: "0.6.1",
    os: "macos",
    arch: "arm64",
    kind: "panic",
    source: "backend",
    message,
    backtrace: null,
    context: {},
    telemetry_sent: false,
  });

  function installCrashes(): void {
    fakeBackend.on("list_pending_crash_reports", () => [
      crash("old", 1, "older crash"),
      crash("new", 2, "newest crash"),
    ]);
    fakeBackend.on("get_telemetry_status", () => ({
      decision: "enabled",
      effective_enabled: true,
      endpoint_configured: true,
      env_disabled: false,
      env_disabled_reason: null,
      events_sent_this_session: 0,
      events_dropped_rate_limit: 0,
    }));
  }

  it("shows the newest one and dismisses exactly that one", async () => {
    installCrashes();
    render(<App />);
    await screen.findByText(/newest crash/);
    expect(screen.getByText(/2 pending/)).toBeTruthy();
    click("Dismiss");
    await waitFor(() => expect(screen.queryByText(/newest crash/)).toBeNull());
    // The banner stays away for this run, although an older report is left.
    expect(screen.queryByText(/older crash/)).toBeNull();
    expect(fakeBackend.callsTo("dismiss_crash_report").map((c) => c.args)).toEqual([{ id: "new" }]);
  });

  it("sends a report once, and offers it again only when that failed", async () => {
    installCrashes();
    let answer: () => unknown = () => false;
    fakeBackend.on("send_crash_report_telemetry", () => answer());
    render(<App />);
    fireEvent.click(await screen.findByRole("button", { name: "Send Report" }));
    await screen.findByText(/Crash report was not sent/);
    answer = () => Promise.reject("offline");
    click("Send Report");
    await screen.findByText("Could not send crash report: offline");
    answer = () => true;
    click("Send Report");
    await screen.findByText(/Crash report sent anonymously/);
    expect(screen.queryByRole("button", { name: "Send Report" })).toBeNull();
    expect(fakeBackend.callsTo("send_crash_report_telemetry")).toHaveLength(3);
    expect(fakeBackend.lastCall("send_crash_report_telemetry")?.args).toEqual({ id: "new" });
  });
});

describe("opening captures", () => {
  it("shows the progress of the file being opened, never running backwards", async () => {
    installSrFile("");
    let finish!: () => void;
    const load = {
      sample_rate: 1_000_000,
      sample_count: 100,
      trigger_sample: null,
      memory_bytes: 1,
      session_json: null,
      channels: [],
    };
    fakeBackend.on(
      "load_sr_file",
      (a) => new Promise((resolve) => (finish = () => resolve({ ...load, session_id: a.sessionId })))
    );
    render(<App />);
    fireEvent.click(await screen.findByRole("button", { name: /Open \.sr Capture/ }));
    const bar = await screen.findByRole("progressbar", { name: "Loading bench.sr" });
    expect(bar.getAttribute("aria-valuenow")).toBe("2");
    await waitFor(() => expect(fakeBackend.callsTo("load_sr_file")).toHaveLength(1));
    const session_id = fakeBackend.lastCall("load_sr_file")!.args.sessionId;
    const progress = (id: string, percent: number, chunks_done: number) =>
      emit("sr-load-progress", {
        session_id: id,
        phase: "decompressing",
        chunks_done,
        chunks_total: 8,
        percent,
      });

    await progress(session_id, 40, 3);
    expect(bar.getAttribute("aria-valuenow")).toBe("40");
    expect(screen.getByText("Decompressing chunks (3 / 8)…")).toBeTruthy();
    await progress(session_id, 30, 4);
    expect(bar.getAttribute("aria-valuenow")).toBe("40");
    expect(screen.getByText("Decompressing chunks (4 / 8)…")).toBeTruthy();
    await progress("someone-else", 90, 7);
    expect(bar.getAttribute("aria-valuenow")).toBe("40");

    await act(async () => finish());
    await screen.findByRole("tab", { name: /bench\.sr/ });
    expect(screen.queryByRole("progressbar")).toBeNull();
  });

  it("releases the session of a file that could not be opened", async () => {
    installSrFile("");
    fakeBackend.on("load_sr_file", () => Promise.reject("not a zip"));
    render(<App />);
    fireEvent.click(await screen.findByRole("button", { name: /Open \.sr Capture/ }));
    await screen.findByText("Open .sr failed: not a zip");
    expect(fakeBackend.lastCall("close_session")?.args).toEqual(
      expect.objectContaining({ sessionId: fakeBackend.lastCall("load_sr_file")?.args.sessionId })
    );
    expect(screen.queryByRole("progressbar")).toBeNull();
    expect(screen.queryAllByRole("tab")).toHaveLength(0);
  });

  it("opens every .sr file dropped on the window and explains other files", async () => {
    installSrFile("");
    render(<App />);
    await waitFor(() => expect(fakeBackend.listenerCount("tauri://drag-drop")).toBe(1));
    const hint = () => screen.queryByText("Drop .sr Capture Archive to Open");
    await emit("tauri://drag-drop", { type: "enter", paths: ["/caps/a.sr"] });
    expect(hint()).not.toBeNull();
    await emit("tauri://drag-drop", { type: "leave" });
    expect(hint()).toBeNull();
    await emit("tauri://drag-drop", { type: "over" });
    expect(hint()).not.toBeNull();
    await emit("tauri://drag-drop", { type: "drop", paths: ["/caps/notes.txt"] });
    expect(hint()).toBeNull();
    expect(screen.getByText(/Drop a \.sr capture archive to open it/)).toBeTruthy();
    expect(fakeBackend.callsTo("load_sr_file")).toHaveLength(0);

    await emit("tauri://drag-drop", {
      type: "drop",
      paths: ["/caps/a.sr", "/caps/notes.txt", "/caps/B.SR"],
    });
    await screen.findByRole("tab", { name: /B\.SR/ });
    expect(fakeBackend.callsTo("load_sr_file").map((c) => c.args.path)).toEqual([
      "/caps/a.sr",
      "/caps/B.SR",
    ]);
  });

  it("in the browser preview names the file it could not read, and refuses other types", async () => {
    setTauriRuntime(false);
    const { container } = render(<App />);
    await screen.findByRole("tab", { name: /Demo/ });
    const shell = container.querySelector(".app-shell")!;
    fireEvent.dragOver(shell);
    expect(screen.getByText("Drop .sr Capture Archive to Open")).toBeTruthy();
    fireEvent.drop(shell, { dataTransfer: { files: [new File(["x"], "notes.txt")] } });
    expect(screen.queryByText("Drop .sr Capture Archive to Open")).toBeNull();
    expect(screen.getByText(/Unsupported drop file notes\.txt/)).toBeTruthy();

    const broken = new File(["x"], "broken.sr");
    // jsdom has no File.arrayBuffer.
    broken.arrayBuffer = async () => new TextEncoder().encode("not a zip").buffer as ArrayBuffer;
    fireEvent.change(container.querySelector('input[accept=".sr"]')!, {
      target: { files: [broken] },
    });
    await screen.findByText(/Open broken\.sr failed: /);
    expect(screen.queryByRole("progressbar")).toBeNull();
    expect(screen.getAllByRole("tab", { name: /Demo|broken/ })).toHaveLength(1);
  });
});

describe("the browser preview", () => {
  function pick(container: HTMLElement, accept: string, file: File): void {
    fireEvent.change(container.querySelector(`input[accept="${accept}"]`)!, {
      target: { files: [file] },
    });
  }

  it("opens a .sr file and loads and downloads scripts", async () => {
    setTauriRuntime(false);
    const { container } = render(<App />);
    await screen.findByRole("tab", { name: /Demo/ });
    const bytes = buildSrArchiveBytes({
      sampleRate: 1_000_000,
      sampleCount: 64,
      channelNames: ["CLK", "DATA"],
      planes: [new Uint32Array([0xaaaaaaaa, 0xaaaaaaaa]), new Uint32Array([1, 0])],
    });
    const capture = new File([bytes], "small.sr");
    capture.arrayBuffer = async () => bytes.buffer;
    pick(container, ".sr", capture);
    await screen.findByText(/Opened small\.sr \(64 samples, 2 ch\)/);
    expect(screen.queryByRole("progressbar")).toBeNull();

    fireEvent.click(screen.getByRole("tab", { name: /Demo/ }));
    fireEvent.click(screen.getByTitle("Toggle JS Studio live decoder IDE"));
    fireEvent.click(await screen.findByRole("button", { name: /Open & Watch \.js/ }));
    const script = new File(["x"], "mine.js");
    script.text = async () => "// picked";
    pick(container, ".js,.mjs", script);
    await screen.findByText("Loaded mine.js into JS Studio");

    const saved: Blob[] = [];
    vi.stubGlobal("URL", Object.assign(URL, {
      createObjectURL: (blob: Blob) => (saved.push(blob), "blob:x"),
      revokeObjectURL: () => {},
    }));
    const clicked = vi.spyOn(HTMLAnchorElement.prototype, "click").mockImplementation(() => {});
    fireEvent.click(button(/Save \.js/));
    await screen.findByText("Downloaded mine.js");
    expect(clicked).toHaveBeenCalledTimes(1);
    expect(saved[0].size).toBe("// picked".length);
  });
});

describe("a decoder script on disk", () => {
  async function openStudio(): Promise<string> {
    const session = await openSession();
    fireEvent.click(screen.getByTitle("Toggle JS Studio live decoder IDE"));
    await screen.findByLabelText("Select JS decoder script");
    await settle();
    return session;
  }

  it("is watched for the tab's session, re-run on every change, and let go again", async () => {
    const sessionId = await openStudio();
    fakeBackend.on("pick_open_path", () => "/scripts/live.js");
    fakeBackend.on("watch_js_file", () => "// from disk");
    fireEvent.click(button(/Open & Watch \.js/));
    await screen.findByText(/Watching live\.js/);
    expect(fakeBackend.lastCall("watch_js_file")?.args).toEqual({
      sessionId,
      analyzerId: "an-hla1",
      path: "/scripts/live.js",
    });
    // The script and the one stacked on it run again, with the new source.
    expect(scriptRuns().slice(2).map((r) => [r.analyzer_id, r.source])).toEqual([
      ["an-hla1", "// from disk"],
      ["an-hla2", "// report hla"],
    ]);

    const change = (session_id: string, source: string) =>
      emit("js-script-changed", {
        session_id,
        analyzer_id: "an-hla1",
        path: "/scripts/live.js",
        source,
      });
    await change("another-session", "// not ours");
    await change(sessionId, "// from disk"); // nothing new
    expect(scriptRuns()).toHaveLength(4);
    await change(sessionId, "// edited outside");
    await screen.findByText("Hot-reloaded live.js from disk");
    await waitFor(() => expect(scriptRuns()).toHaveLength(6));
    expect(scriptRuns()[4].source).toBe("// edited outside");

    fireEvent.click(button(/Watching · Stop/));
    await screen.findByText("Stopped watching external .js file");
    expect(fakeBackend.lastCall("unwatch_js_file")?.args).toEqual({
      sessionId,
      analyzerId: "an-hla1",
    });
    expect(button(/Open & Watch \.js/)).toBeTruthy();
  });

  it("is not written to a remembered path the user never picked: asks, then watches", async () => {
    const sessionId = await openStudio();
    fakeBackend.on("write_text_file", (a) =>
      a.path === "/picked/mine.js" ? null : Promise.reject("PATH_NOT_ALLOWED: nope")
    );
    fakeBackend.on("pick_save_path", () => "/picked/mine.js");
    fireEvent.click(button(/Save \.js/));
    await screen.findByText("Saved & watching mine.js");
    expect(fakeBackend.callsTo("write_text_file").map((c) => c.args)).toEqual([
      { path: "/caps/scripts/sensor.js", contents: "// sensor hla" },
      { path: "/picked/mine.js", contents: "// sensor hla" },
    ]);
    expect(fakeBackend.lastCall("watch_js_file")?.args).toEqual({
      sessionId,
      analyzerId: "an-hla1",
      path: "/picked/mine.js",
    });

    // Saving the watched file again writes it, but does not start a second watcher.
    fireEvent.click(button(/Save \.js/));
    await waitFor(() => expect(fakeBackend.callsTo("write_text_file")).toHaveLength(3));
    await settle();
    expect(fakeBackend.callsTo("watch_js_file")).toHaveLength(1);
  });

  it("says why it could not be saved or watched", async () => {
    await openStudio();
    fakeBackend.on("write_text_file", () => Promise.reject("disk full"));
    fireEvent.click(button(/Save \.js/));
    await screen.findByText("Save .js failed: disk full");
    fakeBackend.on("pick_open_path", () => "/scripts/live.js");
    fakeBackend.on("watch_js_file", () => Promise.reject("gone"));
    fireEvent.click(button(/Open & Watch \.js/));
    await screen.findByText("Open/watch .js failed: gone");
    expect(fakeBackend.callsTo("pick_save_path")).toHaveLength(0);
  });
});

describe("the popped-out JS Studio", () => {
  type Message = Record<string, any>;

  function openPeer() {
    const peer = new FakeBroadcastChannel("bus-badger-js-studio");
    const received: Message[] = [];
    peer.onmessage = (ev) => received.push(ev.data as Message);
    return {
      received,
      send: (msg: Message) => act(async () => peer.postMessage(msg)),
      last: () => received.filter((m) => m.type === "state_sync").at(-1)!.snapshot,
    };
  }

  it("closes the docked workbench, or explains that the pop-up was blocked", async () => {
    await openSession();
    fireEvent.click(screen.getByTitle("Toggle JS Studio live decoder IDE"));
    const popOut = () =>
      fireEvent.click(screen.getByTitle("Open JS Studio in a separate synced window"));
    const open = vi.spyOn(window, "open").mockReturnValue(null);
    popOut();
    await screen.findByText(/Pop-up blocked/);
    open.mockReturnValue({} as Window);
    popOut();
    await screen.findByText("Opened JS Studio in a separate synced window");
    expect(screen.queryByLabelText("Analysis and JS Studio Workbench")).toBeNull();
    expect(open.mock.calls[0][0]).toMatch(/\?standalone=js_studio$/);
  });

  it("cancels a pending auto-run when the host unmounts", async () => {
    await openSession();
    const { send } = openPeer();
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
    await send({ type: "update_source", analyzerId: "an-hla1", source: "// pending", rev: 1 });
    const before = scriptRuns().length;
    cleanup();
    await vi.advanceTimersByTimeAsync(250);
    expect(scriptRuns()).toHaveLength(before);
  });

  it("gets the state on request and edits, runs and selects scripts", async () => {
    await openSession();
    const { send, last, received } = openPeer();
    await send({ type: "ping" });
    expect(received).toEqual([{ type: "pong" }]);
    await send({ type: "state_request" });
    expect(last()).toMatchObject({
      tabTitle: "bench.sr",
      theme: "dark",
      sampleRate: 1_000_000,
      triggerSample: 4_000,
      autoRunJs: true,
      activeJsId: "an-hla1",
      ackedRev: 0,
      upstreamFrames: [],
    });
    expect(last().scripts.map((s: Message) => [s.id, s.fileName, s.source, s.watching])).toEqual([
      ["an-hla1", "sensor.js", "// sensor hla", false],
      ["an-hla2", "report.js", "// report hla", false],
    ]);

    await send({ type: "select_js", analyzerId: "an-hla2" });
    expect(last().activeJsId).toBe("an-hla2");

    await send({ type: "run_script", analyzerId: "an-hla2" });
    expect(scriptRuns().slice(2).map((r) => r.analyzer_id)).toEqual(["an-hla2"]);

    // An edit is acknowledged by its revision and runs after a pause, only the last of them.
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
    const pass = (ms: number) => act(async () => void (await vi.advanceTimersByTimeAsync(ms)));
    await send({ type: "update_source", analyzerId: "an-hla2", source: "// v1", rev: 6 });
    await send({ type: "update_source", analyzerId: "an-hla2", source: "// v2", rev: 7 });
    expect(last()).toMatchObject({ ackedRev: 7 });
    expect(last().sourceForced).toBeUndefined();
    expect(last().scripts[1].source).toBe("// v2");
    await pass(249);
    expect(scriptRuns()).toHaveLength(3);
    await pass(1);
    expect(scriptRuns()).toHaveLength(4);
    expect(scriptRuns()[3].source).toBe("// v2");

    // Without auto-run an edit only changes the source.
    await send({ type: "toggle_autorun" });
    expect(last().autoRunJs).toBe(false);
    await send({ type: "update_source", analyzerId: "an-hla2", source: "// v3", rev: 8 });
    await pass(1_000);
    expect(scriptRuns()).toHaveLength(4);
    expect(last().scripts[1].source).toBe("// v3");
  });

  it("jumps the waveform, and takes over a script changed on disk", async () => {
    const session_id = await openSession();
    const { send, last, received } = openPeer();
    await send({ type: "jump_sample", sample: 30_000 });
    fireEvent.keyDown(document.body, { key: "s", ctrlKey: true });
    await waitFor(() => expect(fakeBackend.callsTo("save_sr_file")).toHaveLength(1));
    const saved = JSON.parse(fakeBackend.lastCall("save_sr_file")!.args.sessionJson);
    expect(saved.viewport).toEqual({ startSample: 26_000, endSample: 34_000 });

    received.length = 0;
    await emit("js-script-changed", {
      session_id,
      analyzer_id: "an-hla1",
      path: "/caps/scripts/sensor.js",
      source: "// new on disk",
    });
    const syncs = received.filter((m) => m.type === "state_sync").map((m) => m.snapshot);
    expect(syncs.filter((s) => s.sourceForced)).toHaveLength(1);
    expect(last().scripts[0].source).toBe("// new on disk");
  });

  it("loads templates, adds scripts, copies the prompt, and is told about a goodbye", async () => {
    await openSession();
    const { send, last, received } = openPeer();
    const writeText = vi.fn((_text: string) => Promise.resolve());
    vi.stubGlobal("navigator", Object.assign(Object.create(navigator), { clipboard: { writeText } }));

    received.length = 0;
    const isTemplateRun = (r: any) => r.options?.max_us === 2;
    expect(scriptRuns().some(isTemplateRun)).toBe(false);
    await send({ type: "load_template", templateId: "glitch-detector" });
    // The window must take this source over even if it was just typing.
    const forced = received.filter((m) => m.type === "state_sync" && m.snapshot.sourceForced);
    expect(forced).toHaveLength(1);
    await waitFor(() => expect(scriptRuns().some(isTemplateRun)).toBe(true));
    expect(scriptRuns().find(isTemplateRun)).toMatchObject({
      analyzer_id: "an-hla1",
      channels: { sig: 3 },
      options: { max_us: 2 },
      parent: null,
    });

    await send({ type: "add_js_analyzer", kind: "js_protocol" });
    expect(last().scripts).toHaveLength(3);
    expect(last().activeJsId).toBe(last().scripts[2].id);

    await send({ type: "toggle_theme" });
    expect(last().theme).toBe("light");
    expect(document.documentElement.getAttribute("data-theme")).toBe("light");

    await send({ type: "copy_llm_prompt", scope: "full" });
    expect(screen.getByText("Copied LLM decoder prompt (full) to clipboard")).toBeTruthy();
    expect(writeText.mock.calls[0][0]).toContain(last().scripts[2].source);
    await send({ type: "copy_llm_prompt", scope: "anything" });
    expect(screen.getByText("Copied LLM decoder prompt (cursor_ab) to clipboard")).toBeTruthy();

    // Anything malformed is ignored.
    received.length = 0;
    await send({ type: "select_js" });
    await send({ type: "add_js_analyzer", kind: "native" });
    await send({ nonsense: true });
    expect(received).toEqual([]);

    fireEvent(window, new Event("beforeunload"));
    expect(received).toEqual([{ type: "host_disconnected" }]);
  });
});

describe("devices", () => {
  const HARDWARE = {
    ...DEMO_DEVICE,
    id: "dsl:1",
    driver_id: "dslogic",
    vendor: "DreamSourceLab",
    model: "DSLogic Plus",
    capabilities: {
      ...DEMO_DEVICE.capabilities,
      presets: [
        {
          mode: "stream",
          max_channels: 16,
          max_sample_rate: 20_000_000,
          supported_rates: [10_000_000, 20_000_000],
        },
      ],
      voltage_threshold: { default_volts: 1.2, min_volts: 0, max_volts: 5 },
      triggers: { hardware_triggers: true, max_stages: 16, supports_pre_trigger_ratio: true },
    },
  };

  it("found by a rescan can be selected, which drops the demo decoders and their watchers", async () => {
    installDemoCapture();
    render(<App />);
    fireEvent.click((await screen.findAllByRole("button", { name: /Demo/ }))[0]);
    await screen.findByRole("tab", { name: /Demo/ });
    await settle();
    const settings = () => screen.getByRole("button", { name: /Demo Simulator/ });

    fakeBackend.on("list_devices", () => Promise.reject("no permission"));
    fireEvent.click(settings());
    fireEvent.click(await screen.findByRole("button", { name: /Rescan USB devices/ }));
    await screen.findByText("USB scan error: no permission");

    fakeBackend.on("list_devices", () => [DEMO_DEVICE, HARDWARE]);
    const memoryReads = fakeBackend.callsTo("get_host_memory_info").length;
    fireEvent.click(settings());
    fireEvent.click(await screen.findByRole("button", { name: /Rescan USB devices/ }));
    await screen.findByText("Found 2 analyzer device(s)");
    expect(fakeBackend.callsTo("get_host_memory_info")).toHaveLength(memoryReads + 1);

    fakeBackend.on("pick_open_path", () => "/scripts/live.js");
    fireEvent.click(screen.getByTitle("Toggle JS Studio live decoder IDE"));
    fireEvent.click(await screen.findByRole("button", { name: /Open & Watch \.js/ }));
    await screen.findByText(/Watching live\.js/);
    const watched = fakeBackend.lastCall("watch_js_file")!.args;

    fireEvent.click(settings());
    fireEvent.click(await screen.findByRole("button", { name: /DSLogic Plus/ }));
    await screen.findByText("Selected DSLogic Plus (dslogic)");
    await screen.findByRole("tab", { name: /DSLogic Plus — Live/ });
    expect(fakeBackend.callsTo("unwatch_js_file").map((c) => c.args)).toEqual([
      { sessionId: watched.sessionId, analyzerId: watched.analyzerId },
    ]);
    fireEvent.click(button(/^Single/));
    await waitFor(() => expect(fakeBackend.callsTo("run_capture").length).toBeGreaterThan(1));
    expect(fakeBackend.lastCall("run_capture")?.args.request).toMatchObject({
      sample_rate: 10_000_000,
      sample_count: 10_000_384,
    });
  });

  it("plugged in at start-up are announced", async () => {
    fakeBackend.on("list_devices", () => [DEMO_DEVICE, HARDWARE]);
    render(<App />);
    await screen.findByText(/Hardware detected: DSLogic Plus/);
  });
});

describe("the MCP control center", () => {
  const entry = (id: string) => ({
    id,
    timestamp: "10:00:00",
    tool: `tool_${id}`,
    summary: `summary ${id}`,
    elapsed_ms: 1.234,
    status: "ok",
  });

  async function openPanel(): Promise<void> {
    await openSession();
    fireEvent.click(screen.getByRole("button", { name: "MCP Activity" }));
  }

  it("lists recent and live activity once each, newest first", async () => {
    fakeBackend.on("get_recent_mcp_activity", () => [entry("b"), entry("a")]);
    await openPanel();
    await emit("mcp-activity", entry("c"));
    await emit("mcp-activity", entry("b"));
    expect(screen.getAllByText(/^tool_/).map((n) => n.textContent)).toEqual([
      "tool_c",
      "tool_b",
      "tool_a",
    ]);
  });

  it("says whether its self-test was recorded", async () => {
    await openPanel();
    fakeBackend.on("record_test_mcp_activity", () => true);
    click("Test Log");
    await screen.findByText("Wrote a self-test entry to the MCP activity log");
    fakeBackend.on("record_test_mcp_activity", () => false);
    click("Test Log");
    await screen.findByText(/nothing was recorded/);
    fakeBackend.on("record_test_mcp_activity", () => Promise.reject("no log"));
    click("Test Log");
    await screen.findByText("MCP activity log self-test failed: no log");
  });

  it("takes the live-capture switch back when the backend refuses", async () => {
    fakeBackend.on("get_mcp_allow_live_capture", () => true);
    await openPanel();
    const toggle = () => screen.getByRole("switch");
    expect(toggle().getAttribute("aria-checked")).toBe("true");
    fireEvent.click(toggle());
    await settle();
    expect(fakeBackend.lastCall("set_mcp_allow_live_capture")?.args).toEqual({ allow: false });
    expect(toggle().getAttribute("aria-checked")).toBe("false");

    fakeBackend.on("set_mcp_allow_live_capture", () => Promise.reject("read-only"));
    fireEvent.click(toggle());
    await screen.findByText("Failed to persist MCP policy: read-only");
    expect(toggle().getAttribute("aria-checked")).toBe("false");
  });
});
