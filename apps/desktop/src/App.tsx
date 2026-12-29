import {
  useCallback,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
} from "react";
import {
  cancelDecode,
  closeSession,
  exportCaptureFile,
  findGlitches,
  isMcpBridgeAvailable,
  isTauriRuntime,
  listDevices,
  logFrontendEvent,
  pickSavePath,
  unwatchJsFile,
  type BackendDeviceInfo,
  type FirmwareRequiredPayload,
} from "./backend/api";
import { useSelectedWireTrace } from "./hooks/useSelectedWireTrace";
import { BottomWorkbench } from "./components/BottomWorkbench";
import { CaptureRecoveryBanner } from "./components/CaptureRecoveryBanner";
import { CloseTabConfirmModal } from "./components/CloseTabConfirmModal";
import { CommandPaletteHost } from "./components/CommandPalette";
import { ContextualBar } from "./components/ContextualBar";
import { CrashReportBanner } from "./components/CrashReportBanner";
import { DiagnosticsModal } from "./components/DiagnosticsModal";
import { EmptyWorkspace } from "./components/EmptyWorkspace";
import { ExportModal } from "./components/ExportModal";
import { FirmwareInstallModal } from "./components/FirmwareInstallModal";
import { MinimapStrip } from "./components/MinimapStrip";
import { QuitConfirmModal } from "./components/QuitConfirmModal";
import { RightInspector } from "./components/RightInspector";
import { SrLoadOverlay } from "./components/SrLoadOverlay";
import { StatusBar } from "./components/StatusBar";
import { TelemetryConsentModal } from "./components/TelemetryConsentModal";
import { TopTabBar } from "./components/TopTabBar";
import { TriggerMatrixDrawer } from "./components/TriggerMatrixDrawer";
import { WaveformViewport } from "./components/WaveformViewport";
import {
  rerunAnalyzers,
  runAnalyzer,
  withDescendantIds,
} from "./state/analyzerRunner";
import {
  addAnalyzer,
  addMarker,
  analyzerTreeIds,
  applyAnalyzerResults,
  applyHardwareSettings,
  assignChannelToGroup,
  centerViewportOn,
  clearTrigger,
  createGroup,
  cycleAnalyzerRadix,
  cycleChannelColor,
  cycleChannelTrigger,
  deleteGroup,
  EMPTY_TABS_STATE,
  hideIdleChannels,
  jumpViewportTo,
  moveCursor,
  moveMarker,
  nudgeCursor,
  panViewport,
  patchAnalyzer,
  removeAnalyzerTree,
  removeMarker,
  renameChannel,
  renameGroup,
  setAnalyzerEnabled,
  setAnalyzerParent,
  setGlitches,
  setTriggerConfig,
  setViewport,
  showAllChannels,
  tabsReducer,
  type TabsAction,
  toggleChannelVisible,
  toggleCursors,
  toggleGroupCollapsed,
  toggleSnap,
  toggleTriggerEnabled,
  zoomBack,
  zoomForward,
  zoomToCursors,
  zoomToFit,
  zoomViewport,
} from "./state/tabsStore";
import { useCaptureBackup } from "./state/useCaptureBackup";
import { useCaptureController } from "./state/useCaptureController";
import { useCaptureRecovery } from "./state/useCaptureRecovery";
import { switchTabToDevice } from "./state/deviceSwitch";
import { useDevices } from "./state/useDevices";
import { useJsScripts } from "./state/useJsScripts";
import { useJsStudioSync } from "./state/useJsStudioSync";
import { useMcpActivity } from "./state/useMcpActivity";
import { useSaveController } from "./state/useSaveController";
import { useSrFiles } from "./state/useSrFiles";
import { useTelemetry } from "./state/useTelemetry";
import {
  createDemoTab,
  createReadyHardwareTab,
  isDemoDeviceId,
  pathBasename,
  selectGlitchChannels,
} from "./state/tabFactory";
import { JS_TEMPLATES } from "./templates/jsTemplates";
import {
  getDefaultDecoderOptions,
  getNativeRowLabels,
  normalizeNativeOptions,
  pickDefaultDecoderChannels,
} from "./utils/decoderConfig";
import {
  readPersistedBool,
  readPersistedNumber,
  saveCrashRecoverySnapshot,
  writePersistedSetting,
} from "./utils/diagnostics";
import { sanitizeHardwareSettings } from "./utils/hardwareLimits";
import { getMaxTriggerStages } from "./utils/triggerSpec";
import { buildCliCommand } from "./utils/cliCommand";
import type { PaletteActions } from "./utils/commandPalette";
import {
  cycleTabId,
  globalShortcut,
  hasPrimaryModifier,
  isReloadKey,
  isTextEntryTarget,
  type WaveformKeyAction,
} from "./utils/keyboard";
import type {
  AnalyzerInstance,
  CaptureRunMode,
  CaptureTab,
  DecodedFrame,
  GlitchPulse,
  GlitchRule,
  HardwareAcquisitionSettings,
  InspectorTab,
  ThemeMode,
  WorkbenchDock,
  WorkbenchFilterState,
  WorkbenchTab,
} from "./types/studio";
import { DEFAULT_WORKBENCH_FILTER_STATE } from "./types/studio";

interface TabUiState {
  channelFilter: string;
  selectedFrameId: string | null;
  activeGlitchIndex: number;
  activeJsAnalyzerId: string | null;
  workbenchFilterState: WorkbenchFilterState;
}

const DEFAULT_TAB_UI: TabUiState = {
  channelFilter: "",
  selectedFrameId: null,
  activeGlitchIndex: -1,
  activeJsAnalyzerId: null,
  workbenchFilterState: { ...DEFAULT_WORKBENCH_FILTER_STATE },
};

