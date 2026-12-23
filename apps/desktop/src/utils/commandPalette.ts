import {
  formatTimeUs,
  type CaptureTab,
  type DecodedFrame,
  type GlitchPulse,
} from "../types/studio";

export type PaletteSection = "Actions" | "Tabs" | "Markers" | "Glitches" | "Frames";

export const PALETTE_SECTION_ORDER: PaletteSection[] = [
  "Actions",
  "Tabs",
  "Markers",
  "Glitches",
  "Frames",
];

export interface PaletteItem {
  id: string;
  section: PaletteSection;
  label: string;
  /** Secondary text shown after the label (time, channel, file…). Searchable. */
  detail?: string;
  /** Keyboard shortcut shown on the right. Not searchable. */
  hint?: string;
  /** Extra words that should find this item. */
  keywords?: string;
  run: () => void;
}

/** Decoded frames are searched on demand — a capture can hold hundreds of thousands. */
export interface PaletteFrameSource {
  frames: readonly DecodedFrame[];
  analyzerName: string;
}

export interface PaletteFrameContext {
  sources: readonly PaletteFrameSource[];
  sampleRate: number;
  triggerSample: number | null;
  onSelect: (frame: DecodedFrame) => void;
}

export interface PaletteSearchOptions {
  /** Maximum results per section. */
  perSection?: number;
  /** Maximum frame results (frames are only searched when a query is typed). */
  maxFrames?: number;
}

function tokenize(query: string): string[] {
  return query.toLowerCase().split(/\s+/).filter(Boolean);
}

function matchesAll(haystack: string, tokens: readonly string[]): boolean {
  for (const token of tokens) {
    if (!haystack.includes(token)) return false;
  }
  return true;
}

/** Lower is better: label prefix, then label substring, then a match elsewhere. */
function rank(item: PaletteItem, tokens: readonly string[]): number {
  if (tokens.length === 0) return 0;
  const label = item.label.toLowerCase();
  if (label.startsWith(tokens[0])) return 0;
  if (matchesAll(label, tokens)) return 1;
  return 2;
}

/**
 * Filter palette entries by a free-text query. Every word of the query must appear
 * in the entry (label, detail, section name or keywords), in any order. Results keep
 * the section order and, within a section, put label matches first.
 */
export function searchPalette(
  items: readonly PaletteItem[],
  frames: PaletteFrameContext | null,
  query: string,
  options: PaletteSearchOptions = {}
): PaletteItem[] {
  const perSection = options.perSection ?? 12;
  const maxFrames = options.maxFrames ?? 30;
  const tokens = tokenize(query);

  const bySection = new Map<PaletteSection, { item: PaletteItem; rank: number; order: number }[]>();
  items.forEach((item, order) => {
    const haystack =
      `${item.label} ${item.detail ?? ""} ${item.section} ${item.keywords ?? ""}`.toLowerCase();
    if (!matchesAll(haystack, tokens)) return;
    let bucket = bySection.get(item.section);
    if (!bucket) {
      bucket = [];
      bySection.set(item.section, bucket);
    }
    bucket.push({ item, rank: rank(item, tokens), order });
  });

  const out: PaletteItem[] = [];
  for (const section of PALETTE_SECTION_ORDER) {
    if (section === "Frames") {
      if (frames && tokens.length > 0) out.push(...searchFrames(frames, tokens, maxFrames));
      continue;
    }
    const bucket = bySection.get(section);
    if (!bucket) continue;
    bucket.sort((a, b) => a.rank - b.rank || a.order - b.order);
    for (const entry of bucket.slice(0, perSection)) out.push(entry.item);
  }
  return out;
}

function searchFrames(
  ctx: PaletteFrameContext,
  tokens: readonly string[],
  limit: number
): PaletteItem[] {
  const out: PaletteItem[] = [];
  for (const source of ctx.sources) {
    const analyzer = source.analyzerName.toLowerCase();
    for (const frame of source.frames) {
      const haystack =
        `${frame.label} ${frame.frameType} ${frame.protocol} ${analyzer} frames`.toLowerCase();
      if (!matchesAll(haystack, tokens)) continue;
      out.push({
        id: `frame:${frame.id}`,
        section: "Frames",
        label: frame.label || frame.frameType,
        detail: `${source.analyzerName} · ${frame.frameType} · ${formatTimeUs(
          frame.startSample,
          ctx.sampleRate,
          ctx.triggerSample
        )}`,
        run: () => ctx.onSelect(frame),
      });
      if (out.length >= limit) return out;
    }
  }
  return out;
}

export type PaletteDecoderKind =
  | "uart"
  | "spi"
  | "i2c"
  | "can"
  | "onewire"
  | "i2s"
  | "swd"
  | "js_hla"
  | "js_protocol";

const DECODER_LABELS: [PaletteDecoderKind, string][] = [
  ["i2c", "I2C"],
  ["spi", "SPI"],
  ["uart", "UART"],
  ["can", "CAN / CAN FD"],
  ["onewire", "1-Wire"],
  ["i2s", "I2S"],
  ["swd", "SWD"],
  ["js_hla", "JS high-level analyzer"],
  ["js_protocol", "JS protocol decoder"],
];

