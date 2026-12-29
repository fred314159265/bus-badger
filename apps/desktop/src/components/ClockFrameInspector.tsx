import { useMemo } from "react";
import { formatDuration, formatFrequency, type DecodedFrame } from "../types/studio";
import { clockBits, clockData, clockIssues, clockIssueSeverity, clockPulses } from "../utils/clockTrace";
import { safeJsonStringify } from "../utils/frameExport";

interface Props {
  frame: DecodedFrame;
  frames: DecodedFrame[];
  sampleRate: number;
  onJumpToSample: (sample: number, desiredSpan?: number) => void;
}

function targetAddress(frame: DecodedFrame) {
  const { raw, special, hex } = frame.fields;
  if (frame.frameType !== "address" || special) return;
  if (typeof raw === "number" && raw >= 0xf0 && raw <= 0xf7) return;
  return hex;
}

export function ClockFrameInspector({ frame, frames, sampleRate, onJumpToSample }: Props) {
  const bits = clockBits(frame);
  const issues = clockIssues(frame);
  const pulses = clockPulses(frame);
  const f = frame.fields;
  const jump = (sample: number) => onJumpToSample(sample, frame.frameType === "transaction"
    ? undefined : Math.ceil((frame.endSample - frame.startSample) * 1.25));
  const address = targetAddress(frame);
  const stats = useMemo(() => {
    if (typeof address !== "string") return null;
    let read = 0, write = 0, nack = 0;
    for (const other of frames) {
      if (targetAddress(other) !== address) continue;
      if (other.fields.rw === "read") read++;
      else write++;
      if (other.fields.ack === false) nack++;
    }
    return [read + " read", write + " write", nack + " address NACK"].join(" · ");
  }, [frames, address]);
  const metrics: [string, string][] = [];
  if (typeof f.clock_hz === "number") metrics.push(["Mean clock", formatFrequency(f.clock_hz)]);
  if (typeof f.duty_pct === "number") metrics.push(["Clock high", f.duty_pct + "%"]);
  if (typeof f.special === "string") metrics.push(["Bus code", f.special]);
  if (typeof f.raw === "number") metrics.push(["Wire address", "0x" + f.raw.toString(16).toUpperCase().padStart(2,"0")]);
  if (typeof f.rw === "string") metrics.push(["Direction", f.rw]);
  if (typeof f.pec_ok === "boolean") metrics.push(["PEC", f.pec_ok ? "Valid" : "Mismatch"]);
  if (typeof f.mode_hint === "number") metrics.push(["Check SPI mode", String(f.mode_hint)]);
  for (const [key,label] of [
    ["min_setup_samples","Min setup"], ["min_hold_samples","Min hold"],
    ["min_low_samples","Min low"], ["max_low_samples","Max low"], ["min_high_samples","Min high"],
    ["cs_setup_samples","CS to first clock"], ["cs_hold_samples","Last clock to CS"],
  ]) {
    const n = f[key];
    if (typeof n === "number") metrics.push([label, (sampleRate > 0 ? formatDuration(n, sampleRate) + " · " : "") + n + " samples"]);
  }
  const wire = bits[0];
  const lines = wire?.sda !== undefined ? "SDA" : [wire?.mosi !== undefined && "MOSI", wire?.miso !== undefined && "MISO"].filter(Boolean).join("/");
  return <div className="can-inspector">
    <div className="can-inspector-head">
      <strong className="can-inspector-title mono">{frame.label}</strong>
      <span className="can-inspector-meta">{typeof f.transaction === "number" ? "#" + f.transaction + " · " : ""}@{frame.startSample}</span>
    </div>
    {issues.map((i,index) => (
      <button key={index} className={"can-issue-btn sev-" + clockIssueSeverity(i)} onClick={() => jump(i.sample)}>
        {i.kind} · {i.message} @{i.sample}
      </button>
    ))}
    {pulses.length > 0 && <div className="can-field-list mono">
      {pulses.map(p => <button key={p.sample} className="can-field-row"
        aria-label={`Clock ${p.level ? "high" : "low"} @${p.sample}`} onClick={() => jump(p.sample)}>
        <span className="can-field-dot cat-data"/><span>Clock</span>
        <span>{p.level ? "High" : "Low"}</span><span className="can-field-span">@{p.sample}</span>
      </button>)}
    </div>}
    {f.alignment_unknown === true && !issues.some(i => i.code === "alignment_unknown") && <span>CS already active at capture start. Verify word alignment.</span>}
    {stats && <span>{stats}</span>}
    {f.rw === "read" && f.ack === false && frame.frameType === "data" && <span>Controller NACK ends a read</span>}
    <div className="can-kv-grid mono">
      {metrics.map(([label,value]) => <div key={label} style={{display:"contents"}}>
        <span className="can-kv-key">{label}</span><span className="can-kv-val">{value}</span>
      </div>)}
    </div>
    {f.clock_trace_omitted === true && <span>Bit detail outside the current trace window</span>}
    {bits.length > 0 && <>
      <strong>Sample points · {lines}</strong>
      <div className="can-field-list mono">
        {bits.map(b => <button key={b.sample} className="can-field-row" title={"Jump to sample " + b.sample} onClick={() => jump(b.sample)}>
          <span className="can-field-dot cat-data"/><span>{b.name}</span><span>{clockData(b)}</span><span className="can-field-span">@{b.sample}</span>
        </button>)}
      </div>
    </>}
    <details><summary>Raw JSON</summary><pre className="frame-detail-pre">{safeJsonStringify(f, 2)}</pre></details>
  </div>;
}
