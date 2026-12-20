import { useEffect, useRef } from "react";
import { Plus, Trash2, X } from "lucide-react";
import type {
  ChannelConfig,
  TriggerCondition,
  TriggerPipelineConfig,
} from "../types/studio";

interface TriggerMatrixDrawerProps {
  channels: ChannelConfig[];
  trigger: TriggerPipelineConfig;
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

export function TriggerMatrixDrawer({
  channels,
  trigger,
  onChange,
  onClose,
}: TriggerMatrixDrawerProps) {
  const drawerRef = useRef<HTMLElement>(null);

  useEffect(() => {
    const previouslyFocused = document.activeElement as HTMLElement | null;
    const focusTarget =
      drawerRef.current?.querySelector<HTMLElement>("button, input, select, [tabIndex]") ??
      drawerRef.current;
    focusTarget?.focus?.();
    return () => {
      previouslyFocused?.focus?.();
    };
  }, []);

  const activeChannels = channels.slice(0, Math.min(channels.length, 16));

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
    if (trigger.stages.length >= 16) return;
    onChange({
      ...trigger,
      enabled: true,
      stages: [
        ...trigger.stages,
        {
          id: `S${trigger.stages.length + 1}`,
          logic: "AND",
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

  const toggleLogic = (idx: number) => {
    const stages = trigger.stages.map((st, i) =>
      i === idx ? { ...st, logic: st.logic === "AND" ? ("OR" as const) : ("AND" as const) } : st
    );
    onChange({ ...trigger, stages });
  };

  const clearAll = () => {
    onChange({
      ...trigger,
      enabled: false,
      stages: [{ id: "S1", logic: "AND", repeatCount: 1, conditions: {} }],
    });
  };

  return (
    <section
      ref={drawerRef}
      className="trigger-matrix-drawer"
      role="dialog"
      aria-label="16-Stage Hardware Trigger Matrix"
      tabIndex={-1}
    >
      <div className="trigger-matrix-header">
        <div style={{ display: "flex", alignItems: "center", gap: 10 }}>
          <span style={{ fontWeight: 600, fontSize: 12 }}>
            Hardware Trigger Matrix ({trigger.stages.length} / 16 Stages)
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
        </div>

        <div style={{ display: "flex", alignItems: "center", gap: 6 }}>
          <button
            type="button"
            className="btn-chip"
            onClick={addStage}
            disabled={trigger.stages.length >= 16}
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

      <div className="trigger-matrix-table-wrap">
        <table className="trigger-matrix-table">
          <thead>
            <tr>
              <th style={{ width: 54 }}>Stage</th>
              <th style={{ width: 52 }}>Logic</th>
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
                <td>
                  <button
                    type="button"
                    className="config-inline-chip"
                    onClick={() => toggleLogic(sIdx)}
                    title="Toggle AND / OR stage match logic"
                  >
                    {st.logic}
                  </button>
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
