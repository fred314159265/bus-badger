import type {
  ChannelActivityBounds,
  ChannelStatsSummary,
  DecodedFrame,
  GlitchPulse,
  GlitchRule,
  PulseInspection,
  ScriptDiagnostic,
} from "../types/studio";
import { parseSrArchiveBytes, type SrLoadProgress } from "../utils/srParser";

export interface RawEdge {
  sample: number;
  level: 0 | 1;
}

export interface PackedBin {
  min: 0 | 1;
  max: 0 | 1;
  first: 0 | 1;
  last: 0 | 1;
  hasTransition: boolean;
  edgeCount: number;
}

export interface SyntheticCapture {
  sessionId: string;
  sampleRate: number;
  sampleCount: number;
  triggerSample: number | null;
  channelNames: string[];
  /** Bit-packed 32-bit words per channel */
  planes: Uint32Array[];
  /** Cached edge lists per channel for instant snapping, glitch search, and decoding */
  edges: RawEdge[][];
}

const sessionStore = new Map<string, SyntheticCapture>();

function setBit(plane: Uint32Array, idx: number, high: boolean) {
  const w = idx >>> 5;
  const b = 1 << (idx & 31);
  if (high) plane[w] |= b;
  else plane[w] &= ~b;
}

export function getBit(plane: Uint32Array, idx: number): 0 | 1 {
  const w = idx >>> 5;
  return ((plane[w] >>> (idx & 31)) & 1) as 0 | 1;
}

function fillRange(plane: Uint32Array, start: number, end: number, high: boolean) {
  const s = Math.max(0, start);
  const e = Math.min(plane.length * 32, end);
  for (let i = s; i < e; i++) {
    setBit(plane, i, high);
  }
}

function computeEdges(plane: Uint32Array, sampleCount: number): RawEdge[] {
  const out: RawEdge[] = [];
  if (sampleCount <= 0) return out;
  let prev = getBit(plane, 0);
  for (let i = 1; i < sampleCount; i++) {
    const cur = getBit(plane, i);
    if (cur !== prev) {
      out.push({ sample: i, level: cur });
      prev = cur;
    }
  }
  return out;
}

