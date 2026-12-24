import { useRef } from "react";
import { Plus, Trash2, X } from "lucide-react";
import { useFocusTrap } from "../hooks/useFocusTrap";
import type {
  ChannelConfig,
  TriggerCondition,
  TriggerPipelineConfig,
} from "../types/studio";

interface TriggerMatrixDrawerProps {
  channels: ChannelConfig[];
  trigger: TriggerPipelineConfig;
  /**
   * Stage limit reported by the selected device (`capabilities.triggers.max_stages`).
   * `0` means the device has no trigger engine; `null` means it is not known yet.
   */
  maxStages: number | null;
  deviceName: string;
  onChange: (next: TriggerPipelineConfig) => void;
  onClose: () => void;
}

const CYCLE_ORDER: TriggerCondition[] = ["X", "R", "F", "1", "0", "E"];

const COND_GLYPH: Record<TriggerCondition, string> = {
  X: "–",
  "0": "0",
  "1": "1",
  R: "↑",
  F: "↓",
  E: "↕",
};

/** 0 = no time limit. */
const TIMEOUT_CHOICES_S = [0, 10, 30, 60, 300, 1800];

function timeoutLabel(seconds: number): string {
  if (seconds === 0) return "Until I press Stop";
  return seconds >= 60 && seconds % 60 === 0 ? `${seconds / 60} min` : `${seconds} s`;
}

