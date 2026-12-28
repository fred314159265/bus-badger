// @vitest-environment jsdom
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import {
  closeSession,
  isPathNotAllowedError,
  listDevices,
  loadSrFile,
  onCaptureProgress,
  onJsFileChanged,
  pickOpenJsPath,
  pickOpenSrPath,
  pickSavePath,
  readTextFile,
  runBackendCapture,
  runScriptDecoder,
  saveGeneratedFile,
  unwatchJsFile,
  watchJsFile,
  writeBinaryFile,
  type UpstreamAnalyzerSpec,
} from "../backend/api";
import { DEMO_DEVICE, fakeBackend, fakeChannels, setTauriRuntime } from "./helpers/fakeTauri";

vi.mock("@tauri-apps/api/core", async () => (await import("./helpers/fakeTauri")).coreModule);
vi.mock("@tauri-apps/api/event", async () => (await import("./helpers/fakeTauri")).eventModule);
vi.mock(
  "@tauri-apps/api/webview",
  async () => (await import("./helpers/fakeTauri")).webviewModule
);

beforeEach(() => {
  fakeBackend.reset();
  setTauriRuntime(true);
});

afterEach(() => {
  setTauriRuntime(false);
});

describe("desktop bridge — session lifecycle", () => {
  it("closeSession releases the backend session for that tab", async () => {
    await closeSession("tab-7");
    expect(fakeBackend.calls).toEqual([{ cmd: "close_session", args: { sessionId: "tab-7" } }]);
  });

  it("says that an opened file holds a capture the device cut short", async () => {
    const open = (stop_reason: string | null) => {
      fakeBackend.on("load_sr_file", (args) => ({
        session_id: args.sessionId,
        sample_rate: 1_000_000,
        sample_count: 2_000,
        trigger_sample: null,
        stop_reason,
        memory_bytes: 4_000,
        session_json: null,
        warnings: ["2 analog channels were not loaded"],
        channels: fakeChannels(2),
      }));
      return loadSrFile("tab-1", "/caps/a.sr");
    };
    const short = await open("short_capture");
    expect(short.stopReason).toBe("short_capture");
    expect(short.warnings).toEqual([
      "This capture is incomplete: the device stored fewer samples than requested",
      "2 analog channels were not loaded",
    ]);
    // Stopping a capture on purpose is not a problem with the file.
    for (const reason of [null, "user_stopped"]) {
      expect((await open(reason)).warnings).toEqual(["2 analog channels were not loaded"]);
    }
  });

  it("asks the backend for devices instead of inventing a demo device", async () => {
    await expect(listDevices()).resolves.toEqual([DEMO_DEVICE]);
    expect(fakeBackend.callsTo("list_devices")).toHaveLength(1);
  });

  it("sends the capture request in the backend's field names, trigger included", async () => {
    fakeBackend.on("run_capture", (args) => ({
      session_id: args.request.session_id,
      sample_rate: 1_000_000,
      sample_count: 2_000,
      trigger_sample: 200,
      stop_reason: null,
      memory_bytes: 4_000,
      channels: fakeChannels(2),
    }));
    const result = await runBackendCapture({
      sessionId: "tab-1",
      device: "dslogic:1",
      channelCount: 16,
      sampleRate: 1_000_000,
      sampleCount: 2_000,
      mode: "buffer",
      rleEnabled: true,
      enabledChannels: [0, 1],
      trigger: {
        pre_trigger_ratio: 0.1,
        stages: [{ conditions: { 0: "rising" }, repeat_count: 1 }],
      },
      triggerTimeoutMs: 30_000,
    });
    expect(fakeBackend.lastCall("run_capture")?.args.request).toEqual({
      session_id: "tab-1",
      device: "dslogic:1",
      sample_rate: 1_000_000,
      sample_count: 2_000,
      mode: "buffer",
      continuous: false,
      memory_limit_bytes: null,
      allow_disk_spool: null,
      disk_spool_limit_bytes: null,
      rle_enabled: true,
      voltage_threshold_v: null,
      capture_id: null,
      enabled_channels: [0, 1],
      trigger: {
        pre_trigger_ratio: 0.1,
        stages: [{ conditions: { 0: "rising" }, repeat_count: 1 }],
      },
      trigger_timeout_ms: 30_000,
    });
    expect(result).toMatchObject({
      sessionId: "tab-1",
      sampleCount: 2_000,
      triggerSample: 200,
      diskBytes: 0,
      compressionRatio: 1,
    });
    expect(result.channels[1]).toEqual({
      index: 1,
      name: "D1",
      initialLevel: 0,
      finalLevel: 1,
      edgeCount: 12,
      stuckLevel: null,
    });
  });

  it("only forwards capture progress for its own listener and maps the payload", async () => {
    const seen: unknown[] = [];
    const unlisten = await onCaptureProgress((ev) => seen.push(ev));
    fakeBackend.emit("capture-progress", {
      session_id: "tab-2",
      phase: "acquiring",
      sample_rate: 1_000_000,
      samples_captured: 512,
      target_samples: 4096,
      percent: 12.5,
    });
    expect(seen).toEqual([
      {
        sessionId: "tab-2",
        phase: "acquiring",
        sampleRate: 1_000_000,
        samplesCaptured: 512,
        targetSamples: 4096,
        percent: 12.5,
        continuous: false,
        memoryBytes: 0,
        memoryLimitBytes: 0,
        diskBytes: 0,
        compressionRatio: 1,
      },
    ]);
    unlisten();
    expect(fakeBackend.listenerCount("capture-progress")).toBe(0);
  });
});

