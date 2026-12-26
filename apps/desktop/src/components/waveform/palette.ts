/** The CSS theme colors the canvases use. Forces a style recalculation: read once per theme. */
export function readPalette() {
  const cs = getComputedStyle(document.documentElement);
  return {
    bgCanvas: cs.getPropertyValue("--bg-canvas").trim() || "#141416",
    bgSurface: cs.getPropertyValue("--bg-surface").trim() || "#1b1b1e",
    bgPanel: cs.getPropertyValue("--bg-panel").trim() || "#222226",
    rowDiv: cs.getPropertyValue("--row-divider").trim() || "rgba(255,255,255,0.065)",
    gridCol: cs.getPropertyValue("--grid-line").trim() || "rgba(255,255,255,0.055)",
    tickCol: cs.getPropertyValue("--border-strong").trim() || "#4c4c56",
    textPrimary: cs.getPropertyValue("--text-primary").trim() || "#e8e8ec",
    textMuted: cs.getPropertyValue("--text-muted").trim() || "#767680",
    accent: cs.getPropertyValue("--accent").trim() || "#14b8a6",
    accentSoft: cs.getPropertyValue("--accent-soft").trim() || "rgba(20,184,166,0.12)",
    trigCol: cs.getPropertyValue("--trigger-line").trim() || "#e5a00d",
    curACol: cs.getPropertyValue("--cursor-a").trim() || "#38bdf8",
    curBCol: cs.getPropertyValue("--cursor-b").trim() || "#f472b6",
    errCol: cs.getPropertyValue("--status-err-strong").trim() || "#dc4a4a",
    warnCol: cs.getPropertyValue("--status-warn").trim() || "#e5a00d",
    pillBg: cs.getPropertyValue("--decoder-pill-bg").trim() || "#232328",
    pillBorder: cs.getPropertyValue("--decoder-pill-border").trim() || "#484852",
    hlaBg: cs.getPropertyValue("--decoder-hla-bg").trim() || "#1e2324",
  };
}

export type WaveformPalette = ReturnType<typeof readPalette>;
