import type { UpstreamAnalyzerSpec } from "../backend/api";
import type { AnalyzerInstance } from "../types/studio";
import { normalizeNativeOptions } from "../utils/decoderConfig";

/** Must match `MAX_CHAIN_DEPTH` in the desktop backend. */
export const MAX_CHAIN_DEPTH = 16;

export type UpstreamChainResult =
  | {
      ok: true;
      /** Nested parent chain for the backend; `null` when the analyzer has no input decoder. */
      parent: UpstreamAnalyzerSpec | null;
      /** The direct parent as configured in the UI (its frames feed the browser runtime). */
      parentAnalyzer: AnalyzerInstance | null;
    }
  | { ok: false; message: string };

/** Options exactly as they are sent to the backend, so its decode cache keys line up. */
export function effectiveAnalyzerOptions(analyzer: AnalyzerInstance): Record<string, unknown> {
  return analyzer.kind === "native"
    ? normalizeNativeOptions(analyzer.decoderId, analyzer.options)
    : analyzer.options;
}

/**
 * Describe the chain of decoders feeding `analyzer`, following `parentId` links exactly
 * as the user configured them: the parent may be a native decoder, a JS protocol
 * decoder or another JS HLA. A parent that no longer exists yields no input (`null`).
 */
export function buildUpstreamChain(
  analyzers: AnalyzerInstance[],
  analyzer: AnalyzerInstance
): UpstreamChainResult {
  const byId = new Map(analyzers.map((a) => [a.id, a]));
  const visited = new Set<string>([analyzer.id]);
  const lineage: AnalyzerInstance[] = [];
  let cursorId = analyzer.parentId;

  while (cursorId !== undefined) {
    const parent = byId.get(cursorId);
    if (!parent) break;
    if (visited.has(parent.id)) {
      return {
        ok: false,
        message: `decoder stacking cycle detected involving '${parent.name}'`,
      };
    }
    visited.add(parent.id);
    lineage.push(parent);
    if (lineage.length > MAX_CHAIN_DEPTH) {
      return {
        ok: false,
        message: `decoder stack is deeper than ${MAX_CHAIN_DEPTH} levels`,
      };
    }
    cursorId = parent.parentId;
  }

  let spec: UpstreamAnalyzerSpec | null = null;
  for (let i = lineage.length - 1; i >= 0; i -= 1) {
    const node = lineage[i];
    spec =
      node.kind === "native"
        ? {
            analyzerId: node.id,
            kind: "native",
            decoderId: node.decoderId,
            channels: node.channels,
            options: effectiveAnalyzerOptions(node),
            parent: spec,
          }
        : {
            analyzerId: node.id,
            kind: "script",
            source: node.source ?? "",
            channels: node.channels,
            options: node.options,
            parent: spec,
          };
  }
  return { ok: true, parent: spec, parentAnalyzer: lineage[0] ?? null };
}

/** True when following `parentId` links from `analyzer` reaches `ancestorId`. */
function hasAncestor(
  byId: Map<string, AnalyzerInstance>,
  analyzer: AnalyzerInstance,
  ancestorId: string
): boolean {
  const seen = new Set<string>([analyzer.id]);
  let cursorId = analyzer.parentId;
  while (cursorId !== undefined) {
    if (cursorId === ancestorId) return true;
    const next = byId.get(cursorId);
    if (!next || seen.has(next.id)) return false;
    seen.add(next.id);
    cursorId = next.parentId;
  }
  return false;
}

/** Every analyzer stacked (directly or transitively) on `id`, parents before children. */
export function descendantsOf(
  analyzers: AnalyzerInstance[],
  id: string
): { analyzer: AnalyzerInstance; depth: number }[] {
  const out: { analyzer: AnalyzerInstance; depth: number }[] = [];
  const seen = new Set<string>([id]);
  const walk = (parentId: string, depth: number) => {
    for (const a of analyzers) {
      if (a.parentId !== parentId || seen.has(a.id)) continue;
      seen.add(a.id);
      out.push({ analyzer: a, depth });
      walk(a.id, depth + 1);
    }
  };
  walk(id, 1);
  return out;
}

/**
 * Analyzers shown at the top level of the stack: those without an input decoder, plus
 * any whose parent is missing or that sit on a parent cycle (so nothing ever disappears
 * from the UI because of a broken link).
 */
export function rootAnalyzers(analyzers: AnalyzerInstance[]): AnalyzerInstance[] {
  const byId = new Map(analyzers.map((a) => [a.id, a]));
  const reachable = new Set<string>();
  const roots: AnalyzerInstance[] = [];
  for (const a of analyzers) {
    if (a.parentId === undefined || !byId.has(a.parentId)) {
      roots.push(a);
      reachable.add(a.id);
      for (const d of descendantsOf(analyzers, a.id)) reachable.add(d.analyzer.id);
    }
  }
  for (const a of analyzers) {
    if (reachable.has(a.id)) continue;
    roots.push(a);
    reachable.add(a.id);
    for (const d of descendantsOf(analyzers, a.id)) reachable.add(d.analyzer.id);
  }
  return roots;
}

/** Decoders `analyzerId` may be stacked on without creating a cycle. */
export function eligibleParents(
  analyzers: AnalyzerInstance[],
  analyzerId: string
): AnalyzerInstance[] {
  const byId = new Map(analyzers.map((a) => [a.id, a]));
  return analyzers.filter(
    (a) => a.id !== analyzerId && !hasAncestor(byId, a, analyzerId)
  );
}

/**
 * Execution order for re-running a stack: every analyzer comes after its parent.
 * Analyzers on a parent cycle are appended last (they report a stacking diagnostic).
 */
export function analyzerRunOrder(analyzers: AnalyzerInstance[]): AnalyzerInstance[] {
  const out: AnalyzerInstance[] = [];
  const placed = new Set<string>();
  for (const root of rootAnalyzers(analyzers)) {
    if (placed.has(root.id)) continue;
    placed.add(root.id);
    out.push(root);
    for (const d of descendantsOf(analyzers, root.id)) {
      if (placed.has(d.analyzer.id)) continue;
      placed.add(d.analyzer.id);
      out.push(d.analyzer);
    }
  }
  for (const a of analyzers) {
    if (!placed.has(a.id)) out.push(a);
  }
  return out;
}


/** Ids of `rootId` and everything stacked on it — the set to re-run after `rootId` changes. */
export function withDescendantIds(
  analyzers: AnalyzerInstance[],
  rootId: string
): Set<string> {
  return new Set([rootId, ...descendantsOf(analyzers, rootId).map((d) => d.analyzer.id)]);
}

/**
 * Merge freshly decoded results into the latest stack without clobbering edits made
 * while the decode was in flight: only run-derived fields are copied, and only for
 * analyzers that still exist.
 */
export function mergeRunResults(
  latest: AnalyzerInstance[],
  results: AnalyzerInstance[],
  ids?: ReadonlySet<string>
): AnalyzerInstance[] {
  const byId = new Map(results.map((a) => [a.id, a]));
  return latest.map((a) => {
    if (ids && !ids.has(a.id)) return a;
    const r = byId.get(a.id);
    if (!r) return a;
    return {
      ...a,
      frames: r.frames,
      elapsedMs: r.elapsedMs,
      truncated: r.truncated,
      logs: r.logs,
      diagnostic: r.diagnostic,
      lastGoodFrames: r.lastGoodFrames,
    };
  });
}
