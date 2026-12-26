import { useEffect, useState } from "react";
import {
  getMcpAllowLiveCapture,
  getRecentMcpActivity,
  isTauriRuntime,
  onMcpActivity,
  setMcpAllowLiveCapture as persistMcpAllowLiveCapture,
  triggerTestMcpActivity,
} from "../backend/api";
import type { McpActivityEntry } from "../types/studio";

/** The live-capture policy and the activity log of the MCP Control Center. */
export function useMcpActivity(notify: (msg: string) => void) {
  const [mcpAllowLiveCapture, setMcpAllowLiveCapture] = useState<boolean>(false);
  // Only real activity reported by the desktop backend ever enters this log.
  const [mcpLog, setMcpLog] = useState<McpActivityEntry[]>([]);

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

  const handleToggleMcpLiveCapture = () => {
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
  };

  const handleSimulateMcpCall = () => {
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
  };

  return {
    mcpAllowLiveCapture,
    mcpLog,
    handleToggleMcpLiveCapture,
    handleSimulateMcpCall,
  };
}
