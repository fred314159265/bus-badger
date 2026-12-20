import type { ThemeMode } from "../types/studio";

/** Dark-theme palette hexes that are too light on white, mapped to AA-friendly light-theme inks. */
const LIGHT_THEME_SIGNAL_COLORS: Record<string, string> = {
  "#fbbf24": "#92400e",
  "#34d399": "#047857",
  "#38bdf8": "#0369a1",
  "#60a5fa": "#1d4ed8",
  "#818cf8": "#4f46e5",
  "#2dd4bf": "#0f766e",
  "#10b981": "#047857",
  "#f06565": "#b91c1c",
  "#a78bfa": "#6d28d9",
  "#c084fc": "#7e22ce",
  "#93c5fd": "#1e40af",
  "#67e8f9": "#0e7490",
  "#0ea5e9": "#0369a1",
  "#f472b6": "#be185d",
  "#4ade80": "#166534",
  "#22d3ee": "#0e7490",
  "#fb923c": "#9a3412",
  "#f59e0b": "#92400e",
  "#6366f1": "#4338ca",
};

export function resolveSignalColorForTheme(hex: string, theme: ThemeMode): string {
  if (theme !== "light") return hex;
  return LIGHT_THEME_SIGNAL_COLORS[hex.toLowerCase()] ?? hex;
}