describe("desktop bridge — stacked decoders", () => {
  it("sends the configured parent chain, not the parent's frames", async () => {
    const chain: UpstreamAnalyzerSpec = {
      analyzerId: "an-hla1",
      kind: "script",
      source: "// first HLA",
      channels: {},
      options: { verbose: true },
      parent: {
        analyzerId: "an-i2c",
        kind: "native",
        decoderId: "i2c",
        channels: { scl: 0, sda: 1 },
        options: { address_format: "shifted" },
        parent: null,
      },
    };
    fakeBackend.on("run_script_decoder", () => ({
      ok: true,
      frames: [
        {
          start_sample: 10,
          end_sample: 20,
          frame_type: "txn",
          label: "READ 0x48",
          fields: { addr: 72 },
          row: 0,
          severity: "info",
        },
      ],
      logs: ["hello"],
      elapsed_ms: 1.234,
      diagnostic: null,
    }));

    const res = await runScriptDecoder({
      sessionId: "tab-1",
      analyzerId: "an-hla2",
      source: "// second HLA",
      channels: {},
      options: {},
      parent: chain,
      // Present for the browser preview only; must not cross the IPC boundary.
      upstreamFrames: [
        {
          id: "x",
          analyzerId: "an-hla1",
          protocol: "JS",
          layer: "hla",
          startSample: 0,
          endSample: 1,
          frameType: "t",
          label: "stale",
          row: 0,
          severity: "normal",
          fields: {},
        },
      ],
    });

    expect(fakeBackend.calls).toHaveLength(1);
    expect(fakeBackend.calls[0]).toEqual({
      cmd: "run_script_decoder",
      args: {
        request: {
          session_id: "tab-1",
          analyzer_id: "an-hla2",
          source: "// second HLA",
          channels: {},
          options: {},
          parent: {
            analyzer_id: "an-hla1",
            kind: "script",
            decoder_id: null,
            source: "// first HLA",
            channels: {},
            options: { verbose: true },
            parent: {
              analyzer_id: "an-i2c",
              kind: "native",
              decoder_id: "i2c",
              source: null,
              channels: { scl: 0, sda: 1 },
              options: { address_format: "shifted" },
              parent: null,
            },
          },
        },
      },
    });
    expect(JSON.stringify(fakeBackend.calls[0].args)).not.toContain("stale");
    expect(res).toMatchObject({ ok: true, logs: ["hello"], elapsedMs: 1.23, diagnostic: null });
    expect(res.frames[0]).toMatchObject({
      id: "an-hla2-js-0",
      analyzerId: "an-hla2",
      startSample: 10,
      endSample: 20,
      label: "READ 0x48",
      fields: { addr: 72 },
    });
  });

  it("sends parent: null for a script with no input decoder", async () => {
    await runScriptDecoder({
      sessionId: "tab-1",
      analyzerId: "an-proto",
      source: "// protocol",
      channels: { sig: 3 },
      options: {},
      parent: null,
      upstreamFrames: [],
    });
    expect(fakeBackend.lastCall("run_script_decoder")?.args.request).toMatchObject({
      analyzer_id: "an-proto",
      channels: { sig: 3 },
      parent: null,
    });
  });

  it("scopes file watchers to the tab that owns the analyzer", async () => {
    await expect(watchJsFile("tab-1", "an-hla", "/work/hla.js")).resolves.toBe("/work/hla.js");
    await unwatchJsFile("tab-1", "an-hla");
    expect(fakeBackend.calls).toEqual([
      {
        cmd: "watch_js_file",
        args: { sessionId: "tab-1", analyzerId: "an-hla", path: "/work/hla.js" },
      },
      { cmd: "unwatch_js_file", args: { sessionId: "tab-1", analyzerId: "an-hla" } },
    ]);
  });

  it("delivers file-change events with the owning session id", async () => {
    const seen: unknown[] = [];
    const unlisten = await onJsFileChanged((ev) => seen.push(ev));
    fakeBackend.emit("js-script-changed", {
      session_id: "tab-2",
      analyzer_id: "an-hla",
      path: "/work/hla.js",
      source: "// v2",
    });
    expect(seen).toEqual([
      { sessionId: "tab-2", analyzerId: "an-hla", path: "/work/hla.js", source: "// v2" },
    ]);
    unlisten();
  });
});

