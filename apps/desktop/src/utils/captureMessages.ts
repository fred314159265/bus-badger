/** Stop codes that mean a capture was cut short by a USB or device fault (data before the stop is valid). */
const FAULT_STOP_REASONS = new Set([
  "usb_error",
  "usb_timeout",
  "stream_overflow",
  "device_disconnected",
]);

export function isCaptureFault(stopReason: string | null | undefined): boolean {
  return !!stopReason && FAULT_STOP_REASONS.has(stopReason);
}

/**
 * Toast text for a finished capture. `summary` describes what was kept
 * (e.g. "1,000 Sa @ 1.00 MHz on Demo (42 edges)"); the stop reason says why it ended.
 */
export function captureToastMessage(
  stopReason: string | null | undefined,
  summary: string
): string {
  switch (stopReason) {
    case "disk_limit":
      return `Disk spool limit reached — saved ${summary}`;
    case "memory_limit":
      return `Host RAM limit reached — saved ${summary}`;
    case "user_stopped":
      return `Stopped — kept ${summary}`;
    case "hardware_limit":
      return `Hardware sample counter limit reached — saved ${summary}`;
    case "short_capture":
      return `Device stored fewer samples than requested — saved ${summary}`;
    case "usb_error":
      return `USB transfer failed mid-capture — kept ${summary}`;
    case "usb_timeout":
      return `Device stopped sending data mid-capture — kept ${summary}`;
    case "stream_overflow":
      return `Stream overflow (host could not keep up) — kept ${summary}`;
    case "device_disconnected":
      return `Device disconnected mid-capture — kept ${summary}`;
    default:
      return `Captured ${summary}`;
  }
}

/** Warning for a capture opened from a file whose device cut it short, or `null`. */
export function endedEarlyWarning(stopReason: string | null | undefined): string | null {
  switch (stopReason) {
    case "short_capture":
      return "This capture is incomplete: the device stored fewer samples than requested";
    case "usb_error":
      return "This capture is incomplete: a USB transfer failed";
    case "usb_timeout":
      return "This capture is incomplete: the device stopped sending data";
    case "stream_overflow":
      return "This capture is incomplete: the host could not keep up with the device";
    case "device_disconnected":
      return "This capture is incomplete: the device was disconnected";
    default:
      return null;
  }
}

/** Append non-fatal warnings (from a file load or a driver) to a toast message. */
export function appendWarnings(message: string, warnings: readonly string[] | undefined): string {
  const shown = (warnings ?? []).map((w) => w.trim()).filter((w) => w.length > 0);
  if (shown.length === 0) return message;
  return `${message} — Warning: ${shown.join(" · ")}`;
}

/** How long a toast stays up: long enough to read when it carries a fault or warnings. */
export function toastDurationMs(
  stopReason: string | null | undefined,
  warnings: readonly string[] | undefined
): number {
  return isCaptureFault(stopReason) || (warnings?.length ?? 0) > 0 ? 9000 : 2600;
}