export function App() {
  const initialParams = useMemo(() => new URLSearchParams(window.location.search), []);

  const [theme, setTheme] = useState<ThemeMode>(() => {
    const param = initialParams.get("theme");
    if (param === "light" || param === "dark") return param;
    try {
      const stored = window.localStorage.getItem("bus-badger-theme");
      if (stored === "light" || stored === "dark") return stored;
    } catch {
      // storage unavailable (privacy mode) — fall through to dark
    }
    return "dark";
  });
  // Tab/session state lives in a pure reducer (state/tabsStore.ts); every change goes
  // through `openTab` / `updateTab` / `dispatchTabs`.
  const [tabsState, setTabsState] = useState(EMPTY_TABS_STATE);
  /**
   * The tabs as of the last change, not of the last render: work that finishes between two
   * renders (a capture, a save) must see what the one before it did.
   */
  const tabsRef = useRef<CaptureTab[]>(EMPTY_TABS_STATE.tabs);
  const tabsStateRef = useRef(EMPTY_TABS_STATE);
  const dispatchTabs = useCallback((action: TabsAction) => {
    const next = tabsReducer(tabsStateRef.current, action);
    tabsStateRef.current = next;
    tabsRef.current = next.tabs;
    setTabsState(next);
  }, []);
  const tabs = tabsState.tabs;
  const activeTabId = tabsState.activeTabId;
  const updateTab = useCallback(
    (id: string, update: (tab: CaptureTab) => CaptureTab) =>
      dispatchTabs({ type: "tab_updated", id, update }),
    [dispatchTabs]
  );
  const openTab = useCallback(
    (tab: CaptureTab) => dispatchTabs({ type: "tab_opened", tab }),
    [dispatchTabs]
  );
  const setActiveTabId = useCallback(
    (id: string) => dispatchTabs({ type: "tab_selected", id }),
    [dispatchTabs]
  );
  // The browser-only preview opens one demo capture; the desktop app starts empty.
  const [booting, setBooting] = useState<boolean>(() => !isTauriRuntime());
  const [pendingCloseTabId, setPendingCloseTabId] = useState<string | null>(null);
  const [paletteOpen, setPaletteOpen] = useState<boolean>(false);
  // Filled in on every render (below) so palette entries always call current handlers.
  const paletteActionsRef = useRef<PaletteActions | null>(null);
  const [gutterWidth, setGutterWidth] = useState<number>(() =>
    readPersistedNumber("bus-badger-gutter-width", 216, 140, 420)
  );
  const [tabUiStateById, setTabUiStateById] = useState<Record<string, TabUiState>>({});
  const [compactRows, setCompactRows] = useState<boolean>(() =>
    readPersistedBool("bus-badger-compact-rows", false)
  );
  const [showSampleDots, setShowSampleDots] = useState<boolean>(() => {
    try {
      return window.localStorage.getItem("bus-badger-show-sample-dots") !== "false";
    } catch {
      return true;
    }
  });
  const [triggerDrawerOpen, setTriggerDrawerOpen] = useState<boolean>(false);

  const [inspectorPanel, setInspectorPanel] = useState<InspectorTab>(() =>
    window.innerWidth >= 1100 ? "analyzers" : null
  );
  const [workbenchOpen, setWorkbenchOpen] = useState<boolean>(
    () => initialParams.has("workbench")
  );
  const [workbenchTab, setWorkbenchTab] = useState<WorkbenchTab>(() => {
    const w = initialParams.get("workbench");
    if (w === "js_studio" || w === "terminal" || w === "frames") return w;
    return "frames";
  });
  const [workbenchDock, setWorkbenchDock] = useState<WorkbenchDock>("bottom");
  const [workbenchHeight, setWorkbenchHeight] = useState<number>(() =>
    initialParams.get("workbench") === "js_studio" ? 290 : 218
  );
  const [workbenchWidth, setWorkbenchWidth] = useState<number>(440);

  const [autoRunJs, setAutoRunJs] = useState<boolean>(() =>
    readPersistedBool("bus-badger-auto-run-js", true)
  );
  const [exportOpen, setExportOpen] = useState<boolean>(false);
  const [diagnosticsOpen, setDiagnosticsOpen] = useState<boolean>(false);
  const [firmwarePrompt, setFirmwarePrompt] = useState<{
    payload: FirmwareRequiredPayload;
    retryMode: CaptureRunMode;
  } | null>(null);
  const [toast, setToast] = useState<string | null>(null);
  const [newlyAddedAnalyzerId, setNewlyAddedAnalyzerId] = useState<string | null>(null);
  const [decodingAnalyzerId, setDecodingAnalyzerId] = useState<string | null>(null);

  const [mcpTargetTabId, setMcpTargetTabId] = useState<string>("");

  const canvasRef = useRef<HTMLCanvasElement | null>(null);
  const nextTabNumberRef = useRef<number>(isTauriRuntime() ? 1 : 2);
  const toastTimerRef = useRef<number | null>(null);
  const captureActionsRef = useRef<{
    isCapturing: boolean;
    canCapture: boolean;
    start: (mode?: CaptureRunMode) => void;
    stop: () => void;
  }>({
    isCapturing: false,
    canCapture: false,
    start: () => {},
    stop: () => {},
  });

  const notify = useCallback(
    (msg: string, opts?: { reportTelemetry?: boolean; durationMs?: number }) => {
      setToast(msg);
      if (
        opts?.reportTelemetry !== false &&
        /failed|error|timed out|overflow|invalid|unknown/i.test(msg)
      ) {
        logFrontendEvent("ui.toast", msg, "ERROR");
      }
      if (toastTimerRef.current) window.clearTimeout(toastTimerRef.current);
      toastTimerRef.current = window.setTimeout(
        () => setToast(null),
        opts?.durationMs ?? 2600
      );
    },
    []
  );

  // Sync theme attribute to <html> BEFORE child canvas useEffects read CSS custom properties
  useLayoutEffect(() => {
    document.documentElement.setAttribute("data-theme", theme);
    try {
      window.localStorage.setItem("bus-badger-theme", theme);
    } catch {
      // storage unavailable — theme simply won't persist
    }
  }, [theme]);

  // Persist PulseView-style sample dots preference across sessions
  useEffect(() => {
    try {
      window.localStorage.setItem("bus-badger-show-sample-dots", String(showSampleDots));
    } catch {
      // storage unavailable — preference simply won't persist
    }
  }, [showSampleDots]);

  // Persist compact rows / auto-run JS / gutter width across sessions (v0.5.0)
  useEffect(() => {
    writePersistedSetting("bus-badger-compact-rows", compactRows);
  }, [compactRows]);
  useEffect(() => {
    writePersistedSetting("bus-badger-auto-run-js", autoRunJs);
  }, [autoRunJs]);
  useEffect(() => {
    writePersistedSetting("bus-badger-gutter-width", gutterWidth);
  }, [gutterWidth]);

  const {
    telemetryStatus,
    telemetryModalMode,
    setTelemetryModalMode,
    pendingCrashes,
    latestCrash,
    crashBannerDismissed,
    handleTelemetryDecision,
    handleToggleTelemetry,
    handleDismissCrashBanner,
    handleSendCrashReport,
  } = useTelemetry({ initialParams, notify });

  // Debounced crash-recovery snapshot of unsaved JS decoder sources.
  useEffect(() => {
    const timer = window.setTimeout(() => {
      const scripts = tabs.flatMap((tab) =>
        tab.analyzers
          .filter((a) => a.source && a.source.length > 0)
          .map((a) => ({
            tabTitle: tab.title,
            analyzerName: a.name,
            kind: a.kind,
            fileName: a.fileName,
            source: a.source as string,
          }))
      );
      saveCrashRecoverySnapshot(scripts);
    }, 500);
    return () => window.clearTimeout(timer);
  }, [tabs]);

  // Startup document. The desktop app opens with no tabs (see <EmptyWorkspace />): it
  // never invents a capture. The browser-only preview has no hardware or file dialogs,
  // so it opens one clearly labelled demo capture to have something to show.
  useEffect(() => {
    if (isTauriRuntime()) return;
    let cancelled = false;
    (async () => {
      try {
        const demoTab = await createDemoTab({
          id: "tab-demo-1",
          title: "Demo — Mixed Bus",
          channelCount: 16,
          sampleRate: 1_000_000,
          sampleCount: 40_000,
        });
        if (cancelled) return;
        openTab(demoTab);
      } catch {
        // Fall through to the empty workspace; the user can still open a file.
      } finally {
        if (!cancelled) setBooting(false);
      }
    })();
    return () => {
      cancelled = true;
    };
  }, [openTab]);

  const activeTab = useMemo(
    () => tabs.find((t) => t.id === activeTabId) ?? tabs[0] ?? null,
    [tabs, activeTabId]
  );

  // Per-tab UI state (filters/selections/glitch focus/active JS/workbench filters)
  // so switching tabs never leaks state across captures.
  const updateTabUi = useCallback((tabId: string, patch: Partial<TabUiState>) => {
    setTabUiStateById((prev) => ({
      ...prev,
      [tabId]: { ...DEFAULT_TAB_UI, ...(prev[tabId] ?? {}), ...patch },
    }));
  }, []);

  const activeTabUi: TabUiState = activeTab
    ? (tabUiStateById[activeTab.id] ?? DEFAULT_TAB_UI)
    : DEFAULT_TAB_UI;
  const channelFilter = activeTabUi.channelFilter;
  const selectedFrameId = activeTabUi.selectedFrameId;
  const inspectedTab = useSelectedWireTrace(activeTab, selectedFrameId);
  const activeJsAnalyzerId = activeTabUi.activeJsAnalyzerId;
  const activeGlitchIndex = activeTabUi.activeGlitchIndex;
  const workbenchFilterState = activeTabUi.workbenchFilterState;

  const setChannelFilter = (v: string | ((p: string) => string)) => {
    if (!activeTab) return;
    updateTabUi(activeTab.id, {
      channelFilter: typeof v === "function" ? v(channelFilter) : v,
    });
  };
  const setSelectedFrameId = (v: string | null | ((p: string | null) => string | null)) => {
    if (!activeTab) return;
    updateTabUi(activeTab.id, {
      selectedFrameId: typeof v === "function" ? v(selectedFrameId) : v,
    });
  };
  const setActiveJsAnalyzerId = (
    v: string | null | ((p: string | null) => string | null)
  ) => {
    if (!activeTab) return;
    updateTabUi(activeTab.id, {
      activeJsAnalyzerId: typeof v === "function" ? v(activeJsAnalyzerId) : v,
    });
  };
  const setActiveGlitchIndex = (v: number | ((p: number) => number)) => {
    if (!activeTab) return;
    updateTabUi(activeTab.id, {
      activeGlitchIndex: typeof v === "function" ? v(activeGlitchIndex) : v,
    });
  };
  const handleWorkbenchFilterChange = (patch: Partial<WorkbenchFilterState>) => {
    if (!activeTab) return;
    updateTabUi(activeTab.id, {
      workbenchFilterState: { ...workbenchFilterState, ...patch },
    });
  };

  // Keep the MCP target tab valid as tabs open/close.
  useEffect(() => {
    if (tabs.length > 0 && !tabs.some((t) => t.id === mcpTargetTabId)) {
      setMcpTargetTabId(
        activeTabId && tabs.some((t) => t.id === activeTabId) ? activeTabId : tabs[0].id
      );
    }
  }, [tabs, mcpTargetTabId, activeTabId]);

  const activeTabIdResolved = activeTab?.id ?? "";
  const updateActiveTab = useCallback(
    (updater: (prev: CaptureTab) => CaptureTab) => {
      if (activeTabIdResolved) updateTab(activeTabIdResolved, updater);
    },
    [activeTabIdResolved, updateTab]
  );

  const jumpToSampleInTab = useCallback(
    (tabId: string, sample: number, desiredSpan?: number) => {
      updateTab(tabId, (t) => centerViewportOn(t, sample, desiredSpan));
    },
    [updateTab]
  );

  const jumpToSample = useCallback(
    (sample: number, desiredSpan?: number) => {
      if (activeTab) jumpToSampleInTab(activeTab.id, sample, desiredSpan);
    },
    [activeTab, jumpToSampleInTab]
  );

  // The webview's reload keys would throw away every open capture. Claimed everywhere,
  // including in text fields and behind dialogs.
  useEffect(() => {
    if (!isTauriRuntime()) return;
    const onReloadKey = (e: KeyboardEvent) => {
      if (isReloadKey(e)) e.preventDefault();
    };
    window.addEventListener("keydown", onReloadKey, true);
    return () => window.removeEventListener("keydown", onReloadKey, true);
  }, []);

  // Global keyboard shortcuts
  useEffect(() => {
    const onKeyDown = (e: KeyboardEvent) => {
      // Escape closes overlays even when focus is inside a form control/checkbox/range.
      if (e.key === "Escape" && pendingCloseTabId !== null) {
        e.preventDefault();
        setPendingCloseTabId(null);
        return;
      }
      if (e.key === "Escape" && (exportOpen || triggerDrawerOpen)) {
        e.preventDefault();
        setExportOpen(false);
        setTriggerDrawerOpen(false);
        return;
      }
      const target = e.target instanceof HTMLElement ? e.target : null;
      if (isTextEntryTarget(e.target)) return;

      // No global shortcut leaks behind open overlays/popovers.
      if (
        exportOpen ||
        triggerDrawerOpen ||
        paletteOpen ||
        pendingCloseTabId !== null ||
        firmwarePrompt !== null ||
        Boolean(document.querySelector(".popover-menu"))
      ) {
        return;
      }

      if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "j") {
        e.preventDefault();
        setWorkbenchOpen((v) => !v);
        return;
      }

      // Space activates a focused button/select/tab (native keyboard operability);
      // only hijack Space for capture when focus is on the page body/canvas.
      const isSpaceKey = e.code === "Space" || e.key === " ";
      const onInteractiveControl =
        target?.closest('button, select, a[href], [role="tab"], [role="menuitem"]') != null;
      if (isSpaceKey && onInteractiveControl) return;

      // Ctrl+F5 captures right away, without waiting for the trigger
      if (e.key === "F5" && hasPrimaryModifier(e) && !e.altKey) {
        if (captureActionsRef.current.canCapture) {
          e.preventDefault();
          if (!captureActionsRef.current.isCapturing) captureActionsRef.current.start("immediate");
        }
        return;
      }

      // Space / F5 toggles Start / Stop capture on live & demo tabs
      if (
        (e.code === "Space" || e.key === " " || e.key === "F5") &&
        !e.ctrlKey &&
        !e.metaKey &&
        !e.altKey
      ) {
        if (captureActionsRef.current.canCapture) {
          e.preventDefault();
          if (captureActionsRef.current.isCapturing) {
            captureActionsRef.current.stop();
          } else {
            captureActionsRef.current.start();
          }
          return;
        }
      }

      if (e.key === "]") {
        e.preventDefault();
        setInspectorPanel((p) => (p ? null : "analyzers"));
      } else if (e.key.toLowerCase() === "f" && activeTab) {
        e.preventDefault();
        updateActiveTab(zoomToFit);
      } else if (e.key.toLowerCase() === "t" && activeTab) {
        e.preventDefault();
        if (activeTab.triggerSample !== null) jumpToSample(activeTab.triggerSample);
      } else if (e.key.toLowerCase() === "m" && activeTab) {
        e.preventDefault();
        const now = Date.now();
        updateActiveTab((t) => addMarker(t, t.cursorA.sample, now));
      } else if (e.altKey && e.key === "ArrowLeft") {
        e.preventDefault();
        updateActiveTab(zoomBack);
      } else if (e.altKey && e.key === "ArrowRight") {
        e.preventDefault();
        updateActiveTab(zoomForward);
      } else if (e.key === "Escape") {
        setExportOpen(false);
        setTriggerDrawerOpen(false);
      }
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [
    activeTab,
    updateActiveTab,
    jumpToSample,
    exportOpen,
    triggerDrawerOpen,
    paletteOpen,
    firmwarePrompt,
    pendingCloseTabId,
  ]);
  const {
    standaloneSourceForcedRef,
    jsFileInputRef,
    executeJsAnalyzer,
    handleUpdateJsSource,
    handleLoadJsTemplate,
    handleOpenWatchJsFile,
    handleUnwatchJsFile,
    handleSaveJsFile,
    handlePickedJsFile,
  } = useJsScripts({
    tabsRef,
    activeTab,
    activeJsAnalyzerId,
    autoRunJs,
    updateTab,
    updateActiveTab,
    notify,
  });

  const scheduleBackgroundGlitchScan = useCallback((tab: CaptureTab) => {
    const chs = selectGlitchChannels(tab.channels, tab.glitchScope);
    if (chs.length === 0) return;
    void findGlitches(tab.id, chs, tab.glitchRule, tab.recordedSampleRate)
      .then((glitches) => {
        updateTab(tab.id, (t) => setGlitches(t, glitches));
      })
      .catch(() => {
        // Non-fatal: tab remains usable even if background glitch scan fails.
      });
  }, [updateTab]);

  const {
    savedFiles,
    loadingSr,
    startSrLoad,
    endSrLoad,
    dragOverFile,
    setDragOverFile,
    fileInputRef,
    handleOpenSrFileObject,
    handleOpenSrFile,
  } = useSrFiles({ openTab, notify, scheduleBackgroundGlitchScan });

  // Global Ctrl+O shortcut to open a .sr file
  useEffect(() => {
    const onOpenKey = (e: KeyboardEvent) => {
      if (!(e.ctrlKey || e.metaKey) || e.key.toLowerCase() !== "o") return;
      if (isTextEntryTarget(e.target)) return;
      if (
        exportOpen ||
        triggerDrawerOpen ||
        paletteOpen ||
        pendingCloseTabId !== null ||
        firmwarePrompt !== null ||
        Boolean(document.querySelector(".popover-menu"))
      ) {
        return;
      }
      e.preventDefault();
      void handleOpenSrFile();
    };
    window.addEventListener("keydown", onOpenKey);
    return () => window.removeEventListener("keydown", onOpenKey);
  }, [
    handleOpenSrFile,
    exportOpen,
    triggerDrawerOpen,
    paletteOpen,
    firmwarePrompt,
    pendingCloseTabId,
  ]);

  const {
    availableDevices,
    setAvailableDevices,
    effectiveBudgetForTab,
    refreshHostMemory,
    handleRescanDevices,
  } = useDevices(notify);

  const capture = useCaptureController({
    tabsRef,
    activeTabId: activeTab?.id,
    updateTab,
    notify,
    availableDevices,
    effectiveBudgetForTab,
    refreshHostMemory,
    scheduleBackgroundGlitchScan,
    onFirmwareRequired: (payload, retryMode) => setFirmwarePrompt({ payload, retryMode }),
  });
  const { isCapturing, capturingTabId, captureProgress } = capture;

  const recovery = useCaptureRecovery({
    openTab,
    notify,
    onLoadStart: startSrLoad,
    onLoadEnd: endSrLoad,
    scheduleBackgroundGlitchScan,
  });

  const {
    saveTab,
    pendingQuit,
    cancelQuit,
    quitWithoutSaving,
    saveAllAndQuit,
  } = useSaveController({
    tabs,
    tabsRef,
    savedFiles,
    capturingTabId,
    isTabCapturing: capture.isTabCapturing,
    recoveryListed: recovery.listed,
    updateTab,
    notify,
  });

  useCaptureBackup({
    tabs,
    tabsRef,
    capturingTabId,
    isTabCapturing: capture.isTabCapturing,
    renamesDone: capture.renamesDone,
    notify,
  });

  const handleSaveSrFile = useCallback(async () => {
    if (activeTab) await saveTab(activeTab.id);
  }, [activeTab, saveTab]);

  // Cmd/Ctrl+K command palette, Cmd/Ctrl+S save, and tab switching
  // (Ctrl+Tab, Ctrl+PageUp/PageDown, Cmd/Ctrl+1…9).
  useEffect(() => {
    const onShortcut = (e: KeyboardEvent) => {
      const shortcut = globalShortcut(e);
      if (!shortcut) return;
      // The script editor has its own bindings for these keys.
      if (e.target instanceof HTMLElement && e.target.closest(".cm-editor")) return;

      if (paletteOpen) {
        // Swallow them while the palette is up; Cmd/Ctrl+K closes it again.
        e.preventDefault();
        if (shortcut.type === "palette") setPaletteOpen(false);
        return;
      }
      // Never act behind a dialog, drawer or open menu.
      const blocked =
        triggerDrawerOpen ||
        Boolean(document.querySelector(".modal-backdrop")) ||
        Boolean(document.querySelector(".popover-menu"));

      if (shortcut.type === "save") {
        // Always claim the key so the webview never offers to "save the page".
        e.preventDefault();
        if (!blocked) void handleSaveSrFile();
        return;
      }
      if (blocked) return;
      e.preventDefault();
      if (shortcut.type === "palette") {
        setPaletteOpen(true);
        return;
      }
      const ids = tabsRef.current.map((t) => t.id);
      const nextId =
        shortcut.type === "cycle_tab"
          ? cycleTabId(ids, activeTabIdResolved, shortcut.direction)
          : (ids[shortcut.index] ?? null);
      if (nextId && nextId !== activeTabIdResolved) setActiveTabId(nextId);
    };
    window.addEventListener("keydown", onShortcut);
    return () => window.removeEventListener("keydown", onShortcut);
  }, [activeTabIdResolved, handleSaveSrFile, paletteOpen, setActiveTabId, triggerDrawerOpen]);

  const handleExportCapture = useCallback(
    async (format: "vcd" | "csv") => {
      if (!activeTab) return;
      const defaultName = `${activeTab.title.replace(/[^a-z0-9_-]/gi, "_")}.${format}`;
      if (!isTauriRuntime()) {
        notify(`Full-capture .${format} disk export requires the Tauri desktop app`);
        return;
      }
      try {
        const dest = await pickSavePath(defaultName, format);
        if (!dest) return;
        await exportCaptureFile(activeTab.id, format, dest);
        notify(`Exported ${format.toUpperCase()} to ${pathBasename(dest)}`);
      } catch (err) {
        notify(`Export .${format} failed: ${String(err)}`);
      }
    },
    [activeTab, notify]
  );

  const { mcpAllowLiveCapture, mcpLog, handleToggleMcpLiveCapture, handleSimulateMcpCall } =
    useMcpActivity(notify);

  const handleSelectDevice = useCallback(
    (dev: BackendDeviceInfo) => {
      const current = tabsRef.current.find((t) => t.id === activeTabIdResolved);
      if (current && current.id === capturingTabId && dev.id !== current.hardware.deviceId) {
        // The capture under way, Force and Repeat all belong to the current device.
        notify("Stop the capture before switching to another device");
        return;
      }
      if (
        current &&
        dev.driver_id !== "demo" &&
        dev.id !== current.hardware.deviceId &&
        isDemoDeviceId(current.hardware.deviceId)
      ) {
        // The demo decoder stack is dropped below; stop any file watchers it owned.
        for (const a of current.analyzers) {
          if (a.watching) void unwatchJsFile(current.id, a.id);
        }
      }
      updateActiveTab((t) => switchTabToDevice(t, dev, effectiveBudgetForTab(t)));
      notify(`Selected ${dev.model} (${dev.driver_id})`);
    },
    [activeTabIdResolved, capturingTabId, effectiveBudgetForTab, notify, updateActiveTab]
  );

  // Handlers
  captureActionsRef.current = {
    isCapturing,
    canCapture: Boolean(activeTab && activeTab.kind !== "file"),
    start: capture.start,
    stop: capture.stop,
  };

  const handleNewTab = async (kind: "live" | "demo", customTitle?: string) => {
    const id = `tab-${kind}-${Date.now()}`;
    if (kind === "live") {
      // Refresh USB devices so newly plugged hardware is picked up automatically
      let devices = availableDevices;
      try {
        devices = await listDevices();
        setAvailableDevices(devices);
      } catch {
        // use cached list
      }
      const realHw = devices.find((d) => d.driver_id !== "demo");
      if (!realHw) {
        // Never substitute simulated data for a hardware session.
        notify(
          "No USB logic analyzer detected — connect one and try again, or open the demo capture"
        );
        return;
      }
      const hwTab = createReadyHardwareTab({ id, device: realHw });
      if (customTitle) hwTab.title = customTitle;
      openTab(hwTab);
      notify(`Opened live session for ${realHw.model} — press Single to capture`);
      return;
    }

    const nextTabNumber = nextTabNumberRef.current++;
    try {
      const next = await createDemoTab({
        id,
        title: customTitle ?? `Demo Capture ${nextTabNumber}`,
        channelCount: 8,
        sampleRate: 1_000_000,
        sampleCount: 40_000,
      });
      openTab(next);
      notify(`Opened ${next.title} (simulated signals)`);
    } catch (err) {
      void closeSession(id).catch(() => {});
      notify(`Could not open the demo capture: ${String(err)}`);
    }
  };

  // Close a tab and release everything it owns: backend capture buffers, cached decoder
  // output, an in-flight capture and the tab's JS file watchers (`close_session`).
  const performCloseTab = (id: string) => {
    capture.releaseTab(id);
    setTabUiStateById((prev) => {
      const copy = { ...prev };
      delete copy[id];
      return copy;
    });
    setPendingCloseTabId((cur) => (cur === id ? null : cur));
    dispatchTabs({ type: "tab_closed", id });
    void closeSession(id).catch((err: unknown) => {
      logFrontendEvent("tab.close", `close_session failed: ${String(err)}`, "ERROR");
    });
  };

  const handleCloseTab = (id: string) => {
    const tab = tabsRef.current.find((t) => t.id === id);
    if (!tab) return;
    // Unsaved work (a hardware capture, or edits to markers/decoders/scripts/channels
    // since the last save) or a capture still running: ask before discarding it.
    if (tab.dirty || capture.isTabCapturing(id)) {
      setPendingCloseTabId(id);
      return;
    }
    performCloseTab(id);
  };

  const handleUpdateGlitchConfig = async (
    rule: GlitchRule,
    scope: "all" | "non_clock" | "selected"
  ) => {
    if (!activeTab) return;
    const chs = selectGlitchChannels(activeTab.channels, scope);
    const list = await findGlitches(activeTab.id, chs, rule, activeTab.recordedSampleRate);
    updateActiveTab((t) => setGlitches(t, list, { rule, scope }));
    setActiveGlitchIndex(list.length > 0 ? 0 : -1);
    notify(`Glitch scan found ${list.length} pulse(s)`);
  };

  const handleStepGlitch = (dir: -1 | 1) => {
    if (!activeTab || activeTab.glitches.length === 0) return;
    const nextIdx =
      activeGlitchIndex < 0
        ? 0
        : (activeGlitchIndex + dir + activeTab.glitches.length) % activeTab.glitches.length;
    setActiveGlitchIndex(nextIdx);
    const g = activeTab.glitches[nextIdx];
    jumpToSample(g.startSample, Math.max(1200, g.widthSamples * 28));
    notify(`Glitch ${nextIdx + 1}/${activeTab.glitches.length}: ${g.channelName} (${g.widthUs.toFixed(2)} µs)`);
  };

  const handleSelectGlitch = (g: GlitchPulse) => {
    if (!activeTab) return;
    const idx = activeTab.glitches.findIndex((x) => x.id === g.id);
    if (idx < 0) return;
    setActiveGlitchIndex(idx);
    notify(`Glitch ${idx + 1}/${activeTab.glitches.length}: ${g.channelName} (${g.widthUs.toFixed(2)} µs)`);
    if (g.startSample < activeTab.viewport.startSample || g.endSample > activeTab.viewport.endSample) {
      jumpToSample(g.startSample, Math.max(1200, g.widthSamples * 28));
    }
  };

  const handleNavigateToFrame = (frame: DecodedFrame) => {
    setSelectedFrameId(frame.id);
    if (!activeTab) return;
    // A long frame can fill the screen while its midpoint is far outside it.
    const { startSample, endSample } = activeTab.viewport;
    if (frame.endSample >= startSample && frame.startSample <= endSample) return;
    const mid = (frame.startSample + frame.endSample) / 2;
    const frameSpan = Math.max(2000, (frame.endSample - frame.startSample) * 6);
    jumpToSample(mid, frameSpan);
  };

  const handleAddAnalyzer = async (
    kind: "uart" | "spi" | "i2c" | "can" | "onewire" | "i2s" | "swd" | "js_hla" | "js_protocol"
  ) => {
    if (!activeTab) return;
    const tabId = activeTab.id;
    if (kind === "js_hla" || kind === "js_protocol") {
      const tpl =
        kind === "js_hla"
          ? JS_TEMPLATES.find((x) => x.id === "uart-lines-hla")!
          : JS_TEMPLATES.find((x) => x.id === "glitch-detector")!;
      const newId = `an-js-${Date.now()}`;
      const parent =
        kind === "js_hla"
          ? activeTab.analyzers.find((a) => a.decoderId === tpl.inputDecoder)
          : undefined;
      const newAn: AnalyzerInstance = {
        id: newId,
        decoderId: tpl.id,
        name: tpl.name,
        kind,
        parentId: parent?.id,
        enabled: true,
        expanded: true,
        radix: "hex",
        channels:
          kind === "js_protocol"
            ? { sig: Math.min(7, Math.max(0, activeTab.channels.length - 1)) }
            : {},
        options: kind === "js_protocol" ? { max_us: 2.0 } : {},
        source: tpl.source,
        fileName: tpl.fileName,
        // An in-memory script: it is only "watching" once a file is opened or saved.
        watching: false,
        frames: [],
        logs: [],
        rowLabels: [tpl.name],
      };
      updateTab(tabId, (t) => addAnalyzer(t, newAn));
      setActiveJsAnalyzerId(newId);
      setWorkbenchOpen(true);
      setWorkbenchTab("js_studio");
      await executeJsAnalyzer(addAnalyzer(activeTab, newAn), newId, tpl.source);
      notify(`Added ${tpl.name} and opened in JS Studio`);
      return;
    }

    const newId = `an-${kind}-${Date.now()}`;
    const channels = pickDefaultDecoderChannels(kind, activeTab.channels);
    const options = getDefaultDecoderOptions(kind);
    const labelMap: Record<"uart" | "spi" | "i2c" | "can" | "onewire" | "i2s" | "swd", string> = {
      uart: "UART",
      spi: "SPI",
      i2c: "I2C",
      can: "CAN",
      onewire: "1-Wire",
      i2s: "I2S",
      swd: "SWD",
    };
    const newAn: AnalyzerInstance = {
      id: newId,
      decoderId: kind,
      name: `${labelMap[kind]} (${activeTab.analyzers.length + 1})`,
      kind: "native",
      enabled: true,
      expanded: true,
      radix: kind === "uart" ? "ascii" : "hex",
      channels,
      options,
      elapsedMs: 0,
      frames: [],
      rowLabels: getNativeRowLabels(kind, labelMap[kind]),
    };
    updateTab(tabId, (t) => addAnalyzer(t, newAn));
    setInspectorPanel("analyzers");
    setNewlyAddedAnalyzerId(newId);
    if (kind === "uart" && channels.rx === undefined) {
      notify("Select the UART data channel to start decoding.");
      return;
    }
    setDecodingAnalyzerId(newId);

    try {
      const outcome = await runAnalyzer(tabId, [...activeTab.analyzers, newAn], newAn, {
        freshData: false,
      });
      if (outcome.cancelled) return;
      updateTab(tabId, (t) => applyAnalyzerResults(t, [outcome.analyzer], new Set([newId])));
      if (outcome.error) {
        notify(`${labelMap[kind]} decode error: ${outcome.error}`);
      } else if (outcome.truncated) {
        notify(
          `Added ${labelMap[kind]} decoder (first ${outcome.analyzer.frames.length.toLocaleString()} frames — display limit reached)`
        );
      } else {
        notify(
          `Added ${labelMap[kind]} decoder (${outcome.analyzer.frames.length.toLocaleString()} frames) — adjust pins in right panel`
        );
      }
    } finally {
      setDecodingAnalyzerId((cur) => (cur === newId ? null : cur));
    }
  };

  const { handlePopOutJsStudio } = useJsStudioSync({
    activeTab,
    activeJsAnalyzerId,
    autoRunJs,
    theme,
    standaloneSourceForcedRef,
    setWorkbenchOpen,
    setActiveJsAnalyzerId,
    setAutoRunJs,
    setTheme,
    handleAddAnalyzer,
    executeJsAnalyzer,
    handleLoadJsTemplate,
    handleUpdateJsSource,
    jumpToSample,
    notify,
  });

  const handleUpdateAnalyzerConfig = async (
    id: string,
    nextChannels: Record<string, number>,
    rawNextOptions: Record<string, unknown>
  ) => {
    if (!activeTab) return;
    const target = activeTab.analyzers.find((a) => a.id === id);
    if (!target || target.kind !== "native") return;

    const tabId = activeTab.id;
    const patch = {
      channels: nextChannels,
      options: normalizeNativeOptions(target.decoderId, rawNextOptions),
    };

    // Optimistically reflect pin & option changes immediately in the config UI
    updateTab(tabId, (t) => patchAnalyzer(t, id, patch));
    setDecodingAnalyzerId(id);

    try {
      // Re-decode this analyzer, then everything stacked on it (at any depth).
      const stack = patchAnalyzer(activeTab, id, patch).analyzers;
      const ids = withDescendantIds(stack, id);
      const { analyzers: results, errors, cancelledIds, truncated } = await rerunAnalyzers(
        tabId,
        stack,
        {
          freshData: false,
          only: ids,
        }
      );
      const idsToApply = new Set([...ids].filter((aid) => !cancelledIds.has(aid)));
      if (idsToApply.size > 0) {
        updateTab(tabId, (t) => applyAnalyzerResults(t, results, idsToApply));
      }
      if (errors.length > 0) {
        notify(`Decoder config error: ${errors[0].message}`);
      } else if (truncated.length > 0) {
        notify(
          `${truncated[0].name} output capped at ${truncated[0].frameCount.toLocaleString()} frames`
        );
      }
    } catch (err) {
      notify(`Decoder config error: ${String(err)}`);
    } finally {
      setDecodingAnalyzerId((cur) => (cur === id ? null : cur));
    }
  };

  const handleCancelDecode = (analyzerId: string) => {
    if (!activeTab) return;
    void cancelDecode(activeTab.id, analyzerId);
    setDecodingAnalyzerId((cur) => (cur === analyzerId ? null : cur));
  };

  const handleToggleAnalyzerEnabled = (id: string) => {
    if (!activeTab) return;
    const target = activeTab.analyzers.find((a) => a.id === id);
    if (!target) return;
    const enabled = !target.enabled;
    if (!enabled) {
      void cancelDecode(activeTab.id, id);
    }
    updateTab(activeTab.id, (t) => setAnalyzerEnabled(t, id, enabled));
    if (enabled && target.frames.length === 0) {
      // Disabled analyzers are skipped when new data arrives, so decode on enable.
      void executeJsAnalyzer(setAnalyzerEnabled(activeTab, id, true), id);
    }
  };

  const handleDeleteAnalyzer = (id: string) => {
    if (!activeTab) return;
    const removedIds = analyzerTreeIds(activeTab, id);
    for (const rid of removedIds) {
      void cancelDecode(activeTab.id, rid);
    }
    for (const a of activeTab.analyzers) {
      if (removedIds.has(a.id) && a.watching) void unwatchJsFile(activeTab.id, a.id);
    }
    if (activeJsAnalyzerId && removedIds.has(activeJsAnalyzerId)) {
      setActiveJsAnalyzerId(null);
    }
    updateTab(activeTab.id, (t) => removeAnalyzerTree(t, id));
    if (removedIds.size > 1) {
      notify(`Deleted analyzer and ${removedIds.size - 1} stacked decoder(s)`);
    }
  };

  // Re-stack a JS HLA on another decoder; the new chain is decoded immediately.
  const handleSetAnalyzerParent = (id: string, parentId: string | undefined) => {
    if (!activeTab) return;
    const updated = setAnalyzerParent(activeTab, id, parentId);
    if (updated === activeTab) return;
    updateTab(activeTab.id, (t) => setAnalyzerParent(t, id, parentId));
    void executeJsAnalyzer(updated, id);
  };

  const handleAddMarkerAtCursorA = () => {
    const now = Date.now();
    updateActiveTab((t) => addMarker(t, t.cursorA.sample, now));
  };

  const handleChangeDock = (nextDock: WorkbenchDock) => {
    setWorkbenchDock(nextDock);
    if (nextDock === "right" && window.innerWidth < 1280 && inspectorPanel !== null) {
      setInspectorPanel(null);
    }
  };

  const pendingCloseTab =
    pendingCloseTabId !== null ? (tabs.find((t) => t.id === pendingCloseTabId) ?? null) : null;

  const shellDropHandlers = {
    onDragOver: (e: React.DragEvent) => {
      e.preventDefault();
      setDragOverFile(true);
    },
    onDragLeave: () => setDragOverFile(false),
    onDrop: (e: React.DragEvent) => {
      e.preventDefault();
      setDragOverFile(false);
      const file = e.dataTransfer.files?.[0];
      if (file) {
        if (file.name.toLowerCase().endsWith(".sr")) {
          void handleOpenSrFileObject(file);
        } else {
          notify(`Unsupported drop file ${file.name} — drop a .sr capture archive`);
        }
      }
    },
  };

  // Hidden local file picker for browser fallback Open .sr
  const srFileInput = (
    <input
      ref={fileInputRef}
      type="file"
      accept=".sr"
      style={{ display: "none" }}
      onChange={(e) => {
        const file = e.target.files?.[0];
        if (file) void handleOpenSrFileObject(file);
        e.target.value = "";
      }}
    />
  );

  const toggleTheme = () =>
    setTheme((prev) => {
      const next = prev === "dark" ? "light" : "dark";
      document.documentElement.setAttribute("data-theme", next);
      return next;
    });

  // Keyboard navigation while the waveform has focus (see utils/keyboard.ts).
  const handleWaveformKeyAction = (action: WaveformKeyAction) => {
    updateActiveTab((t) => {
      switch (action.type) {
        case "pan":
          return panViewport(t, action.fraction);
        case "zoom":
          return zoomViewport(t, action.factor);
        case "jump":
          return jumpViewportTo(t, action.to);
        case "nudge":
          return nudgeCursor(t, action.cursor, action.delta);
      }
    });
  };

  paletteActionsRef.current = {
    openFile: () => void handleOpenSrFile(),
    save: () => void handleSaveSrFile(),
    startCapture: () => capture.start(),
    stopCapture: () => capture.stop(),
    newLive: () => void handleNewTab("live"),
    openDemo: () => void handleNewTab("demo"),
    openExport: () => setExportOpen(true),
    addDecoder: (kind) => void handleAddAnalyzer(kind),
    toggleTheme,
    zoomToFit: () => updateActiveTab(zoomToFit),
    addMarker: handleAddMarkerAtCursorA,
    openTriggerMatrix: () => setTriggerDrawerOpen(true),
    toggleWorkbench: () => setWorkbenchOpen((v) => !v),
    closeTab: handleCloseTab,
    selectTab: setActiveTabId,
    jumpToSample: (sample) => jumpToSample(sample),
    selectGlitch: handleSelectGlitch,
  };

  const commandPalette = paletteOpen && (
    <CommandPaletteHost
      tabs={tabs}
      activeTab={activeTab}
      isCapturing={isCapturing}
      theme={theme}
      actionsRef={paletteActionsRef}
      onSelectFrame={handleNavigateToFrame}
      onClose={() => setPaletteOpen(false)}
    />
  );

  // Pending crash recovery banner (non-intrusive, dismissible)
  const crashBanner = pendingCrashes.length > 0 && !crashBannerDismissed && latestCrash && (
    <CrashReportBanner
      crash={latestCrash}
      pendingCount={pendingCrashes.length}
      canSend={Boolean(telemetryStatus?.effective_enabled && !latestCrash.telemetry_sent)}
      onExport={activeTab ? () => setDiagnosticsOpen(true) : undefined}
      onSend={() => void handleSendCrashReport()}
      onDismiss={() => void handleDismissCrashBanner()}
    />
  );

  const recoveryBanner = (
    <CaptureRecoveryBanner
      captures={recovery.offered}
      busy={recovery.busy}
      onRestore={recovery.restoreAll}
      onDiscard={recovery.discardAll}
      onLater={recovery.postpone}
    />
  );

  const srLoadOverlay = loadingSr && <SrLoadOverlay loadingSr={loadingSr} />;

  // TELEMETRY CONSENT MODAL (first-run opt-in / settings info)
  const telemetryModal = telemetryModalMode !== null && telemetryStatus !== null && (
    <TelemetryConsentModal
      status={telemetryStatus}
      mode={telemetryModalMode}
      onDecide={(decision) => void handleTelemetryDecision(decision)}
      onClose={() => setTelemetryModalMode(null)}
    />
  );

  // DRAG-AND-DROP .SR OVERLAY
  const dropOverlay = dragOverFile && (
    <div
      className="modal-backdrop"
      style={{ pointerEvents: "none", border: "2px dashed var(--accent)" }}
    >
      <div className="modal-panel" style={{ width: 340, padding: 24, textAlign: "center" }}>
        <strong style={{ fontSize: 14 }}>Drop .sr Capture Archive to Open</strong>
        <span style={{ fontSize: 12, color: "var(--text-secondary)", marginTop: 6 }}>
          Opens in a new read-only archive tab with embedded session support.
        </span>
      </div>
    </div>
  );

  // TOAST FEEDBACK
  const toastBanner = toast && (
    <div className="toast-banner" role="status">
      <span className="status-dot ok" />
      <span>{toast}</span>
    </div>
  );

  // Unsaved-changes confirmation before a tab is closed
  const closeConfirmModal = pendingCloseTab && (
    <CloseTabConfirmModal
      tabTitle={pendingCloseTab.title}
      capturing={capturingTabId === pendingCloseTab.id}
      unsaved={pendingCloseTab.dirty}
      onCancel={() => setPendingCloseTabId(null)}
      onDiscard={() => performCloseTab(pendingCloseTab.id)}
      onSaveAndClose={() => {
        const closingId = pendingCloseTab.id;
        void saveTab(closingId).then((result) => {
          if (result === "saved") performCloseTab(closingId);
          else if (result === "saved_but_changed") {
            notify("Saved, but the tab changed meanwhile — it stays open so nothing is lost");
            setPendingCloseTabId((cur) => (cur === closingId ? null : cur));
          }
        });
      }}
    />
  );

  // Unsaved-changes confirmation before the app quits
  const quitConfirmModal = pendingQuit && (
    <QuitConfirmModal
      tabs={pendingQuit.tabs}
      saving={pendingQuit.saving}
      onCancel={cancelQuit}
      onDiscard={quitWithoutSaving}
      onSaveAll={saveAllAndQuit}
    />
  );

  if (!activeTab) {
    if (booting) {
      return (
        <div
          className="app-shell"
          style={{ alignItems: "center", justifyContent: "center", fontSize: 13, color: "var(--text-secondary)" }}
        >
          Initializing Bus Badger logic analyzer engine…
        </div>
      );
    }
    // Honest empty state: nothing is open until the user opens, captures or asks for the demo.
    return (
      <div className="app-shell" {...shellDropHandlers}>
        {srFileInput}
        <TopTabBar
          tabs={tabs}
          activeTabId=""
          theme={theme}
          onSelectTab={setActiveTabId}
          onCloseTab={handleCloseTab}
          onNewLiveTab={() => void handleNewTab("live")}
          onNewDemoTab={() => void handleNewTab("demo")}
          onOpenSrFile={() => void handleOpenSrFile()}
          onOpenExport={() => notify("Nothing to export yet — open or capture a session first")}
          onOpenDiagnostics={() =>
            notify("Open or capture a session first to export diagnostics")
          }
          onToggleTheme={toggleTheme}
        />
        {recoveryBanner}
        {crashBanner}
        {srLoadOverlay}
        <EmptyWorkspace
          isDesktop={isTauriRuntime()}
          detectedHardware={availableDevices
            .filter((d) => d.driver_id !== "demo")
            .map((d) => d.model)}
          onOpenFile={() => void handleOpenSrFile()}
          onNewLive={() => void handleNewTab("live")}
          onOpenDemo={() => void handleNewTab("demo")}
        />
        {commandPalette}
        {telemetryModal}
        {dropOverlay}
        {toastBanner}
      </div>
    );
  }

  const cliCommand = buildCliCommand(activeTab);
  const activeDevice =
    availableDevices.find((d) => d.id === activeTab.hardware.deviceId) ?? null;
  const maxTriggerStages = getMaxTriggerStages(activeDevice);

  return (
    <div className="app-shell" {...shellDropHandlers}>
      {srFileInput}

      {/* Hidden local JS script picker for browser fallback */}
      <input
        ref={jsFileInputRef}
        type="file"
        accept=".js,.mjs"
        style={{ display: "none" }}
        onChange={(e) => {
          handlePickedJsFile(e.target.files?.[0]);
          e.target.value = "";
        }}
      />

      {/* ROW 1: Top Document Tab & Utility Bar */}
      <TopTabBar
        tabs={tabs}
        activeTabId={activeTab.id}
        theme={theme}
        onSelectTab={setActiveTabId}
        onCloseTab={handleCloseTab}
        onNewLiveTab={() => void handleNewTab("live")}
        onNewDemoTab={() => void handleNewTab("demo")}
        onOpenSrFile={() => void handleOpenSrFile()}
        onOpenExport={() => setExportOpen(true)}
        onOpenDiagnostics={() => setDiagnosticsOpen(true)}
        onToggleTheme={toggleTheme}
      />

      {recoveryBanner}
      {crashBanner}
      {srLoadOverlay}

      {/* ROW 2: Tab-Scoped Contextual Hardware / Offline Archive Bar */}
      <ContextualBar
        tab={activeTab}
        availableDevices={availableDevices}
        hostMemoryBudgetBytes={effectiveBudgetForTab(activeTab)}
        isCapturing={isCapturing && capturingTabId === activeTab.id}
        captureProgress={
          captureProgress?.sessionId === activeTab.id ? captureProgress : null
        }
        triggerDrawerOpen={triggerDrawerOpen}
        onToggleTriggerDrawer={() => setTriggerDrawerOpen((v) => !v)}
        onSelectDevice={handleSelectDevice}
        onRescanDevices={handleRescanDevices}
        onUpdateHardware={(patch: Partial<HardwareAcquisitionSettings>) =>
          updateActiveTab((t) => {
            const dev =
              availableDevices.find((d) => d.id === t.hardware.deviceId) ??
              availableDevices.find((d) => d.driver_id === "demo") ??
              null;
            const merged = { ...t.hardware, ...patch };
            const nextHw = sanitizeHardwareSettings(merged, dev, {
              prevRateHz:
                patch.sampleRateHz !== undefined ? t.hardware.sampleRateHz : undefined,
              hostMemoryBudgetBytes: effectiveBudgetForTab(t),
            });
            return applyHardwareSettings(t, nextHw);
          })
        }
        onToggleTriggerEnabled={() => updateActiveTab(toggleTriggerEnabled)}
        onClearTrigger={() => updateActiveTab(clearTrigger)}
        onStartCapture={(mode) => capture.start(mode)}
        onStopCapture={capture.stop}
        onForceTrigger={capture.forceTrigger}
        onSaveSr={() => void handleSaveSrFile()}
        onOpenSr={() => void handleOpenSrFile()}
        onReCaptureLive={() => void handleNewTab("live")}
      />

      {/* Expandable Hardware Trigger Matrix Drawer (stage limit comes from the device) */}
      {triggerDrawerOpen && activeTab.kind !== "file" && (
        <TriggerMatrixDrawer
          channels={activeTab.channels.slice(0, activeTab.hardware.channelTier)}
          trigger={activeTab.hardware.trigger}
          maxStages={maxTriggerStages}
          deviceName={activeTab.hardware.deviceName}
          onChange={(nextTrig) => updateActiveTab((t) => setTriggerConfig(t, nextTrig))}
          onClose={() => setTriggerDrawerOpen(false)}
        />
      )}

      {/* MAIN WORKSPACE BODY */}
      <div className="workspace-body">
        <div className="center-column">
          {/* ROW 3: Minimap & Channel Control Strip */}
          <MinimapStrip
            tab={activeTab}
            theme={theme}
            gutterWidth={gutterWidth}
            channelFilter={channelFilter}
            compactRows={compactRows}
            activeGlitchIndex={activeGlitchIndex}
            onChannelFilterChange={setChannelFilter}
            onToggleCompactRows={() => setCompactRows((v) => !v)}
            onToggleChannelVisible={(chIdx) =>
              updateActiveTab((t) => toggleChannelVisible(t, chIdx))
            }
            onShowAllChannels={() => updateActiveTab(showAllChannels)}
            onHideIdleChannels={() => updateActiveTab(hideIdleChannels)}
            onViewportChange={(start, end, record) =>
              updateActiveTab((t) => setViewport(t, start, end, Boolean(record)))
            }
            onJumpToTrigger={() => {
              if (activeTab.triggerSample !== null) jumpToSample(activeTab.triggerSample);
            }}
            onZoomFit={() => updateActiveTab(zoomToFit)}
            onZoomOneToOne={() => {
              const mid = (activeTab.viewport.startSample + activeTab.viewport.endSample) / 2;
              jumpToSample(
                mid,
                Math.max(80, Math.round(canvasRef.current?.clientWidth || 900))
              );
            }}
            onToggleCursors={() => updateActiveTab(toggleCursors)}
            onToggleSnap={() =>
              updateActiveTab(toggleSnap)
            }
            onStepGlitch={handleStepGlitch}
            onUpdateGlitchConfig={handleUpdateGlitchConfig}
          />

          {/* CENTER WAVEFORM + STACKED DECODER CANVAS */}
          <WaveformViewport
            tab={inspectedTab ?? activeTab}
            theme={theme}
            gutterWidth={gutterWidth}
            compactRows={compactRows}
            showSampleDots={showSampleDots}
            channelFilter={channelFilter}
            selectedFrameId={selectedFrameId}
            activeGlitchId={
              activeGlitchIndex >= 0 ? activeTab.glitches[activeGlitchIndex]?.id ?? null : null
            }
            canvasRef={canvasRef}
            onSelectGlitch={handleSelectGlitch}
            onGutterWidthChange={setGutterWidth}
            onViewportChange={(start, end, record) =>
              updateActiveTab((t) => setViewport(t, start, end, Boolean(record)))
            }
            onMoveCursor={(which, sample, snappedChannel, snappedEdge) =>
              updateActiveTab((t) => moveCursor(t, which, sample, snappedChannel, snappedEdge))
            }
            onToggleGroupCollapsed={(gid) =>
              updateActiveTab((t) => toggleGroupCollapsed(t, gid))
            }
            onRenameChannel={(chIdx, nextName) => {
              void capture.renameChannel(activeTab.id, chIdx, nextName);
              updateActiveTab((t) => renameChannel(t, chIdx, nextName));
            }}
            onCycleChannelColor={(chIdx) => updateActiveTab((t) => cycleChannelColor(t, chIdx))}
            onCycleChannelTrigger={(chIdx) =>
              updateActiveTab((t) => cycleChannelTrigger(t, chIdx))
            }
            onCycleAnalyzerRadix={(analyzerId) =>
              updateActiveTab((t) => cycleAnalyzerRadix(t, analyzerId))
            }
            onSelectFrame={(frame) => setSelectedFrameId(frame.id)}
            onZoomToCursors={() => updateActiveTab(zoomToCursors)}
            onAddMarkerAtCursorA={handleAddMarkerAtCursorA}
            onKeyboardAction={handleWaveformKeyAction}
            onAddMarkerAtSample={(sample) => {
              const now = Date.now();
              updateActiveTab((t) => addMarker(t, sample, now));
            }}
            onRemoveMarker={(id) => updateActiveTab((t) => removeMarker(t, id))}
            onMoveMarker={(id, sample) => updateActiveTab((t) => moveMarker(t, id, sample))}
            onJumpToSample={(sa) => jumpToSample(sa)}
            onEditJsAnalyzer={(id) => {
              setActiveJsAnalyzerId(id);
              setWorkbenchOpen(true);
              setWorkbenchTab("js_studio");
            }}
          />

          {/* BOTTOM-DOCKED WORKBENCH */}
          {workbenchOpen && workbenchDock === "bottom" && (
            <BottomWorkbench
              tab={inspectedTab ?? activeTab}
              theme={theme}
              activeTab={workbenchTab}
              dock={workbenchDock}
              height={workbenchHeight}
              width={workbenchWidth}
              filterState={workbenchFilterState}
              onFilterStateChange={handleWorkbenchFilterChange}
              onAddJsAnalyzer={(kind) => void handleAddAnalyzer(kind)}
              onResizeWidth={(w) =>
                setWorkbenchWidth(
                  Math.max(
                    300,
                    Math.min(Math.min(640, Math.floor(window.innerWidth * 0.48)), w)
                  )
                )
              }
              selectedFrameId={selectedFrameId}
              activeJsAnalyzerId={activeJsAnalyzerId}
              autoRunJs={autoRunJs}
              onSelectTab={setWorkbenchTab}
              onChangeDock={handleChangeDock}
              onPopOutJsStudio={handlePopOutJsStudio}
              onClose={() => setWorkbenchOpen(false)}
              onResizeHeight={setWorkbenchHeight}
              onSelectFrame={handleNavigateToFrame}
              onSelectJsAnalyzer={setActiveJsAnalyzerId}
              onUpdateJsSource={handleUpdateJsSource}
              onRunJsAnalyzer={(id) => void executeJsAnalyzer(activeTab, id)}
              onToggleAutoRunJs={() => setAutoRunJs((v) => !v)}
              onLoadJsTemplate={handleLoadJsTemplate}
              onOpenWatchJsFile={(id) => void handleOpenWatchJsFile(id)}
              onUnwatchJsFile={(id) => void handleUnwatchJsFile(id)}
              onSaveJsFile={(id) => void handleSaveJsFile(id)}
              onJumpToSample={(sa, span) => jumpToSample(sa, span ?? 8000)}
              onNotify={notify}
            />
          )}
        </div>

        {/* RIGHT-DOCKED WORKBENCH (for ultrawide JS Studio) */}
        {workbenchOpen && workbenchDock === "right" && (
          <BottomWorkbench
            tab={inspectedTab ?? activeTab}
            theme={theme}
            activeTab={workbenchTab}
            dock={workbenchDock}
            height={workbenchHeight}
            width={workbenchWidth}
            filterState={workbenchFilterState}
            onFilterStateChange={handleWorkbenchFilterChange}
            onAddJsAnalyzer={(kind) => void handleAddAnalyzer(kind)}
            onResizeWidth={(w) =>
              setWorkbenchWidth(
                Math.max(
                  300,
                  Math.min(Math.min(640, Math.floor(window.innerWidth * 0.48)), w)
                )
              )
            }
            selectedFrameId={selectedFrameId}
            activeJsAnalyzerId={activeJsAnalyzerId}
            autoRunJs={autoRunJs}
            onSelectTab={setWorkbenchTab}
            onChangeDock={handleChangeDock}
            onPopOutJsStudio={handlePopOutJsStudio}
            onClose={() => setWorkbenchOpen(false)}
            onResizeHeight={setWorkbenchHeight}
            onSelectFrame={handleNavigateToFrame}
            onSelectJsAnalyzer={setActiveJsAnalyzerId}
            onUpdateJsSource={handleUpdateJsSource}
            onRunJsAnalyzer={(id) => void executeJsAnalyzer(activeTab, id)}
            onToggleAutoRunJs={() => setAutoRunJs((v) => !v)}
            onLoadJsTemplate={handleLoadJsTemplate}
            onOpenWatchJsFile={(id) => void handleOpenWatchJsFile(id)}
            onUnwatchJsFile={(id) => void handleUnwatchJsFile(id)}
            onSaveJsFile={(id) => void handleSaveJsFile(id)}
            onJumpToSample={(sa, span) => jumpToSample(sa, span ?? 8000)}
            onNotify={notify}
          />
        )}

        {/* RIGHT COLLAPSIBLE INSPECTOR + CANONICAL 4-ICON RAIL (+ 1 SETTINGS) */}
        <RightInspector
          tab={activeTab}
          tabs={tabs}
          theme={theme}
          activePanel={inspectorPanel}
          mcpTargetTabId={mcpTargetTabId}
          acquiring={captureProgress?.sessionId === activeTab.id}
          mcpConnected={isMcpBridgeAvailable()}
          mcpAllowLiveCapture={mcpAllowLiveCapture}
          mcpLog={mcpLog}
          availableDevices={availableDevices}
          compactRows={compactRows}
          autoRunJs={autoRunJs}
          showSampleDots={showSampleDots}
          newlyAddedAnalyzerId={newlyAddedAnalyzerId}
          decodingAnalyzerId={decodingAnalyzerId}
          onSelectPanel={setInspectorPanel}
          onSelectDevice={handleSelectDevice}
          onRescanDevices={handleRescanDevices}
          onToggleAnalyzerEnabled={handleToggleAnalyzerEnabled}
          onUpdateAnalyzerConfig={handleUpdateAnalyzerConfig}
          onSetCanStatusRow={(id, showCanStatusRow) =>
            updateActiveTab((t) => patchAnalyzer(t, id, { showCanStatusRow }))
          }
          onAddAnalyzer={handleAddAnalyzer}
          onDeleteAnalyzer={handleDeleteAnalyzer}
          onCancelDecode={handleCancelDecode}
          onSetAnalyzerParent={handleSetAnalyzerParent}
          onEditJsAnalyzer={(id) => {
            setActiveJsAnalyzerId(id);
            setWorkbenchOpen(true);
            setWorkbenchTab("js_studio");
          }}
          maxTriggerStages={maxTriggerStages}
          onCreateGroup={() => {
            const id = `grp-${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 6)}`;
            updateActiveTab((t) => createGroup(t, { id }));
          }}
          onRenameGroup={(gid, name) => updateActiveTab((t) => renameGroup(t, gid, name))}
          onDeleteGroup={(gid) => updateActiveTab((t) => deleteGroup(t, gid))}
          onAssignChannelGroup={(chIdx, gid) =>
            updateActiveTab((t) => assignChannelToGroup(t, chIdx, gid))
          }
          onOpenTriggerDrawer={() => setTriggerDrawerOpen(true)}
          onAddMarkerAtCursorA={handleAddMarkerAtCursorA}
          onRemoveMarker={(id) => updateActiveTab((t) => removeMarker(t, id))}
          onJumpToSample={(sa) => jumpToSample(sa, 8000)}
          onMcpJumpToSample={(sa) => {
            const targetId =
              mcpTargetTabId && tabs.some((t) => t.id === mcpTargetTabId)
                ? mcpTargetTabId
                : activeTab.id;
            if (targetId !== activeTab.id) setActiveTabId(targetId);
            jumpToSampleInTab(targetId, sa, 8000);
          }}
          onChangeMcpTargetTab={setMcpTargetTabId}
          onToggleMcpLiveCapture={handleToggleMcpLiveCapture}
          onSimulateMcpCall={handleSimulateMcpCall}
          onToggleTheme={() => setTheme((t) => (t === "dark" ? "light" : "dark"))}
          onToggleCompactRows={() => setCompactRows((v) => !v)}
          onToggleAutoRunJs={() => setAutoRunJs((v) => !v)}
          onToggleShowSampleDots={() => setShowSampleDots((v) => !v)}
          onNotify={notify}
          telemetryStatus={telemetryStatus}
          onToggleTelemetry={() => void handleToggleTelemetry()}
          onOpenDiagnostics={() => setDiagnosticsOpen(true)}
          onOpenTelemetryInfo={() => setTelemetryModalMode("info")}
        />
      </div>

      {/* DEDICATED 26PX BOTTOM INSTRUMENT STATUS BAR */}
      <StatusBar
        tab={activeTab}
        workbenchOpen={workbenchOpen}
        workbenchTab={workbenchTab}
        mcpConnected={isMcpBridgeAvailable()}
        onToggleWorkbenchTab={(target) => {
          if (workbenchOpen && workbenchTab === target) {
            setWorkbenchOpen(false);
          } else {
            setWorkbenchOpen(true);
            setWorkbenchTab(target);
          }
        }}
        onCopyCli={() => {
          void (async () => {
            try {
              await navigator.clipboard.writeText(cliCommand);
              notify(`Copied CLI: ${cliCommand}`);
            } catch {
              notify("Clipboard write failed — copy the CLI command manually", {
                reportTelemetry: false,
              });
            }
          })();
        }}
        onOpenMcpPanel={() => setInspectorPanel((p) => (p === "mcp" ? null : "mcp"))}
      />

      {/* EXPORT & SHARE MODAL */}
      {exportOpen && (
        <ExportModal
          tab={activeTab}
          canvasRef={canvasRef}
          cliCommand={cliCommand}
          onSaveSr={handleSaveSrFile}
          onExportCapture={handleExportCapture}
          onClose={() => setExportOpen(false)}
          onNotify={notify}
        />
      )}

      {telemetryModal}

      {/* DIAGNOSTICS & REPORT BUG MODAL */}
      {diagnosticsOpen && (
        <DiagnosticsModal
          tab={activeTab}
          pendingCrashes={pendingCrashes}
          viewportStart={activeTab.viewport.startSample}
          viewportEnd={activeTab.viewport.endSample}
          onClose={() => setDiagnosticsOpen(false)}
          onNotify={notify}
        />
      )}

      {/* FX2LP FIRMWARE INSTALL MODAL */}
      {firmwarePrompt && (
        <FirmwareInstallModal
          payload={firmwarePrompt.payload}
          onClose={() => setFirmwarePrompt(null)}
          onInstalled={(res) => {
            const retryMode = firmwarePrompt.retryMode;
            setFirmwarePrompt(null);
            notify(
              `Installed ${res.installed_files.length} FX2LAFW firmware file(s) — retrying capture…`
            );
            window.setTimeout(() => {
              capture.start(retryMode);
            }, 40);
          }}
        />
      )}

      {closeConfirmModal}
      {quitConfirmModal}
      {commandPalette}
      {dropOverlay}
      {toastBanner}
    </div>
  );
}