describe("desktop bridge — files go through backend dialogs", () => {
  it("opens native pickers in the backend so it can record the chosen path", async () => {
    fakeBackend.on("pick_open_path", (a) => (a.kind === "sr" ? "/caps/run.sr" : null));
    await expect(pickOpenSrPath()).resolves.toBe("/caps/run.sr");
    await expect(pickOpenJsPath()).resolves.toBeNull();
    expect(fakeBackend.callsTo("pick_open_path").map((c) => c.args)).toEqual([
      { kind: "sr" },
      { kind: "js" },
    ]);

    fakeBackend.on("pick_save_path", () => "/out/frames.csv");
    await expect(pickSavePath("frames.csv", "csv")).resolves.toBe("/out/frames.csv");
    expect(fakeBackend.lastCall("pick_save_path")?.args).toEqual({
      defaultName: "frames.csv",
      kind: "csv",
    });
  });

  it("saves generated binary content (PNG) with a dialog and a backend write, not <a download>", async () => {
    const click = vi.spyOn(HTMLAnchorElement.prototype, "click");
    fakeBackend.on("pick_save_path", () => "/out/shot.png");
    fakeBackend.on("write_binary_file", () => null);
    const result = await saveGeneratedFile({
      defaultName: "shot.png",
      kind: "png",
      mime: "image/png",
      data: new Uint8Array([137, 80, 78, 71]),
    });
    expect(result).toEqual({ status: "saved", path: "/out/shot.png" });
    expect(fakeBackend.calls.map((c) => c.cmd)).toEqual(["pick_save_path", "write_binary_file"]);
    expect(fakeBackend.lastCall("write_binary_file")?.args).toEqual({
      path: "/out/shot.png",
      bytes: [137, 80, 78, 71],
    });
    expect(click).not.toHaveBeenCalled();
    click.mockRestore();
  });

  it("saves generated text content (frame CSV/JSON) through write_text_file", async () => {
    fakeBackend.on("pick_save_path", () => "/out/frames.csv");
    fakeBackend.on("write_text_file", () => null);
    await expect(
      saveGeneratedFile({ defaultName: "frames.csv", kind: "csv", mime: "text/csv", data: "a,b\n" })
    ).resolves.toEqual({ status: "saved", path: "/out/frames.csv" });
    expect(fakeBackend.lastCall("write_text_file")?.args).toEqual({
      path: "/out/frames.csv",
      contents: "a,b\n",
    });
  });

  it("writes nothing when the user cancels the save dialog", async () => {
    fakeBackend.on("pick_save_path", () => null);
    await expect(
      saveGeneratedFile({ defaultName: "x.json", kind: "json", mime: "application/json", data: "{}" })
    ).resolves.toEqual({ status: "cancelled" });
    expect(fakeBackend.calls.map((c) => c.cmd)).toEqual(["pick_save_path"]);
  });

  it("passes bytes as a plain array and surfaces the backend's path refusal", async () => {
    fakeBackend.on("write_binary_file", () => {
      throw new Error("PATH_NOT_ALLOWED: /etc/passwd was not chosen in a file dialog");
    });
    const err = await writeBinaryFile("/etc/passwd", new Uint8Array([1, 2])).catch((e) => e);
    expect(isPathNotAllowedError(err)).toBe(true);
    expect(isPathNotAllowedError(new Error("disk full"))).toBe(false);
    expect(isPathNotAllowedError("PATH_NOT_ALLOWED: x")).toBe(true);

    fakeBackend.on("read_text_file", () => {
      throw "PATH_NOT_ALLOWED: nope";
    });
    await expect(readTextFile("/etc/hosts")).rejects.toSatisfy(isPathNotAllowedError);
  });
});

describe("browser preview fallback (no Tauri runtime)", () => {
  it("never touches the bridge", async () => {
    setTauriRuntime(false);
    await closeSession("tab-1");
    await expect(pickOpenSrPath()).resolves.toBeNull();
    await expect(pickSavePath("x.sr", "sr")).resolves.toBeNull();
    const unlisten = await onJsFileChanged(() => {});
    unlisten();
    expect(fakeBackend.calls).toEqual([]);
  });
});
