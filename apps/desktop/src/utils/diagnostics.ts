export const GITHUB_ISSUES_BASE = "https://github.com/fred314159265/bus-badger/issues";

function getStorage(): Storage | null {
  try {
    const w = (globalThis as unknown as { window?: { localStorage?: Storage } }).window;
    if (w?.localStorage) return w.localStorage;
    const ls = (globalThis as unknown as { localStorage?: Storage }).localStorage;
    if (ls) return ls;
    return null;
  } catch {
    return null;
  }
}

export function readPersistedBool(key: string, fallback: boolean): boolean {
  try {
    const raw = getStorage()?.getItem(key);
    if (raw === "true") return true;
    if (raw === "false") return false;
    return fallback;
  } catch {
    return fallback;
  }
}

export function readPersistedNumber(
  key: string,
  fallback: number,
  min: number,
  max: number
): number {
  const clamp = (v: number) => Math.min(max, Math.max(min, v));
  try {
    const raw = getStorage()?.getItem(key);
    if (raw === null || raw === undefined || raw.trim() === "") return clamp(fallback);
    const parsed = Number(raw);
    if (!Number.isFinite(parsed)) return clamp(fallback);
    return clamp(parsed);
  } catch {
    return clamp(fallback);
  }
}

export function writePersistedSetting(
  key: string,
  value: string | number | boolean
): void {
  try {
    getStorage()?.setItem(key, String(value));
  } catch {
    // storage unavailable (privacy mode / SSR) — setting simply won't persist
  }
}

export function isAllowedGitHubIssueUrl(url: string): boolean {
  if (typeof url !== "string" || url.length === 0) return false;
  // ASCII printable only (0x21-0x7E): rejects whitespace, controls, non-ASCII.
  for (let i = 0; i < url.length; i++) {
    const code = url.charCodeAt(i);
    if (code < 0x21 || code > 0x7e) return false;
  }
  // Max 4096 bytes (pure ASCII here, so chars == bytes).
  if (new TextEncoder().encode(url).length > 4096) return false;
  if (url === GITHUB_ISSUES_BASE) return true;
  return (
    url.startsWith(`${GITHUB_ISSUES_BASE}/`) ||
    url.startsWith(`${GITHUB_ISSUES_BASE}?`) ||
    url.startsWith(`${GITHUB_ISSUES_BASE}#`)
  );
}

export function buildGitHubIssueUrl(opts: {
  template?: "desktop-crash.yml" | "hardware-usb.yml" | "decoder-bug.yml";
  title?: string;
  version?: string;
  environment?: string;
  summary?: string;
  steps?: string;
}): string {
  const fields: Record<string, string> = {};
  if (opts.template) fields.template = opts.template;
  if (opts.title) fields.title = opts.title;
  if (opts.version) fields.version = opts.version;
  if (opts.environment) fields.environment = opts.environment;
  if (opts.summary) fields.summary = opts.summary;
  if (opts.steps) fields.steps = opts.steps;

  const build = () => {
    const params = new URLSearchParams();
    for (const [k, v] of Object.entries(fields)) {
      if (v) params.set(k, v);
    }
    const qs = params.toString();
    return qs ? `${GITHUB_ISSUES_BASE}/new?${qs}` : `${GITHUB_ISSUES_BASE}/new`;
  };

  let url = build();
  // Cleanly truncate the longest field values until <= 3800 chars.
  let guard = 0;
  while (url.length > 3800 && guard++ < 100) {
    const keys = ["steps", "summary", "environment", "title", "version"] as const;
    let target: string | null = null;
    let longest = 80;
    for (const k of keys) {
      const v = fields[k];
      if (v && Array.from(v).length > longest) {
        longest = Array.from(v).length;
        target = k;
      }
    }
    if (!target) break;
    const excess = url.length - 3800 + 16;
    const current = Array.from(fields[target]);
    const keep = Math.max(0, current.length - excess);
    fields[target] = current.slice(0, keep).join("");
    url = build();
  }
  // URLSearchParams percent-encodes everything non-ASCII/unsafe, so the
  // result is printable ASCII and passes isAllowedGitHubIssueUrl.
  return url;
}

function asRecordArray(value: unknown): Record<string, unknown>[] {
  if (!Array.isArray(value)) return [];
  return value.filter(
    (v): v is Record<string, unknown> => typeof v === "object" && v !== null
  );
}

function countWhere(
  arr: Record<string, unknown>[],
  key: string
): { hit: number; total: number } {
  return {
    hit: arr.filter((it) => it[key] === true).length,
    total: arr.length,
  };
}