export function createDemoCapture(
  sessionId: string,
  channelCount: 8 | 16 = 16,
  sampleRate = 1_000_000,
  sampleCount = 40_000
): SyntheticCapture {
  const triggerSample = Math.floor(sampleCount * 0.1); // 10% pre-trigger -> sample 4,000
  const wordsPerCh = Math.ceil(sampleCount / 32);
  const planes: Uint32Array[] = Array.from({ length: channelCount }, () => new Uint32Array(wordsPerCh));

  const baseNames = [
    "UART_RX",
    "SPI_CLK",
    "SPI_MOSI",
    "SPI_MISO",
    "SPI_CS#",
    "I2C_SCL",
    "I2C_SDA",
    "PWM_GLITCH",
    "RESET#",
    "DRDY",
    "IRQ#",
    "HEARTBEAT",
    "GPIO_12",
    "GPIO_13",
    "GPIO_14",
    "GPIO_15",
  ];
  const channelNames = baseNames.slice(0, channelCount);

  // Idle levels: UART_RX=1, SPI_CS#=1, I2C_SCL=1, I2C_SDA=1, RESET#=1, IRQ#=1
  fillRange(planes[0], 0, sampleCount, true);
  fillRange(planes[4], 0, sampleCount, true);
  fillRange(planes[5], 0, sampleCount, true);
  fillRange(planes[6], 0, sampleCount, true);
  if (channelCount > 8) fillRange(planes[8], 0, sampleCount, true);
  if (channelCount > 10) fillRange(planes[10], 0, sampleCount, true);

  // --- D0: UART_RX ("Hello Bus Badger!\r\n" at 115200 8N1, bit = ~8.68 samples @ 1 MHz) ---
  const uartMsg = "Hello Bus Badger!\r\n";
  const bitLen = sampleRate / 115200;
  let uartCursor = triggerSample + 18;
  for (let ci = 0; ci < uartMsg.length; ci++) {
    const byte = uartMsg.charCodeAt(ci);
    // Start bit (0)
    fillRange(planes[0], Math.round(uartCursor), Math.round(uartCursor + bitLen), false);
    uartCursor += bitLen;
    // 8 data bits LSB first
    for (let b = 0; b < 8; b++) {
      const high = ((byte >> b) & 1) !== 0;
      fillRange(planes[0], Math.round(uartCursor), Math.round(uartCursor + bitLen), high);
      uartCursor += bitLen;
    }
    // Stop bit (1) + 1 idle bit
    fillRange(planes[0], Math.round(uartCursor), Math.round(uartCursor + bitLen * 1.5), true);
    uartCursor += bitLen * 1.5;
  }

  // --- D1-D4: SPI Flash JEDEC ID read (MOSI: 9F 00 00 00, MISO: FF EF 40 18), 2 bursts ---
  const emitSpiTx = (startAt: number, mosi: number[], miso: number[]) => {
    const half = 4; // 125 kHz visible clock so individual edges look super sharp at 1 MHz
    let t = startAt;
    fillRange(planes[4], t, t + half * 2 + mosi.length * 8 * half * 2 + half * 2, false);
    t += half * 2;
    for (let w = 0; w < mosi.length; w++) {
      for (let bit = 7; bit >= 0; bit--) {
        const mo = ((mosi[w] >> bit) & 1) !== 0;
        const mi = (((miso[w] ?? 0) >> bit) & 1) !== 0;
        fillRange(planes[2], t, t + half * 2, mo);
        fillRange(planes[3], t, t + half * 2, mi);
        // Mode 0: CLK low -> high -> low
        fillRange(planes[1], t, t + half, false);
        fillRange(planes[1], t + half, t + half * 2, true);
        t += half * 2;
      }
    }
    fillRange(planes[1], t, t + half, false);
  };
  emitSpiTx(triggerSample + 35, [0x9f, 0x00, 0x00, 0x00], [0xff, 0xef, 0x40, 0x18]);
  emitSpiTx(triggerSample + 1950, [0x03, 0x00, 0x10, 0x00], [0xff, 0x42, 0x42, 0x21]);

  // --- D5-D6: I2C TMP102 Temperature Sensor (0x48 R ACK -> 0x19 0x80 = 25.5 C) + second NACK probe ---
  const emitI2cTx = (startAt: number, addr7: number, isRead: boolean, ackAddr: boolean, dataBytes: number[]) => {
    const q = 4; // 16 samples per I2C bit
    let t = startAt;
    // Start condition: SDA falls while SCL is high
    fillRange(planes[5], t, t + q * 2, true);
    fillRange(planes[6], t, t + q, true);
    fillRange(planes[6], t + q, t + q * 2, false);
    t += q * 2;

    const sendByte = (byte: number, ackLow: boolean) => {
      for (let bit = 7; bit >= 0; bit--) {
        const high = ((byte >> bit) & 1) !== 0;
        fillRange(planes[5], t, t + q, false);
        fillRange(planes[5], t + q, t + q * 3, true);
        fillRange(planes[5], t + q * 3, t + q * 4, false);
        fillRange(planes[6], t, t + q * 4, high);
        t += q * 4;
      }
      // ACK/NACK bit (ACK = SDA low, NACK = SDA high)
      fillRange(planes[5], t, t + q, false);
      fillRange(planes[5], t + q, t + q * 3, true);
      fillRange(planes[5], t + q * 3, t + q * 4, false);
      fillRange(planes[6], t, t + q * 4, !ackLow);
      t += q * 4;
    };

    sendByte((addr7 << 1) | (isRead ? 1 : 0), ackAddr);
    if (ackAddr) {
      dataBytes.forEach((b, idx) => sendByte(b, idx < dataBytes.length - 1));
    }

    // Stop condition: SDA rises while SCL is high
    fillRange(planes[5], t, t + q, false);
    fillRange(planes[6], t, t + q * 2, false);
    fillRange(planes[5], t + q, t + q * 3, true);
    fillRange(planes[6], t + q * 2, t + q * 3, true);
  };
  emitI2cTx(triggerSample + 30, 0x48, true, true, [0x19, 0x80]); // 25.5 C
  emitI2cTx(triggerSample + 640, 0x48, false, false, []); // Intentional NACK warning!
  emitI2cTx(triggerSample + 1180, 0x48, true, true, [0x19, 0xa0]); // 25.6 C

  // --- D7: PWM_GLITCH (250-sample period, 40% duty) + 3 injected 1-sample (1.0 us) glitches ---
  for (let p = 0; p < sampleCount; p += 250) {
    fillRange(planes[7], p, p + 100, true);
  }
  // Inject 3 distinct 1-sample high spikes during low phases
  setBit(planes[7], triggerSample + 142, true);
  setBit(planes[7], triggerSample + 642, true);
  setBit(planes[7], triggerSample + 1392, true);

  // --- D8-D11: Auxiliary active GPIOs (D12-D15 remain flat LOW for idle-hiding & stuck-line demo) ---
  if (channelCount > 8) {
    fillRange(planes[8], triggerSample - 120, triggerSample - 40, false); // RESET# pulse before trigger
  }
  if (channelCount > 9) {
    fillRange(planes[9], triggerSample + 420, triggerSample + 480, true); // DRDY pulse
    fillRange(planes[9], triggerSample + 1600, triggerSample + 1660, true);
  }
  if (channelCount > 10) {
    fillRange(planes[10], triggerSample + 640, triggerSample + 740, false); // IRQ# low during NACK
  }
  if (channelCount > 11) {
    for (let p = 0; p < sampleCount; p += 400) {
      fillRange(planes[11], p, p + 200, true);
    }
  }

  const edges = planes.map((p) => computeEdges(p, sampleCount));
  const capture: SyntheticCapture = {
    sessionId,
    sampleRate,
    sampleCount,
    triggerSample,
    channelNames,
    planes,
    edges,
  };
  sessionStore.set(sessionId, capture);
  return capture;
}

/** Drop a closed tab's synthetic capture buffers. Returns whether the session existed. */
export function closeSyntheticSession(sessionId: string): boolean {
  return sessionStore.delete(sessionId);
}

export function getSyntheticCapture(sessionId: string): SyntheticCapture | undefined {
  return sessionStore.get(sessionId);
}

/**
 * Fast O(numBins * log(edges)) glitch-preserving bin query matching bus-badger-core's
 * SummaryBin semantics without scanning raw bitplanes on billion-sample captures.
 */
export function querySyntheticBins(
  sessionId: string,
  channel: number,
  startSample: number,
  endSample: number,
  numBins: number
): PackedBin[] {
  const cap = sessionStore.get(sessionId);
  if (!cap || channel < 0 || channel >= cap.planes.length || numBins <= 0) return [];
  const plane = cap.planes[channel];
  const edges = cap.edges[channel] ?? [];
  const initLevel = getBit(plane, 0);
  const s0 = Math.max(0, Math.min(cap.sampleCount - 1, Math.floor(startSample)));
  const s1 = Math.max(s0 + 1, Math.min(cap.sampleCount, Math.ceil(endSample)));
  const span = Math.max(1, s1 - s0);
  const actualBins = Math.min(numBins, span);
  const out: PackedBin[] = new Array(actualBins);

  // Fast path: flat channel with zero edges
  if (edges.length === 0) {
    for (let b = 0; b < actualBins; b++) {
      out[b] = {
        min: initLevel,
        max: initLevel,
        first: initLevel,
        last: initLevel,
        hasTransition: false,
        edgeCount: 0,
      };
    }
    return out;
  }

  for (let b = 0; b < actualBins; b++) {
    const a = s0 + Math.floor((b * span) / actualBins);
    const z = Math.min(
      cap.sampleCount,
      Math.max(a + 1, s0 + Math.floor(((b + 1) * span) / actualBins))
    );

    // First edge strictly after `a` (internal to (a, z))
    const startEdgeIdx = lowerBoundEdge(edges, a + 1);
    const first: 0 | 1 = startEdgeIdx > 0 ? edges[startEdgeIdx - 1].level : initLevel;

    // Fast path: next edge is outside this bin -> completely flat bin
    if (startEdgeIdx >= edges.length || edges[startEdgeIdx].sample >= z) {
      out[b] = {
        min: first,
        max: first,
        first,
        last: first,
        hasTransition: false,
        edgeCount: 0,
      };
      continue;
    }

    const endEdgeIdx = lowerBoundEdge(edges, z);
    const edgeCount = endEdgeIdx - startEdgeIdx;
    const last: 0 | 1 = edges[endEdgeIdx - 1].level;
    out[b] = {
      min: 0,
      max: 1,
      first,
      last,
      hasTransition: true,
      edgeCount,
    };
  }
  return out;
}

