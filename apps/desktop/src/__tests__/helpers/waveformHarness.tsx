import { act, fireEvent, render } from "@testing-library/react";
import { createRef, type ComponentType } from "react";
import type { WaveformViewport } from "../../components/WaveformViewport";
import type { CaptureTab, DecodedFrame } from "../../types/studio";
import { fakeBackend, setTauriRuntime } from "./fakeTauri";
import { makeChannel, makeNative, makeScript, makeTab } from "./fixtures";

/**
 * Renders the waveform on a canvas that writes down everything drawn on it, so tests can
 * compare drawings without pixels, and drives it with a pointer.
 */

type ViewportProps = Parameters<typeof WaveformViewport>[0];
export type ViewportComponent = ComponentType<ViewportProps>;

export const CANVAS_WIDTH = 480;

const round = (v: unknown): unknown =>
  typeof v === "number" ? Math.round(v * 1000) / 1000 : Array.isArray(v) ? v.map(round) : v;

/** Drawing calls by canvas, since the last redraw of that canvas began. */
const drawings = new WeakMap<HTMLCanvasElement, string[]>();

export function installRecordingCanvas(): void {
  const contexts = new WeakMap<HTMLCanvasElement, object>();
  HTMLCanvasElement.prototype.getContext = function (this: HTMLCanvasElement) {
    drawings.set(this, []);
    const known = contexts.get(this);
    if (known) return known;
    const log = (line: string) => drawings.get(this)?.push(line);
    const state: Record<string, unknown> = {};
    const context = new Proxy(state, {
      get: (_, name: string) => {
        if (name === "measureText") return (text: string) => ({ width: text.length * 6 });
        if (name in state) return state[name];
        return (...args: unknown[]) => log(`${name}(${args.map((a) => JSON.stringify(round(a))).join(",")})`);
      },
      set: (_, name: string, value) => {
        state[name] = value;
        log(`${name}=${JSON.stringify(round(value))}`);
        return true;
      },
    });
    contexts.set(this, context);
    return context;
  } as unknown as typeof HTMLCanvasElement.prototype.getContext;
  HTMLElement.prototype.getBoundingClientRect = () => new DOMRect(0, 0, CANVAS_WIDTH, 300);
}

/** Raw canvas calls for checking geometry independently of the drawing checksum. */
export function drawingCallsOf(canvas: HTMLCanvasElement): readonly string[] {
  return drawings.get(canvas) ?? [];
}

/** What `canvas` shows: its text in full, and a checksum of what is drawn in between. */
export function drawingOf(canvas: HTMLCanvasElement): string {
  const out: string[] = [];
  let run: string[] = [];
  const endRun = () => {
    if (run.length > 0) out.push(`${run.length} calls, checksum ${checksum(run.join())}`);
    run = [];
  };
  for (const line of drawingCallsOf(canvas)) {
    if (line.startsWith("fillText(")) {
      endRun();
      out.push(line);
    } else {
      run.push(line);
    }
  }
  endRun();
  return out.join("\n");
}

/** FNV-1a. */
function checksum(text: string): string {
  let hash = 0x811c9dc5;
  for (let i = 0; i < text.length; i++) hash = Math.imul(hash ^ text.charCodeAt(i), 0x01000193);
  return (hash >>> 0).toString(16);
}

