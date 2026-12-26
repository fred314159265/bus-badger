import type { CaptureTab } from "../../types/studio";

/** Size `canvas` for the screen's pixel density and return its context, in CSS pixels. */
export function prepareCanvas(
  canvas: HTMLCanvasElement,
  width: number,
  height: number
): CanvasRenderingContext2D | null {
  const dpr = window.devicePixelRatio || 1;
  if (canvas.width !== Math.floor(width * dpr) || canvas.height !== Math.floor(height * dpr)) {
    canvas.width = Math.floor(width * dpr);
    canvas.height = Math.floor(height * dpr);
  }
  const ctx = canvas.getContext("2d");
  ctx?.setTransform(dpr, 0, 0, dpr, 0, 0);
  return ctx;
}

/** Clean time steps (1, 2 or 5 times a power of ten) counted from the trigger. */
export function timeGrid(tab: CaptureTab, canvasWidth: number) {
  const spanSec = Math.max(1e-9, (tab.viewport.endSample - tab.viewport.startSample) / tab.recordedSampleRate);
  const targetTicks = Math.max(4, Math.floor(canvasWidth / 110));
  const rawStepSec = spanSec / targetTicks;
  // Not `Math.pow`: its last digit depends on the processor, and with it the step chosen for a
  // span that is right on the limit between two.
  const mag = Number(`1e${Math.floor(Math.log10(rawStepSec))}`);
  const norm = rawStepSec / mag;
  const stepSec = (norm <= 1 ? 1 : norm <= 2 ? 2 : norm <= 5 ? 5 : 10) * mag;
  const stepSamples = stepSec * tab.recordedSampleRate;
  const triggerOrigin = tab.triggerSample ?? 0;
  const firstTick =
    Math.floor((tab.viewport.startSample - triggerOrigin) / stepSamples) * stepSamples +
    triggerOrigin;
  return { stepSec, stepSamples, firstTick };
}
