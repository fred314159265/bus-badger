import { AlertTriangle, Crosshair, Info } from "lucide-react";
import {
  formatDuration,
  formatTimeUs,
  type DecodedFrame,
  type RadixFormat,
} from "../types/studio";
import {
  classifyCanField,
  collectCanIssues,
  computeCanJumpTarget,
  formatCanCrcHex,
  formatCanFieldValue,
  formatCanPayloadBytes,
  parseCanTrace,
  summarizeCanTraceBits,
} from "../utils/canTrace";
import { frameFitSpan } from "../utils/activityNav";
import { safeJsonStringify } from "../utils/frameExport";
import { formatFrameByRadix } from "./waveform/frameLabels";

interface CanFrameInspectorProps {
  frame: DecodedFrame & { analyzerName: string };
  radix: RadixFormat;
  sampleRate: number;
  triggerSample: number | null;
  onJumpToSample: (sample: number, desiredSpan?: number) => void;
}

const RADIX_NAME: Record<RadixFormat, string> = {
  hex: "HEX",
  ascii: "ASCII",
  dec: "DEC",
  bin: "BIN",
};

export function CanFrameInspector({
  frame,
  radix,
  sampleRate,
  triggerSample,
  onJumpToSample,
}: CanFrameInspectorProps) {
  const f = frame.fields;
  const trace = parseCanTrace(f);
  const issues = collectCanIssues(frame, trace);
  const bitSummary = trace?.bits ? summarizeCanTraceBits(trace.bits) : null;

  const isFd = f.fd === true || frame.frameType === "can_fd_frame" || frame.frameType === "can_fd";
  const isNonIso = f.fd_variant === "non_iso";
  const isExtended = typeof f.extended === "boolean" ? f.extended : null;
  const isRtr = f.rtr === true;
  const isBrs = f.brs === true;
  const isEsi = f.esi === true;
  const isLongAck = f.long_ack === true;
  const isRecovered = f.recovered === true;
  const isTruncated = frame.frameType === "truncated_frame";
  const isOmitted = f.can_trace_omitted === true;

  const crcBits = typeof f.crc_bits === "number" && Number.isFinite(f.crc_bits) ? f.crc_bits : 15;
  const hasCrcPair = typeof f.crc === "number" || typeof f.crc_expected === "number";
  const crcRx = typeof f.crc === "number" ? formatCanCrcHex(f.crc, crcBits) : "—";
  const crcExp =
    typeof f.crc_expected === "number" ? formatCanCrcHex(f.crc_expected, crcBits) : "—";
  const crcOk = typeof f.crc_ok === "boolean" ? f.crc_ok : null;

  const dataBytes = Array.isArray(f.data)
    ? f.data.filter((v): v is number => typeof v === "number" && Number.isFinite(v))
    : [];

  const frameJump = () => {
    const span = frameFitSpan(frame);
    onJumpToSample(Math.round((frame.startSample + frame.endSample) / 2), span);
  };

  return (
    <div className="can-inspector">
      {/* Header */}
      <div className="can-inspector-head">
        <strong className="mono can-inspector-title" title={formatFrameByRadix(frame, radix)}>
          {formatFrameByRadix(frame, radix)}
        </strong>
        <button
          type="button"
          className="log-sample-link can-jump-chip"
          onClick={frameJump}
          title={`Zoom waveform to frame [${frame.startSample}, ${frame.endSample})`}
        >
          @{frame.startSample}
        </button>
      </div>
      <div className="can-inspector-meta">
        {frame.analyzerName} · {frame.frameType} ·{" "}
        {formatDuration(frame.endSample - frame.startSample, sampleRate)} ·{" "}
        {formatTimeUs(frame.startSample, sampleRate, triggerSample)}
      </div>

      {/* Summary Badges */}
      <div className="can-badge-row">
        <span className={`can-badge ${isFd ? "tone-accent" : "tone-neutral"}`}>
          {isFd ? (isNonIso ? "CAN FD Non-ISO" : "CAN FD") : hasCrcPair ? "Classic CAN" : "CAN"}
        </span>
        {isExtended !== null && (
          <span className="can-badge tone-neutral">{isExtended ? "Ext 29b" : "Std 11b"}</span>
        )}
        {isRtr && <span className="can-badge tone-neutral">RTR</span>}
        {isBrs && <span className="can-badge tone-accent">BRS</span>}
        {isEsi && <span className="can-badge tone-warn">ESI</span>}
        {f.long_crc_delimiter === true && <span className="can-badge tone-neutral">Late ACK</span>}
        {isLongAck && <span className="can-badge tone-neutral">Long ACK</span>}
        {typeof f.ack === "boolean" && (
          <span className={`can-badge ${f.ack ? "tone-ok" : "tone-warn"}`}>
            {f.ack ? "ACK" : "NACK"}
          </span>
        )}
        {crcOk !== null && (
          <span className={`can-badge ${crcOk ? "tone-ok" : "tone-error"}`}>
            {crcOk ? "CRC OK" : "CRC ERR"}
          </span>
        )}
        {f.form_ok === false && <span className="can-badge tone-error">Form ERR</span>}
        {isTruncated && <span className="can-badge tone-warn">Truncated</span>}
        {isRecovered && <span className="can-badge tone-warn">Recovered</span>}
      </div>

      {/* Adaptive Recovery Banner */}
      {isRecovered && (
        <div className="can-callout tone-warn" role="status">
          <AlertTriangle size={12} style={{ flexShrink: 0, marginTop: 1 }} />
          <div>
            <div style={{ fontWeight: 600 }}>Adaptive Recovery</div>
            <div className="mono" style={{ fontSize: 10.5, marginTop: 1 }}>
              Original error: {typeof f.original_error === "string" ? f.original_error : "initial strict decode failed"}
            </div>
          </div>
        </div>
      )}

      {/* Trace Omission / Summary Notice */}
      {isOmitted && (
        <div className="can-callout tone-neutral" role="note">
          <Info size={12} style={{ flexShrink: 0, marginTop: 1 }} />
          <div>
            Detailed trace omitted after 512 frames. Select a frame to inspect it individually.
          </div>
        </div>
      )}
      {!trace && !isOmitted && (
        <div className="can-summary-hint">
          Select a frame for wire detail or set <strong>Trace Detail</strong> to <strong>Fields + Bits</strong> for the capture.
        </div>
      )}

      {/* Click-to-Jump Issues */}
      {issues.length > 0 && (
        <div className="can-section">
          <div className="can-section-title">Issues ({issues.length})</div>
          <div className="can-issue-list">
            {issues.map((item) => {
              const target = computeCanJumpTarget(
                item.startSample,
                item.endSample,
                item.hasExactErrorSample ? item.focusSample : undefined
              );
              return (
                <button
                  key={item.id}
                  type="button"
                  className={`can-issue-btn sev-${item.severity}`}
                  onClick={() => onJumpToSample(target.sample, target.desiredSpan)}
                  title={
                    item.hasExactErrorSample
                      ? `Jump to error sample @${item.focusSample}`
                      : `Jump to ${item.fieldName} field [${item.startSample}, ${item.endSample})`
                  }
                >
                  <Crosshair size={11} style={{ flexShrink: 0, marginTop: 1 }} />
                  <div className="can-issue-body">
                    <div className="can-issue-head">
                      <span className="mono" style={{ fontWeight: 600 }}>{item.fieldName}</span>
                      <span className="mono can-issue-loc">
                        {item.hasExactErrorSample
                          ? `@${item.focusSample}`
                          : `${item.startSample}..${item.endSample}`}
                      </span>
                    </div>
                    <div className="can-issue-msg">{item.message}</div>
                  </div>
                </button>
              );
            })}
          </div>
        </div>
      )}

      {/* Structured Summary, CRC Pair & Validation */}
      <div className="can-section">
        <div className="can-section-title">Summary & Validation</div>
        <div className="can-kv-grid mono">
          {typeof f.id === "number" && (
            <>
              <span className="can-kv-key">ID</span>
              <span className="can-kv-val">
                {typeof f.id_hex === "string"
                  ? f.id_hex
                  : `0x${(f.id >>> 0).toString(16).toUpperCase().padStart(isExtended ? 8 : 3, "0")}`}
                <span className="can-kv-sub"> ({f.id})</span>
              </span>
            </>
          )}
          {(typeof f.dlc === "number" || typeof f.length === "number") && (
            <>
              <span className="can-kv-key">DLC / Len</span>
              <span className="can-kv-val">
                {typeof f.dlc === "number" ? `DLC ${f.dlc}` : ""}
                {typeof f.length === "number"
                  ? `${typeof f.dlc === "number" ? " · " : ""}${f.length} B`
                  : dataBytes.length > 0
                    ? ` · ${dataBytes.length} B`
                    : ""}
              </span>
            </>
          )}
          {dataBytes.length > 0 && (
            <>
              <span className="can-kv-key">Data ({RADIX_NAME[radix]})</span>
              <span className="can-kv-val can-kv-wrap">{formatCanPayloadBytes(dataBytes, radix)}</span>
            </>
          )}
          {hasCrcPair && (
            <>
              <span className="can-kv-key">CRC-{crcBits}</span>
              <span className="can-kv-val can-crc-pair">
                <span>Rx {crcRx}</span>
                <span className="can-kv-sub">/</span>
                <span>Exp {crcExp}</span>
                {crcOk !== null && (
                  <span className={`can-badge ${crcOk ? "tone-ok" : "tone-error"}`}>
                    {crcOk ? "OK" : "MISMATCH"}
                  </span>
                )}
              </span>
            </>
          )}
          {isNonIso && (
            <>
              <span className="can-kv-key">FD Variant</span>
              <span className="can-kv-val">Non-ISO (Bosch)</span>
            </>
          )}
          {typeof f.stuff_bits === "number" && (
            <>
              <span className="can-kv-key">Stuff Bits</span>
              <span className="can-kv-val">{f.stuff_bits}</span>
            </>
          )}
          {typeof f.stuff_bits_before_error === "number" && (
            <>
              <span className="can-kv-key">Stuff Before Err</span>
              <span className="can-kv-val">{f.stuff_bits_before_error}</span>
            </>
          )}
          {typeof f.stuff_count === "number" && (
            <>
              <span className="can-kv-key">SBC</span>
              <span className="can-kv-val can-crc-pair">
                <span>
                  {f.stuff_count}
                  {typeof f.stuff_count_expected === "number"
                    ? ` / exp ${f.stuff_count_expected}`
                    : ""}
                </span>
                {typeof f.stuff_count_ok === "boolean" && (
                  <span className={`can-badge ${f.stuff_count_ok ? "tone-ok" : "tone-error"}`}>
                    {f.stuff_count_ok ? "OK" : "ERR"}
                  </span>
                )}
              </span>
            </>
          )}
          {typeof f.stuff_count_parity_ok === "boolean" && (
            <>
              <span className="can-kv-key">SBC Parity</span>
              <span className="can-kv-val">
                <span className={`can-badge ${f.stuff_count_parity_ok ? "tone-ok" : "tone-error"}`}>
                  {f.stuff_count_parity_ok ? "OK" : "ERR"}
                </span>
              </span>
            </>
          )}
          {typeof f.fixed_stuff_ok === "boolean" && (
            <>
              <span className="can-kv-key">Fixed Stuff</span>
              <span className="can-kv-val">
                <span className={`can-badge ${f.fixed_stuff_ok ? "tone-ok" : "tone-error"}`}>
                  {f.fixed_stuff_ok ? "OK" : "ERR"}
                </span>
              </span>
            </>
          )}
          {typeof f.form_ok === "boolean" && (
            <>
              <span className="can-kv-key">Form</span>
              <span className="can-kv-val">
                <span className={`can-badge ${f.form_ok ? "tone-ok" : "tone-error"}`}>
                  {f.form_ok ? "OK" : "ERR"}
                </span>
              </span>
            </>
          )}
        </div>
      </div>

      {/* Click-to-Jump Field Breakdown */}
      {trace && trace.fields.length > 0 && (
        <div className="can-section">
          <div className="can-section-head">
            <span className="can-section-title">Fields ({trace.fields.length})</span>
            {bitSummary && (
              <span className="mono can-bits-pill" title="Decoded bit sample breakdown">
                {bitSummary.total}b
                {bitSummary.dynamicStuff > 0 ? ` · ${bitSummary.dynamicStuff}s` : ""}
                {bitSummary.fixedStuff > 0 ? ` · ${bitSummary.fixedStuff}f` : ""}
                {bitSummary.recoveredStuff > 0 ? ` · ${bitSummary.recoveredStuff}r` : ""}
                {bitSummary.dataPhaseBits > 0 ? ` · N/D` : ""}
              </span>
            )}
          </div>
          <div className="can-field-list">
            {trace.fields.map((field, idx) => {
              const cat = classifyCanField(field);
              const val = formatCanFieldValue(field, radix, f);
              const target = computeCanJumpTarget(
                field.start_sample,
                field.end_sample,
                field.error_sample
              );
              const spanSamples = Math.max(0, field.end_sample - field.start_sample);
              return (
                <button
                  key={`${field.name}-${field.start_sample}-${idx}`}
                  type="button"
                  className={`can-field-row cat-${cat}`}
                  aria-label={`Jump to field ${field.name}${val ? ` ${val}` : ""}`}
                  onClick={() => onJumpToSample(target.sample, target.desiredSpan)}
                  title={
                    field.issue
                      ? `${field.name}: ${field.issue} (click to jump)`
                      : `${field.name} [${field.start_sample}, ${field.end_sample}) — click to jump`
                  }
                >
                  <span className={`can-field-dot cat-${cat}`} />
                  <span className="mono can-field-name">{field.name}</span>
                  <span className="mono can-field-val">
                    {val ?? (field.issue ? "ERR" : "—")}
                  </span>
                  <span className="mono can-field-span">
                    {field.error_sample !== undefined
                      ? `@${field.error_sample}`
                      : formatDuration(spanSamples, sampleRate)}
                  </span>
                </button>
              );
            })}
          </div>
        </div>
      )}

      {/* Raw JSON Fallback (Collapsed by Default) */}
      <details className="can-raw-json">
        <summary>Raw JSON</summary>
        <pre className="frame-detail-pre">{safeJsonStringify(frame.fields, 2)}</pre>
      </details>
    </div>
  );
}
