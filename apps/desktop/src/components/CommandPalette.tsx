import { Fragment, useEffect, useMemo, useRef, useState, type RefObject } from "react";
import { Search } from "lucide-react";
import { useFocusTrap } from "../hooks/useFocusTrap";
import type { CaptureTab, DecodedFrame } from "../types/studio";
import {
  buildPaletteItems,
  paletteFrameSources,
  searchPalette,
  type PaletteActions,
  type PaletteFrameContext,
  type PaletteItem,
} from "../utils/commandPalette";

interface CommandPaletteProps {
  items: PaletteItem[];
  /** Decoded frames of the active tab, searched once the user types. */
  frames: PaletteFrameContext | null;
  onClose: () => void;
}

/**
 * Cmd/Ctrl+K palette: run an action or jump to a tab, marker, glitch or decoded frame.
 * Type to filter, Up/Down to move, Enter to run, Escape to close.
 */
export function CommandPalette({ items, frames, onClose }: CommandPaletteProps) {
  const panelRef = useRef<HTMLDivElement>(null);
  const listRef = useRef<HTMLDivElement>(null);
  useFocusTrap(panelRef);

  const [query, setQuery] = useState("");
  const [selected, setSelected] = useState(0);

  const results = useMemo(() => searchPalette(items, frames, query), [items, frames, query]);
  const activeIndex = results.length === 0 ? -1 : Math.min(selected, results.length - 1);

  useEffect(() => {
    if (activeIndex < 0) return;
    const el = listRef.current?.querySelector<HTMLElement>(`[data-palette-index="${activeIndex}"]`);
    el?.scrollIntoView?.({ block: "nearest" });
  }, [activeIndex]);

  const runItem = (item: PaletteItem) => {
    onClose();
    item.run();
  };

  const onKeyDown = (e: React.KeyboardEvent) => {
    if (e.key === "Escape") {
      e.preventDefault();
      e.stopPropagation();
      onClose();
    } else if (e.key === "ArrowDown") {
      e.preventDefault();
      if (results.length > 0) setSelected((activeIndex + 1) % results.length);
    } else if (e.key === "ArrowUp") {
      e.preventDefault();
      if (results.length > 0) setSelected((activeIndex - 1 + results.length) % results.length);
    } else if (e.key === "Enter") {
      e.preventDefault();
      if (activeIndex >= 0) runItem(results[activeIndex]);
    }
  };

  const hasFrames = frames !== null && frames.sources.some((s) => s.frames.length > 0);

  return (
    <div
      className="modal-backdrop"
      style={{ alignItems: "flex-start", paddingTop: "12vh" }}
      onMouseDown={(e) => {
        if (e.target === e.currentTarget) onClose();
      }}
    >
      <div
        ref={panelRef}
        className="modal-panel"
        role="dialog"
        aria-modal="true"
        aria-label="Command palette"
        tabIndex={-1}
        style={{ width: 560, maxHeight: "64vh", overflow: "hidden" }}
        onKeyDown={onKeyDown}
      >
        <div
          style={{
            display: "flex",
            alignItems: "center",
            gap: 8,
            padding: "8px 10px",
            borderBottom: "1px solid var(--border-subtle)",
          }}
        >
          <Search size={14} style={{ color: "var(--text-muted)", flexShrink: 0 }} />
          <input
            data-autofocus
            type="text"
            className="channel-filter-input"
            style={{ height: 26, fontSize: 12.5 }}
            placeholder="Run an action or jump to a tab, marker, glitch or frame…"
            value={query}
            onChange={(e) => {
              setQuery(e.target.value);
              setSelected(0);
            }}
            role="combobox"
            aria-label="Search commands"
            aria-expanded="true"
            aria-controls="command-palette-results"
            aria-activedescendant={
              activeIndex >= 0 ? `command-palette-item-${activeIndex}` : undefined
            }
            autoComplete="off"
            spellCheck={false}
          />
          <span className="kbd-hint">Esc</span>
        </div>

        <div
          ref={listRef}
          id="command-palette-results"
          role="listbox"
          aria-label="Results"
          style={{
            overflowY: "auto",
            padding: 4,
            display: "flex",
            flexDirection: "column",
            gap: 1,
          }}
        >
          {results.length === 0 && (
            <div style={{ padding: "10px 8px", fontSize: 12, color: "var(--text-muted)" }}>
              Nothing matches “{query}”.
            </div>
          )}
          {results.map((item, idx) => {
            const showSection = idx === 0 || results[idx - 1].section !== item.section;
            return (
              <Fragment key={item.id}>
                {showSection && (
                  <div className="popover-section-label" role="presentation">
                    {item.section}
                  </div>
                )}
                <button
                  type="button"
                  id={`command-palette-item-${idx}`}
                  data-palette-index={idx}
                  role="option"
                  aria-selected={idx === activeIndex}
                  tabIndex={-1}
                  className={`popover-item${idx === activeIndex ? " selected" : ""}`}
                  onMouseMove={() => {
                    if (idx !== activeIndex) setSelected(idx);
                  }}
                  onClick={() => runItem(item)}
                >
                  <span
                    style={{
                      display: "inline-flex",
                      alignItems: "baseline",
                      gap: 8,
                      minWidth: 0,
                    }}
                  >
                    <span
                      style={{ overflow: "hidden", textOverflow: "ellipsis", whiteSpace: "nowrap" }}
                    >
                      {item.label}
                    </span>
                    {item.detail && (
                      <span
                        className="mono"
                        style={{
                          fontSize: 11,
                          color: "var(--text-muted)",
                          overflow: "hidden",
                          textOverflow: "ellipsis",
                          whiteSpace: "nowrap",
                        }}
                      >
                        {item.detail}
                      </span>
                    )}
                  </span>
                  {item.hint && <span className="kbd-hint">{item.hint}</span>}
                </button>
              </Fragment>
            );
          })}
        </div>

        <div
          style={{
            display: "flex",
            justifyContent: "space-between",
            gap: 8,
            padding: "6px 10px",
            borderTop: "1px solid var(--border-subtle)",
            fontSize: 11,
            color: "var(--text-muted)",
          }}
        >
          <span>
            <span className="kbd-hint">↑↓</span> move · <span className="kbd-hint">Enter</span> run
          </span>
          <span>
            {query.trim() === "" && hasFrames ? "Type to search decoded frames" : `${results.length} shown`}
          </span>
        </div>
      </div>
    </div>
  );
}

