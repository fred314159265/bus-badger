import type { BackendDeviceInfo, BackendTriggerSpec } from "../backend/api";
import type { CaptureRunMode, TriggerPipelineConfig } from "../types/studio";

type BackendCondition = "low" | "high" | "rising" | "falling" | "either_edge";

const CONDITION_MAP: Record<string, BackendCondition> = {
  "0": "low",
  "1": "high",
  R: "rising",
  F: "falling",
  E: "either_edge",
};

/**
 * Number of trigger stages the device can evaluate (`capabilities.triggers.max_stages`),
 * or `null` when the device's capabilities are not known yet.
 */
export function getMaxTriggerStages(
  device: BackendDeviceInfo | null | undefined
): number | null {
  if (!device) return null;
  const max = device.capabilities.triggers.max_stages;
  return Number.isFinite(max) && max >= 0 ? Math.floor(max) : null;
}

/** Time limit for the trigger wait as the backend takes it; 0 waits until Stop. */
export function triggerTimeoutMs(trigger: TriggerPipelineConfig): number {
  return Math.round(Math.max(0, trigger.timeoutSeconds ?? 0) * 1000);
}

/**
 * Translate the trigger matrix into the capture request. Within a stage every
 * condition must hold at once (the core trigger model has no per-stage OR), stages
 * are matched in sequence, and stages beyond the device's limit are never sent.
 */
export function toBackendTriggerSpec(
  trigger: TriggerPipelineConfig,
  runMode: CaptureRunMode,
  maxChannels: number,
  maxStages: number | null = null
): BackendTriggerSpec | null {
  if (!trigger.enabled || runMode === "immediate") return null;
  const stages = trigger.stages
    .map((st) => {
      const conditions: Record<number, BackendCondition> = {};
      for (const [k, v] of Object.entries(st.conditions)) {
        const ch = Number(k);
        const mapped = CONDITION_MAP[v];
        if (mapped && ch >= 0 && ch < maxChannels) conditions[ch] = mapped;
      }
      return { conditions, repeat_count: Math.max(1, st.repeatCount || 1) };
    })
    .filter((st) => Object.keys(st.conditions).length > 0);
  const limited = maxStages === null ? stages : stages.slice(0, maxStages);
  if (limited.length === 0) return null;
  return {
    stages: limited,
    pre_trigger_ratio: Math.max(0, Math.min(0.9, trigger.preTriggerPercent / 100)),
  };
}