export function querySyntheticEdges(
  sessionId: string,
  channel: number,
  startSample: number,
  endSample: number
): RawEdge[] {
  const cap = sessionStore.get(sessionId);
  if (!cap || !cap.edges[channel]) return [];
  const list = cap.edges[channel];
  // Binary search start
  let lo = 0;
  let hi = list.length;
  while (lo < hi) {
    const mid = (lo + hi) >>> 1;
    if (list[mid].sample < startSample) lo = mid + 1;
    else hi = mid;
  }
  const out: RawEdge[] = [];
  for (let i = lo; i < list.length && list[i].sample <= endSample; i++) {
    out.push(list[i]);
  }
  return out;
}

function lowerBoundEdge(list: RawEdge[], sample: number): number {
  let lo = 0;
  let hi = list.length;
  while (lo < hi) {
    const mid = (lo + hi) >>> 1;
    if (list[mid].sample < sample) lo = mid + 1;
    else hi = mid;
  }
  return lo;
}

export function inspectSyntheticPulseAt(
  sessionId: string,
  channel: number,
  sample: number
): PulseInspection | null {
  const cap = sessionStore.get(sessionId);
  if (!cap || !cap.planes[channel] || cap.sampleCount <= 0) return null;
  const list = cap.edges[channel] ?? [];
  if (list.length === 0) return null;

  const clamped = Math.max(0, Math.min(cap.sampleCount - 1, Math.floor(sample)));
  const level = getBit(cap.planes[channel], clamped);

  // First edge strictly greater than clamped
  const nextIdx = lowerBoundEdge(list, clamped + 1);
  const prevIdx = nextIdx - 1;

  const prev = prevIdx >= 0 ? list[prevIdx] : null;
  const next = nextIdx < list.length ? list[nextIdx] : null;
  if (!prev && !next) return null;

  const startSample = prev ? prev.sample : 0;
  const endSample = next ? next.sample : cap.sampleCount;
  const bounded = prev !== null && next !== null;
  const widthSamples = Math.max(0, endSample - startSample);
  const usPerSa = 1e6 / cap.sampleRate;
  const widthUs = widthSamples * usPerSa;

  let periodUs: number | null = null;
  let freqHz: number | null = null;
  let dutyPercent: number | null = null;

  if (prev && next) {
    let periodSa: number | null = null;
    if (nextIdx + 1 < list.length && list[nextIdx + 1].sample > prev.sample) {
      periodSa = list[nextIdx + 1].sample - prev.sample;
    } else if (prevIdx > 0 && next.sample > list[prevIdx - 1].sample) {
      periodSa = next.sample - list[prevIdx - 1].sample;
    }
    if (periodSa !== null && periodSa > 0) {
      periodUs = periodSa * usPerSa;
      freqHz = cap.sampleRate / periodSa;
      dutyPercent = (widthSamples / periodSa) * 100;
    }
  }

  return {
    channel,
    channelName: cap.channelNames[channel] ?? `D${channel}`,
    level,
    startSample,
    endSample,
    bounded,
    widthSamples,
    widthUs,
    periodUs,
    freqHz,
    dutyPercent,
  };
}

export function querySyntheticChannelActivity(
  sessionId: string,
  channels: number[],
  startSample: number,
  endSample: number
): ChannelActivityBounds[] {
  const cap = sessionStore.get(sessionId);
  if (!cap) return [];

  const targets = channels.length > 0 ? channels : cap.planes.map((_, idx) => idx);
  const s0 = Math.max(0, Math.min(cap.sampleCount, Math.floor(startSample)));
  const s1 = Math.max(s0, Math.min(cap.sampleCount, Math.ceil(endSample)));

  return targets.map((ch) => {
    const list = cap.edges[ch] ?? [];
    if (list.length === 0) {
      return {
        channel: ch,
        firstVisibleEdge: null,
        lastVisibleEdge: null,
        prevOffscreenEdge: null,
        nextOffscreenEdge: null,
      };
    }

    const idxAtStart = lowerBoundEdge(list, s0);
    const idxAtEnd = lowerBoundEdge(list, s1);

    const prevOffscreenEdge = idxAtStart > 0 ? list[idxAtStart - 1].sample : null;
    const nextOffscreenEdge = idxAtEnd < list.length ? list[idxAtEnd].sample : null;
    const firstVisibleEdge =
      idxAtStart < idxAtEnd && idxAtStart < list.length ? list[idxAtStart].sample : null;
    const lastVisibleEdge =
      idxAtEnd > idxAtStart && idxAtEnd - 1 >= 0 ? list[idxAtEnd - 1].sample : null;

    return {
      channel: ch,
      firstVisibleEdge,
      lastVisibleEdge,
      prevOffscreenEdge,
      nextOffscreenEdge,
    };
  });
}

