import type { AnalyzerInstance, BusGroup, CaptureTab, ChannelConfig } from "../../types/studio";
import { VALUE_HEIGHT, canLayout, type CanLayout } from "./canLayout";

export type RenderRow =
  | { kind: "group"; group: BusGroup; height: number; y: number }
  | { kind: "channel"; channel: ChannelConfig; groupColor: string | null; height: number; y: number }
  | {
      kind: "decoder";
      analyzer: AnalyzerInstance;
      rowIndex: number;
      can?: CanLayout;
      bitHeight?: number;
      label: string;
      groupColor: string | null;
      height: number;
      y: number;
    };

export type ChannelRow = Extract<RenderRow, { kind: "channel" }>;
export type DecoderRow = Extract<RenderRow, { kind: "decoder" }>;

export const isChannelRow = (row: RenderRow): row is ChannelRow => row.kind === "channel";

function decoderLabels(a: AnalyzerInstance) {
  if (a.decoderId === "spi") {
    const wires = [a.channels.mosi !== undefined && "MOSI", a.channels.miso !== undefined && "MISO"].filter(Boolean);
    const rows = [a.name + " " + wires.join("/")];
    if (a.channels.cs !== undefined) rows.push(a.name + " Transactions");
    return rows;
  }
  if (a.decoderId === "i2c" && a.options.transactions) return [a.name, a.name + " Transactions"];
  if (a.decoderId === "uart" && a.channels.tx !== undefined) return [a.name + " RX", a.name + " TX"];
  return a.rowLabels.length > 0 ? a.rowLabels : [a.name];
}

const GROUP_ROW_HEIGHT = 22;

function mapAnalyzerToGroup(analyzer: AnalyzerInstance, channels: ChannelConfig[]): string | null {
  const mappedIndices = Object.values(analyzer.channels);
  for (const chIdx of mappedIndices) {
    const ch = channels[chIdx];
    if (ch?.groupId) return ch.groupId;
  }
  if (analyzer.decoderId.includes("uart")) return "grp-uart";
  if (analyzer.decoderId.includes("spi") || analyzer.decoderId.includes("w25q")) return "grp-spi";
  if (analyzer.decoderId.includes("i2c") || analyzer.decoderId.includes("tmp102")) return "grp-i2c";
  return null;
}

/** Rows from top to bottom: bus groups, their wires, and the decoders stacked below them. */
export function buildRows(
  tab: Pick<CaptureTab, "channels" | "groups" | "analyzers">,
  channelFilter: string,
  compactRows: boolean
): RenderRow[] {
  const chRowH = compactRows ? 26 : 38;
  const decRowH = compactRows ? 21 : 25;
  const out: RenderRow[] = [];
  const q = channelFilter.trim().toLowerCase();
  let y = 0;

  const enabledAnalyzers = tab.analyzers.filter((a) => a.enabled);
  const analyzersByGroup = new Map<string, AnalyzerInstance[]>();
  const ungroupedAnalyzers: AnalyzerInstance[] = [];

  for (const a of enabledAnalyzers) {
    let gid = mapAnalyzerToGroup(a, tab.channels);
    if (!gid && a.parentId) {
      const parent = tab.analyzers.find((p) => p.id === a.parentId);
      if (parent) gid = mapAnalyzerToGroup(parent, tab.channels);
    }
    if (gid && tab.groups.some((g) => g.id === gid)) {
      const list = analyzersByGroup.get(gid) ?? [];
      list.push(a);
      analyzersByGroup.set(gid, list);
    } else {
      ungroupedAnalyzers.push(a);
    }
  }

  const pushDecoderSubRows = (list: AnalyzerInstance[], groupColor: string | null) => {
    // Order LL decoders first, then their child HLAs directly underneath
    const ll = list.filter((a) => a.kind !== "js_hla");
    const hlas = list.filter((a) => a.kind === "js_hla");
    const ordered: AnalyzerInstance[] = [];
    for (const a of ll) {
      ordered.push(a);
      for (const h of hlas) {
        if (h.parentId === a.id) ordered.push(h);
      }
    }
    for (const h of hlas) {
      if (!ordered.includes(h)) ordered.push(h);
    }

    for (const a of ordered) {
      const uart = a.decoderId === "uart";
      const labels = decoderLabels(a);
      const can = a.decoderId === "can" ? canLayout(a) : undefined;
      labels.forEach((lbl, rIdx) => {
        const clocked = rIdx === 0 && ["i2c", "spi", "swd", "onewire"].includes(a.decoderId);
        const bitHeight = (uart || clocked) && a.options.detail === "bits" ? VALUE_HEIGHT : can?.bitHeight ?? 0;
        const height = decRowH + bitHeight + (can?.statusHeight ?? 0);
        out.push({
          kind: "decoder",
          analyzer: a,
          can,
          bitHeight,
          rowIndex: rIdx,
          label: lbl,
          groupColor,
          height,
          y,
        });
        y += height;
      });
    }
  };

  const groupedChannelSet = new Set<number>();

  for (const grp of tab.groups) {
    const grpChannels = tab.channels.filter((c) => {
      if (c.groupId !== grp.id || !c.visible) return false;
      if (q && !c.name.toLowerCase().includes(q) && !`d${c.index}`.includes(q)) return false;
      return true;
    });
    const grpAnalyzers = analyzersByGroup.get(grp.id) ?? [];
    const matchingAnalyzers = q
      ? grpAnalyzers.filter(
          (a) =>
            a.name.toLowerCase().includes(q) ||
            a.decoderId.toLowerCase().includes(q) ||
            decoderLabels(a).some((lbl) => lbl.toLowerCase().includes(q))
        )
      : grpAnalyzers;
    if (!q) {
      // Keep group header + decoder lanes even when all its raw wires are hidden.
      if (grpChannels.length === 0 && grpAnalyzers.length === 0) continue;
    } else if (grpChannels.length === 0 && matchingAnalyzers.length === 0) {
      continue;
    }

    out.push({ kind: "group", group: grp, height: GROUP_ROW_HEIGHT, y });
    y += GROUP_ROW_HEIGHT;

    grpChannels.forEach((c) => groupedChannelSet.add(c.index));

    if (!grp.collapsed) {
      for (const ch of grpChannels) {
        out.push({ kind: "channel", channel: ch, groupColor: grp.color, height: chRowH, y });
        y += chRowH;
      }
      pushDecoderSubRows(q ? matchingAnalyzers : grpAnalyzers, grp.color);
    }
  }

  // Any remaining visible ungrouped channels
  const ungroupedChs = tab.channels.filter((c) => {
    if (groupedChannelSet.has(c.index) || !c.visible) return false;
    if (q && !c.name.toLowerCase().includes(q) && !`d${c.index}`.includes(q)) return false;
    return true;
  });
  for (const ch of ungroupedChs) {
    out.push({ kind: "channel", channel: ch, groupColor: null, height: chRowH, y });
    y += chRowH;
  }

  pushDecoderSubRows(ungroupedAnalyzers, null);
  return out;
}