export function TriggerMatrixDrawer({
  channels,
  trigger,
  maxStages,
  deviceName,
  onChange,
  onClose,
}: TriggerMatrixDrawerProps) {
  const drawerRef = useRef<HTMLElement>(null);
  // Focus moves into the drawer on open, Tab wraps inside it, and focus returns on close.
  useFocusTrap(drawerRef);

  const triggerUnsupported = maxStages === 0;
  // Always keep one editable row; unknown capabilities are treated as a single stage.
  const stageLimit = Math.max(1, maxStages ?? 1);
  const canAddStage = !triggerUnsupported && trigger.stages.length < stageLimit;
  const overLimit = !triggerUnsupported && trigger.stages.length > stageLimit;

  const activeChannels = channels.slice(0, Math.min(channels.length, 16));

  // A time limit loaded from a session file may not be one of the usual choices.
  const timeoutChoices = [...new Set([...TIMEOUT_CHOICES_S, trigger.timeoutSeconds ?? 0])].sort(
    (a, b) => a - b
  );

  const cycleCell = (stageIdx: number, chIdx: number) => {
    const stages = trigger.stages.map((st, idx) => {
      if (idx !== stageIdx) return st;
      const cur = st.conditions[chIdx] ?? "X";
      const next = CYCLE_ORDER[(CYCLE_ORDER.indexOf(cur) + 1) % CYCLE_ORDER.length];
      const nextConds = { ...st.conditions };
      if (next === "X") {
        delete nextConds[chIdx];
      } else {
        nextConds[chIdx] = next;
      }
      return { ...st, conditions: nextConds };
    });
    onChange({ ...trigger, enabled: true, stages });
  };

  const addStage = () => {
    if (!canAddStage) return;
    onChange({
      ...trigger,
      enabled: true,
      stages: [
        ...trigger.stages,
        {
          id: `S${trigger.stages.length + 1}`,
          repeatCount: 1,
          conditions: {},
        },
      ],
    });
  };

  const removeStage = (idx: number) => {
    if (trigger.stages.length <= 1) return;
    const stages = trigger.stages
      .filter((_, i) => i !== idx)
      .map((st, i) => ({ ...st, id: `S${i + 1}` }));
    onChange({ ...trigger, stages });
  };

  const clearAll = () => {
    onChange({
      ...trigger,
      enabled: false,
      stages: [{ id: "S1", repeatCount: 1, conditions: {} }],
    });
  };

  return (
    <section
      ref={drawerRef}
      className="trigger-matrix-drawer"
      role="dialog"
      aria-label="Hardware Trigger Matrix"
      tabIndex={-1}
    >
      <div className="trigger-matrix-header">
        <div style={{ display: "flex", alignItems: "center", gap: 10 }}>
          <span style={{ fontWeight: 600, fontSize: 12 }}>
            Hardware Trigger Matrix ({trigger.stages.length} / {stageLimit}{" "}
            {stageLimit === 1 ? "Stage" : "Stages"})
          </span>
          <label
            style={{
              display: "inline-flex",
              alignItems: "center",
              gap: 6,
              fontSize: 11.5,
              color: "var(--text-secondary)",
            }}
          >
            <span>Pre-trigger:</span>
            <input
              type="range"
              min={0}
              max={90}
              step={5}
              value={trigger.preTriggerPercent}
              onChange={(e) =>
                onChange({ ...trigger, preTriggerPercent: Number(e.target.value) })
              }
              style={{ width: 92, accentColor: "var(--accent)" }}
            />
            <span className="mono">{trigger.preTriggerPercent}%</span>
          </label>
          <label
            style={{
              display: "inline-flex",
              alignItems: "center",
              gap: 6,
              fontSize: 11.5,
              color: "var(--text-secondary)",
            }}
            title="How long a capture waits for the trigger before it gives up"
          >
            <span>Wait for trigger:</span>
            <select
              className="select-native"
              value={String(trigger.timeoutSeconds ?? 0)}
              onChange={(e) => {
                const seconds = Number(e.target.value);
                onChange({ ...trigger, timeoutSeconds: seconds > 0 ? seconds : undefined });
              }}
            >
              {timeoutChoices.map((seconds) => (
                <option key={seconds} value={String(seconds)}>
                  {timeoutLabel(seconds)}
                </option>
              ))}
            </select>
          </label>
        </div>

        <div style={{ display: "flex", alignItems: "center", gap: 6 }}>
          <button
            type="button"
            className="btn-chip"
            onClick={addStage}
            disabled={!canAddStage}
            title={
              canAddStage
                ? "Add a sequential trigger stage"
                : triggerUnsupported
                  ? `${deviceName} has no trigger engine`
                  : `${deviceName} supports at most ${stageLimit} trigger stage${stageLimit === 1 ? "" : "s"}`
            }
          >
            <Plus size={12} /> Add Stage
          </button>
          <button type="button" className="btn-chip ghost" onClick={clearAll}>
            <Trash2 size={12} /> Clear All
          </button>
          <button
            type="button"
            className="btn-icon ghost"
            onClick={onClose}
            aria-label="Close trigger matrix"
          >
            <X size={14} />
          </button>
        </div>
      </div>

      <div style={{ fontSize: 11, color: "var(--text-muted)", lineHeight: 1.5 }} role="note">
        {triggerUnsupported
          ? `${deviceName} has no trigger engine — these conditions are not applied to its captures.`
          : "All conditions in a stage must match at the same time; stages are matched in order."}
        {overLimit
          ? ` Only the first ${stageLimit} stage${stageLimit === 1 ? "" : "s"} can be sent to ${deviceName}.`
          : ""}
      </div>

      <div className="trigger-matrix-table-wrap">
        <table className="trigger-matrix-table">
          <thead>
            <tr>
              <th style={{ width: 54 }}>Stage</th>
              {activeChannels.map((ch) => (
                <th key={ch.index} title={ch.name}>
                  <span style={{ display: "inline-flex", alignItems: "center", gap: 4 }}>
                    <span
                      style={{
                        width: 6,
                        height: 6,
                        borderRadius: "50%",
                        background: ch.color,
                      }}
                    />
                    <span className="mono">D{ch.index}</span>
                  </span>
                </th>
              ))}
              <th style={{ width: 34 }} />
            </tr>
          </thead>
          <tbody>
            {trigger.stages.map((st, sIdx) => (
              <tr key={st.id}>
                <td className="mono" style={{ fontWeight: 600 }}>
                  {st.id}
                </td>
                {activeChannels.map((ch) => {
                  const cond = st.conditions[ch.index] ?? "X";
                  return (
                    <td key={ch.index}>
                      <button
                        type="button"
                        className={`trig-cell-btn${cond !== "X" ? " active" : ""}`}
                        onClick={() => cycleCell(sIdx, ch.index)}
                        aria-label={`Trigger ${st.id} channel D${ch.index} ${ch.name} condition ${cond}`}
                        title={`D${ch.index} (${ch.name}) in ${st.id}: click to cycle – / ↑ / ↓ / 1 / 0 / ↕`}
                      >
                        {COND_GLYPH[cond]}
                      </button>
                    </td>
                  );
                })}
                <td>
                  {trigger.stages.length > 1 && (
                    <button
                      type="button"
                      className="btn-icon ghost"
                      style={{ width: 20, height: 20 }}
                      onClick={() => removeStage(sIdx)}
                      aria-label={`Remove stage ${st.id}`}
                    >
                      <X size={11} />
                    </button>
                  )}
                </td>
              </tr>
            ))}
          </tbody>
        </table>
      </div>
    </section>
  );
}
