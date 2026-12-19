export interface CompiledFrameFilter {
  test: (haystack: string) => boolean;
  error: string | null;
  mode: "empty" | "substring" | "wildcard" | "regex";
}

function escapeRegExpChar(ch: string): string {
  return ch.replace(/[.+^${}()|[\]\\]/g, "\\$&");
}

/**
 * Compile a Protocol Frames search query.
 *
 * - In default mode (`regexMode = false`):
 *   - Plain queries use fast case-insensitive substring matching.
 *   - Queries containing `*` (any sequence) or `?` (single char) compile to a case-insensitive glob RegExp.
 * - In regex mode (`regexMode = true`):
 *   - Compiles the full JavaScript RegExp (`i` flag) and surfaces syntax errors cleanly without throwing.
 */
export function compileFrameFilter(rawQuery: string, regexMode: boolean): CompiledFrameFilter {
  const trimmed = rawQuery.trim();
  if (!trimmed) {
    return { test: () => true, error: null, mode: "empty" };
  }

  if (regexMode) {
    try {
      const re = new RegExp(trimmed, "i");
      return {
        test: (haystack: string) => re.test(haystack),
        error: null,
        mode: "regex",
      };
    } catch (err) {
      return {
        test: () => false,
        error: err instanceof Error ? err.message : "Invalid regular expression",
        mode: "regex",
      };
    }
  }

  if (trimmed.includes("*") || trimmed.includes("?")) {
    let pattern = "";
    for (const ch of trimmed) {
      if (ch === "*") pattern += ".*";
      else if (ch === "?") pattern += ".";
      else pattern += escapeRegExpChar(ch);
    }
    const re = new RegExp(pattern, "i");
    return {
      test: (haystack: string) => re.test(haystack),
      error: null,
      mode: "wildcard",
    };
  }

  const needle = trimmed.toLowerCase();
  return {
    test: (haystack: string) => haystack.toLowerCase().includes(needle),
    error: null,
    mode: "substring",
  };
}
