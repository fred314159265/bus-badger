import { useCallback, useEffect, useState } from "react";
import {
  getHostMemoryInfo,
  listDevices,
  type BackendDeviceInfo,
  type HostMemoryInfo,
} from "../backend/api";
import type { CaptureTab } from "../types/studio";

/** The analyzers that are plugged in, and the memory this computer has for captures. */
export function useDevices(notify: (msg: string) => void) {
  const [availableDevices, setAvailableDevices] = useState<BackendDeviceInfo[]>([]);
  const [hostMemory, setHostMemory] = useState<HostMemoryInfo | null>(null);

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

  return {
    availableDevices,
    setAvailableDevices,
    effectiveBudgetForTab,
    refreshHostMemory,
    handleRescanDevices,
  };
}
