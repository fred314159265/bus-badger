import type { AnalyzerInstance, CaptureTab } from "../types/studio";
import { getNativeDecoderSchema, normalizeNativeOptions } from "./decoderConfig";

/** Keep paths, option values and device identifiers together as shell arguments. */
function argument(value: unknown): string {
  const text = String(value);
  return /^[a-zA-Z0-9_./:+=,@-]+$/.test(text) ? text : "'" + text.replaceAll("'", "'\\''") + "'";
}

function nativeArguments(analyzer: AnalyzerInstance): string {
  const schema = getNativeDecoderSchema(analyzer.decoderId);
  const options = normalizeNativeOptions(analyzer.decoderId, analyzer.options);
  const parts = ["--decoder", argument(analyzer.decoderId)];
  for (const [name, channel] of Object.entries(analyzer.channels)) {
    if (channel >= 0) parts.push("--channel", argument(`${name}=${channel}`));
  }
  for (const [key, value] of Object.entries(options)) {
    const field = schema?.options.find((option) => option.id === key);
    if (value !== undefined && value !== field?.defaultValue) {
      parts.push("--option", argument(`${key}=${value}`));
    }
  }
  return parts.join(" ");
}

/** The `bus-badger-cli` command that reproduces a tab's capture and decoders. */
export function buildCliCommand(tab: CaptureTab): string {
  const decodeSuffix = (file: string) =>
    tab.analyzers
      .filter((a) => a.enabled)
      .map((a) => {
        const args = a.kind === "native"
          ? nativeArguments(a)
          : `--script ${argument(a.filePath ?? a.fileName ?? `${a.decoderId}.js`)}`;
        return `bus-badger-cli decode ${argument(file)} ${args}`;
      })
      .join(" && ");

  if (tab.kind === "file") {
    const file = tab.filePath ?? tab.title;
    return decodeSuffix(file) || `bus-badger-cli info ${argument(file)}`;
  }
  const hw = tab.hardware;
  const depthFlag = hw.continuous ? "--continuous" : `--samples ${hw.sampleCount}`;
  const capture = `bus-badger-cli capture --device ${argument(hw.deviceId)} --rate ${hw.sampleRateHz} ${depthFlag} --vth ${hw.vthVolts} -o capture.sr`;
  const suffix = decodeSuffix("capture.sr");
  return suffix ? `${capture} && ${suffix}` : capture;
}