export function computeSyntheticStats(sessionId: string, channel: number): ChannelStatsSummary {
  const cap = sessionStore.get(sessionId);
  if (!cap || !cap.planes[channel]) {
    return {
      channel,
      name: `D${channel}`,
      edgeCount: 0,
      dutyCycle: 0,
      minPulseUs: null,
      maxPulseUs: null,
      estimatedFreqHz: null,
    };
  }
  const plane = cap.planes[channel];
  const edges = cap.edges[channel];
  let highCount = 0;
  for (let i = 0; i < cap.sampleCount; i++) {
    if (getBit(plane, i)) highCount++;
  }
  let minW = Infinity;
  let maxW = 0;
  let rising = 0;
  let firstR = -1;
  let lastR = -1;
  for (let i = 0; i < edges.length; i++) {
    if (edges[i].level === 1) {
      rising++;
      if (firstR < 0) firstR = edges[i].sample;
      lastR = edges[i].sample;
    }
    if (i > 0) {
      const w = edges[i].sample - edges[i - 1].sample;
      if (w < minW) minW = w;
      if (w > maxW) maxW = w;
    }
  }
  const usPerSa = 1e6 / cap.sampleRate;
  return {
    channel,
    name: cap.channelNames[channel] ?? `D${channel}`,
    edgeCount: edges.length,
    dutyCycle: cap.sampleCount > 0 ? highCount / cap.sampleCount : 0,
    minPulseUs: Number.isFinite(minW) ? minW * usPerSa : null,
    maxPulseUs: maxW > 0 ? maxW * usPerSa : null,
    estimatedFreqHz:
      rising >= 2 && lastR > firstR ? cap.sampleRate / ((lastR - firstR) / (rising - 1)) : null,
  };
}

export function findSyntheticGlitches(
  sessionId: string,
  channels: number[],
  rule: GlitchRule,
  maxResults = 200
): GlitchPulse[] {
  const cap = sessionStore.get(sessionId);
  if (!cap) return [];
  const targets = channels.length > 0 ? channels : cap.planes.map((_, idx) => idx);
  const usPerSa = 1e6 / cap.sampleRate;
  const out: GlitchPulse[] = [];
  const MEDIAN_LIMIT = 32_768;

  for (const ch of targets) {
    const edges = cap.edges[ch] ?? [];
    if (edges.length < 2) continue;

    let threshold = 1;
    if (rule.mode === "single_sample") {
      threshold = 1;
    } else if (rule.mode === "max_width_ns") {
      threshold = Math.max(1, Math.floor((rule.maxNs / 1e9) * cap.sampleRate));
    } else {
      const sampleEnd = Math.min(edges.length, MEDIAN_LIMIT + 1);
      const widths: number[] = [];
      for (let i = 1; i < sampleEnd; i++) {
        widths.push(edges[i].sample - edges[i - 1].sample);
      }
      if (widths.length < 3) {
        threshold = 1;
      } else {
        widths.sort((a, b) => a - b);
        const median = widths[Math.floor(widths.length / 2)];
        threshold = Math.floor(median * rule.ratio);
      }
    }
    if (threshold < 1) continue;

    for (let i = 0; i + 1 < edges.length; i++) {
      const width = edges[i + 1].sample - edges[i].sample;
      if (width > 0 && width <= threshold) {
        out.push({
          id: `g-${ch}-${edges[i].sample}`,
          channel: ch,
          channelName: cap.channelNames[ch] ?? `D${ch}`,
          startSample: edges[i].sample,
          endSample: edges[i + 1].sample,
          widthSamples: width,
          widthUs: width * usPerSa,
          level: edges[i].level,
        });
        if (maxResults > 0 && out.length >= maxResults) {
          break;
        }
      }
    }
    if (maxResults > 0 && out.length >= maxResults) {
      break;
    }
  }
  out.sort((a, b) => a.startSample - b.startSample);
  if (maxResults > 0 && out.length > maxResults) {
    out.length = maxResults;
  }
  return out;
}

