import { describe, expect, it } from "vitest";
import {
  appendWarnings,
  captureToastMessage,
  endedEarlyWarning,
  isCaptureFault,
  toastDurationMs,
} from "../utils/captureMessages";

const SUMMARY = "1,000 Sa @ 1.00 MHz on Demo (42 edges)";

describe("capture toast messages", () => {
  it("names each way a capture can end early", () => {
    expect(captureToastMessage(null, SUMMARY)).toBe(`Captured ${SUMMARY}`);
    expect(captureToastMessage(undefined, SUMMARY)).toBe(`Captured ${SUMMARY}`);
    expect(captureToastMessage("user_stopped", SUMMARY)).toBe(`Stopped — kept ${SUMMARY}`);
    expect(captureToastMessage("disk_limit", SUMMARY)).toContain("Disk spool limit");
    expect(captureToastMessage("memory_limit", SUMMARY)).toContain("Host RAM limit");
    expect(captureToastMessage("hardware_limit", SUMMARY)).toContain("sample counter limit");
    expect(captureToastMessage("short_capture", SUMMARY)).toContain("fewer samples than requested");
  });

  it("says a USB or device fault cut the capture short, and that the data was kept", () => {
    // These stop codes come from the drivers (bus_badger_driver_api::stop_reason).
    const faults: Record<string, string> = {
      usb_error: "USB transfer failed",
      usb_timeout: "stopped sending data",
      stream_overflow: "overflow",
      device_disconnected: "disconnected",
    };
    for (const [code, phrase] of Object.entries(faults)) {
      const msg = captureToastMessage(code, SUMMARY);
      expect(msg).toContain(phrase);
      expect(msg).toContain(`kept ${SUMMARY}`);
      expect(msg.startsWith("Captured")).toBe(false);
      expect(isCaptureFault(code)).toBe(true);
      expect(endedEarlyWarning(code)).toContain("incomplete");
    }
    for (const code of [null, undefined, "", "user_stopped", "disk_limit", "hardware_limit", "short_capture"]) {
      expect(isCaptureFault(code)).toBe(false);
    }
  });

  it("an unknown stop code still reports the capture rather than hiding it", () => {
    expect(captureToastMessage("some_future_code", SUMMARY)).toBe(`Captured ${SUMMARY}`);
  });

  it("appends warnings only when there are some", () => {
    expect(appendWarnings("Opened a.sr", undefined)).toBe("Opened a.sr");
    expect(appendWarnings("Opened a.sr", [])).toBe("Opened a.sr");
    expect(appendWarnings("Opened a.sr", ["  ", ""])).toBe("Opened a.sr");
    expect(appendWarnings("Opened a.sr", ["no sample rate", "2 analog channels skipped"])).toBe(
      "Opened a.sr — Warning: no sample rate · 2 analog channels skipped"
    );
  });

  it("keeps a toast with a fault or warnings on screen long enough to read", () => {
    expect(toastDurationMs(null, [])).toBe(2600);
    expect(toastDurationMs("user_stopped", undefined)).toBe(2600);
    expect(toastDurationMs("usb_error", [])).toBeGreaterThan(5000);
    expect(toastDurationMs(null, ["something"])).toBeGreaterThan(5000);
  });
});
