import { useEffect, useRef, useState, type MutableRefObject } from "react";
import {
  closeSession,
  logFrontendEvent,
  onCaptureProgress,
  parseFirmwareRequiredError,
  renameChannelBackend,
  runBackendCapture,
  stopCapture,
  type BackendDeviceInfo,
  type CaptureProgressEvent,
  type FirmwareRequiredPayload,
} from "../backend/api";
import type { CaptureRunMode, CaptureTab } from "../types/studio";
import {
  appendWarnings,
  captureToastMessage,
  isCaptureFault,
  toastDurationMs,
} from "../utils/captureMessages";
import { sanitizeHardwareSettings } from "../utils/hardwareLimits";
import { getMaxTriggerStages, toBackendTriggerSpec, triggerTimeoutMs } from "../utils/triggerSpec";
import { mergeRunResults, rerunAnalyzers } from "./analyzerRunner";
import { createDemoTab, isDemoDeviceId } from "./tabFactory";
import {
  applyAnalyzerResults,
  applyCaptureProgress,
  applyDemoCaptureResult,
  applyHardwareCaptureResult,
  beginHardwareCapture,
  restoreAfterFailedCapture,
} from "./tabsStore";

/** Stop is repeated this often until the backend confirms it or the capture ends. */
const STOP_RETRY_MS = 100;

export interface CaptureControllerDeps {
  tabsRef: MutableRefObject<CaptureTab[]>;
  /** The tab a capture starts on when none is named. */
  activeTabId: string | undefined;
  updateTab: (id: string, updater: (prev: CaptureTab) => CaptureTab) => void;
  notify: (msg: string, opts?: { reportTelemetry?: boolean; durationMs?: number }) => void;
  availableDevices: BackendDeviceInfo[];
  effectiveBudgetForTab: (tab: CaptureTab) => number | undefined;
  refreshHostMemory: () => void;
  scheduleBackgroundGlitchScan: (tab: CaptureTab) => void;
  onFirmwareRequired: (payload: FirmwareRequiredPayload, retryMode: CaptureRunMode) => void;
}

/**
 * Runs captures: at most one at a time, on one tab, from Start until the run is over.
 * A Repeat run spans many captures and counts as capturing during the pauses between them.
 */