// ============================================================================
// Faithful Browser-Side Native Decoders (UART, SPI, I2C) & Live JS Sandbox
// ============================================================================
export function runSyntheticNativeDecoder(
  sessionId: string,
  analyzerId: string,
  decoderId: string,
  channels: Record<string, number>,
  options: Record<string, unknown>
): { frames: DecodedFrame[]; elapsedMs: number } {
  const t0 = performance.now();
  const cap = sessionStore.get(sessionId);
  if (!cap) return { frames: [], elapsedMs: 0 };
  const frames: DecodedFrame[] = [];

  if (["spi", "i2c"].includes(decoderId) && (options.pec ||
      Object.entries(options).some(([key,value]) => key.endsWith("_ns") && Number(value) !== 0))) {
    throw new Error("Timing checks, glitch filtering and PEC require the desktop app.");
  }

  if (decoderId === "uart") {
    // The synthetic preview has no native timing estimator. Do not quietly
    // decode at a stale manual rate when a session requests auto detection.
    if (options.auto_baud) throw new Error("Auto baud requires the desktop app. Set a manual baud for browser preview.");
    const baud = Number(options.baud ?? options.baud_rate ?? 115200);
    const width = cap.sampleRate / baud;
    const count = Number(options.data_bits ?? 8);
    const parity = String(options.parity ?? "none");
    const stops = Number(options.stop_bits ?? 1);
    const percent = Number(options.sample_point ?? 50);
    const point = percent / 100;
    const detailed = options.detail === "bits";
    if (!Number.isFinite(width) || width < 2 || !Number.isInteger(count) || count < 5 || count > 9 ||
        ![0.5, 1, 1.5, 2].includes(stops) || !Number.isInteger(percent) || !(point >= 0.1 && point <= 0.9) ||
        !["none", "odd", "even", "ignore", "space", "mark"].includes(parity)) throw new Error("Invalid UART timing or format");
    if (!cap.planes[channels.rx]) throw new Error("Select a valid UART RX / Data channel.");
    const wires = [channels.rx];
    if (channels.tx !== undefined) {
      if (channels.tx === wires[0]) throw new Error("RX and TX must be different channels");
      wires.push(channels.tx);
    }
    const duration = 1 + count + Number(parity !== "none") + stops;
    const cursors = wires.map(() => ({ index: 0, next: 0, previous: -1, rejected: 0 }));
    for (;;) {
      const rx = cap.edges[wires[0]]?.[cursors[0].index];
      const tx = wires.length > 1 ? cap.edges[wires[1]]?.[cursors[1].index] : undefined;
      if (!rx && !tx) break;
      const row = tx && (!rx || tx.sample < rx.sample) ? 1 : 0;
      const c = cursors[row];
      const wire = wires[row];
      const edge = cap.edges[wire][c.index++];
      const start = edge.sample;
      const invert = Number(Boolean(row ? options.invert_tx : options.invert));
      if (start < c.next || edge.level !== invert) continue;
      const fields: Record<string, unknown> = {};
      const bits: Record<string, unknown>[] = [];
      const boundary = (n: number) => start + Math.round(n * width);
      let offset = 0, last = start, missing = "";
      const cell = (name: string, expected?: number, size = 1) => {
        const start_sample = boundary(offset);
        const end_sample = Math.min(cap.sampleCount, boundary(offset + size));
        const sample = Math.min(boundary(offset + size) - 1, boundary(offset + size * point));
        offset += size;
        if (sample >= cap.sampleCount) {
          if (!missing) missing = name;
          return 0;
        }
        last = sample;
        const value = getBit(cap.planes[wire], sample) ^ invert;
        if (detailed && frames.length < 512) {
          const issue = expected === undefined || value === expected ? undefined
            : name === "Parity" ? "Parity mismatch" : "Invalid stop bit";
          bits.push({ name, value, start_sample, end_sample, sample, expected, issue });
        }
        return value;
      };
      const previous = frames[c.previous];
      if (previous?.endSample === cap.sampleCount) continue;
      if (cell("Start", 0)) { c.rejected++; continue; }
      if (missing && (!detailed || (previous && start < previous.endSample))) continue;
      // Once the start is sampled, it ends the preceding stop on this wire,
      // even when the capture cuts off the rest of the new word.
      if (previous && start < previous.endSample) {
        previous.endSample = start;
        const trace = previous.fields.uart_trace as { bits: { end_sample: number }[] } | undefined;
        const stop = trace?.bits.at(-1);
        if (stop) stop.end_sample = start;
      }
      const held = (cap.edges[wire][c.index]?.sample ?? cap.sampleCount) - start;
      let end = Math.min(cap.sampleCount, boundary(duration));
      let frameType = "data", label = "";
      if (missing) {
        frameType = "truncated_frame";
        label = "Incomplete UART start";
        fields.missing = missing;
        c.next = cap.sampleCount;
      } else if (held >= width * duration) {
        frameType = "break";
        label = "BREAK";
        end = c.next = start + held;
        fields.duration_bits = Math.round(held / width * 10) / 10;
        fields.duration_samples = held;
      } else {
        let value = 0, odd = 0;
        for (let i = 0; i < count; i++) {
          const index = options.bit_order === "msb" ? count - 1 - i : i;
          const bit = cell("D" + index);
          value |= bit << index;
          odd ^= bit;
        }
        const expected = ({ odd: odd ^ 1, even: odd, mark: 1, space: 0 } as Record<string, number>)[parity];
        const received = parity === "none" ? undefined : cell("Parity", expected);
        const parity_ok = expected === undefined || received === expected;
        let framing_ok = true;
        for (let i = 0; i < stops; i++) {
          const size = Math.min(1, stops - i);
          if (!cell(size < 1 ? "Stop ½" : i ? "Stop 2" : "Stop", 1, size)) framing_ok = false;
        }
        c.next = missing ? cap.sampleCount : framing_ok ? last + 1 : end;
        if (missing) {
          if (!detailed) continue;
          fields.missing = missing;
          label = "Incomplete UART word";
          frameType = "truncated_frame";
        } else {
          frameType = !framing_ok ? "framing_error" : !parity_ok ? "parity_error" : "data";
          const hex = "0x" + value.toString(16).toUpperCase().padStart(2, "0");
          const ascii = value >= 32 && value < 127 ? String.fromCharCode(value) : hex;
          Object.assign(fields, { value, hex, ascii, framing_ok, parity_ok });
          if (detailed && received !== undefined) fields.parity_received = received;
          if (detailed && expected !== undefined) fields.parity_expected = expected;
          label = hex;
        }
        if (detailed) {
          if (frames.length < 512) fields.uart_trace = { bits };
          else fields.uart_trace_omitted = true;
        }
      }
      const direction = row ? "TX" : "RX";
      if (wires.length > 1 || detailed) fields.direction = direction;
      if (detailed) {
        fields.baud = baud;
        if (previous) fields.gap_samples = start - previous.endSample;
        const prev = frames.at(-1);
        if (prev && prev.row !== row && prev.endSample <= start) fields.turnaround_samples = start - prev.endSample;
        if (c.rejected) fields.rejected_starts = c.rejected;
      }
      c.rejected = 0;
      c.previous = frames.length;
      frames.push({ id: analyzerId + "-" + frames.length, analyzerId, protocol: "UART", layer: "ll",
        startSample: start, endSample: end, frameType, label: wires.length > 1 ? direction + " " + label : label,
        row, fields, severity: frameType === "data" ? "normal" : frameType.endsWith("error") ? "error" : "warning" });
    }
  } else if (decoderId === "spi") {
    const clk = channels.clk ?? 1;
    const mosiCh = channels.mosi;
    const misoCh = channels.miso;
    const csCh = channels.cs;
    const cpol = Number(options.cpol ?? 0);
    const cpha = Number(options.cpha ?? 0);
    const sampleOnRising = cpol === cpha;
    const csActiveLow = options.cs_active_low !== false;
    const clkEdges = cap.edges[clk] ?? [];
    let idx = 0;

    const width = Number(options.word_size ?? 8);
    if (!Number.isInteger(width) || width < 4 || width > 32) throw new Error("SPI word size must be 4–32");
    const lsb = options.bit_order === "lsb";
    const hasCs = csCh !== undefined && cap.planes[csCh] !== undefined;
    const active = csActiveLow ? 0 : 1;
    const windows: { start: number; end: number }[] = [];
    let start = !hasCs || getBit(cap.planes[csCh], 0) === active ? 0 : undefined;
    for (const edge of hasCs ? cap.edges[csCh] : []) {
      if (edge.level === active) start = edge.sample;
      else if (start !== undefined) {
        windows.push({ start, end: edge.sample });
        start = undefined;
      }
    }
    if (start !== undefined) windows.push({ start, end: cap.sampleCount });
    let cursor = 0;
    let budget = 512;
    for (const [transaction, win] of windows.entries()) {
      const clipped = hasCs && win.start === 0;
      const alignment = clipped ? { alignment_unknown: true, issues: [{
        kind: "capture", code: "alignment_unknown", sample: 0,
        message: "Range starts with CS active. Word alignment unknown",
      }] } : {};
      const mosi_words: number[] = [], miso_words: number[] = [];
      let mosi = 0, miso = 0;
      let bits = [];
      while (cursor < clkEdges.length && clkEdges[cursor].sample < win.end) {
        const e = clkEdges[cursor++];
        if (e.sample < win.start || e.level !== Number(sampleOnRising)) continue;
        const shift: number = lsb ? bits.length : width - 1 - bits.length;
        const mo = mosiCh === undefined ? undefined : getBit(cap.planes[mosiCh], e.sample);
        const mi = misoCh === undefined ? undefined : getBit(cap.planes[misoCh], e.sample);
        mosi = (mosi | ((mo ?? 0) << shift)) >>> 0;
        miso = (miso | ((mi ?? 0) << shift)) >>> 0;
        bits.push({ sample: e.sample, name: "D" + shift, mosi: mo, miso: mi });
        if (bits.length < width) continue;
        const fields: Record<string, unknown> = { transaction, word_size: width, ...alignment };
        const labels = [];
        if (mosiCh !== undefined) {
          mosi_words.push(mosi);
          fields.mosi = mosi;
          labels.push("MOSI:0x" + mosi.toString(16).toUpperCase().padStart(Math.ceil(width / 4), "0"));
        }
        if (misoCh !== undefined) {
          miso_words.push(miso);
          fields.miso = miso;
          labels.push("MISO:0x" + miso.toString(16).toUpperCase().padStart(Math.ceil(width / 4), "0"));
        }
        if (options.detail === "bits") {
          if (bits[0].sample >= Number(options.trace_start_sample ?? 0) && budget-- > 0) fields.clock_trace = { bits };
          else fields.clock_trace_omitted = true;
        }
        frames.push({id: analyzerId + "-" + idx++, analyzerId, protocol: "SPI", layer:"ll",
          startSample: bits[0].sample, endSample:e.sample + 1, frameType:"transfer",
          label:labels.join(" "), row:0, severity:clipped ? "info" : "normal", fields});
        bits = [];
        mosi = miso = 0;
      }
      if (hasCs && bits.length && win.end < cap.sampleCount) {
        frames.push({id: analyzerId + "-" + idx++, analyzerId, protocol:"SPI", layer:"ll",
          startSample:bits[0].sample, endSample:win.end, frameType:"incomplete_word",
          label:"Incomplete word: " + bits.length + " bits of " + width, row:0,
          severity:clipped ? "info" : "warning", fields:{bits:bits.length,transaction,...alignment}});
      }
      const count = Math.max(mosi_words.length, miso_words.length);
      if (hasCs && count) {
        frames.push({id: analyzerId + "-" + idx++, analyzerId, protocol:"SPI", layer:"ll",
          startSample:win.start, endSample:win.end, frameType:"transaction",
          label:"CS#" + transaction + " (" + count + " words)", row:1, severity:clipped ? "info" : "normal",
          fields:{transaction, mosi_words, miso_words, ...alignment}});
      }
    }
    frames.sort((a,b) => a.startSample - b.startSample || a.row - b.row);
  } else if (decoderId === "i2c") {
    const scl = channels.scl ?? 5;
    const sda = channels.sda ?? 6;
    const sclPlane = cap.planes[scl];
    const sdaPlane = cap.planes[sda];
    const sdaEdges = cap.edges[sda] ?? [];
    const sclEdges = cap.edges[scl] ?? [];

    // Find Start/Stop events on SDA while SCL=1
    interface Ev {
      sample: number;
      kind: "start" | "stop" | "bit";
      val?: number;
      fall?: number;
    }
    const events: Ev[] = [];
    for (const e of sdaEdges) {
      if (getBit(sclPlane, e.sample) === 1 && getBit(sclPlane, e.sample - 1) === 1) {
        events.push({ sample: e.sample, kind: e.level === 0 ? "start" : "stop" });
      }
    }
    for (const [index, e] of sclEdges.entries()) {
      if (e.level === 1) {
        events.push({ sample: e.sample, kind: "bit", val: getBit(sdaPlane, e.sample), fall: sclEdges[index+1]?.sample });
      }
    }
    events.sort((a, b) => a.sample - b.sample);

    let inTx = false;
    let expectAddr = false;
    let bits: { sample: number; val: number }[] = [];
    let idx = 0;

    let rw = "write";
    let transaction = -1;
    let txStart = 0;
    let budget = 512;
    for (const [eventIndex, ev] of events.entries()) {
      if (ev.kind === "start") {
        const isRepeated = inTx;
        if (!inTx) {
          transaction++;
          txStart = frames.length;
        }
        inTx = true;
        expectAddr = true;
        bits = [];
        frames.push({
          id: `${analyzerId}-${idx++}`,
          analyzerId,
          protocol: "I2C",
          layer: "ll",
          startSample: Math.max(0, ev.sample),
          endSample: Math.min(cap.sampleCount, ev.sample + 1),
          frameType: isRepeated ? "repeated_start" : "start",
          label: isRepeated ? "Sr" : "S",
          row: 0,
          severity: "normal",
          fields: { transaction },
        });
      } else if (ev.kind === "stop" && inTx) {
        inTx = false;
        bits = [];
        frames.push({
          id: `${analyzerId}-${idx++}`,
          analyzerId,
          protocol: "I2C",
          layer: "ll",
          startSample: Math.max(0, ev.sample),
          endSample: Math.min(cap.sampleCount, ev.sample + 1),
          frameType: "stop",
          label: "P",
          row: 0,
          severity: "normal",
          fields: { transaction },
        });
        if (options.transactions === true) {
          const part = frames.slice(txStart);
          const summary = part.filter(f => ["address","data"].includes(f.frameType))
            .slice(0, 16).map(f => f.label.replace(/ ACK$/, "")).join(" ");
          frames.push({id: analyzerId + "-" + idx++, analyzerId, protocol:"I2C", layer:"ll",
            startSample:part[0].startSample, endSample:ev.sample + 1, frameType:"transaction",
            label:summary || "No address", row:1, severity:part.some(f=>f.severity==="warning") ? "warning" : "normal",
            fields:{transaction}});
        }
      } else if (ev.kind === "bit" && inTx) {
        const next = events[eventIndex + 1];
        if (next && next.kind !== "bit" && getBit(sclPlane, next.sample) === 1 &&
            (ev.fall ?? Infinity) > next.sample) continue;
        bits.push({ sample: ev.sample, val: ev.val ?? 0 });
        if (bits.length === 9) {
          let byte = 0;
          for (let k = 0; k < 8; k++) byte = (byte << 1) | bits[k].val;
          const ack = bits[8].val === 0;
          const fStart = bits[0].sample;
          const fEnd = bits[8].sample + 1;
          const detail: Record<string, unknown> = { transaction };
          if (options.detail === "bits") {
            if (fStart >= Number(options.trace_start_sample ?? 0) && budget-- > 0) detail.clock_trace = { bits: bits.map(({sample,val}, k) => ({
              sample, sda:val, name:k === 8 ? (ack ? "ACK" : "NACK") : k === 7 && expectAddr ? "R/W" : "D" + (7-k)
            })) };
            else detail.clock_trace_omitted = true;
          }
          if (expectAddr) {
            const addr = byte >> 1;
            rw = (byte & 1) === 1 ? "read" : "write";
            const hex = `0x${addr.toString(16).toUpperCase().padStart(2, "0")}`;
            frames.push({
              id: `${analyzerId}-${idx++}`,
              analyzerId,
              protocol: "I2C",
              layer: "ll",
              startSample: fStart,
              endSample: fEnd,
              frameType: "address",
              label: `${hex} ${rw === "read" ? "R" : "W"} ${ack ? "ACK" : "NACK"}`,
              row: 0,
              severity: ack ? "normal" : "warning",
              fields: { ...detail, address: addr, hex, rw, ack, raw: byte },
            });
            expectAddr = false;
          } else {
            const hex = `0x${byte.toString(16).toUpperCase().padStart(2, "0")}`;
            frames.push({
              id: `${analyzerId}-${idx++}`,
              analyzerId,
              protocol: "I2C",
              layer: "ll",
              startSample: fStart,
              endSample: fEnd,
              frameType: "data",
              label: `${hex} ${ack ? "ACK" : "NACK"}`,
              row: 0,
              severity: !ack && rw === "write" ? "warning" : "normal",
              fields: { ...detail, value: byte, hex, ack, rw },
            });
          }
          bits = [];
        }
      }
    }
    frames.sort((a,b) => a.startSample - b.startSample || a.row - b.row);
  }

  return { frames, elapsedMs: Number((performance.now() - t0).toFixed(2)) };
}

