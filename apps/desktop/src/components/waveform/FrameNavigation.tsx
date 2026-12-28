import { useMemo } from "react";
import { ChevronLeft, ChevronRight } from "lucide-react";
import type { CaptureTab, DecodedFrame } from "../../types/studio";
import { frameFitSpan } from "../../utils/activityNav";
import { usesAppleKeyNames } from "../../utils/keyboard";
import { visibleFrameIndexRange } from "../../utils/rangeIndex";
import type { DecoderRow } from "./rows";

interface FrameNavigationProps {
  row: DecoderRow;
  viewport: CaptureTab["viewport"];
  sampleCount: number;
  selectedFrameId: string | null;
  onSelectFrame: (frame: DecodedFrame) => void;
  onViewportChange: (start: number, end: number, record: boolean) => void;
}

function findIssue(frames: DecodedFrame[], from: number, step: 1 | -1) {
  for (let i = from; frames[i]; i += step) {
    if (frames[i].severity === "error" || frames[i].severity === "warning") return i;
  }
  return -1;
}

/** A visible selection is the anchor. After a manual pan, resume from the new view. */
export function FrameNavigation({
  row, viewport, sampleCount, selectedFrameId, onSelectFrame, onViewportChange,
}: FrameNavigationProps) {
  const { startSample, endSample } = viewport;
  const { analyzer, rowIndex, label } = row;
  const { frames, firstIssue, lastIssue } = useMemo(() => {
    const frames = analyzer.frames.filter((frame) => frame.row === rowIndex);
    const firstIssue = findIssue(frames, 0, 1);
    const lastIssue = firstIssue < 0 ? -1 : findIssue(frames, frames.length - 1, -1);
    return { frames, firstIssue, lastIssue };
  }, [analyzer.frames, rowIndex]);
  const index = useMemo(
    () => selectedFrameId === null ? -1 : frames.findIndex((frame) => frame.id === selectedFrameId),
    [frames, selectedFrameId]
  );
  if (!frames.length) return null;

  const selected = frames[index];
  const anchored = selected && selected.startSample <= endSample && selected.endSample >= startSample;
  // Without a selection, start with the first/last visible frame start, or
  // the nearest neighbour in that direction when the viewport is in a gap.
  const { startIdx, endIdx } = visibleFrameIndexRange(frames, startSample, endSample, 0);

  const covering = endIdx > 0 && frames[endIdx - 1].startSample <= startSample
    && frames[endIdx - 1].endSample >= endSample;
  const anchor = anchored ? index : covering ? endIdx - 1 : -1;

  const modifier = usesAppleKeyNames() ? "Option" : "Alt";
  const button = (step: -1 | 1) => {
    const forward = step === 1;
    const target = anchor >= 0 ? anchor + step : forward ? startIdx : endIdx - 1;
    const hasIssue = forward ? lastIssue >= target : firstIssue >= 0 && firstIssue <= target;
    const frame = frames[target];
    const direction = forward ? "Next" : "Previous";
    const name = `${direction} frame`;
    const tooltip = [name];
    if (frame) {
      tooltip.push(`${modifier}-click — Fit frame`);
      if (hasIssue) {
        tooltip.push(`Shift-click — ${direction} warning or error`);
        tooltip.push(`Shift+${modifier}-click — Fit ${direction.toLowerCase()} warning or error`);
      } else if (firstIssue >= 0) {
        tooltip.push(`No ${forward ? "later" : "earlier"} warning or error`);
      }
    }

    const jump = (issuesOnly: boolean, fit: boolean) => {
      if (issuesOnly && !hasIssue) return;
      const dest = issuesOnly ? frames[findIssue(frames, target, step)] : frame;
      if (!dest) return;
      onSelectFrame(dest);
      if (!fit && dest.startSample >= startSample && dest.endSample <= endSample) return;

      // Always enter at SOF, including when stepping backwards. Reduce the
      // lead-in for a nearly screen-wide frame so EOF still fits.
      const span = fit ? Math.min(sampleCount, frameFitSpan(dest)) : endSample - startSample;
      const duration = dest.endSample - dest.startSample;
      const margin = (span - duration) / 2;
      let lead = span * 0.1;
      if (fit) lead = margin;
      else if (duration <= span) lead = Math.min(lead, margin);
      const start = Math.max(0, Math.min(dest.startSample - lead, sampleCount - span));
      const end = start + span;
      if (start !== startSample || end !== endSample) onViewportChange(start, end, true);
    };

    return (
      <button
        type="button"
        disabled={!frame}
        aria-label={`${name} on ${label}`}
        title={tooltip.join("\n")}
        onClick={(event) => jump(event.shiftKey, event.altKey)}
      >
        {forward ? <ChevronRight size={14} /> : <ChevronLeft size={14} />}
      </button>
    );
  };

  return <span className="frame-navigation">{button(-1)}{button(1)}</span>;
}
