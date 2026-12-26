import type { BackendDeviceInfo } from "../backend/api";
import type { CaptureTab } from "../types/studio";
import { sanitizeHardwareSettings } from "../utils/hardwareLimits";
import { isDemoDeviceId } from "./tabFactory";
import { emptyTriggerStage, switchDevice } from "./tabsStore";

/** `t` set up for `dev`, with settings that device supports. */
export function switchTabToDevice(
  t: CaptureTab,
  dev: BackendDeviceInfo,
  hostMemoryBudgetBytes: number | undefined
): CaptureTab {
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
    { hostMemoryBudgetBytes }
  );
  return switchDevice(t, {
    hardware: sanitizedHw,
    isReal,
    title: isReal ? `${dev.model} — Live` : "Demo — Mixed Bus",
    switchingFromDemo,
  });
}