/** Everything the palette can do; the app supplies the implementations. */
export interface PaletteActions {
  openFile: () => void;
  save: () => void;
  startCapture: () => void;
  stopCapture: () => void;
  newLive: () => void;
  openDemo: () => void;
  openExport: () => void;
  addDecoder: (kind: PaletteDecoderKind) => void;
  toggleTheme: () => void;
  zoomToFit: () => void;
  addMarker: () => void;
  openTriggerMatrix: () => void;
  toggleWorkbench: () => void;
  closeTab: (tabId: string) => void;
  selectTab: (tabId: string) => void;
  jumpToSample: (sample: number) => void;
  selectGlitch: (glitch: GlitchPulse) => void;
}

export interface PaletteContext {
  tabs: readonly CaptureTab[];
  activeTab: CaptureTab | null;
  isCapturing: boolean;
  theme: "dark" | "light";
  /** Shortcut prefix shown in hints: "⌘" on macOS, "Ctrl+" elsewhere. */
  mod: string;
  /** Looked up when an entry runs, so entries never hold stale handlers. */
  actions: () => PaletteActions;
}

/**
 * Actions and jump targets for the current workspace. Entries that cannot work right
 * now (save with nothing open, capture on a file tab…) are left out rather than shown
 * disabled.
 */
export function buildPaletteItems(ctx: PaletteContext): PaletteItem[] {
  const { tabs, activeTab, isCapturing, mod } = ctx;
  const act = ctx.actions;
  const items: PaletteItem[] = [];
  const action = (
    id: string,
    label: string,
    run: (a: PaletteActions) => void,
    extra: { hint?: string; keywords?: string } = {}
  ) => {
    items.push({ id: `action:${id}`, section: "Actions", label, run: () => run(act()), ...extra });
  };

  action("open", "Open .sr capture…", (a) => a.openFile(), {
    hint: `${mod}O`,
    keywords: "file load",
  });
  if (activeTab) {
    action("save", "Save capture as .sr", (a) => a.save(), {
      hint: `${mod}S`,
      keywords: "write session",
    });
    if (activeTab.kind !== "file") {
      if (isCapturing) {
        action("stop", "Stop capture", (a) => a.stopCapture(), { hint: "Space" });
      } else {
        action("start", "Start capture", (a) => a.startCapture(), {
          hint: "Space",
          keywords: "run acquire record",
        });
      }
      action("trigger", "Open trigger matrix", (a) => a.openTriggerMatrix(), {
        keywords: "hardware stage condition",
      });
    }
    action("export", "Export…", (a) => a.openExport(), {
      keywords: "png csv vcd json screenshot",
    });
    for (const [kind, label] of DECODER_LABELS) {
      action(`decoder:${kind}`, `Add decoder: ${label}`, (a) => a.addDecoder(kind), {
        keywords: "analyzer protocol hla script",
      });
    }
    action("fit", "Zoom to fit", (a) => a.zoomToFit(), { hint: "F", keywords: "view all" });
    action("marker", "Add marker at cursor A", (a) => a.addMarker(), { hint: "M" });
    if (activeTab.triggerSample !== null) {
      const trigger = activeTab.triggerSample;
      action("goto-trigger", "Jump to trigger", (a) => a.jumpToSample(trigger), { hint: "T" });
    }
    action("workbench", "Toggle bottom workbench", (a) => a.toggleWorkbench(), {
      hint: `${mod}J`,
      keywords: "frames table script editor panel",
    });
    const activeId = activeTab.id;
    action("close-tab", "Close tab", (a) => a.closeTab(activeId));
  }
  action("new-live", "New live hardware capture", (a) => a.newLive(), {
    keywords: "tab device analyzer",
  });
  action("open-demo", "Open demo capture", (a) => a.openDemo(), {
    keywords: "tab simulated example",
  });
  action(
    "theme",
    ctx.theme === "dark" ? "Switch to light theme" : "Switch to dark theme",
    (a) => a.toggleTheme(),
    { keywords: "toggle appearance dark light" }
  );

  tabs.forEach((tab, idx) => {
    items.push({
      id: `tab:${tab.id}`,
      section: "Tabs",
      label: tab.title,
      detail:
        (tab.kind === "file" ? "file" : tab.kind === "live" ? "live" : "demo") +
        (tab.dirty ? " · unsaved" : "") +
        (activeTab && tab.id === activeTab.id ? " · current" : ""),
      hint: idx < 9 ? `${mod}${idx + 1}` : undefined,
      run: () => act().selectTab(tab.id),
    });
  });

  if (activeTab) {
    const rate = activeTab.recordedSampleRate;
    const trig = activeTab.triggerSample;
    for (const marker of activeTab.markers) {
      items.push({
        id: `marker:${marker.id}`,
        section: "Markers",
        label: marker.label,
        detail: formatTimeUs(marker.sample, rate, trig),
        run: () => act().jumpToSample(marker.sample),
      });
    }
    for (const glitch of activeTab.glitches) {
      items.push({
        id: `glitch:${glitch.id}`,
        section: "Glitches",
        label: `${glitch.channelName} glitch`,
        detail: `${glitch.widthUs.toFixed(2)} µs · ${formatTimeUs(glitch.startSample, rate, trig)}`,
        run: () => act().selectGlitch(glitch),
      });
    }
  }
  return items;
}

/** Enabled decoders of the tab as frame sources for {@link searchPalette}. */
export function paletteFrameSources(
  tab: Pick<CaptureTab, "analyzers"> | null
): PaletteFrameSource[] {
  if (!tab) return [];
  return tab.analyzers
    .filter((a) => a.enabled && a.frames.length > 0)
    .map((a) => ({ frames: a.frames, analyzerName: a.name }));
}
