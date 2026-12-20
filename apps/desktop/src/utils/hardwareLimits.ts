import type { BackendDeviceInfo } from "../backend/api";
import type { AcquisitionMode, HardwareAcquisitionSettings } from "../types/studio";

export const DEFAULT_SAMPLE_RATES = [
  100_000,
  500_000,
  1_000_000,
  2_000_000,
  5_000_000,
  10_000_000,
  20_000_000,
  25_000_000,
  50_000_000,
  100_000_000,
];

export const DURATION_PRESETS_SEC = [
  0.001,
  0.005,
  0.01,
  0.02,
  0.05,
  0.1,
  0.25,
  0.5,
  1,
  2,
  5,
  10,
  30,
  60,
];

/** Logarithmic streaming duration presets (1-2-5 / 10-20-30-60) up to 30 minutes. */
export const STREAM_DURATION_PRESETS_SEC = [
  0.001,
  0.002,
  0.005,
  0.01,
  0.02,
  0.05,
  0.1,
  0.2,
  0.5,
  1,
  2,
  5,
  10,
  20,
  30,
  60,
  120,
  300,
  600,
  1200,
  1800,
];

export const VTH_PRESETS = [
  { label: "1.2V CMOS", volts: 0.6 },
  { label: "1.8V CMOS", volts: 0.9 },
  { label: "2.5V CMOS", volts: 1.25 },
  { label: "3.3V CMOS", volts: 1.65 },
  { label: "5V TTL", volts: 2.0 },
];

export const MAX_HOST_SAMPLES = 200_000_000;
export const MAX_HOST_BYTES = 400 * 1024 * 1024;
export const DEFAULT_STREAM_MEMORY_BUDGET_BYTES = 2 * 1024 * 1024 * 1024;
export const MIN_HARDWARE_SAMPLES = 1024;

export interface ChannelTierOption {
  tier: number;
  maxSampleRate: number;
  maxRawBufferSamples: number | null;
}

export function alignSampleCountUp(samples: number): number {
  const clamped = Math.max(MIN_HARDWARE_SAMPLES, Math.round(samples));
  // Arithmetic (not bitwise) alignment: counts can exceed 2^31 (e.g. 30 s @ 100 MHz),
  // where `& ~1023` would overflow to a negative int32.
  return Math.ceil(clamped / 1024) * 1024;
}

export function alignSampleCountDown(samples: number): number {
  return Math.max(MIN_HARDWARE_SAMPLES, Math.floor(Math.floor(samples) / 1024) * 1024);
}

export function getSupportedAcqModes(device: BackendDeviceInfo | null): AcquisitionMode[] {
  if (!device || device.capabilities.presets.length === 0) {
    return ["stream", "buffer_rle", "buffer"];
  }
  const hasStream = device.capabilities.presets.some((p) => p.mode === "stream");
  const hasBuffer = device.capabilities.presets.some((p) => p.mode === "buffer");
  const modes: AcquisitionMode[] = [];
  if (hasStream) modes.push("stream");
  if (hasBuffer && device.capabilities.supports_rle) modes.push("buffer_rle");
  if (hasBuffer) modes.push("buffer");
  return modes.length > 0 ? modes : ["stream"];
}

export function getHardwareMemoryBits(device: BackendDeviceInfo | null): number | null {
  if (!device) return null;
  const preset = device.capabilities.presets.find(
    (p) => typeof p.hardware_memory_bits === "number" && p.hardware_memory_bits > 0
  );
  return preset?.hardware_memory_bits ?? null;
}

