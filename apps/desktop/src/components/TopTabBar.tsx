import { useEffect, useRef, useState } from "react";
import {
  Activity,
  Bug,
  ChevronDown,
  Download,
  FileText,
  FolderOpen,
  Moon,
  Plus,
  Sun,
  Usb,
  X,
} from "lucide-react";
import type { CaptureTab, ThemeMode } from "../types/studio";
import { BadgerMark } from "./BadgerMark";

interface TopTabBarProps {
  tabs: CaptureTab[];
  activeTabId: string;
  theme: ThemeMode;
  onSelectTab: (id: string) => void;
  onCloseTab: (id: string) => void;
  onNewLiveTab: () => void;
  onNewDemoTab: () => void;
  onOpenSrFile: () => void;
  onOpenExport: () => void;
  onOpenDiagnostics: () => void;
  onToggleTheme: () => void;
}

export function TopTabBar({
  tabs,
  activeTabId,
  theme,
  onSelectTab,
  onCloseTab,
  onNewLiveTab,
  onNewDemoTab,
  onOpenSrFile,
  onOpenExport,
  onOpenDiagnostics,
  onToggleTheme,
}: TopTabBarProps) {
  const [plusOpen, setPlusOpen] = useState(false);
  const plusRef = useRef<HTMLDivElement>(null);

  useEffect(() => {
    if (!plusOpen) return;
    const onDocClick = (e: MouseEvent) => {
      if (plusRef.current && !plusRef.current.contains(e.target as Node)) {
        setPlusOpen(false);
      }
    };
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === "Escape") setPlusOpen(false);
    };
    window.addEventListener("mousedown", onDocClick);
    window.addEventListener("keydown", onKeyDown);
    return () => {
      window.removeEventListener("mousedown", onDocClick);
      window.removeEventListener("keydown", onKeyDown);
    };
  }, [plusOpen]);

  return (
    <header className="top-tab-bar" role="banner">
      <div className="brand-lockup" title="Bus Badger — Precision Logic Analyzer Suite">
        <BadgerMark size={20} />
        <span className="brand-name">Bus Badger</span>
      </div>

      <div className="tab-strip-wrap">
        <div className="tab-strip" role="tablist" aria-label="Capture sessions">
          {tabs.map((tab) => {
            const isActive = tab.id === activeTabId;
            const SourceIcon =
              tab.kind === "live" ? Usb : tab.kind === "file" ? FileText : Activity;
            return (
              <div
                key={tab.id}
                role="tab"
                aria-selected={isActive}
                tabIndex={0}
                className={`doc-tab${isActive ? " active" : ""}${tab.dirty ? " dirty" : ""}`}
                onClick={() => onSelectTab(tab.id)}
                onMouseDown={(e) => {
                  if (e.button === 1) {
                    // Prevent Windows/Chromium middle-click autoscroll icon
                    e.preventDefault();
                  }
                }}
                onAuxClick={(e) => {
                  if (e.button === 1) {
                    e.preventDefault();
                    e.stopPropagation();
                    onCloseTab(tab.id);
                  }
                }}
                onKeyDown={(e) => {
                  if (e.key === "Enter" || e.key === " ") {
                    e.preventDefault();
                    onSelectTab(tab.id);
                  }
                }}
                title={
                  tab.kind === "file"
                    ? `${tab.title}${tab.dirty ? " (unsaved annotations)" : ""} — middle-click to close`
                    : `${tab.title} — Live hardware session — middle-click to close`
                }
              >
                <span className={`tab-source-icon${tab.kind === "live" ? " live" : ""}`}>
                  <SourceIcon size={13} strokeWidth={2} />
                </span>
                <span>{tab.title}</span>
                <button
                  type="button"
                  className="tab-close-slot"
                  disabled={tabs.length <= 1}
                  title={tabs.length <= 1 ? "Last tab cannot be closed" : undefined}
                  aria-label={`Close ${tab.title}`}
                  onClick={(e) => {
                    e.stopPropagation();
                    onCloseTab(tab.id);
                  }}
                >
                  {tab.dirty && <span className="tab-dirty-dot" aria-label="Unsaved changes" />}
                  <span className={`tab-close-x${tab.dirty ? "" : " clean"}`}>
                    <X size={12} />
                  </span>
                </button>
              </div>
            );
          })}
        </div>

        <div
          className="popover-anchor"
          ref={plusRef}
          style={{ alignItems: "center", marginLeft: 2, flexShrink: 0 }}
        >
          <button
            type="button"
            className="btn-chip ghost"
            style={{ height: 24, padding: "0 6px" }}
            aria-label="New tab or open capture"
            aria-expanded={plusOpen}
            title="New capture session or open .sr file"
            onClick={() => setPlusOpen((v) => !v)}
          >
            <Plus size={13} />
            <ChevronDown size={11} />
          </button>

          {plusOpen && (
            <div className="popover-menu" role="menu">
              <div className="popover-section-label">New session</div>
              <button
                type="button"
                className="popover-item"
                role="menuitem"
                onClick={() => {
                  setPlusOpen(false);
                  onNewLiveTab();
                }}
              >
                <span style={{ display: "inline-flex", alignItems: "center", gap: 7 }}>
                  <Usb size={13} /> New Live Hardware Capture
                </span>
                <span className="kbd-hint">16ch</span>
              </button>
              <button
                type="button"
                className="popover-item"
                role="menuitem"
                onClick={() => {
                  setPlusOpen(false);
                  onOpenSrFile();
                }}
              >
                <span style={{ display: "inline-flex", alignItems: "center", gap: 7 }}>
                  <FolderOpen size={13} /> Open .sr Archive…
                </span>
                <span className="kbd-hint">Ctrl+O</span>
              </button>
              <div className="popover-divider" />
              <button
                type="button"
                className="popover-item"
                role="menuitem"
                onClick={() => {
                  setPlusOpen(false);
                  onNewDemoTab();
                }}
              >
                <span style={{ display: "inline-flex", alignItems: "center", gap: 7 }}>
                  <Activity size={13} /> New Demo Mixed-Bus Capture
                </span>
                <span className="kbd-hint">8ch</span>
              </button>
            </div>
          )}
        </div>
      </div>

      <div className="top-right-utils">
        <button
          type="button"
          className="btn-icon"
          onClick={onOpenDiagnostics}
          title="Report Bug & Export Diagnostics"
          aria-label="Report Bug and Export Diagnostics"
        >
          <Bug size={13} />
        </button>

        <button
          type="button"
          className="btn-chip"
          onClick={onOpenExport}
          title="Export Annotated PNG, .sr, .vcd, .csv, Session JSON, or CLI"
        >
          <Download size={13} />
          <span>Export</span>
          <ChevronDown size={11} />
        </button>

        <button
          type="button"
          className="btn-icon"
          onClick={onToggleTheme}
          title={theme === "dark" ? "Switch to light theme" : "Switch to dark theme"}
          aria-label={theme === "dark" ? "Switch to light theme" : "Switch to dark theme"}
        >
          {theme === "dark" ? <Sun size={13} /> : <Moon size={13} />}
        </button>
      </div>
    </header>
  );
}