/** Backend waveforms with every shape a bin can have, the same for every request. */
export function installWaveformBackend(): void {
  setTauriRuntime(true);
  fakeBackend.on("query_waveform_bins_batch", ({ channels, numBins }) => {
    // Per bin: min, max, first, last, edge count.
    const shapes = [
      [0, 0, 0, 0, 0],
      [0, 0, 0, 0, 0],
      [0, 1, 0, 1, 1],
      [1, 1, 1, 1, 0],
      [1, 1, 1, 1, 0],
      [0, 1, 1, 0, 1],
      [0, 1, 0, 0, 2],
      [0, 1, 0, 1, 9],
      [0, 1, 1, 1, 400],
      [0, 1, 1, 0, 3],
    ];
    // The layout `pack_bins_batch` writes.
    const bytes = new Uint8Array(4 + channels.length * (8 + numBins * 4));
    const view = new DataView(bytes.buffer);
    view.setUint32(0, channels.length, true);
    let at = 4;
    for (const channel of channels as number[]) {
      view.setUint32(at, channel, true);
      view.setUint32(at + 4, numBins, true);
      at += 8;
      for (let bin = 0; bin < numBins; bin++, at += 4) {
        const [min, max, first, last, edges] = shapes[(bin + channel * 3) % shapes.length];
        view.setUint8(at, min | (max << 1) | (first << 2) | (last << 3) | (edges ? 16 : 0));
        view.setUint16(at + 1, edges, true);
      }
    }
    return bytes.buffer;
  });
  fakeBackend.on("query_channel_activity", ({ channels }) =>
    (channels as number[]).map((channel) => ({
      channel,
      first_visible_edge: channel === 0 ? 1_300 : null,
      last_visible_edge: channel === 0 ? 1_900 : null,
      prev_offscreen_edge: 200,
      next_offscreen_edge: 9_000,
    }))
  );
  fakeBackend.on("inspect_pulse_at", ({ channel, sample }) => ({
    channel,
    channel_name: `D${channel}`,
    level: sample % 2 === 0 ? 1 : 0,
    start_sample: sample - 100,
    end_sample: sample + 300,
    width_samples: 400,
    width_us: 400,
    period_us: 800,
    freq_hz: 1250,
    duty_percent: 50,
    bounded: true,
  }));
  fakeBackend.on("find_nearest_edge", ({ channels, sample }) => ({
    channel: channels[0],
    sample: Math.round(sample) + 3,
    level: 1,
  }));
}

function frame(
  analyzerId: string,
  id: string,
  startSample: number,
  endSample: number,
  label: string,
  extra: Partial<DecodedFrame> = {}
): DecodedFrame {
  return {
    id: `${analyzerId}-${id}`,
    analyzerId,
    protocol: "I2C",
    layer: "ll",
    startSample,
    endSample,
    frameType: "data",
    label,
    row: 0,
    severity: "normal",
    fields: {},
    ...extra,
  };
}

/** A tab that shows something of everything the waveform can draw. */
export function busyTab(overrides: Partial<CaptureTab> = {}): CaptureTab {
  const i2cFrames = [
    frame("i2c", "s", 1_050, 1_050, "S", { frameType: "start" }),
    frame("i2c", "addr", 1_060, 1_260, "0x48 W ACK", { frameType: "address" }),
    frame("i2c", "d0", 1_270, 1_470, "0x41", { fields: { value: 0x41, ack: true } }),
    frame("i2c", "sr", 1_480, 1_480, "Sr", { frameType: "repeated_start" }),
    frame("i2c", "d1", 1_490, 1_690, "0x0D", { fields: { value: 0x0d, ack: false } }),
    frame("i2c", "bad", 1_700, 1_760, "cut short", { severity: "error", frameType: "error" }),
    frame("i2c", "warn", 1_770, 1_772, "?", { severity: "warning", frameType: "note" }),
    frame("i2c", "tiny", 1_780, 1_781, "x"),
    frame("i2c", "p", 1_800, 1_800, "P", { frameType: "stop" }),
  ];
  const glitch = (id: string, channel: number, start: number, end: number) => ({
    id,
    channel,
    channelName: `D${channel}`,
    startSample: start,
    endSample: end,
    widthSamples: end - start,
    widthUs: end - start,
    level: 1 as const,
  });
  return makeTab({
    triggerSample: 1_200,
    recordedSampleCount: 10_000,
    viewport: { startSample: 1_000, endSample: 2_000 },
    cursorA: { sample: 1_300, snappedChannel: 0, snappedEdge: "R" },
    cursorB: { sample: 1_600 },
    channels: [
      makeChannel(0, { name: "SCL", groupId: "bus" }),
      makeChannel(1, { name: "SDA", groupId: "bus", color: "#f472b6" }),
      makeChannel(2, { name: "IRQ", color: "#fbbf24" }),
      makeChannel(3, { name: "Hidden", visible: false }),
    ],
    groups: [{ id: "bus", name: "Sensor bus", color: "#34d399", collapsed: false }],
    analyzers: [
      makeNative("i2c", "i2c", { frames: i2cFrames, rowLabels: ["I2C0"] }),
      makeScript("temp", "js_hla", "i2c", {
        frames: [frame("temp", "t", 1_060, 1_690, "TMP102: 25.0 °C and rising", { frameType: "temp" })],
      }),
    ],
    glitches: [
      glitch("g1", 2, 1_100, 1_101),
      glitch("g2", 2, 1_110, 1_112),
      glitch("g3", 2, 1_700, 1_703),
    ],
    markers: [
      { id: "m1", label: "M1", sample: 1_400, color: "#0ea5e9" },
      { id: "m2", label: "Reset", sample: 1_900, color: "#10b981" },
    ],
    ...overrides,
  });
}