interface CommandPaletteHostProps {
  tabs: CaptureTab[];
  activeTab: CaptureTab | null;
  isCapturing: boolean;
  theme: "dark" | "light";
  /** Current handlers; read when an entry runs. */
  actionsRef: RefObject<PaletteActions | null>;
  onSelectFrame: (frame: DecodedFrame) => void;
  onClose: () => void;
}

function primaryModifierLabel(): string {
  const platform = typeof navigator !== "undefined" ? navigator.platform || navigator.userAgent : "";
  return /mac|iphone|ipad/i.test(platform) ? "⌘" : "Ctrl+";
}

/** Builds the palette's entries from the workspace and shows the palette. */
export function CommandPaletteHost({
  tabs,
  activeTab,
  isCapturing,
  theme,
  actionsRef,
  onSelectFrame,
  onClose,
}: CommandPaletteHostProps) {
  const selectFrameRef = useRef(onSelectFrame);
  selectFrameRef.current = onSelectFrame;

  const items = useMemo(
    () =>
      buildPaletteItems({
        tabs,
        activeTab,
        isCapturing,
        theme,
        mod: primaryModifierLabel(),
        actions: () => {
          const actions = actionsRef.current;
          if (!actions) throw new Error("Command palette actions are not ready");
          return actions;
        },
      }),
    [tabs, activeTab, isCapturing, theme, actionsRef]
  );

  const analyzers = activeTab?.analyzers;
  const sampleRate = activeTab?.recordedSampleRate ?? 1;
  const triggerSample = activeTab?.triggerSample ?? null;
  const frames = useMemo<PaletteFrameContext | null>(() => {
    if (!analyzers) return null;
    return {
      sources: paletteFrameSources({ analyzers }),
      sampleRate,
      triggerSample,
      onSelect: (frame) => selectFrameRef.current(frame),
    };
  }, [analyzers, sampleRate, triggerSample]);

  return <CommandPalette items={items} frames={frames} onClose={onClose} />;
}
