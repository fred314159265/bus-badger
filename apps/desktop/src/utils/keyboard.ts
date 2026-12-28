export function usesAppleKeyNames(): boolean {
  const platform = typeof navigator !== "undefined" ? navigator.platform || navigator.userAgent : "";
  return /mac|iphone|ipad/i.test(platform);
}

/**
 * True when a key event started in something the user types into (form field,
 * contenteditable, the CodeMirror script editor). Global shortcuts must not fire there.
 *
 * The target is `window`/`document` when nothing is focused, so anything that is not an
 * element is treated as "not typing".
 */
export function isTextEntryTarget(target: EventTarget | null): boolean {
  if (typeof HTMLElement === "undefined" || !(target instanceof HTMLElement)) return false;
  return (
    target.tagName === "INPUT" ||
    target.tagName === "TEXTAREA" ||
    target.tagName === "SELECT" ||
    target.isContentEditable ||
    target.closest(".cm-editor") !== null
  );
}

/** Cmd on macOS, Ctrl elsewhere — the app accepts either everywhere. */
export function hasPrimaryModifier(e: { ctrlKey: boolean; metaKey: boolean }): boolean {
  return e.ctrlKey || e.metaKey;
}

/** Keys on which a webview reloads its page: F5 and Ctrl/Cmd+R, with or without Shift. */
export function isReloadKey(e: { key: string; ctrlKey: boolean; metaKey: boolean }): boolean {
  return e.key === "F5" || (hasPrimaryModifier(e) && e.key.toLowerCase() === "r");
}

export interface KeyLike {
  key: string;
  code?: string;
  ctrlKey: boolean;
  metaKey: boolean;
  altKey: boolean;
  shiftKey: boolean;
}

/** What a key press means while the waveform has keyboard focus. */
export type WaveformKeyAction =
  /** Move the view by a fraction of its width (negative = earlier). */
  | { type: "pan"; fraction: number }
  /** Scale the visible span around its centre (< 1 zooms in). */
  | { type: "zoom"; factor: number }
  | { type: "jump"; to: "start" | "end" }
  /** Move a measurement cursor by whole samples. */
  | { type: "nudge"; cursor: "A" | "B"; delta: number };

/**
 * Keyboard navigation for the focused waveform:
 *
 * - Left / Right: pan 10% (Shift: 50%); Page Up / Page Down: pan one screen
 * - Up or + : zoom in; Down or - : zoom out
 * - Home / End: start / end of the capture
 * - , and . : move cursor A one sample; Shift (< and >): cursor B
 *
 * Combinations with Ctrl, Cmd or Alt are left to the global shortcuts.
 */
export function waveformKeyAction(e: KeyLike): WaveformKeyAction | null {
  if (e.ctrlKey || e.metaKey || e.altKey) return null;
  const coarse = e.shiftKey;
  switch (e.key) {
    case "ArrowLeft":
      return { type: "pan", fraction: coarse ? -0.5 : -0.1 };
    case "ArrowRight":
      return { type: "pan", fraction: coarse ? 0.5 : 0.1 };
    case "PageUp":
      return { type: "pan", fraction: -0.9 };
    case "PageDown":
      return { type: "pan", fraction: 0.9 };
    case "ArrowUp":
    case "+":
    case "=":
      return { type: "zoom", factor: 0.5 };
    case "ArrowDown":
    case "-":
    case "_":
      return { type: "zoom", factor: 2 };
    case "Home":
      return { type: "jump", to: "start" };
    case "End":
      return { type: "jump", to: "end" };
    default:
      break;
  }
  // Physical comma/period keys, so Shift works on any layout.
  const isComma = e.code === "Comma" || e.key === "," || e.key === "<";
  const isPeriod = e.code === "Period" || e.key === "." || e.key === ">";
  if (isComma || isPeriod) {
    const cursorB = e.shiftKey || e.key === "<" || e.key === ">";
    return { type: "nudge", cursor: cursorB ? "B" : "A", delta: isComma ? -1 : 1 };
  }
  return null;
}

/** App-wide shortcuts that use the primary modifier (Cmd / Ctrl). */
export type GlobalShortcut =
  | { type: "palette" }
  | { type: "save" }
  | { type: "cycle_tab"; direction: 1 | -1 }
  /** Zero-based tab position (Cmd/Ctrl+1 is the first tab). */
  | { type: "select_tab"; index: number };

/**
 * - Cmd/Ctrl+K: command palette
 * - Cmd/Ctrl+S: save the active capture
 * - Ctrl+Tab / Ctrl+Shift+Tab, Ctrl+PageDown / Ctrl+PageUp: next / previous tab
 * - Cmd/Ctrl+1 … 9: go to that tab
 */
export function globalShortcut(e: KeyLike): GlobalShortcut | null {
  if (!hasPrimaryModifier(e) || e.altKey) return null;
  const key = e.key.toLowerCase();
  if (key === "k" && !e.shiftKey) return { type: "palette" };
  if (key === "s" && !e.shiftKey) return { type: "save" };
  if (e.ctrlKey && e.key === "Tab") return { type: "cycle_tab", direction: e.shiftKey ? -1 : 1 };
  if (e.ctrlKey && e.key === "PageDown") return { type: "cycle_tab", direction: 1 };
  if (e.ctrlKey && e.key === "PageUp") return { type: "cycle_tab", direction: -1 };
  if (!e.shiftKey && /^[1-9]$/.test(e.key)) return { type: "select_tab", index: Number(e.key) - 1 };
  return null;
}

/** Tab id reached by stepping `direction` from the active tab, wrapping at the ends. */
export function cycleTabId(
  tabIds: readonly string[],
  activeId: string,
  direction: 1 | -1
): string | null {
  if (tabIds.length === 0) return null;
  const idx = tabIds.indexOf(activeId);
  if (idx < 0) return tabIds[0];
  return tabIds[(idx + direction + tabIds.length) % tabIds.length];
}
