export interface ParsedSrArchive {
  sampleRate: number;
  sampleCount: number;
  channelNames: string[];
  planes: Uint32Array[];
  sessionJson: string | null;
}

function parseSrSampleRate(raw: string): number {
  const s = raw.trim().toLowerCase();
  if (!s) return 1_000_000;
  let mult = 1;
  let numPart = s;
  if (s.endsWith("ghz")) {
    mult = 1_000_000_000;
    numPart = s.slice(0, -3);
  } else if (s.endsWith("mhz")) {
    mult = 1_000_000;
    numPart = s.slice(0, -3);
  } else if (s.endsWith("khz")) {
    mult = 1_000;
    numPart = s.slice(0, -3);
  } else if (s.endsWith("hz")) {
    mult = 1;
    numPart = s.slice(0, -2);
  }
  const val = Number.parseFloat(numPart.trim());
  return Number.isFinite(val) && val > 0 ? Math.max(1, Math.round(val * mult)) : 1_000_000;
}

function parseProbeKeyNumber(keyLower: string): number | null {
  const rest = keyLower.startsWith("probe")
    ? keyLower.slice(5)
    : keyLower.startsWith("channel")
      ? keyLower.slice(7)
      : null;
  if (rest === null) return null;
  const trimmed = rest.trim();
  if (!/^\d+$/.test(trimmed)) return null;
  return Number.parseInt(trimmed, 10);
}

async function inflateRawBytes(data: Uint8Array): Promise<Uint8Array> {
  if (typeof DecompressionStream === "undefined") {
    throw new Error("Browser DecompressionStream API unavailable for deflated .sr entries");
  }
  const copy = new Uint8Array(data.byteLength);
  copy.set(data);
  const stream = new Blob([copy]).stream().pipeThrough(new DecompressionStream("deflate-raw"));
  const buf = await new Response(stream).arrayBuffer();
  return new Uint8Array(buf);
}

async function readZipEntries(bytes: Uint8Array): Promise<Map<string, Uint8Array>> {
  const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
  // Locate End of Central Directory (EOCD: 0x06054b50)
  const minOffset = Math.max(0, bytes.byteLength - 65_557);
  let eocdOffset = -1;
  for (let i = bytes.byteLength - 22; i >= minOffset; i--) {
    if (view.getUint32(i, true) === 0x06054b50) {
      eocdOffset = i;
      break;
    }
  }
  if (eocdOffset < 0) {
    throw new Error("Invalid .sr archive: ZIP End of Central Directory not found");
  }

  const totalEntries = view.getUint16(eocdOffset + 10, true);
  const cdOffset = view.getUint32(eocdOffset + 16, true);
  const decoder = new TextDecoder("utf-8");
  const entries = new Map<string, Uint8Array>();

  let pos = cdOffset;
  for (let i = 0; i < totalEntries; i++) {
    if (pos + 46 > bytes.byteLength || view.getUint32(pos, true) !== 0x02014b50) {
      throw new Error("Invalid .sr archive: corrupt ZIP Central Directory");
    }
    const method = view.getUint16(pos + 10, true);
    const compSize = view.getUint32(pos + 20, true);
    const nameLen = view.getUint16(pos + 28, true);
    const extraLen = view.getUint16(pos + 30, true);
    const commentLen = view.getUint16(pos + 32, true);
    const localHeaderOffset = view.getUint32(pos + 42, true);
    const name = decoder.decode(bytes.subarray(pos + 46, pos + 46 + nameLen));
    pos += 46 + nameLen + extraLen + commentLen;

    if (localHeaderOffset + 30 > bytes.byteLength || view.getUint32(localHeaderOffset, true) !== 0x04034b50) {
      throw new Error(`Invalid .sr archive: corrupt local header for ${name}`);
    }
    const lhNameLen = view.getUint16(localHeaderOffset + 26, true);
    const lhExtraLen = view.getUint16(localHeaderOffset + 28, true);
    const dataStart = localHeaderOffset + 30 + lhNameLen + lhExtraLen;
    const compData = bytes.subarray(dataStart, dataStart + compSize);

    if (method === 0) {
      entries.set(name, compData.slice());
    } else if (method === 8) {
      entries.set(name, await inflateRawBytes(compData));
    } else {
      throw new Error(`Unsupported ZIP compression method ${method} for ${name}`);
    }
  }

  return entries;
}

/**
 * Parse a standard sigrok `.sr` ZIP v2 archive in the browser/frontend.
 * Preserves probe names from `metadata` (or falls back to `D0`, `D1`, ... defaults)
 * and extracts any embedded `bus-badger-session.json` sidecar.
 */