export function getSupportedChannelTiers(
  device: BackendDeviceInfo | null,
  acqMode: AcquisitionMode
): ChannelTierOption[] {
  const wantMode = acqMode === "stream" ? "stream" : "buffer";
  if (!device || device.capabilities.presets.length === 0) {
    return [
      { tier: 16, maxSampleRate: 100_000_000, maxRawBufferSamples: null },
      { tier: 8, maxSampleRate: 100_000_000, maxRawBufferSamples: null },
      { tier: 4, maxSampleRate: 100_000_000, maxRawBufferSamples: null },
    ];
  }

  const modePresets = device.capabilities.presets.filter((p) => p.mode === wantMode);
  const pool = modePresets.length > 0 ? modePresets : device.capabilities.presets;
  const maxCh = Math.max(
    1,
    pool.reduce((acc, p) => Math.max(acc, p.max_channels), 0)
  );
  const memBits = getHardwareMemoryBits(device);

  const tierSet = new Set<number>();
  for (const p of pool) {
    if (p.max_channels >= 1) tierSet.add(p.max_channels);
  }
  // Include standard 16 / 8 / 4 convenience tiers whenever supported by the device's max channels.
  for (const std of [16, 8, 4]) {
    if (std <= maxCh) tierSet.add(std);
  }

  const tiers = Array.from(tierSet).sort((a, b) => b - a);
  return tiers
    .map((tier) => {
      const maxSampleRate = pool
        .filter((p) => p.max_channels >= tier)
        .reduce((acc, p) => Math.max(acc, p.max_sample_rate), 0);
      const maxRawBufferSamples =
        memBits && wantMode === "buffer"
          ? alignSampleCountDown(Math.floor(memBits / tier))
          : null;
      return { tier, maxSampleRate, maxRawBufferSamples };
    })
    .filter((opt) => opt.maxSampleRate > 0);
}

export function getSupportedSampleRates(
  device: BackendDeviceInfo | null,
  acqMode: AcquisitionMode,
  channelTier: number
): number[] {
  if (!device || device.capabilities.presets.length === 0) {
    return DEFAULT_SAMPLE_RATES;
  }
  const wantMode = acqMode === "stream" ? "stream" : "buffer";
  const matching = device.capabilities.presets.filter(
    (p) => p.mode === wantMode && p.max_channels >= channelTier
  );
  const modeFallback = device.capabilities.presets.filter((p) => p.mode === wantMode);
  const pool =
    matching.length > 0
      ? matching
      : modeFallback.length > 0
        ? modeFallback
        : device.capabilities.presets;

  const rateSet = new Set<number>();
  for (const p of pool) {
    for (const r of p.supported_rates) {
      if (r >= 1_000 && r <= p.max_sample_rate) {
        rateSet.add(r);
      }
    }
  }
  const sorted = Array.from(rateSet).sort((a, b) => a - b);
  return sorted.length > 0 ? sorted : DEFAULT_SAMPLE_RATES;
}

/**
 * Whether the selected hardware device and mode support indefinite live streaming.
 */
export function supportsContinuousStreaming(
  device: BackendDeviceInfo | null,
  acqMode: AcquisitionMode,
  channelTier?: number
): boolean {
  if (!device || acqMode !== "stream" || device.driver_id === "demo") {
    return false;
  }
  const streamPresets = device.capabilities.presets.filter(
    (p) =>
      p.mode === "stream" &&
      (channelTier === undefined || p.max_channels >= channelTier)
  );
  const pool =
    streamPresets.length > 0
      ? streamPresets
      : device.capabilities.presets.filter((p) => p.mode === "stream");
  return pool.some((p) => p.supports_continuous === true);
}

export function getPresetMaxSamples(
  device: BackendDeviceInfo | null,
  acqMode: AcquisitionMode,
  channelTier: number
): number | null {
  if (!device) return null;
  const wantMode = acqMode === "stream" ? "stream" : "buffer";
  const matching = device.capabilities.presets.filter(
    (p) => p.mode === wantMode && p.max_channels >= channelTier
  );
  const pool =
    matching.length > 0
      ? matching
      : device.capabilities.presets.filter((p) => p.mode === wantMode);
  let maxSamples: number | null = null;
  for (const p of pool) {
    if (typeof p.max_samples === "number" && p.max_samples > 0) {
      maxSamples = maxSamples === null ? p.max_samples : Math.max(maxSamples, p.max_samples);
    }
  }
  return maxSamples;
}

