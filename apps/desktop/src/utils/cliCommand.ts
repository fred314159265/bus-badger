import type { CaptureTab } from "../types/studio";

/** The `bus-badger-cli` command that reproduces a tab's capture and decoders. */
export function buildCliCommand(tab: CaptureTab): string {
  const decodeSuffix = (file: string) =>
    tab.analyzers
      .filter((a) => a.enabled)
      .map((a) =>
        a.kind === "native"
          ? `bus-badger-cli decode ${file} --decoder ${a.decoderId}`
          : `bus-badger-cli decode ${file} --script ${a.fileName ?? `${a.decoderId}.js`}`
      )
      .join(" && ");

  if (tab.kind === "file") {
    const suffix = decodeSuffix(tab.title);
    return suffix || `bus-badger-cli info ${tab.title}`;
  }
  const hw = tab.hardware;
  const depthFlag = hw.continuous ? "--continuous" : `--samples ${hw.sampleCount}`;
  const capture = `bus-badger-cli capture --device ${hw.deviceId} --rate ${hw.sampleRateHz} ${depthFlag} --vth ${hw.vthVolts} -o capture.sr`;
  const suffix = decodeSuffix("capture.sr");
  return suffix ? `${capture} && ${suffix}` : capture;
}