export function formatEnvironmentMarkdown(
  doctorSummary: Record<string, unknown>
): string {
  const str = (v: unknown) => (typeof v === "string" && v ? v : null);
  const version = str(doctorSummary.version) ?? "unknown";
  const os = str(doctorSummary.os) ?? "unknown";
  const arch = str(doctorSummary.arch) ?? "unknown";

  const decodersRaw = doctorSummary.native_decoders;
  const decoders: string[] = Array.isArray(decodersRaw)
    ? decodersRaw
        .map((d) =>
          typeof d === "string"
            ? d
            : typeof d === "object" && d !== null
              ? str((d as Record<string, unknown>).id) ?? str((d as Record<string, unknown>).name)
              : null
        )
        .filter((d): d is string => Boolean(d))
    : [];

  const devices = asRecordArray(doctorSummary.detected_devices);
  const fx2 = countWhere(asRecordArray(doctorSummary.fx2lafw_profiles), "installed");
  const dslogic = countWhere(asRecordArray(doctorSummary.dslogic_bitstreams), "available");

  const lines: string[] = [
    "### Environment",
    "",
    `- Bus Badger version: ${version}`,
    `- OS / arch: ${os} / ${arch}`,
    `- Native decoders: ${decoders.length > 0 ? decoders.join(", ") : "none reported"}`,
    `- Detected USB devices: ${devices.length}`,
  ];
  if (devices.length === 0) {
    lines.push("  - none detected");
  } else {
    for (const d of devices) {
      const model =
        str(d.model) ??
        str(d.name) ??
        str(d.device_name) ??
        "Unknown device";
      const vidPid =
        str(d.usb_vid_pid) ?? str(d.vid_pid) ?? str(d.usbVidPid);
      // Model + VID:PID only — never serials or paths.
      lines.push(`  - ${model}${vidPid ? ` (${vidPid})` : ""}`);
    }
  }
  lines.push(
    `- FX2LAFW firmware installed: ${fx2.hit}/${fx2.total}`,
    `- DSLogic bitstreams available: ${dslogic.hit}/${dslogic.total}`
  );
  const hint = str(doctorSummary.usb_hint);
  if (hint) lines.push(`- USB hint: ${hint}`);
  return lines.join("\n");
}

export interface CrashRecoveryScript {
  tabTitle: string;
  analyzerName: string;
  kind: string;
  fileName?: string;
  source: string;
}

export const CRASH_RECOVERY_KEY = "bus-badger-crash-recovery";

const MAX_RECOVERY_SCRIPTS = 12;
const MAX_RECOVERY_BYTES = 128 * 1024;

function byteLength(s: string): number {
  try {
    return new TextEncoder().encode(s).length;
  } catch {
    return s.length;
  }
}

function isValidScript(v: unknown): v is CrashRecoveryScript {
  if (typeof v !== "object" || v === null) return false;
  const r = v as Record<string, unknown>;
  return (
    typeof r.tabTitle === "string" &&
    typeof r.analyzerName === "string" &&
    typeof r.kind === "string" &&
    typeof r.source === "string" &&
    (r.fileName === undefined || typeof r.fileName === "string")
  );
}

export function saveCrashRecoverySnapshot(scripts: CrashRecoveryScript[]): void {
  try {
    const storage = getStorage();
    if (!storage) return;
    const valid = scripts.filter(isValidScript).slice(0, MAX_RECOVERY_SCRIPTS);
    if (valid.length === 0) {
      storage.removeItem(CRASH_RECOVERY_KEY);
      return;
    }
    let list = valid;
    let json = JSON.stringify(list);
    let guard = 0;
    while (byteLength(json) > MAX_RECOVERY_BYTES && list.length > 0 && guard++ < 200) {
      if (list.length > 1) {
        list = list.slice(0, -1);
      } else {
        const only = list[0];
        const excess = byteLength(json) - MAX_RECOVERY_BYTES + 64;
        const points = Array.from(only.source);
        const keep = Math.max(0, points.length - excess);
        if (keep <= 0) {
          list = [];
          break;
        }
        list = [{ ...only, source: points.slice(0, keep).join("") }];
      }
      json = JSON.stringify(list);
    }
    if (list.length === 0 || byteLength(json) > MAX_RECOVERY_BYTES) {
      storage.removeItem(CRASH_RECOVERY_KEY);
      return;
    }
    storage.setItem(CRASH_RECOVERY_KEY, json);
  } catch {
    // storage unavailable — recovery snapshot simply won't be saved
  }
}

export function readCrashRecoverySnapshot(): CrashRecoveryScript[] {
  try {
    const raw = getStorage()?.getItem(CRASH_RECOVERY_KEY);
    if (!raw) return [];
    const parsed: unknown = JSON.parse(raw);
    if (!Array.isArray(parsed)) return [];
    return parsed.filter(isValidScript).slice(0, MAX_RECOVERY_SCRIPTS);
  } catch {
    return [];
  }
}

export function clearCrashRecoverySnapshot(): void {
  try {
    getStorage()?.removeItem(CRASH_RECOVERY_KEY);
  } catch {
    // ignore
  }
}