export async function parseSrArchiveBytes(bytes: Uint8Array): Promise<ParsedSrArchive> {
  const entries = await readZipEntries(bytes);
  const metaBytes = entries.get("metadata");
  if (!metaBytes) {
    throw new Error("Invalid .sr archive: missing metadata file");
  }
  const metaStr = new TextDecoder("utf-8").decode(metaBytes);

  let capturefile = "logic-1";
  let totalProbes: number | null = null;
  let sampleRate = 1_000_000;
  let unitsize: number | null = null;
  const rawProbeNames = new Map<number, string>();

  for (const rawLine of metaStr.split(/\r?\n/)) {
    const line = rawLine.trim();
    if (!line || line.startsWith("[") || line.startsWith("#") || line.startsWith(";")) continue;
    const eq = line.indexOf("=");
    if (eq < 0) continue;
    const keyLower = line.slice(0, eq).trim().toLowerCase();
    const val = line.slice(eq + 1).trim();
    if (keyLower === "capturefile" && val) {
      capturefile = val;
    } else if (keyLower === "total probes") {
      const parsed = Number.parseInt(val, 10);
      if (Number.isFinite(parsed) && parsed > 0) totalProbes = parsed;
    } else if (keyLower === "samplerate") {
      sampleRate = parseSrSampleRate(val);
    } else if (keyLower === "unitsize") {
      const parsed = Number.parseInt(val, 10);
      if (Number.isFinite(parsed) && parsed > 0) unitsize = parsed;
    } else {
      const n = parseProbeKeyNumber(keyLower);
      if (n !== null && val) {
        rawProbeNames.set(n, val);
      }
    }
  }

  const zeroBased = rawProbeNames.has(0);
  const probeNames = new Map<number, string>();
  for (const [k, v] of rawProbeNames.entries()) {
    const idx = zeroBased ? k : k - 1;
    if (idx >= 0) probeNames.set(idx, v);
  }

  const maxNamed = probeNames.size > 0 ? Math.max(...probeNames.keys()) + 1 : 0;
  const inferredFromUnit = (unitsize ?? 1) * 8;
  const numChannels = Math.max(1, Math.min(64, totalProbes ?? (maxNamed > 0 ? maxNamed : inferredFromUnit)));
  const resolvedUnitsize = Math.max(1, Math.min(8, unitsize ?? Math.ceil(numChannels / 8)));

  const channelNames: string[] = Array.from({ length: numChannels }, (_, idx) => {
    return probeNames.get(idx) ?? `D${idx}`;
  });

  // Collect chunked logic files (`logic-1-1`, `logic-1-2`, ...) or monolithic `logic-1`
  const prefix = `${capturefile}-`;
  const chunkEntries: { order: number; data: Uint8Array }[] = [];
  for (const [name, data] of entries.entries()) {
    if (name.startsWith(prefix)) {
      const suffix = name.slice(prefix.length);
      if (/^\d+$/.test(suffix)) {
        chunkEntries.push({ order: Number.parseInt(suffix, 10), data });
      }
    } else if (name === capturefile) {
      chunkEntries.push({ order: 0, data });
    }
  }
  chunkEntries.sort((a, b) => a.order - b.order);

  let totalBytes = 0;
  for (const c of chunkEntries) totalBytes += c.data.byteLength;
  const sampleCount = Math.floor(totalBytes / resolvedUnitsize);
  const wordsPerCh = Math.max(1, Math.ceil(sampleCount / 32));
  const planes: Uint32Array[] = Array.from({ length: numChannels }, () => new Uint32Array(wordsPerCh));

  let sampleIdx = 0;
  for (const chunk of chunkEntries) {
    const data = chunk.data;
    const limit = Math.floor(data.byteLength / resolvedUnitsize) * resolvedUnitsize;
    for (let off = 0; off < limit; off += resolvedUnitsize) {
      const wordIdx = sampleIdx >>> 5;
      const bitMask = 1 << (sampleIdx & 31);
      for (let b = 0; b < resolvedUnitsize; b++) {
        const byteVal = data[off + b];
        if (byteVal === 0) continue;
        const baseCh = b * 8;
        for (let bit = 0; bit < 8; bit++) {
          const ch = baseCh + bit;
          if (ch >= numChannels) break;
          if ((byteVal & (1 << bit)) !== 0) {
            planes[ch][wordIdx] |= bitMask;
          }
        }
      }
      sampleIdx++;
    }
  }

  const sessionBytes = entries.get("bus-badger-session.json");
  const sessionJson = sessionBytes ? new TextDecoder("utf-8").decode(sessionBytes) : null;

  return {
    sampleRate,
    sampleCount,
    channelNames,
    planes,
    sessionJson,
  };
}
