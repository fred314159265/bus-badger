import { formatDuration, type DecodedFrame } from "../types/studio";
import { safeJsonStringify } from "../utils/frameExport";
import { uartBits } from "../utils/uartTrace";

interface Props {
  frame: DecodedFrame;
  sampleRate: number;
  onJumpToSample: (sample: number, desiredSpan?: number) => void;
}

export function UartFrameInspector({ frame, sampleRate, onJumpToSample }: Props) {
  const jump = (sample: number) => onJumpToSample(sample, Math.ceil((frame.endSample - frame.startSample) * 1.25));
  const f = frame.fields;
  const bits = uartBits(frame);
  const metrics: [string, string][] = [];
  const time = (n: number) => formatDuration(n, sampleRate);
  if (typeof f.baud === "number") {
    const auto = typeof f.baud_confidence === "number";
    metrics.push([auto ? "Auto baud" : "Baud", String(f.baud)]);
    if (auto) metrics.push(["Timing fit", Math.round(Number(f.baud_confidence) * 100) + "%"]);
  }
  if (typeof f.measured_baud === "number") {
    const error = typeof f.baud_error_pct === "number" ? " (" + f.baud_error_pct + "%)" : "";
    metrics.push(["Word estimate", f.measured_baud + " baud" + error]);
  }
  if (typeof f.parity_received === "number") {
    metrics.push(["Parity", f.parity_received + (typeof f.parity_expected === "number"
      ? " received, " + f.parity_expected + " expected" : " (ignored)")]);
  }
  for (const [key, label] of [
    ["gap_samples", "Idle gap"], ["turnaround_samples", "Direction change"],
    ["drift_samples", "End drift"], ["jitter_samples", "Peak jitter"],
    ["rejected_starts", "Rejected starts"], ["narrow_pulses", "Narrow pulses"],
    ["duration_bits", "BREAK length"],
  ]) {
    const n = f[key];
    if (typeof n !== "number") continue;
    const unit = key.endsWith("_samples") ? " samples" : key === "duration_bits" ? " bits" : "";
    const value = key === "gap_samples" || key === "turnaround_samples" ? time(n) : n + unit;
    metrics.push([label, value]);
  }
  return (
    <div className="can-inspector">
      <div className="can-inspector-head">
        <strong className="can-inspector-title mono">{frame.label}</strong>
        <span className="can-inspector-meta">{frame.row === 1 ? "TX" : "RX"} · {time(frame.endSample - frame.startSample)}</span>
      </div>
      {bits.filter(b => b.issue).map(b => (
        <button key={b.sample} className="can-issue-btn sev-error" onClick={() => jump(b.sample)}>
          {b.issue} · {b.name} at sample {b.sample}
        </button>
      ))}
      {f.baud_ambiguous === true && <span className="sev-warning">Ambiguous baud rate. Verify manually or select more varied traffic.</span>}
      {typeof f.missing === "string" && <span>Capture ended before {f.missing}</span>}
      {f.uart_trace_omitted === true && <span>Bit detail omitted from this decode window</span>}
      <div className="can-kv-grid mono">
        {metrics.map(([label, value]) => (
          <div key={label} style={{ display: "contents" }}>
            <span className="can-kv-key">{label}</span>
            <span className="can-kv-val">{value}</span>
          </div>
        ))}
      </div>
      {bits.length > 0 && <>
        <strong>Sample points</strong>
        <div className="can-field-list mono">
          {bits.map(b => (
            <button key={b.sample} className={"can-field-row" + (b.issue ? " cat-error" : "")}
              onClick={() => jump(b.sample)} title={"Jump to sample " + b.sample}>
              <span className={"can-field-dot " + (b.issue ? "cat-error" : "cat-data")} />
              <span>{b.name}</span><span>{b.value}</span><span className="can-field-span">@{b.sample}</span>
            </button>
          ))}
        </div>
      </>}
      <details><summary>Raw JSON</summary><pre className="frame-detail-pre">{safeJsonStringify(f, 2)}</pre></details>
    </div>
  );
}
