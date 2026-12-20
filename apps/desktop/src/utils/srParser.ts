export interface SrLoadProgress {
  phase: "opening" | "reading" | "decompressing" | "indexing" | "done";
  chunksDone: number;
  chunksTotal: number;
  percent: number;
}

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

interface ZipEntryRef {
  name: string;
  method: number;
  compSize: number;
  uncompSize: number;
  dataStart: number;
}

function indexZipCentralDirectory(bytes: Uint8Array): Map<string, ZipEntryRef> {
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
  const entries = new Map<string, ZipEntryRef>();

  let pos = cdOffset;
  for (let i = 0; i < totalEntries; i++) {
    if (pos + 46 > bytes.byteLength || view.getUint32(pos, true) !== 0x02014b50) {
      throw new Error("Invalid .sr archive: corrupt ZIP Central Directory");
    }
    const method = view.getUint16(pos + 10, true);
    const compSize = view.getUint32(pos + 20, true);
    const uncompSize = view.getUint32(pos + 24, true);
    const nameLen = view.getUint16(pos + 28, true);
    const extraLen = view.getUint16(pos + 30, true);
    const commentLen = view.getUint16(pos + 32, true);
    const localHeaderOffset = view.getUint32(pos + 42, true);
    const name = decoder.decode(bytes.subarray(pos + 46, pos + 46 + nameLen));
    pos += 46 + nameLen + extraLen + commentLen;

    if (
      localHeaderOffset + 30 > bytes.byteLength ||
      view.getUint32(localHeaderOffset, true) !== 0x04034b50
    ) {
      throw new Error(`Invalid .sr archive: corrupt local header for ${name}`);
    }
    const lhNameLen = view.getUint16(localHeaderOffset + 26, true);
    const lhExtraLen = view.getUint16(localHeaderOffset + 28, true);
    const dataStart = localHeaderOffset + 30 + lhNameLen + lhExtraLen;

    entries.set(name, { name, method, compSize, uncompSize, dataStart });
  }

  return entries;
}

async function readZipEntryBytes(bytes: Uint8Array, ref: ZipEntryRef): Promise<Uint8Array> {
  const compData = bytes.subarray(ref.dataStart, ref.dataStart + ref.compSize);
  if (ref.method === 0) {
    return compData;
  }
  if (ref.method === 8) {
    try {
      return await inflateRawBytes(compData);
    } catch {
      throw new Error(`Invalid .sr archive: corrupt deflate data in ${ref.name}`);
    }
  }
  throw new Error(`Unsupported ZIP compression method ${ref.method} for ${ref.name}`);
}

/**
 * Parse a standard sigrok `.sr` ZIP v2 archive in the browser/frontend.
 * Preserves probe names from `metadata` (or falls back to `D0`, `D1`, ... defaults),
 * extracts any embedded `bus-badger-session.json` sidecar, and streams chunks one at a time
 * with a constant-32-sample fast path to keep memory and CPU low on huge captures.
 */
