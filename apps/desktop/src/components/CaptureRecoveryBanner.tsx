import { useState } from "react";
import type { RecoverableCapture } from "../backend/api";
import { formatDuration } from "../types/studio";

interface CaptureRecoveryBannerProps {
  captures: RecoverableCapture[];
  busy: boolean;
  onRestore: () => void;
  /** Resolves when it is done, also if some captures could not be deleted. */
  onDiscard: () => Promise<void>;
  onLater: () => void;
}

/** Offers unsaved captures left behind by a crash, a power cut or a forced quit. */
export function CaptureRecoveryBanner({
  captures,
  busy,
  onRestore,
  onDiscard,
  onLater,
}: CaptureRecoveryBannerProps) {
  const [confirming, setConfirming] = useState(false);
  if (captures.length === 0) return null;
  const count = `${captures.length} unsaved ${captures.length === 1 ? "capture" : "captures"}`;
  const describe = (c: RecoverableCapture) =>
    `${c.title} (${formatDuration(c.sampleCount, c.sampleRate)}, ${new Date(c.savedAtMs).toLocaleString()})`;

  return (
    <div
      className="crash-recovery-banner"
      role="region"
      aria-label="Unsaved captures"
      onKeyDown={(e) => {
        if (e.key !== "Escape" || !confirming || busy) return;
        e.stopPropagation();
        setConfirming(false);
      }}
    >
      <span className="crash-recovery-banner-text">
        <strong style={{ color: "var(--text-primary)" }}>
          {confirming ? `Delete ${count} for good?` : `${count} from last time:`}
        </strong>{" "}
        {captures.map(describe).join(", ")}
      </span>
      {confirming ? (
        <>
          <button
            type="button"
            className="btn-danger"
            onClick={() => void onDiscard().then(() => setConfirming(false))}
            disabled={busy}
          >
            {busy ? "Deleting…" : "Delete"}
          </button>
          <button
            type="button"
            className="btn-chip outlined"
            onClick={() => setConfirming(false)}
            disabled={busy}
          >
            Keep
          </button>
        </>
      ) : (
        <>
          <button type="button" className="btn-primary" onClick={onRestore} disabled={busy}>
            {busy ? "Restoring…" : "Restore"}
          </button>
          <button
            type="button"
            className="btn-chip outlined"
            onClick={() => setConfirming(true)}
            disabled={busy}
          >
            Discard…
          </button>
          <button type="button" className="btn-chip" onClick={onLater} disabled={busy}>
            Later
          </button>
        </>
      )}
    </div>
  );
}
