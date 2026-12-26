import { useCallback, useEffect, useState } from "react";
import {
  dismissCrashReport,
  getTelemetryStatus,
  isTauriRuntime,
  listPendingCrashReports,
  sendCrashReportTelemetry,
  setTelemetryDecision,
  type CrashReport,
  type TelemetryStatus,
} from "../backend/api";

interface TelemetryDeps {
  initialParams: URLSearchParams;
  notify: (msg: string) => void;
}

/** The telemetry choice (opt-in only) and the crash reports an earlier run left behind. */
export function useTelemetry({ initialParams, notify }: TelemetryDeps) {
  const [telemetryStatus, setTelemetryStatus] = useState<TelemetryStatus | null>(null);
  const [telemetryModalMode, setTelemetryModalMode] =
    useState<"first_run" | "info" | null>(null);
  const [pendingCrashes, setPendingCrashes] = useState<CrashReport[]>([]);
  const [crashBannerDismissed, setCrashBannerDismissed] = useState<boolean>(false);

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

  return {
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
  };
}
