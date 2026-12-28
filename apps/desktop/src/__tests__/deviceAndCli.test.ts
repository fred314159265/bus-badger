import { describe, expect, it } from "vitest";
import type { BackendDeviceInfo } from "../backend/api";
import { switchTabToDevice } from "../state/deviceSwitch";
import { buildCliCommand } from "../utils/cliCommand";
import { makeNative, makeScript, makeTab } from "./helpers/fixtures";
import { DEMO_DEVICE } from "./helpers/fakeTauri";

function device(mode: "stream" | "buffer", supports_rle: boolean, rates: number[]) {
  return {
    ...DEMO_DEVICE,
    id: "dslogic:2",
    driver_id: "dslogic",
    model: "DSLogic U2",
    capabilities: {
      ...DEMO_DEVICE.capabilities,
      supports_rle,
      presets: [
        { mode, max_channels: 16, max_sample_rate: Math.max(...rates), supported_rates: rates },
      ],
    },
  } as unknown as BackendDeviceInfo;
}

describe("switching a tab to another device", () => {
  it("changes nothing when it is the same device", () => {
    const tab = makeTab();
    const same = { ...device("stream", false, [10_000_000]), id: tab.hardware.deviceId };
    expect(switchTabToDevice(tab, same, undefined)).toBe(tab);
  });

  it("picks the acquisition mode the device has", () => {
    const mode = (dev: BackendDeviceInfo) =>
      switchTabToDevice(makeTab(), dev, undefined).hardware.acqMode;
    expect(mode(device("stream", true, [1_000_000]))).toBe("stream");
    expect(mode(device("buffer", true, [1_000_000]))).toBe("buffer_rle");
    expect(mode(device("buffer", false, [1_000_000]))).toBe("buffer");
  });

  it("keeps the rate if it can, and otherwise takes 10 MHz, 1 MHz or the fastest", () => {
    const rate = (current: number, rates: number[]) => {
      const tab = makeTab();
      tab.hardware = { ...tab.hardware, sampleRateHz: current };
      return switchTabToDevice(tab, device("stream", false, rates), undefined).hardware
        .sampleRateHz;
    };
    expect(rate(2_000_000, [1_000_000, 2_000_000, 10_000_000])).toBe(2_000_000);
    expect(rate(2_000_000, [1_000_000, 10_000_000])).toBe(10_000_000);
    expect(rate(2_000_000, [1_000_000, 5_000_000])).toBe(1_000_000);
    expect(rate(2_000_000, [5_000_000, 20_000_000])).toBe(20_000_000);
  });
});

describe("the CLI command of a tab", () => {
  it("decodes a file with the enabled decoders only", () => {
    expect(buildCliCommand(makeTab())).toBe("bus-badger-cli info bench.sr");
    const analyzers = [
      makeNative("bus"),
      makeNative("off", "spi", { enabled: false }),
      makeScript("hla", "js_hla", "bus"),
    ];
    expect(buildCliCommand(makeTab({ analyzers }))).toBe(
      "bus-badger-cli decode bench.sr --decoder i2c --channel scl=0 --channel sda=1 && bus-badger-cli decode bench.sr --script hla.js"
    );
  });

  it("captures from the device first on a live tab", () => {
    const live = makeTab({ kind: "live", analyzers: [makeNative("bus")] } as never);
    expect(buildCliCommand(live)).toBe(
      "bus-badger-cli capture --device dslogic:1 --rate 1000000 --samples 40000 --vth 1.65 -o capture.sr" +
        " && bus-badger-cli decode capture.sr --decoder i2c --channel scl=0 --channel sda=1"
    );
    live.hardware.continuous = true;
    expect(buildCliCommand(live)).toContain(" --continuous ");
  });
});
