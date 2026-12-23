import {
  runNativeDecoder,
  runScriptDecoder,
  type UpstreamAnalyzerSpec,
} from "../backend/api";
import type { AnalyzerInstance, DecodedFrame, ScriptDiagnostic } from "../types/studio";
import {
  analyzerRunOrder,
  buildUpstreamChain,
  descendantsOf,
  effectiveAnalyzerOptions,
} from "./analyzerChain";

/** The two decode entry points, injectable so the runner is testable without a backend. */
export interface AnalyzerRuntime {
  runNative: (
    sessionId: string,
    analyzerId: string,
    decoderId: string,
    channels: Record<string, number>,
    options: Record<string, unknown>
  ) => Promise<{
    frames: DecodedFrame[];
    elapsedMs: number;
    truncated?: boolean;
    stopReason?: string | null;
    cancelled?: boolean;
  }>;
  runScript: (params: {
    sessionId: string;
    analyzerId: string;
    source: string;
    channels: Record<string, number>;
    options: Record<string, unknown>;
    parent: UpstreamAnalyzerSpec | null;
    upstreamFrames: DecodedFrame[];
  }) => Promise<{
    ok: boolean;
    frames: DecodedFrame[];
    logs: string[];
    elapsedMs: number;
    diagnostic: ScriptDiagnostic | null;
  }>;
}

export const defaultAnalyzerRuntime: AnalyzerRuntime = {
  runNative: runNativeDecoder,
  runScript: runScriptDecoder,
};

export interface RunAnalyzerOptions {
  /**
   * `true` when the capture data itself changed (new capture, file load): frames from
   * the previous data must never survive a failed run. `false` for edits on the same
   * data, where a failing script keeps showing its last good frames.
   */
  freshData: boolean;
  runtime?: AnalyzerRuntime;
}

export interface AnalyzerRunOutcome {
  analyzer: AnalyzerInstance;
  /** Set when a native decoder could not run (bad pin mapping, unknown decoder, ...). */
  error?: string;
  /** Set when a native decode was cancelled before finishing. */
  cancelled?: boolean;
  /** Set when a native decode stopped early at the frame cap. */
  truncated?: boolean;
}

/**
 * Run one analyzer against the session's current capture. `analyzers` is the stack it
 * lives in (used to resolve its parent chain); parents must already be up to date.
 */
export async function runAnalyzer(
  sessionId: string,
  analyzers: AnalyzerInstance[],
  analyzer: AnalyzerInstance,
  opts: RunAnalyzerOptions
): Promise<AnalyzerRunOutcome> {
  const rt = opts.runtime ?? defaultAnalyzerRuntime;

  if (analyzer.kind === "native") {
    try {
      const res = await rt.runNative(
        sessionId,
        analyzer.id,
        analyzer.decoderId,
        analyzer.channels,
        effectiveAnalyzerOptions(analyzer)
      );
      if (res.cancelled) {
        return { analyzer, cancelled: true };
      }
      const truncated = Boolean(res.truncated);
      return {
        analyzer: { ...analyzer, frames: res.frames, elapsedMs: res.elapsedMs, truncated },
        truncated,
      };
    } catch (err) {
      return {
        analyzer: opts.freshData ? { ...analyzer, frames: [], elapsedMs: 0 } : analyzer,
        error: err instanceof Error ? err.message : String(err),
      };
    }
  }

  const failed = (
    diagnostic: ScriptDiagnostic,
    logs: string[],
    elapsedMs: number
  ): AnalyzerRunOutcome => ({
    analyzer: {
      ...analyzer,
      elapsedMs,
      logs,
      diagnostic,
      frames: opts.freshData ? [] : (analyzer.lastGoodFrames ?? analyzer.frames),
      lastGoodFrames: opts.freshData ? [] : analyzer.lastGoodFrames,
    },
  });

  const chain = buildUpstreamChain(analyzers, analyzer);
  if (!chain.ok) {
    return failed(
      { kind: "stacking", message: chain.message, line: null, column: null },
      [],
      0
    );
  }

  let res: Awaited<ReturnType<AnalyzerRuntime["runScript"]>>;
  try {
    res = await rt.runScript({
      sessionId,
      analyzerId: analyzer.id,
      source: analyzer.source ?? "",
      channels: analyzer.channels,
      options: analyzer.options,
      parent: chain.parent,
      upstreamFrames: chain.parentAnalyzer?.frames ?? [],
    });
  } catch (err) {
    return failed(
      {
        kind: "core",
        message: err instanceof Error ? err.message : String(err),
        line: null,
        column: null,
      },
      [],
      0
    );
  }

  if (!res.ok) {
    return failed(
      res.diagnostic ?? {
        kind: "core",
        message: "Script failed without a diagnostic",
        line: null,
        column: null,
      },
      res.logs,
      res.elapsedMs
    );
  }
  return {
    analyzer: {
      ...analyzer,
      elapsedMs: res.elapsedMs,
      logs: res.logs,
      diagnostic: res.diagnostic,
      frames: res.frames,
      lastGoodFrames: res.frames,
    },
  };
}

