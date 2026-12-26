import type { SrLoadingState } from "../state/useSrFiles";

/** Progress bar and status card while a `.sr` archive loads. */
export function SrLoadOverlay({ loadingSr }: { loadingSr: SrLoadingState }) {
  return (
    <>
      <div
        className="sr-load-bar"
        role="progressbar"
        aria-label={`Loading ${loadingSr.fileName}`}
        aria-valuemin={0}
        aria-valuemax={100}
        aria-valuenow={Math.round(loadingSr.percent)}
      >
        <div
          className="sr-load-bar-fill"
          style={{ width: `${Math.max(2, Math.min(100, loadingSr.percent))}%` }}
        />
      </div>
      <div className="sr-load-card" role="status" aria-live="polite">
        <span className="sr-load-spinner" aria-hidden="true" />
        <div className="sr-load-card-body">
          <div className="sr-load-card-title">
            <span>Loading {loadingSr.fileName}</span>
            <span className="mono">{Math.round(loadingSr.percent)}%</span>
          </div>
          <div className="sr-load-card-sub">
            {loadingSr.phase === "opening"
              ? "Opening capture archive…"
              : loadingSr.phase === "reading"
                ? "Reading archive metadata…"
                : loadingSr.phase === "decompressing"
                  ? loadingSr.chunksTotal > 0
                    ? `Decompressing chunks (${loadingSr.chunksDone} / ${loadingSr.chunksTotal})…`
                    : "Decompressing capture chunks…"
                  : loadingSr.phase === "indexing"
                    ? "Building waveform index…"
                    : "Finalizing capture…"}
          </div>
          <div className="sr-load-card-track">
            <div
              className="sr-load-card-fill"
              style={{ width: `${Math.max(2, Math.min(100, loadingSr.percent))}%` }}
            />
          </div>
        </div>
      </div>
    </>
  );
}