function normalizeEsm(src: string): string {
  return src
    .split("\n")
    .map((line) =>
      line
        .replace(/^(\s*)export\s+default\s+/, "$1")
        .replace(/^(\s*)export\s+(const|let|var|function|async\s+function|class)\s+/, "$1$2 ")
    )
    .join("\n");
}

function parseErrorLine(err: unknown): { line: number | null; column: number | null } {
  const stack = err instanceof Error ? err.stack || err.message : String(err);
  const m = stack.match(/<anonymous>:(\d+):(\d+)/) || stack.match(/line (\d+)/i);
  if (m) {
    // Function wrapper adds 2 leading lines
    const rawLine = Number(m[1]);
    return { line: Math.max(1, rawLine - 2), column: m[2] ? Number(m[2]) : null };
  }
  return { line: null, column: null };
}

export function runSyntheticScriptDecoder(params: {
  sessionId: string;
  analyzerId: string;
  source: string;
  channels: Record<string, number>;
  options: Record<string, unknown>;
  upstreamFrames: DecodedFrame[];
}): {
  ok: boolean;
  frames: DecodedFrame[];
  logs: string[];
  elapsedMs: number;
  diagnostic: ScriptDiagnostic | null;
} {
  const t0 = performance.now();
  const cap = sessionStore.get(params.sessionId);
  if (!cap) {
    return {
      ok: false,
      frames: [],
      logs: [],
      elapsedMs: 0,
      diagnostic: { kind: "core", message: "No active capture buffer", line: null, column: null },
    };
  }

  const normalized = normalizeEsm(params.source);
  const logs: string[] = [];
  const emitted: DecodedFrame[] = [];
  let frameIdx = 0;

  try {
    // eslint-disable-next-line no-new-func
    const factory = new Function(
      `${normalized}\nreturn { meta: typeof meta !== 'undefined' ? meta : null, decode: typeof decode === 'function' ? decode : null };`
    );
    const mod = factory() as {
      meta: { id?: string; name?: string; kind?: string } | null;
      decode: ((ctx: unknown) => void) | null;
    };

    if (!mod.meta || !mod.meta.id) {
      return {
        ok: false,
        frames: [],
        logs: [],
        elapsedMs: Number((performance.now() - t0).toFixed(2)),
        diagnostic: {
          kind: "invalid_meta",
          message: "Script must define `export const meta = { id, name, ... }`",
          line: 1,
          column: null,
        },
      };
    }
    if (!mod.decode) {
      return {
        ok: false,
        frames: [],
        logs: [],
        elapsedMs: Number((performance.now() - t0).toFixed(2)),
        diagnostic: {
          kind: "invalid_meta",
          message: "Script must define `export function decode(ctx)`",
          line: 1,
          column: null,
        },
      };
    }

    const resolveCh = (c: string | number): number => {
      if (typeof c === "number") return c;
      if (c in params.channels) return params.channels[c];
      const n = Number(c);
      if (Number.isInteger(n)) return n;
      throw new Error(`Unknown channel '${c}'`);
    };

    const ctx = {
      sampleRate: cap.sampleRate,
      sampleCount: cap.sampleCount,
      options: params.options,
      frames: params.upstreamFrames.map((f) => ({
        start_sample: f.startSample,
        end_sample: f.endSample,
        frame_type: f.frameType,
        label: f.label,
        fields: f.fields,
        row: f.row,
        severity: f.severity,
      })),
      edges: (ch: string | number, start = 0, end = cap.sampleCount, maxEdges?: number) => {
        const list = querySyntheticEdges(params.sessionId, resolveCh(ch), start, end);
        return typeof maxEdges === "number" ? list.slice(0, maxEdges) : list;
      },
      sampleAt: (ch: string | number, sample: number) => {
        const plane = cap.planes[resolveCh(ch)];
        if (!plane || sample < 0 || sample >= cap.sampleCount) return 0;
        return getBit(plane, Math.floor(sample));
      },
      log: (msg: unknown) => {
        logs.push(String(msg));
      },
      emit: (item: {
        start?: number;
        start_sample?: number;
        end?: number;
        end_sample?: number;
        type?: string;
        frame_type?: string;
        label?: string;
        row?: number;
        severity?: "normal" | "info" | "warning" | "error";
        fields?: Record<string, unknown>;
      }) => {
        const s = Number(item.start ?? item.start_sample ?? 0);
        const e = Number(item.end ?? item.end_sample ?? s + 1);
        if (!Number.isFinite(s) || !Number.isFinite(e) || s < 0 || e < s) {
          throw new Error(
            `ctx.emit() requires finite start/end samples with 0 <= start <= end (got start=${item.start ?? item.start_sample}, end=${item.end ?? item.end_sample})`
          );
        }
        try {
          JSON.stringify(item.fields ?? {});
        } catch {
          throw new Error(
            "ctx.emit() fields must be JSON-serializable (no circular references or BigInt)"
          );
        }
        emitted.push({
          id: `${params.analyzerId}-js-${frameIdx++}`,
          analyzerId: params.analyzerId,
          protocol: mod.meta?.name || mod.meta?.id || "JS",
          layer: mod.meta?.kind === "hla" ? "hla" : "ll",
          startSample: s,
          endSample: e,
          frameType: String(item.type ?? item.frame_type ?? "frame"),
          label: String(item.label ?? ""),
          row: Number(item.row ?? 0),
          severity: item.severity ?? "normal",
          fields: item.fields ?? {},
        });
      },
    };

    mod.decode(ctx);
    return {
      ok: true,
      frames: emitted,
      logs,
      elapsedMs: Number((performance.now() - t0).toFixed(2)),
      diagnostic: null,
    };
  } catch (err) {
    const pos = parseErrorLine(err);
    const msg = err instanceof Error ? err.message : String(err);
    return {
      ok: false,
      frames: [],
      logs,
      elapsedMs: Number((performance.now() - t0).toFixed(2)),
      diagnostic: {
        kind: err instanceof SyntaxError ? "syntax" : "runtime",
        message: msg,
        line: pos.line,
        column: pos.column,
      },
    };
  }
}