export function useCaptureController(deps: CaptureControllerDeps) {
  // Captures outlive the render that started them, so they always read current values.
  const depsRef = useRef(deps);
  depsRef.current = deps;

  const [isCapturing, setIsCapturing] = useState<boolean>(false);
  const [capturingTabId, setCapturingTabId] = useState<string | null>(null);
  const [captureProgress, setCaptureProgress] = useState<CaptureProgressEvent | null>(null);

  const isCapturingRef = useRef<boolean>(false);
  const capturingTabIdRef = useRef<string | null>(null);
  const captureStartedAtRef = useRef<number>(0);
  const captureTimerRef = useRef<number | null>(null);
  const demoProgressTimerRef = useRef<number | null>(null);
  const pendingDemoCompletionRef = useRef<(() => void) | null>(null);
  const repeatActiveRef = useRef<boolean>(false);
  const forceRestartRef = useRef<boolean>(false);
  /** Counts captures, so late work can tell whether "its" capture is still the current one. */
  const captureSeqRef = useRef<number>(0);
  /** The acquisition the backend is running for us right now, if any. */
  const acquisitionIdRef = useRef<string | null>(null);
  /** What the run started on; the tab's device may be changed while it is under way. */
  const onHardwareRef = useRef<boolean>(false);
  /** Renames reach the backend in the order they were made. */
  const lastRenameRef = useRef<Promise<void>>(Promise.resolve());
  /** Set while a run pauses before its next capture. */
  const nextRunTimerRef = useRef<number | null>(null);

  // Subscribe to real-time hardware capture progress so waveforms stream onto the canvas live
  useEffect(() => {
    let disposed = false;
    let unlisten: (() => void) | null = null;
    onCaptureProgress((ev) => {
      // Only the acquisition in flight may drive the live preview: a late event must not
      // overwrite a capture that is complete, nor a tab restored after a failed one.
      if (disposed || !ev.captureId || ev.captureId !== acquisitionIdRef.current) return;
      if (ev.phase === "done") {
        setCaptureProgress(null);
        return;
      }
      setCaptureProgress(ev);
      if (
        (ev.phase === "streaming" || ev.phase === "downloading") &&
        ev.samplesCaptured > 0
      ) {
        depsRef.current.updateTab(ev.sessionId, (t) => applyCaptureProgress(t, ev));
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
  }, []);

  // Without this component (after a UI crash) nobody could stop the run any more.
  useEffect(
    () => () => {
      if (!isCapturingRef.current || capturingTabIdRef.current === null) return;
      repeatActiveRef.current = false;
      forceRestartRef.current = false;
      if (acquisitionIdRef.current !== null) {
        stopHardware(capturingTabIdRef.current);
      } else if (pendingDemoCompletionRef.current !== null || nextRunTimerRef.current !== null) {
        finish();
      }
      // Otherwise the backend has a new capture that the tab is about to adopt. The run ends
      // by itself then; ending it here would let a queued save mix the two.
    },
    []
  );

  /** The run is over (or never started): nothing is capturing and nothing is scheduled. */
  const finish = () => {
    for (const timer of [captureTimerRef, nextRunTimerRef]) {
      if (timer.current !== null) window.clearTimeout(timer.current);
      timer.current = null;
    }
    if (demoProgressTimerRef.current !== null) window.clearInterval(demoProgressTimerRef.current);
    demoProgressTimerRef.current = null;
    pendingDemoCompletionRef.current = null;
    isCapturingRef.current = false;
    capturingTabIdRef.current = null;
    setCapturingTabId(null);
    setCaptureProgress(null);
    setIsCapturing(false);
  };

  const renameChannels = (tabId: string, names: [index: number, name: string][]): Promise<void> => {
    lastRenameRef.current = lastRenameRef.current.then(async () => {
      for (const [index, name] of names) {
        try {
          await renameChannelBackend(tabId, index, name);
        } catch (err) {
          logFrontendEvent("capture.rename", `channel ${index}: ${String(err)}`, "ERROR");
        }
      }
    });
    return lastRenameRef.current;
  };

  /** Resolves once the backend has every channel name shown so far. */
  const renamesDone = async (): Promise<void> => {
    let last: Promise<void>;
    do {
      last = lastRenameRef.current;
      await last;
    } while (last !== lastRenameRef.current);
  };

  /**
   * A new capture starts with default channel names in the backend. Give it the names
   * shown on the tab, so saves and exports carry them.
   */
  const syncChannelNames = (
    tabId: string,
    shown: CaptureTab,
    captured: { index: number; name: string }[]
  ): Promise<void> => {
    const names = new Map(shown.channels.map((c) => [c.index, c.name]));
    return renameChannels(
      tabId,
      captured.flatMap(({ index, name }): [number, string][] => {
        const wanted = names.get(index);
        return wanted && wanted !== name ? [[index, wanted]] : [];
      })
    );
  };

  /** Stop the capture in flight, also when its request has not reached the backend yet. */
  const stopHardware = (tabId: string) => {
    const id = acquisitionIdRef.current;
    const attempt = async () => {
      if (id === null || acquisitionIdRef.current !== id) return;
      if (!(await stopCapture(tabId, id).catch(() => false))) {
        window.setTimeout(() => void attempt(), STOP_RETRY_MS);
      }
    };
    void attempt();
  };

  const start = (mode?: CaptureRunMode, tabId: string | undefined = depsRef.current.activeTabId) => {
    const { tabsRef, updateTab, notify, availableDevices, effectiveBudgetForTab } = depsRef.current;
    const currentTab = tabsRef.current.find((t) => t.id === tabId);
    if (!currentTab) return;
    if (isCapturingRef.current) return;
    const runMode = mode ?? currentTab.hardware.runMode;
    const targetTab = currentTab;
    const isRealHw = !isDemoDeviceId(targetTab.hardware.deviceId);
    isCapturingRef.current = true;
    onHardwareRef.current = isRealHw;
    captureStartedAtRef.current = performance.now();
    captureSeqRef.current += 1;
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
      const acquisitionId = `${Date.now()}-${captureSeqRef.current}`;
      acquisitionIdRef.current = acquisitionId;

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
            triggerTimeoutMs: triggerTimeoutMs(hw.trigger),
            captureId: acquisitionId,
          }).finally(() => {
            acquisitionIdRef.current = null;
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
          if (latest) await syncChannelNames(targetTab.id, latest, cap.channels);

          // Re-run the user's decoder stack (including edits made while capturing) on
          // the freshly captured data, then fold the results in without touching the
          // view the user may already have moved.
          if (latest) {
            const nextTab = withoutStaleFrames(latest);
            const { analyzers: decoded } = await rerunAnalyzers(targetTab.id, latest.analyzers, {
              freshData: true,
            });
            updateTab(targetTab.id, (t) => applyAnalyzerResults(t, decoded));
            depsRef.current.scheduleBackgroundGlitchScan(nextTab);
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
            depsRef.current.onFirmwareRequired(fwReq, runMode);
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
          const next: CaptureRunMode | null = forceRestartRef.current
            ? "immediate"
            : shouldRepeat && repeatActiveRef.current
              ? "repeat"
              : null;
          forceRestartRef.current = false;
          setCaptureProgress(null);
          depsRef.current.refreshHostMemory();
          if (next === null) {
            finish();
          } else {
            // The run is not over: the tab stays "capturing" through the pause, so Stop
            // and closing the tab still find it and call off the next capture.
            nextRunTimerRef.current = window.setTimeout(
              () => {
                nextRunTimerRef.current = null;
                finish();
                start(next, targetTab.id);
              },
              next === "immediate" ? 30 : 180
            );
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
    const seq = captureSeqRef.current;
    const completeDemoCapture = async () => {
      // From here on the backend replaces its capture; the run ends when the tab has it too.
      pendingDemoCompletionRef.current = null;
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
        await syncChannelNames(targetTab.id, latestT, fresh.channels);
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
        // Closing the tab ended this run early; another one may have started since.
        if (captureSeqRef.current === seq) finish();
      }
    };
    pendingDemoCompletionRef.current = () => {
      void completeDemoCapture();
    };
    captureTimerRef.current = window.setTimeout(() => {
      void completeDemoCapture();
    }, delay);
  };

  const stop = (detail?: number) => {
    // Ignore accidental double-click Stop immediately after Start (pointer clicks only;
    // keyboard stops pass no detail and are always honored). A Repeat run that is already
    // between captures is not "just started".
    const betweenRuns = nextRunTimerRef.current !== null;
    if (
      !betweenRuns &&
      typeof detail === "number" &&
      captureStartedAtRef.current > 0 &&
      performance.now() - captureStartedAtRef.current < 300
    ) {
      return;
    }
    const { notify } = depsRef.current;
    const tabId = capturingTabIdRef.current;
    if (!isCapturingRef.current || tabId === null) return;
    repeatActiveRef.current = false;
    forceRestartRef.current = false;
    if (!betweenRuns && onHardwareRef.current) {
      stopHardware(tabId);
      notify("Stopping hardware capture…");
      return;
    }
    if (!betweenRuns && pendingDemoCompletionRef.current === null) {
      // Too late to call the demo capture off: the backend is already replacing the old one.
      notify("Finishing the demo capture…");
      return;
    }
    finish();
    notify("Capture stopped");
  };

  const forceTrigger = () => {
    const { tabsRef, notify } = depsRef.current;
    const tabId = capturingTabIdRef.current;
    const tab = tabId ? tabsRef.current.find((t) => t.id === tabId) : undefined;
    if (isCapturingRef.current && nextRunTimerRef.current !== null) {
      // Between two runs nothing is armed: skip the pause.
      finish();
      start("immediate", tabId ?? undefined);
      return;
    }
    if (isCapturingRef.current && tab && onHardwareRef.current) {
      // Cleanly abort the armed trigger wait and restart immediately once USB releases.
      repeatActiveRef.current = false;
      forceRestartRef.current = true;
      stopHardware(tab.id);
      notify("Forcing immediate capture…");
      return;
    }
    if (isCapturingRef.current && pendingDemoCompletionRef.current) {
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
    start("immediate");
  };

  /** The tab is being closed: call off whatever capture it is running or about to run. */
  const releaseTab = (tabId: string) => {
    if (capturingTabIdRef.current !== tabId) return;
    repeatActiveRef.current = false;
    forceRestartRef.current = false;
    const betweenRuns = nextRunTimerRef.current !== null;
    if (betweenRuns || !onHardwareRef.current) finish();
    // Otherwise close_session cancels the hardware capture; its pending request then
    // rejects and `start` finishes the run.
  };

  const isTabCapturing = (tabId: string) => capturingTabIdRef.current === tabId;

  return {
    isCapturing,
    capturingTabId,
    captureProgress,
    start,
    stop,
    forceTrigger,
    releaseTab,
    isTabCapturing,
    renamesDone,
    renameChannel: (tabId: string, index: number, name: string) =>
      renameChannels(tabId, [[index, name]]),
  };
}