/** Every drawing situation worth telling apart. */
export const SCENARIOS: Record<string, Partial<ViewportProps>> = {
  "dark theme": {},
  "light theme, compact rows": { theme: "light", compactRows: true },
  "selected frame and focused glitch": { selectedFrameId: "i2c-d0", activeGlitchId: "g2" },
  "selected point event": { selectedFrameId: "i2c-sr" },
  "zoomed in to samples": {
    tab: busyTab({ viewport: { startSample: 1_100, endSample: 1_140 } }),
  },
  "zoomed in without sample dots": {
    tab: busyTab({ viewport: { startSample: 1_100, endSample: 1_140 } }),
    showSampleDots: false,
  },
  "zoomed out": { tab: busyTab({ viewport: { startSample: 0, endSample: 10_000 } }) },
  "cursors close together": {
    tab: busyTab({ cursorA: { sample: 1_300 }, cursorB: { sample: 1_310 } }),
  },
  "nothing but the signal": {
    tab: busyTab({
      cursorsEnabled: false,
      triggerSample: null,
      markers: [],
      glitches: [],
      analyzers: [],
      groups: [],
    }),
  },
  "collapsed group": {
    tab: busyTab({
      groups: [{ id: "bus", name: "Sensor bus", color: "#34d399", collapsed: true }],
    }),
  },
  "filtered by name": { channelFilter: "sda" },
  "everything filtered out": { channelFilter: "nothing" },
  "no capture yet": { tab: busyTab({ recordedSampleCount: 0 }) },
};

const CALLBACKS = [
  "onGutterWidthChange",
  "onViewportChange",
  "onMoveCursor",
  "onAddMarkerAtSample",
  "onRemoveMarker",
  "onMoveMarker",
  "onToggleGroupCollapsed",
  "onRenameChannel",
  "onCycleChannelColor",
  "onCycleChannelTrigger",
  "onCycleAnalyzerRadix",
  "onSelectFrame",
  "onSelectGlitch",
  "onZoomToCursors",
  "onAddMarkerAtCursorA",
  "onKeyboardAction",
  "onJumpToSample",
  "onEditJsAnalyzer",
] as const;

/** Mount the waveform. `events` collects every callback as `[name, ...arguments]`. */
export async function mountViewport(
  Component: ViewportComponent,
  props: Partial<ViewportProps> = {}
) {
  const events: unknown[][] = [];
  const callbacks = Object.fromEntries(
    CALLBACKS.map((name) => [
      name,
      (...args: unknown[]) => void events.push([name, ...args.map((a) => idOf(a))]),
    ])
  ) as unknown as ViewportProps;
  const all: ViewportProps = {
    ...callbacks,
    tab: busyTab(),
    theme: "dark",
    gutterWidth: 216,
    compactRows: false,
    channelFilter: "",
    selectedFrameId: null,
    activeGlitchId: null,
    canvasRef: createRef<HTMLCanvasElement>(),
    ...props,
  };
  const view = render(<Component {...all} />);
  await act(async () => {});
  await act(async () => {});
  const [ruler, waveform] = [...view.container.querySelectorAll("canvas")];
  const update = async (next: Partial<ViewportProps>) => {
    view.rerender(<Component {...Object.assign(all, next)} />);
    await act(async () => {});
    await act(async () => {});
  };
  return { ...view, events, ruler, waveform, update };
}

const idOf = (value: unknown): unknown =>
  typeof value === "object" && value !== null && "id" in value ? value.id : round(value);

export const at = (x: number, y: number, extra: object = {}) => ({
  clientX: x,
  clientY: y,
  button: 0,
  ...extra,
});

export async function drag(
  target: Element,
  from: [number, number],
  to: [number, number],
  extra: object = {}
): Promise<void> {
  fireEvent.mouseDown(target, at(...from, extra));
  fireEvent.mouseMove(window, at(...to, extra));
  await act(async () => {});
  fireEvent.mouseUp(window, at(...to, extra));
  await act(async () => {});
}