export async function loadSyntheticSrBytes(
  sessionId: string,
  bytes: Uint8Array,
  onProgress?: (progress: SrLoadProgress) => void
): Promise<{ capture: SyntheticCapture; sessionJson: string | null }> {
  let lastChunksTotal = 0;
  const parsed = await parseSrArchiveBytes(bytes, (p) => {
    lastChunksTotal = p.chunksTotal;
    onProgress?.(p);
  });
  onProgress?.({
    phase: "indexing",
    chunksDone: lastChunksTotal,
    chunksTotal: lastChunksTotal,
    percent: 85,
  });
  const edges = parsed.planes.map((plane) => computeEdges(plane, parsed.sampleCount));
  onProgress?.({
    phase: "done",
    chunksDone: lastChunksTotal,
    chunksTotal: lastChunksTotal,
    percent: 100,
  });
  const capture: SyntheticCapture = {
    sessionId,
    sampleRate: parsed.sampleRate,
    sampleCount: parsed.sampleCount,
    triggerSample: null,
    channelNames: parsed.channelNames,
    planes: parsed.planes,
    edges,
  };
  sessionStore.set(sessionId, capture);
  return { capture, sessionJson: parsed.sessionJson };
}

export function renameSyntheticChannel(
  sessionId: string,
  channel: number,
  name: string
): void {
  const cap = sessionStore.get(sessionId);
  if (!cap) return;
  if (channel >= 0 && channel < cap.channelNames.length) {
    cap.channelNames[channel] = name;
  }
}

