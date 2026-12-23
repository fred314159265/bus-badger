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