export function estimateCaptureBytes(sampleCount: number, channelTier: number): number {
  return Math.ceil(Math.max(0, sampleCount) / 8) * Math.max(1, channelTier);
}

export function getMaxSamplesForConfig(
  device: BackendDeviceInfo | null,
  acqMode: AcquisitionMode,
  channelTier: number,
  hostMemoryBudgetBytes?: number
): number {
  const chCount = Math.max(1, channelTier);

  if (supportsContinuousStreaming(device, acqMode, channelTier)) {
    const budget =
      typeof hostMemoryBudgetBytes === "number" && hostMemoryBudgetBytes > 0
        ? hostMemoryBudgetBytes
        : DEFAULT_STREAM_MEMORY_BUDGET_BYTES;
    const ramCap = alignSampleCountDown(Math.floor((budget * 8) / chCount));
    const presetMax = getPresetMaxSamples(device, acqMode, channelTier);
    return presetMax !== null ? Math.min(ramCap, alignSampleCountDown(presetMax)) : ramCap;
  }

  const hostByteCap = alignSampleCountDown(Math.floor((MAX_HOST_BYTES * 8) / chCount));
  const hostCap = Math.min(MAX_HOST_SAMPLES, hostByteCap);

  if (acqMode === "buffer") {
    const memBits = getHardwareMemoryBits(device);
    if (memBits) {
      const sdramCap = alignSampleCountDown(Math.floor(memBits / chCount));
      return Math.min(hostCap, sdramCap);
    }
  }

  if (acqMode === "buffer_rle") {
    const rleCap = chCount > 8 ? 100_000_000 : 200_000_000;
    return Math.min(hostCap, rleCap);
  }

  return hostCap;
}

export function getSupportedSampleCounts(
  device: BackendDeviceInfo | null,
  acqMode: AcquisitionMode,
  channelTier: number,
  sampleRateHz: number,
  hostMemoryBudgetBytes?: number
): number[] {
  const rate = Math.max(1_000, sampleRateHz);
  const canContinuous = supportsContinuousStreaming(device, acqMode, channelTier);
  const presets = canContinuous ? STREAM_DURATION_PRESETS_SEC : DURATION_PRESETS_SEC;
  const ceiling = getMaxSamplesForConfig(
    device,
    acqMode,
    channelTier,
    hostMemoryBudgetBytes
  );
  const seen = new Set<number>();
  const out: number[] = [];

  for (const sec of presets) {
    const aligned = alignSampleCountUp(sec * rate);
    if (aligned > ceiling) continue;
    if (!seen.has(aligned)) {
      seen.add(aligned);
      out.push(aligned);
    }
  }

  // Always expose exact SDRAM capacity in Buffer Raw mode so the user can fill 100% of hardware RAM.
  if (acqMode === "buffer" && getHardwareMemoryBits(device) && !seen.has(ceiling)) {
    seen.add(ceiling);
    out.push(ceiling);
  }

  out.sort((a, b) => a - b);
  return out.length > 0 ? out : [Math.min(ceiling, 65_536)];
}

export function getSupportedVthPresets(device: BackendDeviceInfo | null) {
  const minV = device?.capabilities.voltage_threshold?.min_volts ?? 0.0;
  const maxV = device?.capabilities.voltage_threshold?.max_volts ?? 5.0;
  return VTH_PRESETS.filter((p) => p.volts >= minV - 1e-6 && p.volts <= maxV + 1e-6);
}

/**
 * Clamp and reconcile a HardwareAcquisitionSettings object against the selected device's
 * real hardware capabilities so no invalid (mode, channelTier, sampleRate, sampleCount, vth)
 * combination can ever be displayed or sent to the driver.
 */
