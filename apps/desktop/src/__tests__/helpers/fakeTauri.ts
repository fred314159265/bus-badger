/**
 * A stand-in for the Tauri bridge so tests can drive the desktop (`isTauriRuntime()`)
 * code paths: `invoke` calls are recorded and answered from a command table, and
 * backend events can be emitted by hand.
 *
 * Wire it up at the top of a test file:
 *
 *   vi.mock("@tauri-apps/api/core", async () => (await import("./helpers/fakeTauri")).coreModule);
 *   vi.mock("@tauri-apps/api/event", async () => (await import("./helpers/fakeTauri")).eventModule);
 *   vi.mock("@tauri-apps/api/webview", async () => (await import("./helpers/fakeTauri")).webviewModule);
 */

export type InvokeArgs = Record<string, unknown> | undefined;
export type CommandHandler = (args: Record<string, any>) => unknown;

export interface RecordedCall {
  cmd: string;
  args: Record<string, any>;
}

type Listener = (event: { payload: unknown }) => void;

export interface FakeChannelSummary {
  index: number;
  name: string;
  initial_level: 0 | 1;
  final_level: 0 | 1;
  edge_count: number;
  stuck_level: 0 | 1 | null;
}

export function fakeChannels(count: number, edgeCount = 12): FakeChannelSummary[] {
  return Array.from({ length: count }, (_, index) => ({
    index,
    name: `D${index}`,
    initial_level: 0,
    final_level: 1,
    edge_count: edgeCount,
    stuck_level: null,
  }));
}

export const DEMO_DEVICE = {
  id: "demo:default",
  driver_id: "demo",
  vendor: "Bus Badger",
  model: "Demo Simulator",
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
    triggers: { hardware_triggers: false, max_stages: 0, supports_pre_trigger_ratio: false },
  },
};

/** Answers every command the app issues on its own with an idle, empty backend. */
function defaultHandlers(): Map<string, CommandHandler> {
  const h = new Map<string, CommandHandler>();
  h.set("list_devices", () => [DEMO_DEVICE]);
  h.set("get_host_memory_info", () => ({
    total_bytes: 16e9,
    available_bytes: 8e9,
    recommended_budget_bytes: 2e9,
    available_disk_bytes: 100e9,
    recommended_disk_budget_bytes: 10e9,
  }));
  h.set("get_recent_mcp_activity", () => []);
  h.set("get_mcp_allow_live_capture", () => false);
  h.set("get_telemetry_status", () => ({
    decision: "disabled",
    effective_enabled: false,
    endpoint_configured: false,
    env_disabled: false,
    env_disabled_reason: null,
    events_sent_this_session: 0,
    events_dropped_rate_limit: 0,
  }));
  h.set("list_pending_crash_reports", () => []);
  h.set("list_recoverable_captures", () => []);
  h.set("back_up_capture", () => null);
  h.set("delete_capture_backup", () => null);
  h.set("get_desktop_log_path", () => null);
  h.set("get_fx2_firmware_status", () => ({
    install_dir: null,
    release_version: "test",
    release_url: "",
    release_sha256: "",
    license: "",
    all_installed: true,
    profiles: [],
  }));
  h.set("find_glitches", () => []);
  h.set("query_edges", () => []);
  h.set("query_channel_activity", () => []);
  h.set("query_waveform_bins", () => []);
  h.set("query_waveform_bins_batch", () => new ArrayBuffer(4));
  h.set("find_nearest_edge", () => null);
  h.set("inspect_pulse_at", () => null);
  h.set("close_session", () => true);
  h.set("stop_capture", () => true);
  h.set("unwatch_js_file", () => null);
  h.set("watch_js_file", (a) => a.path);
  h.set("log_frontend_event", () => null);
  h.set("run_native_decoder", () => ({ frames: [], elapsed_ms: 0.5 }));
  h.set("cancel_decode", () => 0);
  h.set("run_script_decoder", () => ({
    ok: true,
    frames: [],
    logs: [],
    elapsed_ms: 0.5,
    diagnostic: null,
  }));
  return h;
}

export class FakeBackend {
  calls: RecordedCall[] = [];
  /** Commands that were invoked without a handler (answered with `null`). */
  unhandled: string[] = [];
  private handlers = defaultHandlers();
  private listeners = new Map<string, Set<Listener>>();

  reset(): void {
    this.calls = [];
    this.unhandled = [];
    this.handlers = defaultHandlers();
    this.listeners.clear();
  }

  on(cmd: string, handler: CommandHandler): void {
    this.handlers.set(cmd, handler);
  }

  async invoke(cmd: string, args?: InvokeArgs): Promise<unknown> {
    const recorded = { cmd, args: (args ?? {}) as Record<string, any> };
    this.calls.push(recorded);
    const handler = this.handlers.get(cmd);
    if (!handler) {
      this.unhandled.push(cmd);
      return null;
    }
    return handler(recorded.args);
  }

  callsTo(cmd: string): RecordedCall[] {
    return this.calls.filter((c) => c.cmd === cmd);
  }

  lastCall(cmd: string): RecordedCall | undefined {
    const all = this.callsTo(cmd);
    return all[all.length - 1];
  }

  listen(event: string, listener: Listener): () => void {
    let set = this.listeners.get(event);
    if (!set) {
      set = new Set();
      this.listeners.set(event, set);
    }
    set.add(listener);
    return () => {
      set.delete(listener);
    };
  }

  listenerCount(event: string): number {
    return this.listeners.get(event)?.size ?? 0;
  }

  emit(event: string, payload: unknown): void {
    for (const listener of [...(this.listeners.get(event) ?? [])]) listener({ payload });
  }
}

export const fakeBackend = new FakeBackend();

/** Make `isTauriRuntime()` true (or false again) for the current jsdom window. */
export function setTauriRuntime(enabled: boolean): void {
  const w = window as unknown as Record<string, unknown>;
  if (enabled) w.__TAURI_INTERNALS__ = {};
  else delete w.__TAURI_INTERNALS__;
}

export const coreModule = {
  invoke: (cmd: string, args?: InvokeArgs) => fakeBackend.invoke(cmd, args),
};

export const eventModule = {
  listen: async (event: string, listener: Listener) => fakeBackend.listen(event, listener),
};

export const webviewModule = {
  getCurrentWebview: () => ({
    onDragDropEvent: async (listener: Listener) => fakeBackend.listen("tauri://drag-drop", listener),
  }),
};
