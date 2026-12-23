import {
  useCallback,
  useEffect,
  useLayoutEffect,
  useMemo,
  useReducer,
  useRef,
  useState,
} from "react";
import {
  cancelDecode,
  closeSession,
  dismissCrashReport,
  exportCaptureFile,
  findGlitches,
  getHostMemoryInfo,
  getMcpAllowLiveCapture,
  getRecentMcpActivity,
  getTelemetryStatus,
  listPendingCrashReports,
  isMcpBridgeAvailable,
  isPathNotAllowedError,
  isTauriRuntime,
  listDevices,
  logFrontendEvent,
  onCaptureProgress,
  onJsFileChanged,
  onMcpActivity,
  onNativeFileDrop,
  onSrLoadProgress,
  parseFirmwareRequiredError,
  pickOpenJsPath,
  pickOpenSrPath,
  pickSavePath,
  renameChannelBackend,
  runBackendCapture,
  saveSrFile,
  sendCrashReportTelemetry,
  setMcpAllowLiveCapture as persistMcpAllowLiveCapture,
  setTelemetryDecision,
  stopCapture,
  triggerTestMcpActivity,
  unwatchJsFile,
  watchJsFile,
  writeTextFile,
  type BackendDeviceInfo,
  type CaptureProgressEvent,
  type CrashReport,
  type FirmwareRequiredPayload,
  type HostMemoryInfo,
  type SrLoadProgressEvent,
  type TelemetryStatus,
} from "./backend/api";
import { BottomWorkbench } from "./components/BottomWorkbench";
import { CloseTabConfirmModal } from "./components/CloseTabConfirmModal";
import { CommandPaletteHost } from "./components/CommandPalette";
import { ContextualBar } from "./components/ContextualBar";
import { DiagnosticsModal } from "./components/DiagnosticsModal";
import { EmptyWorkspace } from "./components/EmptyWorkspace";
import { ExportModal } from "./components/ExportModal";
import { FirmwareInstallModal } from "./components/FirmwareInstallModal";
import { MinimapStrip } from "./components/MinimapStrip";
import { RightInspector } from "./components/RightInspector";
import {
  JS_STUDIO_CHANNEL,
  type JsStudioSyncSnapshot,
} from "./components/StandaloneJsStudio";
import { StatusBar } from "./components/StatusBar";
import { TelemetryConsentModal } from "./components/TelemetryConsentModal";
import { TopTabBar } from "./components/TopTabBar";
import { TriggerMatrixDrawer } from "./components/TriggerMatrixDrawer";
import { WaveformViewport } from "./components/WaveformViewport";
import {
  mergeRunResults,
  rerunAnalyzers,
  runAnalyzer,
  withDescendantIds,
} from "./state/analyzerRunner";
import {
  addAnalyzer,
  addMarker,
  analyzerTreeIds,
  applyAnalyzerResults,
  applyCaptureProgress,
  applyDemoCaptureResult,
  applyHardwareCaptureResult,
  applyHardwareSettings,
  assignChannelToGroup,
  beginHardwareCapture,
  centerViewportOn,
  clearTrigger,
  createGroup,
  cycleAnalyzerRadix,
  cycleChannelColor,
  cycleChannelTrigger,
  deleteGroup,
  EMPTY_TABS_STATE,
  emptyTriggerStage,
  hideIdleChannels,
  jumpViewportTo,
  markSaved,
  moveCursor,
  moveMarker,
  nudgeCursor,
  panViewport,
  patchAnalyzer,
  removeAnalyzerTree,
  removeMarker,
  renameChannel,
  renameGroup,
  restoreAfterFailedCapture,
  setAnalyzerEnabled,
  setAnalyzerParent,
  setGlitches,
  setTriggerConfig,
  setViewport,
  showAllChannels,
  switchDevice,
  tabsReducer,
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
import {
  createDemoTab,
  createReadyHardwareTab,
  hydrateLoadedSrBytes,
  hydrateLoadedSrTab,
  isDemoDeviceId,
  pathBasename,
  selectGlitchChannels,
} from "./state/tabFactory";
import { buildLlmDecoderPrompt, JS_TEMPLATES } from "./templates/jsTemplates";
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
import { getSyntheticCapture } from "./backend/browserFallback";
import { serializeSessionJson } from "./utils/sessionFile";
import { buildSrArchiveBytes } from "./utils/srWriter";
import { getMaxTriggerStages, toBackendTriggerSpec } from "./utils/triggerSpec";
import {
  appendWarnings,
  captureToastMessage,
  isCaptureFault,
  toastDurationMs,
} from "./utils/captureMessages";
import type { PaletteActions } from "./utils/commandPalette";
import {
  cycleTabId,
  globalShortcut,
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
  McpActivityEntry,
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

function buildCliCommand(tab: CaptureTab): string {
  const decodeSuffix = (file: string) =>
    tab.analyzers
      .filter((a) => a.enabled)
      .map((a) =>
        a.kind === "native"
          ? `bus-badger-cli decode ${file} --decoder ${a.decoderId}`
          : `bus-badger-cli decode ${file} --script ${a.fileName ?? `${a.decoderId}.js`}`
      )
      .join(" && ");

  if (tab.kind === "file") {
    const suffix = decodeSuffix(tab.title);
    return suffix || `bus-badger-cli info ${tab.title}`;
  }
  const hw = tab.hardware;
  const depthFlag = hw.continuous ? "--continuous" : `--samples ${hw.sampleCount}`;
  const capture = `bus-badger-cli capture --device ${hw.deviceId} --rate ${hw.sampleRateHz} ${depthFlag} --vth ${hw.vthVolts} -o capture.sr`;
  const suffix = decodeSuffix("capture.sr");
  return suffix ? `${capture} && ${suffix}` : capture;
}

interface SrLoadingState {
  sessionId: string;
  fileName: string;
  phase: SrLoadProgressEvent["phase"];
  chunksDone: number;
  chunksTotal: number;
  percent: number;
}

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
  const [tabsState, dispatchTabs] = useReducer(tabsReducer, EMPTY_TABS_STATE);
  const tabs = tabsState.tabs;
  const activeTabId = tabsState.activeTabId;
  const updateTab = useCallback(
    (id: string, update: (tab: CaptureTab) => CaptureTab) =>
      dispatchTabs({ type: "tab_updated", id, update }),
    []
  );
  const openTab = useCallback(
    (tab: CaptureTab) => dispatchTabs({ type: "tab_opened", tab }),
    []
  );
  const setActiveTabId = useCallback(
    (id: string) => dispatchTabs({ type: "tab_selected", id }),
    []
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
  const [isCapturing, setIsCapturing] = useState<boolean>(false);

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
  const [capturingTabId, setCapturingTabId] = useState<string | null>(null);

  const [autoRunJs, setAutoRunJs] = useState<boolean>(() =>
    readPersistedBool("bus-badger-auto-run-js", true)
  );
  const [exportOpen, setExportOpen] = useState<boolean>(false);
  const [telemetryStatus, setTelemetryStatus] = useState<TelemetryStatus | null>(null);
  const [telemetryModalMode, setTelemetryModalMode] =
    useState<"first_run" | "info" | null>(null);
  const [diagnosticsOpen, setDiagnosticsOpen] = useState<boolean>(false);
  const [pendingCrashes, setPendingCrashes] = useState<CrashReport[]>([]);
  const [crashBannerDismissed, setCrashBannerDismissed] = useState<boolean>(false);
  const [dragOverFile, setDragOverFile] = useState<boolean>(false);
  const [firmwarePrompt, setFirmwarePrompt] = useState<{
    payload: FirmwareRequiredPayload;
    retryMode: CaptureRunMode;
  } | null>(null);
  const [toast, setToast] = useState<string | null>(null);
  const [availableDevices, setAvailableDevices] = useState<BackendDeviceInfo[]>([]);
  const [hostMemory, setHostMemory] = useState<HostMemoryInfo | null>(null);
  const [loadingSr, setLoadingSr] = useState<SrLoadingState | null>(null);
  const [captureProgress, setCaptureProgress] = useState<CaptureProgressEvent | null>(null);
  const [newlyAddedAnalyzerId, setNewlyAddedAnalyzerId] = useState<string | null>(null);
  const [decodingAnalyzerId, setDecodingAnalyzerId] = useState<string | null>(null);

  const [mcpTargetTabId, setMcpTargetTabId] = useState<string>("");
  const [mcpAllowLiveCapture, setMcpAllowLiveCapture] = useState<boolean>(false);
  // Only real activity reported by the desktop backend ever enters this log.
  const [mcpLog, setMcpLog] = useState<McpActivityEntry[]>([]);

  const canvasRef = useRef<HTMLCanvasElement | null>(null);
  const captureTimerRef = useRef<number | null>(null);
  const demoProgressTimerRef = useRef<number | null>(null);
  const repeatTimerRef = useRef<number | null>(null);
  const isCapturingRef = useRef<boolean>(false);
  const capturingTabIdRef = useRef<string | null>(null);
  const captureStartedAtRef = useRef<number>(0);
  const pendingDemoCompletionRef = useRef<(() => void) | null>(null);
  const lastStandaloneRevRef = useRef<number>(0);
  const standaloneSourceForcedRef = useRef<boolean>(false);
  const nextTabNumberRef = useRef<number>(isTauriRuntime() ? 1 : 2);
  const repeatActiveRef = useRef<boolean>(false);
  const forceRestartRef = useRef<boolean>(false);
  const jsDebounceRef = useRef<number | null>(null);
  const toastTimerRef = useRef<number | null>(null);
  const fileInputRef = useRef<HTMLInputElement | null>(null);
  const jsFileInputRef = useRef<HTMLInputElement | null>(null);
  const pendingJsAnalyzerIdRef = useRef<string | null>(null);
  const tabsRef = useRef<CaptureTab[]>(tabs);
  tabsRef.current = tabs;
  const captureActionsRef = useRef<{
    isCapturing: boolean;
    canCapture: boolean;
    start: () => void;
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

  // Load telemetry status + pending crash reports on mount; first-run consent
  // prompt only in Tauri (or ?telemetry_prompt=1) when undecided and not env-disabled.
  useEffect(() => {
    let cancelled = false;
    (async () => {
      try {
        const [status, crashes] = await Promise.all([
          getTelemetryStatus(),
          listPendingCrashReports(),
        ]);
        if (cancelled) return;
        setTelemetryStatus(status);
        setPendingCrashes(crashes);
        if (
          (isTauriRuntime() || initialParams.get("telemetry_prompt") === "1") &&
          status.decision === "undecided" &&
          !status.env_disabled
        ) {
          setTelemetryModalMode("first_run");
        }
      } catch {
        // Telemetry/crash loading is non-fatal — app remains fully usable offline.
      }
    })();
    return () => {
      cancelled = true;
    };
  }, [initialParams]);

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

  const handleTelemetryDecision = useCallback(
    async (decision: "enabled" | "disabled") => {
      try {
        const next = await setTelemetryDecision(decision);
        setTelemetryStatus(next);
      } catch (err) {
        notify(`Failed to save telemetry preference: ${String(err)}`);
      } finally {
        setTelemetryModalMode(null);
      }
    },
    [notify]
  );

  const handleToggleTelemetry = useCallback(async () => {
    if (!telemetryStatus || telemetryStatus.env_disabled) return;
    const next = telemetryStatus.decision === "enabled" ? "disabled" : "enabled";
    try {
      setTelemetryStatus(await setTelemetryDecision(next));
      notify(
        next === "enabled"
          ? "Anonymous crash & error reports enabled (scrubbed errors only)"
          : "Anonymous crash & error reports disabled"
      );
    } catch (err) {
      notify(`Failed to save telemetry preference: ${String(err)}`);
    }
  }, [notify, telemetryStatus]);

  const latestCrash =
    pendingCrashes.length > 0
      ? [...pendingCrashes].sort((a, b) => b.timestamp_ms - a.timestamp_ms)[0]
      : null;

  const handleDismissCrashBanner = useCallback(async () => {
    if (!latestCrash) return;
    const id = latestCrash.id;
    setPendingCrashes((prev) => prev.filter((c) => c.id !== id));
    setCrashBannerDismissed(true);
    try {
      await dismissCrashReport(id);
    } catch {
      // Banner already dismissed locally; backend cleanup is best-effort here.
    }
  }, [latestCrash]);

  const handleSendCrashReport = useCallback(async () => {
    if (!latestCrash) return;
    try {
      const sent = await sendCrashReportTelemetry(latestCrash.id);
      if (sent) {
        setPendingCrashes((prev) =>
          prev.map((c) => (c.id === latestCrash.id ? { ...c, telemetry_sent: true } : c))
        );
        notify("Crash report sent anonymously — thank you");
      } else {
        notify("Crash report was not sent (telemetry unavailable or disabled)");
      }
    } catch (err) {
      notify(`Could not send crash report: ${String(err)}`);
    }
  }, [latestCrash, notify]);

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

  // Run one JS analyzer (and everything stacked on it) on the tab's current capture.
  // The script receives the frames of the parent chain configured in the UI — a native
  // decoder, a JS protocol decoder or another HLA — identically in the desktop backend
  // and the browser preview runtime.
  const executeJsAnalyzer = useCallback(
    async (tabSnapshot: CaptureTab, analyzerId: string, overrideSource?: string) => {
      const stack = tabSnapshot.analyzers.map((a) =>
        a.id === analyzerId && overrideSource !== undefined
          ? { ...a, source: overrideSource }
          : a
      );
      if (!stack.some((a) => a.id === analyzerId)) return;
      const ids = withDescendantIds(stack, analyzerId);
      const { analyzers: results } = await rerunAnalyzers(tabSnapshot.id, stack, {
        freshData: false,
        only: ids,
      });
      updateTab(tabSnapshot.id, (t) => applyAnalyzerResults(t, results, ids));
    },
    [updateTab]
  );

  const handleUpdateJsSource = useCallback(
    (analyzerId: string, source: string) => {
      if (!activeTab) return;
      updateActiveTab((t) => patchAnalyzer(t, analyzerId, { source }));
      if (autoRunJs) {
        if (jsDebounceRef.current) window.clearTimeout(jsDebounceRef.current);
        jsDebounceRef.current = window.setTimeout(() => {
          void executeJsAnalyzer(activeTab, analyzerId, source);
        }, 250);
      }
    },
    [activeTab, autoRunJs, executeJsAnalyzer, updateActiveTab]
  );

  const handleLoadJsTemplate = useCallback(
    (tplId: string) => {
      if (!activeTab) return;
      const tpl = JS_TEMPLATES.find((x) => x.id === tplId);
      const target =
        activeTab.analyzers.find((a) => a.id === activeJsAnalyzerId) ??
        activeTab.analyzers.find((a) => a.kind !== "native");
      if (!tpl || !target) return;
      const targetId = target.id;
      // Retarget the analyzer's metadata to the template kind so cross-type loads
      // (e.g. HLA -> js_protocol) rebind parent/channels/options instead of failing
      // with "Unknown channel 'sig'" or silently producing 0 frames.
      let parentId: string | undefined;
      let channels: Record<string, number> = {};
      let options: Record<string, unknown> = {};
      if (tpl.kind === "js_hla" && tpl.inputDecoder) {
        const parent = activeTab.analyzers.find(
          (a) => a.kind === "native" && a.decoderId === tpl.inputDecoder
        );
        parentId = parent?.id;
        channels = {};
        options = {};
      } else if (tpl.kind === "js_protocol") {
        parentId = undefined;
        channels = {
          sig: Math.min(7, Math.max(0, activeTab.channels.length - 1)),
        };
        options = { max_us: 2.0 };
      }
      const updatedAnalyzer: AnalyzerInstance = {
        ...target,
        kind: tpl.kind,
        name: tpl.name,
        fileName: tpl.fileName,
        rowLabels: [tpl.name],
        source: tpl.source,
        diagnostic: null,
        parentId,
        channels,
        options,
      };
      const updatedTab: CaptureTab = {
        ...activeTab,
        dirty: true,
        analyzers: activeTab.analyzers.map((a) =>
          a.id === targetId ? updatedAnalyzer : a
        ),
      };
      standaloneSourceForcedRef.current = true;
      updateTab(activeTab.id, (t) => patchAnalyzer(t, targetId, updatedAnalyzer));
      void executeJsAnalyzer(updatedTab, targetId, tpl.source);
      notify(`Loaded template: ${tpl.name}`);
    },
    [activeTab, activeJsAnalyzerId, executeJsAnalyzer, notify, updateTab]
  );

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

  // Subscribe to Tauri .sr archive decompression & pyramid indexing progress events
  useEffect(() => {
    if (!isTauriRuntime()) return;
    let disposed = false;
    let unlisten: (() => void) | null = null;
    onSrLoadProgress((ev) => {
      if (disposed) return;
      setLoadingSr((prev) => {
        if (!prev || prev.sessionId !== ev.sessionId) return prev;
        return {
          ...prev,
          phase: ev.phase,
          chunksDone: ev.chunksDone,
          chunksTotal: ev.chunksTotal,
          percent: Math.max(prev.percent, ev.percent),
        };
      });
    })
      .then((fn) => {
        if (disposed) fn();
        else unlisten = fn;
      })
      .catch(() => {});
    return () => {
      disposed = true;
      if (unlisten) unlisten();
    };
  }, []);

  const openSrFromPath = useCallback(
    async (path: string) => {
      const fileName = pathBasename(path);
      const id = `tab-file-${Date.now()}-${Math.random().toString(36).slice(2, 6)}`;
      setLoadingSr({
        sessionId: id,
        fileName,
        phase: "opening",
        chunksDone: 0,
        chunksTotal: 0,
        percent: 2,
      });
      try {
        const { tab, restoredSession, warnings } = await hydrateLoadedSrTab(id, path);
        openTab(tab);
        // File problems (assumed sample rate, skipped analog channels, ...) describe the
        // user's own file, so they are shown but never forwarded as app errors.
        notify(
          appendWarnings(
            restoredSession
              ? `Opened ${tab.title} (restored bus-badger-session.json)`
              : `Opened ${tab.title} (${tab.recordedSampleCount.toLocaleString()} samples, ${tab.channels.length} ch)`,
            warnings
          ),
          { reportTelemetry: false, durationMs: toastDurationMs(null, warnings) }
        );
        scheduleBackgroundGlitchScan(tab);
      } catch (err) {
        void closeSession(id).catch(() => {});
        notify(`Open .sr failed: ${String(err)}`);
      } finally {
        setLoadingSr((prev) => (prev?.sessionId === id ? null : prev));
      }
    },
    [notify, openTab, scheduleBackgroundGlitchScan]
  );

  const handleOpenSrFileObject = useCallback(
    async (file: File) => {
      const id = `tab-file-${Date.now()}-${Math.random().toString(36).slice(2, 6)}`;
      setLoadingSr({
        sessionId: id,
        fileName: file.name,
        phase: "opening",
        chunksDone: 0,
        chunksTotal: 0,
        percent: 2,
      });
      try {
        const bytes = new Uint8Array(await file.arrayBuffer());
        const { tab, restoredSession, warnings } = await hydrateLoadedSrBytes(id, file.name, bytes, (ev) => {
          setLoadingSr((prev) =>
            prev && prev.sessionId === id
              ? {
                  ...prev,
                  phase: ev.phase,
                  chunksDone: ev.chunksDone,
                  chunksTotal: ev.chunksTotal,
                  percent: Math.max(prev.percent, ev.percent),
                }
              : prev
          );
        });
        openTab(tab);
        // File problems (assumed sample rate, skipped analog channels, ...) describe the
        // user's own file, so they are shown but never forwarded as app errors.
        notify(
          appendWarnings(
            restoredSession
              ? `Opened ${tab.title} (restored bus-badger-session.json)`
              : `Opened ${tab.title} (${tab.recordedSampleCount.toLocaleString()} samples, ${tab.channels.length} ch)`,
            warnings
          ),
          { reportTelemetry: false, durationMs: toastDurationMs(null, warnings) }
        );
        scheduleBackgroundGlitchScan(tab);
      } catch (err) {
        void closeSession(id).catch(() => {});
        notify(`Open ${file.name} failed: ${String(err)}`);
      } finally {
        setLoadingSr((prev) => (prev?.sessionId === id ? null : prev));
      }
    },
    [notify, openTab, scheduleBackgroundGlitchScan]
  );

  const handleOpenSrFile = useCallback(async () => {
    if (!isTauriRuntime()) {
      fileInputRef.current?.click();
      return;
    }
    try {
      const path = await pickOpenSrPath();
      if (!path) return;
      await openSrFromPath(path);
    } catch (err) {
      notify(`Open .sr failed: ${String(err)}`);
    }
  }, [notify, openSrFromPath]);

  // Support native OS drag-and-drop of .sr archives in Tauri desktop runtime
  useEffect(() => {
    if (!isTauriRuntime()) return;
    let disposed = false;
    let unlisten: (() => void) | null = null;
    onNativeFileDrop((ev) => {
      if (disposed) return;
      if (ev.kind === "enter" || ev.kind === "over") {
        setDragOverFile(true);
      } else if (ev.kind === "leave") {
        setDragOverFile(false);
      } else if (ev.kind === "drop") {
        setDragOverFile(false);
        const srPaths = ev.paths.filter((p) => p.toLowerCase().endsWith(".sr"));
        for (const p of srPaths) {
          void openSrFromPath(p);
        }
        if (ev.paths.length > 0 && srPaths.length === 0) {
          notify("Drop a .sr capture archive to open it in a new tab");
        }
      }
    })
      .then((fn) => {
        if (disposed) fn();
        else unlisten = fn;
      })
      .catch(() => {});
    return () => {
      disposed = true;
      if (unlisten) unlisten();
    };
  }, [notify, openSrFromPath]);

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

  // Save one tab's capture + session sidecar. Resolves true when it was written (or
  // downloaded, in the browser preview) and false when the user cancelled or it failed.
  const saveTab = useCallback(
    async (tab: CaptureTab): Promise<boolean> => {
      if (!isTauriRuntime()) {
        const sessionJson = serializeSessionJson(tab);
        const safeTitle = tab.title.replace(/[^a-z0-9_-]/gi, "_");
        const cap = getSyntheticCapture(tab.id);
        if (cap) {
          const bytes = buildSrArchiveBytes({
            sampleRate: cap.sampleRate || tab.recordedSampleRate,
            sampleCount: cap.sampleCount || tab.recordedSampleCount,
            channelNames:
              cap.channelNames.length > 0 ? cap.channelNames : tab.channels.map((c) => c.name),
            planes: cap.planes,
            sessionJson,
          });
          const blob = new Blob([bytes], { type: "application/zip" });
          const url = URL.createObjectURL(blob);
          const a = document.createElement("a");
          a.href = url;
          a.download = `${safeTitle}.sr`;
          a.click();
          URL.revokeObjectURL(url);
          updateTab(tab.id, (t) => markSaved(t));
          notify(`Saved ${safeTitle}.sr with embedded bus-badger-session.json`);
          return true;
        }
        const blob = new Blob([sessionJson], { type: "application/json" });
        const url = URL.createObjectURL(blob);
        const a = document.createElement("a");
        a.href = url;
        a.download = `${safeTitle}.bus-badger-session.json`;
        a.click();
        URL.revokeObjectURL(url);
        updateTab(tab.id, (t) => markSaved(t));
        notify("Exported session JSON (no synthetic capture buffer for this session)");
        return true;
      }
      try {
        const defaultName = tab.title.endsWith(".sr")
          ? tab.title
          : `${tab.title.replace(/[^a-z0-9_-]/gi, "_")}.sr`;
        const targetPath = tab.filePath ?? (await pickSavePath(defaultName, "sr"));
        if (!targetPath) return false;
        // Serialized after the destination is known so decoder script paths can be
        // stored relative to the capture file.
        const sessionJson = serializeSessionJson(tab, { captureFilePath: targetPath });
        await saveSrFile(tab.id, targetPath, sessionJson);
        updateTab(tab.id, (t) =>
          markSaved(t, {
            filePath: targetPath,
            title: t.kind === "file" ? pathBasename(targetPath) : t.title,
          })
        );
        notify(`Saved ${pathBasename(targetPath)} with embedded bus-badger-session.json`);
        return true;
      } catch (err) {
        notify(`Save .sr failed: ${String(err)}`);
        return false;
      }
    },
    [notify, updateTab]
  );

  const handleSaveSrFile = useCallback(async () => {
    if (activeTab) await saveTab(activeTab);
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

  const handleOpenWatchJsFile = useCallback(
    async (analyzerId: string) => {
      if (!activeTab) return;
      if (!isTauriRuntime()) {
        pendingJsAnalyzerIdRef.current = analyzerId;
        jsFileInputRef.current?.click();
        return;
      }
      try {
        const path = await pickOpenJsPath();
        if (!path) return;
        // Watchers belong to the tab's session, so closing the tab stops them.
        const source = await watchJsFile(activeTab.id, analyzerId, path);
        const fileName = pathBasename(path);
        const patch = { filePath: path, fileName, watching: true, source };
        const updatedTab = patchAnalyzer(activeTab, analyzerId, patch);
        updateTab(activeTab.id, (t) => patchAnalyzer(t, analyzerId, patch));
        await executeJsAnalyzer(updatedTab, analyzerId, source);
        notify(`Watching ${fileName} — external IDE saves will live-reload`);
      } catch (err) {
        notify(`Open/watch .js failed: ${String(err)}`);
      }
    },
    [activeTab, executeJsAnalyzer, notify, updateTab]
  );

  const handleUnwatchJsFile = useCallback(
    async (analyzerId: string) => {
      if (!activeTab) return;
      await unwatchJsFile(activeTab.id, analyzerId);
      updateTab(activeTab.id, (t) =>
        patchAnalyzer(t, analyzerId, { watching: false }, { dirty: false })
      );
      notify("Stopped watching external .js file");
    },
    [activeTab, notify, updateTab]
  );

  const handleSaveJsFile = useCallback(
    async (analyzerId: string) => {
      if (!activeTab) return;
      const tabId = activeTab.id;
      const target = activeTab.analyzers.find((a) => a.id === analyzerId);
      if (!target) return;
      const source = target.source ?? "";
      const defaultName = target.fileName ?? `${target.decoderId}.js`;

      if (!isTauriRuntime()) {
        const blob = new Blob([source], { type: "text/javascript" });
        const url = URL.createObjectURL(blob);
        const a = document.createElement("a");
        a.href = url;
        a.download = defaultName;
        a.click();
        URL.revokeObjectURL(url);
        notify(`Downloaded ${defaultName}`);
        return;
      }

      try {
        let dest = target.filePath ?? (await pickSavePath(defaultName, "js"));
        if (!dest) return;
        try {
          await writeTextFile(dest, source);
        } catch (err) {
          // A path remembered from a session file was never picked by the user in this
          // run, so the backend refuses to write it. Ask where to save instead.
          if (!target.filePath || !isPathNotAllowedError(err)) throw err;
          const picked = await pickSavePath(defaultName, "js");
          if (!picked) return;
          dest = picked;
          await writeTextFile(dest, source);
        }
        const fileName = pathBasename(dest);
        const savedPath = dest;
        if (!target.watching || target.filePath !== savedPath) {
          await watchJsFile(tabId, analyzerId, savedPath);
        }
        updateTab(tabId, (t) =>
          patchAnalyzer(t, analyzerId, { filePath: savedPath, fileName, watching: true })
        );
        notify(`Saved & watching ${fileName}`);
      } catch (err) {
        notify(`Save .js failed: ${String(err)}`);
      }
    },
    [activeTab, notify, updateTab]
  );

  // Subscribe to Tauri external JS file watcher hot-reload events
  useEffect(() => {
    let disposed = false;
    let unlisten: (() => void) | null = null;
    onJsFileChanged(({ sessionId, analyzerId, path, source }) => {
      if (disposed) return;
      // Analyzer ids repeat across tabs (every demo tab has `an-tmp102`), so the event
      // is routed by the session that registered the watcher.
      const ownerTab = tabsRef.current.find((t) => t.id === sessionId);
      if (!ownerTab) return;
      const existing = ownerTab.analyzers.find((a) => a.id === analyzerId);
      if (!existing || existing.source === source) return;
      const fileName = pathBasename(path);
      const patch = { filePath: path, fileName, watching: true, source };
      standaloneSourceForcedRef.current = true;
      updateTab(ownerTab.id, (t) => patchAnalyzer(t, analyzerId, patch));
      void executeJsAnalyzer(patchAnalyzer(ownerTab, analyzerId, patch), analyzerId, source);
      notify(`Hot-reloaded ${fileName} from disk`);
    })
      .then((fn) => {
        if (disposed) fn();
        else unlisten = fn;
      })
      .catch(() => {});
    return () => {
      disposed = true;
      if (unlisten) unlisten();
    };
  }, [executeJsAnalyzer, notify, updateTab]);

  // Stream live MCP-to-Desktop activity events from bus-badger-mcp into the MCP Control Center
  useEffect(() => {
    if (!isTauriRuntime()) return;
    let disposed = false;
    let unlisten: (() => void) | null = null;

    getMcpAllowLiveCapture()
      .then((allow) => {
        if (!disposed) setMcpAllowLiveCapture(allow);
      })
      .catch(() => {});

    getRecentMcpActivity(50)
      .then((recent) => {
        if (disposed || recent.length === 0) return;
        setMcpLog((prev) => {
          const seen = new Set<string>();
          const merged: McpActivityEntry[] = [];
          for (const item of [...recent, ...prev]) {
            if (!seen.has(item.id)) {
              seen.add(item.id);
              merged.push(item);
            }
          }
          return merged.slice(0, 50);
        });
      })
      .catch(() => {});

    onMcpActivity((entry) => {
      if (disposed) return;
      setMcpLog((prev) => {
        if (prev.some((x) => x.id === entry.id)) return prev;
        return [entry, ...prev].slice(0, 50);
      });
    })
      .then((fn) => {
        if (disposed) fn();
        else unlisten = fn;
      })
      .catch(() => {});

    return () => {
      disposed = true;
      if (unlisten) unlisten();
    };
  }, []);

  const handlePopOutJsStudio = useCallback(() => {
    const url = `${window.location.origin}${window.location.pathname}?standalone=js_studio`;
    const popup = window.open(
      url,
      "bus-badger-js-studio",
      "width=1120,height=720,menubar=no,toolbar=no,location=no"
    );
    if (popup) {
      setWorkbenchOpen(false);
      notify("Opened JS Studio in a separate synced window");
    } else {
      notify("Pop-up blocked — allow pop-ups to open JS Studio in a separate window");
    }
  }, [notify]);

  const buildJsStudioSnapshot = useCallback((): JsStudioSyncSnapshot | null => {
    if (!activeTab) return null;
    const jsAnalyzers = activeTab.analyzers.filter((a) => a.kind !== "native");
    const current =
      jsAnalyzers.find((a) => a.id === activeJsAnalyzerId) ?? jsAnalyzers[0];
    const parent = current?.parentId
      ? activeTab.analyzers.find((a) => a.id === current.parentId)
      : undefined;
    return {
      tabId: activeTab.id,
      tabTitle: activeTab.title,
      theme,
      sampleRate: activeTab.recordedSampleRate,
      triggerSample: activeTab.triggerSample,
      autoRunJs,
      activeJsId: current?.id ?? "",
      ackedRev: lastStandaloneRevRef.current,
      sourceForced: standaloneSourceForcedRef.current || undefined,
      scripts: jsAnalyzers.map((a) => ({
        id: a.id,
        name: a.name,
        fileName: a.fileName ?? `${a.decoderId}.js`,
        source: a.source ?? "",
        elapsedMs: a.elapsedMs ?? 0,
        logs: a.logs ?? [],
        frames: a.frames,
        diagnostic: a.diagnostic ?? null,
        watching: Boolean(a.watching && a.filePath),
        filePath: a.filePath,
      })),
      upstreamFrames: parent?.frames ?? [],
    };
  }, [activeTab, activeJsAnalyzerId, autoRunJs, theme]);

  // Bidirectional BroadcastChannel sync with popped-out JS Studio window
  useEffect(() => {
    if (typeof BroadcastChannel === "undefined") return;
    const bc = new BroadcastChannel(JS_STUDIO_CHANNEL);
    const postSnapshot = () => {
      const latest = buildJsStudioSnapshot();
      if (latest) {
        bc.postMessage({ type: "state_sync", snapshot: latest });
        standaloneSourceForcedRef.current = false;
      }
    };
    postSnapshot();
    bc.onmessage = (ev) => {
      const msg = ev.data as Record<string, unknown> | undefined;
      if (!msg || typeof msg.type !== "string") return;
      if (msg.type === "ping") {
        bc.postMessage({ type: "pong" });
      } else if (msg.type === "state_request") {
        postSnapshot();
      } else if (
        msg.type === "update_source" &&
        typeof msg.analyzerId === "string" &&
        typeof msg.source === "string"
      ) {
        if (typeof msg.rev === "number") {
          lastStandaloneRevRef.current = msg.rev;
        }
        handleUpdateJsSource(msg.analyzerId, msg.source);
      } else if (
        msg.type === "add_js_analyzer" &&
        (msg.kind === "js_hla" || msg.kind === "js_protocol")
      ) {
        void handleAddAnalyzer(msg.kind);
      } else if (
        msg.type === "run_script" &&
        typeof msg.analyzerId === "string" &&
        activeTab
      ) {
        void executeJsAnalyzer(activeTab, msg.analyzerId);
      } else if (msg.type === "select_js" && typeof msg.analyzerId === "string") {
        setActiveJsAnalyzerId(msg.analyzerId);
      } else if (msg.type === "toggle_autorun") {
        setAutoRunJs((v) => !v);
      } else if (
        msg.type === "load_template" &&
        typeof msg.templateId === "string"
      ) {
        handleLoadJsTemplate(msg.templateId);
      } else if (msg.type === "jump_sample" && typeof msg.sample === "number") {
        jumpToSample(msg.sample, 8000);
      } else if (msg.type === "toggle_theme") {
        setTheme((t) => (t === "dark" ? "light" : "dark"));
      } else if (msg.type === "copy_llm_prompt" && activeTab) {
        const scope =
          msg.scope === "full" || msg.scope === "api_only"
            ? msg.scope
            : "cursor_ab";
        const jsList = activeTab.analyzers.filter((a) => a.kind !== "native");
        const activeJs =
          jsList.find((a) => a.id === activeJsAnalyzerId) ?? jsList[0];
        if (activeJs) {
          const parent = activeJs.parentId
            ? activeTab.analyzers.find((a) => a.id === activeJs.parentId)
            : undefined;
          const prompt = buildLlmDecoderPrompt({
            tab: activeTab,
            source: activeJs.source ?? "",
            upstreamFrames: parent?.frames ?? [],
            logs: activeJs.logs ?? [],
            diagnostic: activeJs.diagnostic ?? null,
            scope,
          });
          navigator.clipboard?.writeText(prompt).catch(() => {});
          notify(`Copied LLM decoder prompt (${scope}) to clipboard`);
        }
      }
    };
    return () => bc.close();
  }, [
    activeTab,
    activeJsAnalyzerId,
    buildJsStudioSnapshot,
    executeJsAnalyzer,
    handleLoadJsTemplate,
    handleUpdateJsSource,
    jumpToSample,
    notify,
  ]);

  // Notify a popped-out JS Studio window when this host window goes away.
  useEffect(() => {
    const onBeforeUnload = () => {
      if (typeof BroadcastChannel === "undefined") return;
      const bc = new BroadcastChannel(JS_STUDIO_CHANNEL);
      bc.postMessage({ type: "host_disconnected" });
      bc.close();
    };
    window.addEventListener("beforeunload", onBeforeUnload);
    return () => window.removeEventListener("beforeunload", onBeforeUnload);
  }, []);

  const effectiveBudgetForTab = useCallback(
    (t: CaptureTab): number | undefined => {
      if (!hostMemory) return undefined;
      const ramBudget = Math.min(
        Math.floor(hostMemory.totalBytes * 0.8),
        hostMemory.recommendedBudgetBytes + (t.memoryBytes || 0)
      );
      return ramBudget + (hostMemory.recommendedDiskBudgetBytes || 0);
    },
    [hostMemory]
  );

  const refreshHostMemory = useCallback(() => {
    getHostMemoryInfo()
      .then((info) => setHostMemory(info))
      .catch(() => {});
  }, []);

  const handleRescanDevices = useCallback(async () => {
    try {
      const found = await listDevices();
      setAvailableDevices(found);
      refreshHostMemory();
      notify(`Found ${found.length} analyzer device(s)`);
    } catch (err) {
      notify(`USB scan error: ${String(err)}`);
    }
  }, [notify, refreshHostMemory]);

  // Subscribe to real-time hardware capture progress so waveforms stream onto the canvas live
  useEffect(() => {
    let disposed = false;
    let unlisten: (() => void) | null = null;
    onCaptureProgress((ev) => {
      if (disposed) return;
      if (ev.phase === "done") {
        setCaptureProgress(null);
        return;
      }
      setCaptureProgress(ev);
      if (
        (ev.phase === "streaming" || ev.phase === "downloading") &&
        ev.samplesCaptured > 0
      ) {
        // Only the capture in flight may drive the live preview; a late event must not
        // overwrite a tab that was already restored after a failed capture.
        if (capturingTabIdRef.current !== ev.sessionId) return;
        updateTab(ev.sessionId, (t) => applyCaptureProgress(t, ev));
      }
    })
      .then((fn) => {
        if (disposed) fn();
        else unlisten = fn;
      })
      .catch(() => {});
    return () => {
      disposed = true;
      if (unlisten) unlisten();
    };
  }, [updateTab]);

  useEffect(() => {
    refreshHostMemory();
    listDevices()
      .then((found) => {
        setAvailableDevices(found);
        const hw = found.find((d) => d.driver_id !== "demo");
        if (hw) {
          notify(`Hardware detected: ${hw.model} — open a New Live Hardware Capture to use it`);
        }
      })
      .catch(() => {});
  }, [notify, refreshHostMemory]);

  const handleSelectDevice = useCallback(
    (dev: BackendDeviceInfo) => {
      const current = tabsRef.current.find((t) => t.id === activeTabIdResolved);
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
      updateActiveTab((t) => {
        // Re-selecting the already-active device must not mutate settings
        // (sanitize would 1024-align the depth, drifting it e.g. 40k -> 40.96k).
        if (t.hardware.deviceId === dev.id) return t;
        const isReal = dev.driver_id !== "demo";
        const maxCh = dev.capabilities.max_channels >= 16 ? 16 : 8;
        const streamPreset = isReal
          ? dev.capabilities.presets.find((p) => p.mode === "stream" && p.max_channels >= maxCh)
          : null;
        const defaultPreset =
          streamPreset ??
          (isReal ? dev.capabilities.presets.find((p) => p.mode === "buffer") : null) ??
          dev.capabilities.presets[0];
        const nextVth =
          dev.capabilities.voltage_threshold?.default_volts ?? t.hardware.vthVolts;
        const nextAcqMode =
          defaultPreset?.mode === "stream"
            ? "stream"
            : defaultPreset?.mode === "buffer"
              ? dev.capabilities.supports_rle
                ? "buffer_rle"
                : "buffer"
              : "stream";
        const nextRate = defaultPreset?.supported_rates.includes(t.hardware.sampleRateHz)
          ? t.hardware.sampleRateHz
          : defaultPreset?.supported_rates.includes(10_000_000)
            ? 10_000_000
            : defaultPreset?.supported_rates.includes(1_000_000)
              ? 1_000_000
              : (defaultPreset?.max_sample_rate ?? 1_000_000);
        const switchingFromDemo = isReal && isDemoDeviceId(t.hardware.deviceId);
        const sanitizedHw = sanitizeHardwareSettings(
          {
            ...t.hardware,
            deviceId: dev.id,
            deviceName: isReal ? dev.model : "Demo Simulator",
            channelTier: maxCh,
            acqMode: nextAcqMode,
            sampleRateHz: nextRate,
            sampleCount: switchingFromDemo
              ? Math.min(20_000_000, Math.max(200_000, nextRate))
              : t.hardware.sampleCount,
            vthVolts: nextVth,
            vthLabel: nextVth === 1.65 ? "3.3V CMOS" : `${nextVth}V`,
            // Turn off demo's default SPI_CS# trigger when switching to real hardware so first capture succeeds immediately
            trigger: switchingFromDemo
              ? {
                  ...t.hardware.trigger,
                  enabled: false,
                  stages: [emptyTriggerStage()],
                }
              : t.hardware.trigger,
          },
          dev,
          { hostMemoryBudgetBytes: effectiveBudgetForTab(t) }
        );
        return switchDevice(t, {
          hardware: sanitizedHw,
          isReal,
          title: isReal ? `${dev.model} — Live` : "Demo — Mixed Bus",
          switchingFromDemo,
        });
      });
      notify(`Selected ${dev.model} (${dev.driver_id})`);
    },
    [activeTabIdResolved, effectiveBudgetForTab, notify, updateActiveTab]
  );

  // Handlers
  const handleStartCapture = (mode?: CaptureRunMode) => {
    const currentTab = tabsRef.current.find((t) => t.id === activeTabId) ?? activeTab;
    if (!currentTab) return;
    if (isCapturingRef.current) return;
    const runMode = mode ?? currentTab.hardware.runMode;
    const targetTab = currentTab;
    const isRealHw = !isDemoDeviceId(targetTab.hardware.deviceId);
    isCapturingRef.current = true;
    captureStartedAtRef.current = performance.now();
    capturingTabIdRef.current = targetTab.id;
    setCapturingTabId(targetTab.id);
    repeatActiveRef.current = runMode === "repeat";
    forceRestartRef.current = false;
    setIsCapturing(true);
    if (captureTimerRef.current) window.clearTimeout(captureTimerRef.current);
    if (demoProgressTimerRef.current) {
      window.clearInterval(demoProgressTimerRef.current);
      demoProgressTimerRef.current = null;
    }
    if (repeatTimerRef.current) {
      window.clearTimeout(repeatTimerRef.current);
      repeatTimerRef.current = null;
    }

    if (isRealHw) {
      const matchedDevice =
        availableDevices.find((d) => d.id === targetTab.hardware.deviceId) ?? null;
      const hw = sanitizeHardwareSettings(targetTab.hardware, matchedDevice, {
        hostMemoryBudgetBytes: effectiveBudgetForTab(targetTab),
      });
      if (hw.continuous) {
        repeatActiveRef.current = false;
      }

      // Real physical USB hardware capture — prepare channels to match selected tier & stream live
      setCaptureProgress({
        sessionId: targetTab.id,
        phase: "arming",
        sampleRate: hw.sampleRateHz,
        samplesCaptured: 0,
        targetSamples: hw.continuous ? 0 : hw.sampleCount,
        percent: 0,
        continuous: hw.continuous,
        memoryBytes: 0,
        memoryLimitBytes: 0,
        diskBytes: 0,
        compressionRatio: 1.0,
      });
      // The tab as it was before this capture: if the capture fails or is cancelled
      // before producing data the backend keeps the previous capture, and this snapshot
      // puts its markers, glitches, trigger position and viewport back.
      const preCaptureSnapshot = targetTab;
      updateTab(targetTab.id, (t) => beginHardwareCapture(t, hw));

      void (async () => {
        let shouldRepeat = false;
        // True once the backend has replaced the capture; from then on the previous
        // capture is gone and must not be "restored" on a later error.
        let committed = false;
        try {
          const enabledChannels = Array.from({ length: hw.channelTier }, (_, idx) => idx);
          const triggerSpec = toBackendTriggerSpec(
            hw.trigger,
            runMode,
            hw.channelTier,
            getMaxTriggerStages(matchedDevice)
          );
          const cap = await runBackendCapture({
            sessionId: targetTab.id,
            device: hw.deviceId,
            channelCount: hw.channelTier,
            sampleRate: hw.sampleRateHz,
            sampleCount: hw.sampleCount,
            mode: hw.acqMode === "stream" ? "stream" : "buffer",
            continuous: hw.continuous,
            rleEnabled: hw.acqMode === "buffer_rle",
            voltageThresholdV: hw.vthVolts,
            enabledChannels,
            trigger: triggerSpec,
          });
          committed = true;
          // Adopt the new samples right away, with the old capture's decoded frames
          // cleared, so the tab never shows old annotations over new data — even if
          // decoding below is slow or goes wrong.
          const withoutStaleFrames = (t: CaptureTab) =>
            applyHardwareCaptureResult(
              t,
              cap,
              hw,
              t.analyzers.map((an) => (an.frames.length > 0 ? { ...an, frames: [] } : an))
            );
          const latest = tabsRef.current.find((t) => t.id === targetTab.id);
          updateTab(targetTab.id, withoutStaleFrames);

          // Re-run the user's decoder stack (including edits made while capturing) on
          // the freshly captured data, then fold the results in without touching the
          // view the user may already have moved.
          if (latest) {
            const nextTab = withoutStaleFrames(latest);
            const { analyzers: decoded } = await rerunAnalyzers(targetTab.id, latest.analyzers, {
              freshData: true,
            });
            updateTab(targetTab.id, (t) => applyAnalyzerResults(t, decoded));
            scheduleBackgroundGlitchScan(nextTab);
            shouldRepeat = repeatActiveRef.current;
            const totalEdges = nextTab.channels.reduce((acc, c) => acc + c.edgeCount, 0);
            const summaryMsg = `${cap.sampleCount.toLocaleString()} Sa @ ${(cap.sampleRate / 1e6).toFixed(2)} MHz on ${hw.deviceName} (${totalEdges.toLocaleString()} edges)`;
            notify(
              appendWarnings(captureToastMessage(cap.stopReason, summaryMsg), cap.warnings),
              { durationMs: toastDurationMs(cap.stopReason, cap.warnings) }
            );
            // A capture cut short by a USB or device fault must not silently re-arm.
            if (isCaptureFault(cap.stopReason)) {
              shouldRepeat = false;
              repeatActiveRef.current = false;
            }
          }
        } catch (err) {
          const fwReq = parseFirmwareRequiredError(err);
          const msg = String(err);
          repeatActiveRef.current = false;
          const tabStillOpen = tabsRef.current.some((t) => t.id === targetTab.id);
          if (!committed) {
            // No new data was committed: show the previous capture again, markers included.
            updateTab(targetTab.id, (t) => restoreAfterFailedCapture(t, preCaptureSnapshot));
          }
          if (!tabStillOpen) {
            // The tab was closed mid-capture; its session is already released.
          } else if (fwReq) {
            setFirmwarePrompt({ payload: fwReq, retryMode: runMode });
          } else if (/Capture cancelled by user/i.test(msg)) {
            if (!forceRestartRef.current) {
              notify("Capture stopped");
            }
          } else {
            const kept =
              !committed && preCaptureSnapshot.recordedSampleCount > 0
                ? " — previous capture kept"
                : "";
            notify(
              committed
                ? `Captured, but decoding failed: ${msg}`
                : `Hardware capture failed: ${msg}${kept}`,
              { reportTelemetry: false }
            );
          }
        } finally {
          const doForceRestart = forceRestartRef.current;
          forceRestartRef.current = false;
          isCapturingRef.current = false;
          capturingTabIdRef.current = null;
          setCapturingTabId(null);
          pendingDemoCompletionRef.current = null;
          setCaptureProgress(null);
          setIsCapturing(false);
          refreshHostMemory();
          if (doForceRestart) {
            repeatTimerRef.current = window.setTimeout(() => {
              repeatTimerRef.current = null;
              handleStartCapture("immediate");
            }, 30);
          } else if (shouldRepeat && repeatActiveRef.current) {
            repeatTimerRef.current = window.setTimeout(() => {
              repeatTimerRef.current = null;
              if (repeatActiveRef.current) handleStartCapture("repeat");
            }, 180);
          }
        }
      })();
      return;
    }

    // Built-in Demo Simulator capture
    const delay = runMode === "immediate" ? 120 : 280;
    const requestedSamples = targetTab.hardware.sampleCount;
    const cappedSamples = Math.min(300_000, requestedSamples);
    const visibleBeforeCapture = targetTab.channels.filter((c) => c.visible).length;
    const captureStartMs = Date.now();
    const updateDemoProgress = () => {
      const pct = Math.min(95, Math.round(((Date.now() - captureStartMs) / delay) * 100));
      setCaptureProgress({
        sessionId: targetTab.id,
        phase: "acquiring",
        sampleRate: targetTab.hardware.sampleRateHz,
        samplesCaptured: Math.round((pct / 100) * cappedSamples),
        targetSamples: cappedSamples,
        percent: pct,
        continuous: false,
        memoryBytes: 0,
        memoryLimitBytes: 0,
        diskBytes: 0,
        compressionRatio: 1.0,
      });
    };
    updateDemoProgress();
    demoProgressTimerRef.current = window.setInterval(updateDemoProgress, 40);
    const completeDemoCapture = async () => {
      try {
        const fresh = await createDemoTab({
          id: targetTab.id,
          title: targetTab.title,
          channelCount: targetTab.hardware.channelTier <= 8 ? 8 : 16,
          sampleRate: targetTab.hardware.sampleRateHz,
          sampleCount: cappedSamples,
          mode: targetTab.hardware.acqMode === "stream" ? "stream" : "buffer",
          rleEnabled: targetTab.hardware.acqMode === "buffer_rle",
          voltageThresholdV: targetTab.hardware.vthVolts,
        });
        const latestT = tabsRef.current.find((x) => x.id === targetTab.id);
        if (!latestT) {
          // The tab was closed while the simulated capture ran: release what it created.
          void closeSession(targetTab.id).catch(() => {});
          return;
        }
        // Preserve the user's analyzer stack (added/edited/configured/deleted,
        // enabled/radix/channels/options/source/fileName/watching) and re-run it
        // against the freshly generated data instead of discarding it for fresh defaults.
        const { analyzers: decoded } = await rerunAnalyzers(targetTab.id, latestT.analyzers, {
          freshData: true,
        });
        updateTab(targetTab.id, (t) =>
          applyDemoCaptureResult(t, fresh, mergeRunResults(t.analyzers, decoded))
        );
        const capNote =
          cappedSamples < requestedSamples
            ? ` (demo simulator caps at 300,000; requested ${requestedSamples.toLocaleString()})`
            : "";
        const visNote =
          visibleBeforeCapture === 0
            ? " — note: 0 channels visible, unhide channels to view the waveform"
            : "";
        notify(
          `Captured ${fresh.recordedSampleCount.toLocaleString()} samples on ${targetTab.hardware.deviceName}${capNote}${visNote}`
        );
      } catch (err) {
        if (tabsRef.current.some((t) => t.id === targetTab.id)) {
          notify(`Capture failed: ${String(err)}`);
        }
      } finally {
        if (demoProgressTimerRef.current) {
          window.clearInterval(demoProgressTimerRef.current);
          demoProgressTimerRef.current = null;
        }
        setCaptureProgress(null);
        isCapturingRef.current = false;
        capturingTabIdRef.current = null;
        setCapturingTabId(null);
        pendingDemoCompletionRef.current = null;
        setIsCapturing(false);
      }
    };
    pendingDemoCompletionRef.current = () => {
      void completeDemoCapture();
    };
    captureTimerRef.current = window.setTimeout(() => {
      void completeDemoCapture();
    }, delay);
  };

  const handleStopCapture = (detail?: number) => {
    // Ignore accidental double-click Stop immediately after Start (pointer clicks only;
    // keyboard stops pass no detail and are always honored).
    if (
      typeof detail === "number" &&
      captureStartedAtRef.current > 0 &&
      performance.now() - captureStartedAtRef.current < 300
    ) {
      return;
    }
    const capTabId = capturingTabIdRef.current ?? activeTab?.id;
    const capTab = capTabId
      ? (tabsRef.current.find((t) => t.id === capTabId) ?? activeTab)
      : activeTab;
    repeatActiveRef.current = false;
    forceRestartRef.current = false;
    if (captureTimerRef.current) window.clearTimeout(captureTimerRef.current);
    if (demoProgressTimerRef.current) {
      window.clearInterval(demoProgressTimerRef.current);
      demoProgressTimerRef.current = null;
    }
    if (repeatTimerRef.current) {
      window.clearTimeout(repeatTimerRef.current);
      repeatTimerRef.current = null;
    }
    if (capTabId && capTab && !isDemoDeviceId(capTab.hardware.deviceId)) {
      void stopCapture(capTabId);
      notify("Stopping hardware capture…");
      return;
    }
    isCapturingRef.current = false;
    capturingTabIdRef.current = null;
    setCapturingTabId(null);
    pendingDemoCompletionRef.current = null;
    setCaptureProgress(null);
    setIsCapturing(false);
    notify("Capture stopped");
  };

  const handleForceTrigger = () => {
    if (!activeTab) return;
    const capTabId = capturingTabIdRef.current;
    const capTab = capTabId
      ? (tabsRef.current.find((t) => t.id === capTabId) ?? activeTab)
      : activeTab;
    if (isCapturingRef.current && capTab && !isDemoDeviceId(capTab.hardware.deviceId)) {
      // Cleanly abort the armed trigger wait and restart immediately once USB releases.
      repeatActiveRef.current = false;
      forceRestartRef.current = true;
      void stopCapture(capTab?.id ?? activeTab.id);
      notify("Forcing immediate capture…");
      return;
    }
    if (isCapturingRef.current && capTabId && pendingDemoCompletionRef.current) {
      // Demo capture is only waiting on its timer: complete it immediately.
      if (captureTimerRef.current) {
        window.clearTimeout(captureTimerRef.current);
        captureTimerRef.current = null;
      }
      const pending = pendingDemoCompletionRef.current;
      pendingDemoCompletionRef.current = null;
      pending();
      notify("Forcing immediate capture…");
      return;
    }
    handleStartCapture("immediate");
  };

  captureActionsRef.current = {
    isCapturing,
    canCapture: Boolean(activeTab && activeTab.kind !== "file"),
    start: () => handleStartCapture(),
    stop: handleStopCapture,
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
    const closing = tabsRef.current.find((t) => t.id === id);
    if (capturingTabIdRef.current === id) {
      repeatActiveRef.current = false;
      forceRestartRef.current = false;
      if (captureTimerRef.current) {
        window.clearTimeout(captureTimerRef.current);
        captureTimerRef.current = null;
      }
      if (repeatTimerRef.current) {
        window.clearTimeout(repeatTimerRef.current);
        repeatTimerRef.current = null;
      }
      if (demoProgressTimerRef.current) {
        window.clearInterval(demoProgressTimerRef.current);
        demoProgressTimerRef.current = null;
      }
      pendingDemoCompletionRef.current = null;
      if (!closing || isDemoDeviceId(closing.hardware.deviceId)) {
        // A simulated capture is only a timer; nothing else will reset these flags.
        isCapturingRef.current = false;
        capturingTabIdRef.current = null;
        setCapturingTabId(null);
        setCaptureProgress(null);
        setIsCapturing(false);
      }
      // A hardware capture is cancelled by close_session; its pending request then
      // rejects and resets the capture flags in handleStartCapture's `finally`.
    }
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
    if (tab.dirty || capturingTabIdRef.current === id) {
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

  const handleSelectFrame = (frame: DecodedFrame) => {
    setSelectedFrameId(frame.id);
    if (!activeTab) return;
    const mid = (frame.startSample + frame.endSample) / 2;
    if (mid < activeTab.viewport.startSample || mid > activeTab.viewport.endSample) {
      const frameSpan = Math.max(2000, (frame.endSample - frame.startSample) * 6);
      jumpToSample(mid, frameSpan);
    }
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
    startCapture: () => handleStartCapture(),
    stopCapture: () => handleStopCapture(),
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
      onSelectFrame={handleSelectFrame}
      onClose={() => setPaletteOpen(false)}
    />
  );

  // Pending crash recovery banner (non-intrusive, dismissible)
  const crashBanner = pendingCrashes.length > 0 && !crashBannerDismissed && latestCrash && (
    <div className="crash-recovery-banner" role="status">
      <span className="crash-recovery-banner-text">
        <strong style={{ color: "var(--text-primary)" }}>
          Previous crash detected ({pendingCrashes.length} pending):
        </strong>{" "}
        {latestCrash.source}: {latestCrash.message.slice(0, 160)}
        {latestCrash.message.length > 160 ? "…" : ""}
      </span>
      {activeTab && (
        <button
          type="button"
          className="btn-chip outlined"
          onClick={() => setDiagnosticsOpen(true)}
        >
          Export &amp; Report Bug
        </button>
      )}
      {telemetryStatus?.effective_enabled && !latestCrash.telemetry_sent && (
        <button
          type="button"
          className="btn-chip outlined"
          onClick={() => void handleSendCrashReport()}
        >
          Send Report
        </button>
      )}
      <button type="button" className="btn-chip" onClick={() => void handleDismissCrashBanner()}>
        Dismiss
      </button>
    </div>
  );

  // .sr Archive Load Progress Bar + Floating Status Card
  const srLoadOverlay = loadingSr && (
    <>
      <div
        className="sr-load-bar"
        role="progressbar"
        aria-label={`Loading ${loadingSr.fileName}`}
        aria-valuemin={0}
        aria-valuemax={100}
        aria-valuenow={Math.round(loadingSr.percent)}
      >
        <div
          className="sr-load-bar-fill"
          style={{ width: `${Math.max(2, Math.min(100, loadingSr.percent))}%` }}
        />
      </div>
      <div className="sr-load-card" role="status" aria-live="polite">
        <span className="sr-load-spinner" aria-hidden="true" />
        <div className="sr-load-card-body">
          <div className="sr-load-card-title">
            <span>Loading {loadingSr.fileName}</span>
            <span className="mono">{Math.round(loadingSr.percent)}%</span>
          </div>
          <div className="sr-load-card-sub">
            {loadingSr.phase === "opening"
              ? "Opening capture archive…"
              : loadingSr.phase === "reading"
                ? "Reading archive metadata…"
                : loadingSr.phase === "decompressing"
                  ? loadingSr.chunksTotal > 0
                    ? `Decompressing chunks (${loadingSr.chunksDone} / ${loadingSr.chunksTotal})…`
                    : "Decompressing capture chunks…"
                  : loadingSr.phase === "indexing"
                    ? "Building waveform index…"
                    : "Finalizing capture…"}
          </div>
          <div className="sr-load-card-track">
            <div
              className="sr-load-card-fill"
              style={{ width: `${Math.max(2, Math.min(100, loadingSr.percent))}%` }}
            />
          </div>
        </div>
      </div>
    </>
  );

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
        void saveTab(pendingCloseTab).then((saved) => {
          if (saved) performCloseTab(closingId);
        });
      }}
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
          const file = e.target.files?.[0];
          const analyzerId = pendingJsAnalyzerIdRef.current;
          if (file && analyzerId && activeTab) {
            void file.text().then((source) => {
              const patch = { fileName: file.name, source };
              updateTab(activeTab.id, (t) => patchAnalyzer(t, analyzerId, patch));
              void executeJsAnalyzer(patchAnalyzer(activeTab, analyzerId, patch), analyzerId, source);
              notify(`Loaded ${file.name} into JS Studio`);
            });
          }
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
        onStartCapture={handleStartCapture}
        onStopCapture={handleStopCapture}
        onForceTrigger={handleForceTrigger}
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
            tab={activeTab}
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
              void renameChannelBackend(activeTab.id, chIdx, nextName);
              updateActiveTab((t) => renameChannel(t, chIdx, nextName));
            }}
            onCycleChannelColor={(chIdx) => updateActiveTab((t) => cycleChannelColor(t, chIdx))}
            onCycleChannelTrigger={(chIdx) =>
              updateActiveTab((t) => cycleChannelTrigger(t, chIdx))
            }
            onCycleAnalyzerRadix={(analyzerId) =>
              updateActiveTab((t) => cycleAnalyzerRadix(t, analyzerId))
            }
            onSelectFrame={handleSelectFrame}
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
              tab={activeTab}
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
              onSelectFrame={handleSelectFrame}
              onSelectJsAnalyzer={setActiveJsAnalyzerId}
              onUpdateJsSource={handleUpdateJsSource}
              onRunJsAnalyzer={(id) => void executeJsAnalyzer(activeTab, id)}
              onToggleAutoRunJs={() => setAutoRunJs((v) => !v)}
              onLoadJsTemplate={handleLoadJsTemplate}
              onOpenWatchJsFile={(id) => void handleOpenWatchJsFile(id)}
              onUnwatchJsFile={(id) => void handleUnwatchJsFile(id)}
              onSaveJsFile={(id) => void handleSaveJsFile(id)}
              onJumpToSample={(sa) => jumpToSample(sa, 8000)}
              onNotify={notify}
            />
          )}
        </div>

        {/* RIGHT-DOCKED WORKBENCH (for ultrawide JS Studio) */}
        {workbenchOpen && workbenchDock === "right" && (
          <BottomWorkbench
            tab={activeTab}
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
            onSelectFrame={handleSelectFrame}
            onSelectJsAnalyzer={setActiveJsAnalyzerId}
            onUpdateJsSource={handleUpdateJsSource}
            onRunJsAnalyzer={(id) => void executeJsAnalyzer(activeTab, id)}
            onToggleAutoRunJs={() => setAutoRunJs((v) => !v)}
            onLoadJsTemplate={handleLoadJsTemplate}
            onOpenWatchJsFile={(id) => void handleOpenWatchJsFile(id)}
            onUnwatchJsFile={(id) => void handleUnwatchJsFile(id)}
            onSaveJsFile={(id) => void handleSaveJsFile(id)}
            onJumpToSample={(sa) => jumpToSample(sa, 8000)}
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
          onToggleMcpLiveCapture={() => {
            const next = !mcpAllowLiveCapture;
            setMcpAllowLiveCapture(next);
            if (isTauriRuntime()) {
              void persistMcpAllowLiveCapture(next).catch((err: unknown) => {
                setMcpAllowLiveCapture(!next);
                notify(`Failed to persist MCP policy: ${String(err)}`);
              });
            }
            notify(
              next
                ? "Enabled live hardware capture over MCP"
                : "Locked MCP to read-only analysis (safe default)"
            );
          }}
          onSimulateMcpCall={() => {
            // Desktop only: writes a labelled self-test entry through the real activity
            // log. The browser preview has no MCP bridge and never invents entries.
            if (!isTauriRuntime()) {
              notify("The MCP activity log is only available in the desktop app");
              return;
            }
            void triggerTestMcpActivity()
              .then((recorded) => {
                notify(
                  recorded
                    ? "Wrote a self-test entry to the MCP activity log"
                    : "MCP activity log unavailable — nothing was recorded"
                );
              })
              .catch((err) => notify(`MCP activity log self-test failed: ${String(err)}`));
          }}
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
              handleStartCapture(retryMode);
            }, 40);
          }}
        />
      )}

      {closeConfirmModal}
      {commandPalette}
      {dropOverlay}
      {toastBanner}
    </div>
  );
}