export function sanitizeHardwareSettings(
  hw: HardwareAcquisitionSettings,
  device: BackendDeviceInfo | null,
  options?: { prevRateHz?: number; hostMemoryBudgetBytes?: number }
): HardwareAcquisitionSettings {
  const validModes = getSupportedAcqModes(device);
  const acqMode: AcquisitionMode = validModes.includes(hw.acqMode)
    ? hw.acqMode
    : validModes[0];

  const validTiers = getSupportedChannelTiers(device, acqMode);
  let channelTier = hw.channelTier;
  if (validTiers.length > 0 && !validTiers.some((t) => t.tier === channelTier)) {
    const le = validTiers.find((t) => t.tier <= channelTier);
    channelTier = le ? le.tier : validTiers[0].tier;
  }

  const validRates = getSupportedSampleRates(device, acqMode, channelTier);
  let sampleRateHz = hw.sampleRateHz;
  if (!validRates.includes(sampleRateHz)) {
    // Pick the highest supported rate <= desired, else the lowest supported rate.
    let best = validRates[0];
    for (const r of validRates) {
      if (r <= sampleRateHz) best = r;
    }
    sampleRateHz = best;
  }

  const canContinuous = supportsContinuousStreaming(device, acqMode, channelTier);
  const continuous = Boolean(hw.continuous && canContinuous);
  const presets = canContinuous ? STREAM_DURATION_PRESETS_SEC : DURATION_PRESETS_SEC;

  // If sample rate changed, preserve the user's selected capture duration before clamping.
  let targetSamples = hw.sampleCount;
  if (options?.prevRateHz && options.prevRateHz > 0 && options.prevRateHz !== sampleRateHz) {
    const prevSec = hw.sampleCount / options.prevRateHz;
    targetSamples = alignSampleCountUp(prevSec * sampleRateHz);
  }

  const maxSamples = getMaxSamplesForConfig(
    device,
    acqMode,
    channelTier,
    options?.hostMemoryBudgetBytes
  );
  const validCounts = getSupportedSampleCounts(
    device,
    acqMode,
    channelTier,
    sampleRateHz,
    options?.hostMemoryBudgetBytes
  );
  const maxDurationSamples = alignSampleCountUp(presets[presets.length - 1] * sampleRateHz);
  const effectiveCeiling = Math.min(maxSamples, Math.max(maxDurationSamples, validCounts[validCounts.length - 1]));

  let sampleCount = alignSampleCountUp(targetSamples);
  if (sampleCount > effectiveCeiling || sampleCount < MIN_HARDWARE_SAMPLES) {
    // Clamp to the largest valid preset <= effectiveCeiling (or effectiveCeiling itself).
    sampleCount = Math.min(effectiveCeiling, Math.max(MIN_HARDWARE_SAMPLES, sampleCount));
    if (sampleCount > maxSamples) {
      sampleCount = alignSampleCountDown(maxSamples);
    }
  }
  // If sample rate changed, snap to the nearest preset in validCounts so the dropdown highlights cleanly.
  if (options?.prevRateHz && options.prevRateHz !== sampleRateHz && validCounts.length > 0) {
    let closest = validCounts[0];
    let bestDist = Math.abs(validCounts[0] - sampleCount);
    for (const c of validCounts) {
      const d = Math.abs(c - sampleCount);
      if (d < bestDist) {
        bestDist = d;
        closest = c;
      }
    }
    sampleCount = closest;
  }

  const vthSpec = device?.capabilities.voltage_threshold;
  let vthVolts = hw.vthVolts;
  let vthLabel = hw.vthLabel;
  if (vthSpec) {
    const clamped = Math.max(vthSpec.min_volts, Math.min(vthSpec.max_volts, vthVolts));
    if (Math.abs(clamped - vthVolts) > 1e-6) {
      vthVolts = Math.round(clamped * 100) / 100;
      const preset = VTH_PRESETS.find((p) => Math.abs(p.volts - vthVolts) < 0.02);
      vthLabel = preset ? preset.label : `${vthVolts}V`;
    }
  }

  return {
    ...hw,
    acqMode,
    channelTier,
    sampleRateHz,
    sampleCount,
    continuous,
    vthVolts,
    vthLabel,
  };
}
