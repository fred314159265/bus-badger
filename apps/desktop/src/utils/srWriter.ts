const CRC_TABLE = (() => {
  const table = new Uint32Array(256);
  for (let n = 0; n < 256; n++) {
    let c = n;
    for (let k = 0; k < 8; k++) c = c & 1 ? 0xedb88320 ^ (c >>> 1) : c >>> 1;
    table[n] = c >>> 0;
  }
  return table;
})();

function crc32(data: Uint8Array): number {
  let crc = 0xffffffff;
  for (let i = 0; i < data.length; i++) crc = CRC_TABLE[(crc ^ data[i]) & 0xff] ^ (crc >>> 8);
  return (crc ^ 0xffffffff) >>> 0;
}

function getBit(plane: Uint32Array | undefined, idx: number): number {
  if (!plane) return 0;
  const w = plane[idx >>> 5];
  if (w === undefined) return 0;
  return (w >>> (idx & 31)) & 1;
}

export interface BuildSrArchiveParams {
  sampleRate: number;
  sampleCount: number;
  channelNames: string[];
  planes: Uint32Array[];
  sessionJson?: string;
}

/**
 * Build a valid uncompressed (ZIP method 0, IEEE CRC32) sigrok `.sr` v2 archive
 * containing `version`, `metadata`, `logic-1-1`, and an optional embedded
 * `bus-badger-session.json` sidecar.
 */
export function buildSrArchiveBytes(params: BuildSrArchiveParams): Uint8Array<ArrayBuffer> {
  const { sampleRate, sampleCount, channelNames, planes } = params;
  const numChannels = Math.max(1, channelNames.length);
  const unitsize = Math.ceil(numChannels / 8);

  const logic = new Uint8Array(sampleCount * unitsize);
  for (let s = 0; s < sampleCount; s++) {
    for (let ch = 0; ch < numChannels; ch++) {
      if (getBit(planes[ch], s)) {
        logic[s * unitsize + (ch >>> 3)] |= 1 << (ch & 7);
      }
    }
  }

  const probeLines = channelNames
    .map((name, i) => `probe${i + 1} = ${name}`)
    .join("\n");
  const metadata = [
    "[device 1]",
    "capturefile = logic-1",
    `total probes = ${numChannels}`,
    `samplerate = ${sampleRate} Hz`,
    `unitsize = ${unitsize}`,
    probeLines,
    "",
  ].join("\n");

  const encoder = new TextEncoder();
  const entries: { name: string; data: Uint8Array }[] = [
    { name: "version", data: encoder.encode("2") },
    { name: "metadata", data: encoder.encode(metadata) },
    { name: "logic-1-1", data: logic },
  ];
  if (params.sessionJson !== undefined) {
    entries.push({
      name: "bus-badger-session.json",
      data: encoder.encode(params.sessionJson),
    });
  }

  const dosTime = 0;
  const dosDate = ((1980 - 1980) << 9) | (1 << 5) | 1; // 1980-01-01

  const chunks: Uint8Array[] = [];
  const central: { nameBytes: Uint8Array; crc: number; size: number; offset: number }[] = [];
  let offset = 0;

  for (const entry of entries) {
    const nameBytes = encoder.encode(entry.name);
    const crc = crc32(entry.data);
    const size = entry.data.byteLength;
    const local = new Uint8Array(30);
    const lv = new DataView(local.buffer);
    lv.setUint32(0, 0x04034b50, true);
    lv.setUint16(4, 20, true); // version needed
    lv.setUint16(8, 0, true); // method 0 (stored)
    lv.setUint16(10, dosTime, true);
    lv.setUint16(12, dosDate, true);
    lv.setUint32(14, crc, true);
    lv.setUint32(18, size, true);
    lv.setUint32(22, size, true);
    lv.setUint16(26, nameBytes.byteLength, true);
    lv.setUint16(28, 0, true);
    chunks.push(local, nameBytes, entry.data);
    central.push({ nameBytes, crc, size, offset });
    offset += local.byteLength + nameBytes.byteLength + entry.data.byteLength;
  }

  const cdOffset = offset;
  for (const c of central) {
    const rec = new Uint8Array(46);
    const v = new DataView(rec.buffer);
    v.setUint32(0, 0x02014b50, true);
    v.setUint16(4, 20, true); // version made by
    v.setUint16(6, 20, true); // version needed
    v.setUint16(10, 0, true); // method 0
    v.setUint16(12, dosTime, true);
    v.setUint16(14, dosDate, true);
    v.setUint32(16, c.crc, true);
    v.setUint32(20, c.size, true);
    v.setUint32(24, c.size, true);
    v.setUint16(28, c.nameBytes.byteLength, true);
    // extra/comment/disk/internal/external offsets stay 0 except local header offset
    v.setUint32(42, c.offset, true);
    chunks.push(rec, c.nameBytes);
    offset += rec.byteLength + c.nameBytes.byteLength;
  }
  const cdSize = offset - cdOffset;

  const eocd = new Uint8Array(22);
  const ev = new DataView(eocd.buffer);
  ev.setUint32(0, 0x06054b50, true);
  ev.setUint16(8, central.length, true);
  ev.setUint16(10, central.length, true);
  ev.setUint32(12, cdSize, true);
  ev.setUint32(16, cdOffset, true);
  chunks.push(eocd);
  offset += eocd.byteLength;

  const out = new Uint8Array(offset);
  let pos = 0;
  for (const chunk of chunks) {
    out.set(chunk, pos);
    pos += chunk.byteLength;
  }
  return out;
}