export async function parseSrArchiveBytes(
  bytes: Uint8Array,
  onProgress?: (progress: SrLoadProgress) => void
): Promise<ParsedSrArchive> {
  const index = indexZipCentralDirectory(bytes);
  const metaRef = index.get("metadata");
  if (!metaRef) {
    throw new Error("Invalid .sr archive: missing metadata file");
  }
  const metaBytes = await readZipEntryBytes(bytes, metaRef);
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
  const numChannels = Math.max(
    1,
    Math.min(64, totalProbes ?? (maxNamed > 0 ? maxNamed : inferredFromUnit))
  );
  const resolvedUnitsize = Math.max(1, Math.min(8, unitsize ?? Math.ceil(numChannels / 8)));

  const channelNames: string[] = Array.from({ length: numChannels }, (_, idx) => {
    return probeNames.get(idx) ?? `D${idx}`;
  });

  // Collect chunked logic files (`logic-1-1`, `logic-1-2`, ...) or monolithic `logic-1`
  const prefix = `${capturefile}-`;
  const chunkRefs: { order: number; ref: ZipEntryRef }[] = [];
  for (const [name, ref] of index.entries()) {
    if (name.startsWith(prefix)) {
      const suffix = name.slice(prefix.length);
      if (/^\d+$/.test(suffix)) {
        chunkRefs.push({ order: Number.parseInt(suffix, 10), ref });
      }
    } else if (name === capturefile) {
      chunkRefs.push({ order: 0, ref });
    }
  }
  chunkRefs.sort((a, b) => a.order - b.order);

  onProgress?.({
    phase: "reading",
    chunksDone: 0,
    chunksTotal: chunkRefs.length,
    percent: 2,
  });

  let totalUncompBytes = 0;
  for (const c of chunkRefs) totalUncompBytes += c.ref.uncompSize;
  const estimatedSamples = Math.floor(totalUncompBytes / resolvedUnitsize);
  let wordsPerCh = Math.max(1, Math.ceil(estimatedSamples / 32));
  let planes: Uint32Array[] = Array.from(
    { length: numChannels },
    () => new Uint32Array(wordsPerCh)
  );

  const ensureCapacity = (neededSamples: number) => {
    const neededWords = Math.ceil(neededSamples / 32);
    if (neededWords <= wordsPerCh) return;
    const nextWords = Math.max(neededWords, Math.ceil(wordsPerCh * 1.5));
    planes = planes.map((old) => {
      const next = new Uint32Array(nextWords);
      next.set(old);
      return next;
    });
    wordsPerCh = nextWords;
  };

  let sampleIdx = 0;
  let lastPct = 2;
  for (let cIdx = 0; cIdx < chunkRefs.length; cIdx++) {
    const data = await readZipEntryBytes(bytes, chunkRefs[cIdx].ref);
    const chunkSamples = Math.floor(data.byteLength / resolvedUnitsize);
    ensureCapacity(sampleIdx + chunkSamples);

    let off = 0;
    const limit = chunkSamples * resolvedUnitsize;

    if (resolvedUnitsize === 1) {
      const chLim = Math.min(numChannels, 8);
      // Fast aligned 32-sample block path using Uint32Array view for constant-block skipping
      const canU32 = (data.byteOffset & 3) === 0;
      const u32 = canU32
        ? new Uint32Array(data.buffer, data.byteOffset, data.byteLength >>> 2)
        : null;

      while (off < limit) {
        if ((sampleIdx & 31) === 0 && off + 32 <= limit) {
          const b0 = data[off];
          let allSame = true;
          if (u32) {
            const uOff = off >>> 2;
            const splat = (b0 | (b0 << 8) | (b0 << 16) | (b0 << 24)) >>> 0;
            for (let k = 0; k < 8; k++) {
              if (u32[uOff + k] !== splat) {
                allSame = false;
                break;
              }
            }
          } else {
            for (let k = 1; k < 32; k++) {
              if (data[off + k] !== b0) {
                allSame = false;
                break;
              }
            }
          }

          const wordIdx = sampleIdx >>> 5;
          if (allSame) {
            if (b0 !== 0) {
              for (let ch = 0; ch < chLim; ch++) {
                if ((b0 & (1 << ch)) !== 0) {
                  planes[ch][wordIdx] = 0xffffffff;
                }
              }
            }
            off += 32;
            sampleIdx += 32;
            continue;
          }

          // Active 32-sample block: accumulate into local scalars then write once per channel
          let w0 = 0,
            w1 = 0,
            w2 = 0,
            w3 = 0,
            w4 = 0,
            w5 = 0,
            w6 = 0,
            w7 = 0;
          for (let k = 0; k < 32; k++) {
            const v = data[off + k];
            if (v === 0) continue;
            const bit = 1 << k;
            if (v & 1) w0 |= bit;
            if (v & 2) w1 |= bit;
            if (v & 4) w2 |= bit;
            if (v & 8) w3 |= bit;
            if (v & 16) w4 |= bit;
            if (v & 32) w5 |= bit;
            if (v & 64) w6 |= bit;
            if (v & 128) w7 |= bit;
          }
          if (chLim > 0) planes[0][wordIdx] = w0 >>> 0;
          if (chLim > 1) planes[1][wordIdx] = w1 >>> 0;
          if (chLim > 2) planes[2][wordIdx] = w2 >>> 0;
          if (chLim > 3) planes[3][wordIdx] = w3 >>> 0;
          if (chLim > 4) planes[4][wordIdx] = w4 >>> 0;
          if (chLim > 5) planes[5][wordIdx] = w5 >>> 0;
          if (chLim > 6) planes[6][wordIdx] = w6 >>> 0;
          if (chLim > 7) planes[7][wordIdx] = w7 >>> 0;
          off += 32;
          sampleIdx += 32;
          continue;
        }

        const byteVal = data[off];
        if (byteVal !== 0) {
          const wordIdx = sampleIdx >>> 5;
          const bitMask = 1 << (sampleIdx & 31);
          for (let ch = 0; ch < chLim; ch++) {
            if ((byteVal & (1 << ch)) !== 0) {
              planes[ch][wordIdx] |= bitMask;
            }
          }
        }
        off += 1;
        sampleIdx++;
      }
    } else {
      for (; off < limit; off += resolvedUnitsize) {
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

    const chunksDone = cIdx + 1;
    const pct = Math.min(80, 2 + Math.floor((chunksDone * 78) / Math.max(1, chunkRefs.length)));
    if (pct > lastPct || chunksDone === 1 || chunksDone === chunkRefs.length) {
      lastPct = pct;
      onProgress?.({
        phase: "decompressing",
        chunksDone,
        chunksTotal: chunkRefs.length,
        percent: pct,
      });
    }

    // Yield periodically so the browser event loop stays responsive on huge captures
    if ((cIdx & 7) === 7) {
      await new Promise<void>((resolve) => setTimeout(resolve, 0));
    }
  }

  const sessionRef = index.get("bus-badger-session.json");
  const sessionJson = sessionRef
    ? new TextDecoder("utf-8").decode(await readZipEntryBytes(bytes, sessionRef))
    : null;

  return {
    sampleRate,
    sampleCount: sampleIdx,
    channelNames,
    planes,
    sessionJson,
  };
}