/** An analyzer has to run when it is enabled, or when an enabled analyzer is stacked on it. */
function needsRun(analyzers: AnalyzerInstance[], analyzer: AnalyzerInstance): boolean {
  if (analyzer.enabled) return true;
  return descendantsOf(analyzers, analyzer.id).some((d) => d.analyzer.enabled);
}

export interface RerunResult {
  analyzers: AnalyzerInstance[];
  errors: { analyzerId: string; name: string; message: string }[];
  cancelledIds: Set<string>;
  truncated: { analyzerId: string; name: string; frameCount: number }[];
}

/**
 * The single re-run path for a decoder stack: after a capture, a file load, a pin/option
 * change or a script edit. Runs parents before children so stacked HLAs always see their
 * parent's current frames, in both the desktop backend and the browser preview runtime.
 *
 * Without `only`, the whole stack is considered and analyzers that are disabled (and
 * feed no enabled analyzer) are skipped. With `only`, exactly those analyzer ids run —
 * for example one edited decoder and everything stacked on it — and the rest of the
 * stack is returned untouched.
 *
 * When a native decoder cannot run, the scripts stacked on it are not run either: on
 * fresh data they are cleared with an `upstream` diagnostic, otherwise left as they were.
 */
export async function rerunAnalyzers(
  sessionId: string,
  analyzers: AnalyzerInstance[],
  opts: RunAnalyzerOptions & { only?: ReadonlySet<string> }
): Promise<RerunResult> {
  const current = new Map(analyzers.map((a) => [a.id, a]));
  const errors: RerunResult["errors"] = [];
  const cancelledIds = new Set<string>();
  const truncated: RerunResult["truncated"] = [];
  /** Analyzers that could not run in this pass, with the reason their children inherit. */
  const blocked = new Map<string, string>();
  const snapshot = () => analyzers.map((a) => current.get(a.id) ?? a);

  for (const original of analyzerRunOrder(analyzers)) {
    if (opts.only && !opts.only.has(original.id)) continue;
    const analyzer = current.get(original.id) ?? original;
    const stack = snapshot();

    if (analyzer.parentId !== undefined && cancelledIds.has(analyzer.parentId)) {
      cancelledIds.add(analyzer.id);
      continue;
    }

    const upstreamFailure =
      analyzer.parentId !== undefined ? blocked.get(analyzer.parentId) : undefined;
    if (upstreamFailure !== undefined) {
      blocked.set(analyzer.id, upstreamFailure);
      if (opts.freshData && analyzer.kind !== "native") {
        current.set(analyzer.id, {
          ...analyzer,
          frames: [],
          lastGoodFrames: [],
          logs: [],
          elapsedMs: 0,
          diagnostic: { kind: "upstream", message: upstreamFailure, line: null, column: null },
        });
      }
      continue;
    }

    if (!opts.only && !needsRun(stack, analyzer)) {
      if (opts.freshData) {
        // Never leave frames decoded from the previous capture on a disabled analyzer.
        current.set(analyzer.id, {
          ...analyzer,
          frames: [],
          lastGoodFrames: analyzer.kind === "native" ? analyzer.lastGoodFrames : [],
        });
      }
      continue;
    }

    const outcome = await runAnalyzer(sessionId, stack, analyzer, opts);
    current.set(analyzer.id, outcome.analyzer);
    if (outcome.cancelled) {
      cancelledIds.add(analyzer.id);
      continue;
    }
    if (outcome.truncated) {
      truncated.push({
        analyzerId: analyzer.id,
        name: analyzer.name,
        frameCount: outcome.analyzer.frames.length,
      });
    }
    if (outcome.error) {
      errors.push({
        analyzerId: analyzer.id,
        name: analyzer.name,
        message: outcome.error,
      });
      blocked.set(
        analyzer.id,
        `upstream decoder '${analyzer.name}' failed: ${outcome.error}`
      );
    }
  }
  return { analyzers: snapshot(), errors, cancelledIds, truncated };
}

export { mergeRunResults, withDescendantIds } from "./analyzerChain";
