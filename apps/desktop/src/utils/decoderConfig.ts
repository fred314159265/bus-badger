import type { AnalyzerInstance, ChannelConfig } from "../types/studio";

export type NativeDecoderId = "i2c" | "uart" | "spi" | "can" | "onewire" | "i2s" | "swd";

export interface DecoderChannelSlot {
  id: string;
  label: string;
  required: boolean;
  nameHint: RegExp;
}

export interface DecoderOptionChoice {
  label: string;
  value: string | number | boolean;
}

export interface DecoderOptionField {
  id: string;
  label: string;
  kind: "select" | "number" | "boolean";
  defaultValue: string | number | boolean;
  choices?: DecoderOptionChoice[];
  min?: number;
  max?: number;
  step?: number;
}

export interface NativeDecoderSchema {
  id: NativeDecoderId;
  label: string;
  channels: DecoderChannelSlot[];
  options: DecoderOptionField[];
  swappablePair?: [string, string];
}

const traceOptions: DecoderOptionField[] = [
  { id: "detail", label: "Detail", kind: "select", defaultValue: "summary",
    choices: [{ label: "Summary", value: "summary" }, { label: "Wire bits", value: "bits" }] },
  { id: "trace_start_sample", label: "Bits from sample", kind: "number", defaultValue: 0, min: 0, step: 1 },
];
const clockOptions: DecoderOptionField[] = [
  ...traceOptions,
  { id: "min_setup_ns", label: "Min setup (ns)", kind: "number", defaultValue: 0, min: 0, step: 1 },
  { id: "min_hold_ns", label: "Min hold (ns)", kind: "number", defaultValue: 0, min: 0, step: 1 },
  { id: "min_high_ns", label: "Min high (ns)", kind: "number", defaultValue: 0, min: 0, step: 1 },
  { id: "min_low_ns", label: "Min low (ns)", kind: "number", defaultValue: 0, min: 0, step: 1 },
  { id: "max_low_ns", label: "Max clock low (ns)", kind: "number", defaultValue: 0, min: 0, step: 1 },
];

export const NATIVE_DECODER_SCHEMAS: Record<NativeDecoderId, NativeDecoderSchema> = {
  i2c: {
    id: "i2c",
    label: "I2C",
    channels: [
      { id: "scl", label: "SCL (Clock)", required: true, nameHint: /(?:^|[\s_\-.])scl(?:$|[\s_\-.0-9])|i2c.*clk/i },
      { id: "sda", label: "SDA (Data)", required: true, nameHint: /(?:^|[\s_\-.])sda(?:$|[\s_\-.0-9])|i2c.*dat/i },
    ],
    options: [
      ...clockOptions,
      { id: "transactions", label: "Transaction row", kind: "boolean", defaultValue: false },
      { id: "pec", label: "SMBus PEC", kind: "boolean", defaultValue: false },
      {
        id: "glitch_filter_ns",
        label: "Glitch Filter (ns)",
        kind: "number",
        defaultValue: 0,
        min: 0,
        max: 1000,
        step: 10,
        choices: [
          { label: "Off (0 ns)", value: 0 },
          { label: "20 ns", value: 20 },
          { label: "50 ns (I2C spec)", value: 50 },
          { label: "100 ns", value: 100 },
        ],
      },
    ],
    swappablePair: ["scl", "sda"],
  },
  uart: {
    id: "uart",
    label: "UART",
    channels: [
      { id: "rx", label: "RX / Data", required: true, nameHint: /(?:^|[\s_\-.]|(?:us?art|serial)\d*)rxd?(?:us?art|serial)?(?:$|[\s_\-.0-9])/i },
      { id: "tx", label: "TX (optional)", required: false, nameHint: /(?:^|[\s_\-.]|(?:us?art|serial)\d*)txd?(?:us?art|serial)?(?:$|[\s_\-.0-9])/i },
    ],
    swappablePair: ["rx", "tx"],
    options: [
      { id: "auto_baud", label: "Auto baud", kind: "boolean", defaultValue: false },
      { id: "detail", label: "Detail", kind: "select", defaultValue: "summary", choices: [
        { label: "Summary", value: "summary" },
        { label: "Bits & timing", value: "bits" },
      ] },
      {
        id: "baud",
        label: "Baud Rate",
        kind: "number",
        defaultValue: 115200,
        min: 300,
        max: 12_000_000,
        step: 100,
        choices: [
          { label: "9600", value: 9600 },
          { label: "19200", value: 19200 },
          { label: "38400", value: 38400 },
          { label: "57600", value: 57600 },
          { label: "115200", value: 115200 },
          { label: "230400", value: 230400 },
          { label: "460800", value: 460800 },
          { label: "921600", value: 921600 },
          { label: "1000000", value: 1_000_000 },
        ],
      },
      {
        id: "data_bits",
        label: "Data Bits",
        kind: "select",
        defaultValue: 8,
        choices: [
          { label: "5", value: 5 },
          { label: "6", value: 6 },
          { label: "7", value: 7 },
          { label: "8", value: 8 },
          { label: "9", value: 9 },
        ],
      },
      {
        id: "parity",
        label: "Parity",
        kind: "select",
        defaultValue: "none",
        choices: [
          { label: "None", value: "none" },
          { label: "Even", value: "even" },
          { label: "Odd", value: "odd" },
          { label: "Mark (1)", value: "mark" },
          { label: "Space (0)", value: "space" },
          { label: "Ignore", value: "ignore" },
        ],
      },
      {
        id: "stop_bits",
        label: "Stop Bits",
        kind: "select",
        defaultValue: 1,
        choices: [
          { label: "0.5", value: 0.5 },
          { label: "1", value: 1 },
          { label: "1.5", value: 1.5 },
          { label: "2", value: 2 },
        ],
      },
      {
        id: "bit_order",
        label: "Bit Order",
        kind: "select",
        defaultValue: "lsb",
        choices: [
          { label: "LSB first", value: "lsb" },
          { label: "MSB first", value: "msb" },
        ],
      },
      {
        id: "invert",
        label: "Invert RX",
        kind: "boolean",
        defaultValue: false,
      },
      { id: "invert_tx", label: "Invert TX", kind: "boolean", defaultValue: false },
      { id: "sample_point", label: "Sample point (%)", kind: "number", min: 10, max: 90, step: 1, defaultValue: 50 },
    ],
  },
  spi: {
    id: "spi",
    label: "SPI",
    channels: [
      { id: "clk", label: "CLK (Clock)", required: true, nameHint: /spi.*clk|(?:^|[\s_\-.])(sck|clk)(?:$|[\s_\-.0-9])/i },
      { id: "mosi", label: "MOSI", required: false, nameHint: /mosi|sdo|copi/i },
      { id: "miso", label: "MISO", required: false, nameHint: /miso|sdi|cipo/i },
      { id: "cs", label: "CS (Chip Select)", required: false, nameHint: /(?:^|[\s_\-.])(cs|ss|nsel)(?:$|[\s_\-.0-9])|cs_?n/i },
    ],
    options: [
      ...clockOptions,
      {
        id: "cpol",
        label: "CPOL",
        kind: "select",
        defaultValue: 0,
        choices: [
          { label: "0 (Idle Low)", value: 0 },
          { label: "1 (Idle High)", value: 1 },
        ],
      },
      {
        id: "cpha",
        label: "CPHA",
        kind: "select",
        defaultValue: 0,
        choices: [
          { label: "0 (Leading Edge)", value: 0 },
          { label: "1 (Trailing Edge)", value: 1 },
        ],
      },
      {
        id: "word_size",
        label: "Word Size (bits)",
        kind: "number", min: 4, max: 32, step: 1,
        defaultValue: 8,
      },
      {
        id: "bit_order",
        label: "Bit Order",
        kind: "select",
        defaultValue: "msb",
        choices: [
          { label: "MSB first", value: "msb" },
          { label: "LSB first", value: "lsb" },
        ],
      },
      {
        id: "cs_active_low",
        label: "CS Active Low",
        kind: "boolean",
        defaultValue: true,
      },
    ],
  },
  can: {
    id: "can",
    label: "CAN / CAN FD",
    channels: [
      { id: "rx", label: "CAN RX", required: true, nameHint: /can|(?:^|[\s_\-.])rx(?:$|[\s_\-.0-9])/i },
    ],
    options: [
      {
        id: "bitrate",
        label: "Bitrate (bps)",
        kind: "number",
        defaultValue: 500_000,
        min: 10_000,
        max: 2_000_000,
        step: 1000,
        choices: [
          { label: "125 kbps", value: 125_000 },
          { label: "250 kbps", value: 250_000 },
          { label: "500 kbps", value: 500_000 },
          { label: "1 Mbps", value: 1_000_000 },
        ],
      },
      {
        id: "sample_point",
        label: "Sample Point (%)",
        kind: "number",
        min: 10,
        max: 95,
        step: 0.1,
        defaultValue: 75.0,
        choices: [
          { label: "62.5%", value: 62.5 },
          { label: "75.0%", value: 75.0 },
          { label: "80.0%", value: 80.0 },
          { label: "87.5%", value: 87.5 },
        ],
      },
      {
        id: "data_bitrate",
        label: "FD Data Bitrate (bps)",
        kind: "number",
        defaultValue: 2_000_000,
        min: 10_000,
        max: 20_000_000,
        step: 1000,
        choices: [
          { label: "500 kbps", value: 500_000 },
          { label: "1 Mbps", value: 1_000_000 },
          { label: "2 Mbps", value: 2_000_000 },
          { label: "4 Mbps", value: 4_000_000 },
          { label: "5 Mbps", value: 5_000_000 },
          { label: "8 Mbps", value: 8_000_000 },
        ],
      },
      {
        id: "data_sample_point",
        label: "FD Data Sample Point (%)",
        kind: "number",
        min: 10,
        max: 95,
        step: 0.1,
        defaultValue: 75.0,
        choices: [
          { label: "62.5%", value: 62.5 },
          { label: "70.0%", value: 70.0 },
          { label: "75.0%", value: 75.0 },
          { label: "80.0%", value: 80.0 },
          { label: "87.5%", value: 87.5 },
        ],
      },
      {
        id: "invert",
        label: "Invert Polarity",
        kind: "boolean",
        defaultValue: false,
      },
      {
        id: "detail",
        label: "Trace Detail",
        kind: "select",
        defaultValue: "summary",
        choices: [
          { label: "Summary (Fast)", value: "summary" },
          { label: "Fields", value: "fields" },
          { label: "Fields + Bits", value: "bits" },
        ],
      },
      {
        id: "fd_variant",
        label: "FD Variant",
        kind: "select",
        defaultValue: "iso",
        choices: [
          { label: "ISO 11898-1", value: "iso" },
          { label: "Non-ISO (Bosch)", value: "non_iso" },
        ],
      },
      {
        id: "recovery",
        label: "Error Recovery",
        kind: "select",
        defaultValue: "strict",
        choices: [
          { label: "Strict", value: "strict" },
          { label: "Adaptive Retry", value: "adaptive" },
        ],
      },
    ],
  },
  onewire: {
    id: "onewire",
    label: "1-Wire",
    channels: [
      { id: "owr", label: "DQ (Data)", required: true, nameHint: /1w|ow|onewire|(?:^|[\s_\-.])dq(?:$|[\s_\-.0-9])/i },
    ],
    options: [
      {
        id: "speed",
        label: "Bus Speed",
        kind: "select",
        defaultValue: "auto",
        choices: [
          { label: "Standard", value: "standard" },
          { label: "Start in overdrive", value: "overdrive" },
          { label: "Auto (follow commands)", value: "auto" },
        ],
      },
      ...traceOptions,
    ],
  },
  i2s: {
    id: "i2s",
    label: "I2S",
    channels: [
      { id: "sck", label: "SCK / BCLK (Clock)", required: true, nameHint: /i2s.*(sck|bclk|clk)|(?:^|[\s_\-.])(bclk|sck)(?:$|[\s_\-.0-9])/i },
      { id: "ws", label: "WS / LRCLK (Word Select)", required: true, nameHint: /(?:^|[\s_\-.])(ws|lrclk|wclk|fs)(?:$|[\s_\-.0-9])/i },
      { id: "sd", label: "SD (Serial Data)", required: true, nameHint: /i2s.*(sd|dat)|(?:^|[\s_\-.])(sd|sdin|sdout|din|dout)(?:$|[\s_\-.0-9])/i },
    ],
    options: [
      {
        id: "format",
        label: "Format",
        kind: "select",
        defaultValue: "i2s",
        choices: [
          { label: "Philips I2S", value: "i2s" },
          { label: "Left-Justified", value: "left_justified" },
          { label: "Right-Justified", value: "right_justified" },
        ],
      },
      {
        id: "word_size",
        label: "Word Size",
        kind: "number",
        defaultValue: 0,
        min: 0,
        max: 64,
        step: 1,
        choices: [
          { label: "Auto (Full Slot)", value: 0 },
          { label: "8-bit", value: 8 },
          { label: "16-bit", value: 16 },
          { label: "20-bit", value: 20 },
          { label: "24-bit", value: 24 },
          { label: "32-bit", value: 32 },
        ],
      },
      {
        id: "bit_order",
        label: "Bit Order",
        kind: "select",
        defaultValue: "msb",
        choices: [
          { label: "MSB first", value: "msb" },
          { label: "LSB first", value: "lsb" },
        ],
      },
      {
        id: "ws_left",
        label: "WS Level For Left",
        kind: "select",
        defaultValue: "low",
        choices: [
          { label: "Low (0 = Left)", value: "low" },
          { label: "High (1 = Left)", value: "high" },
        ],
      },
      {
        id: "sample_edge",
        label: "Sample Edge",
        kind: "select",
        defaultValue: "rising",
        choices: [
          { label: "Rising Edge", value: "rising" },
          { label: "Falling Edge", value: "falling" },
        ],
      },
    ],
  },
  swd: {
    id: "swd",
    label: "SWD",
    channels: [
      { id: "swclk", label: "SWCLK (Clock)", required: true, nameHint: /swclk|swd.*clk|(?:^|[\s_\-.])tck(?:$|[\s_\-.0-9])/i },
      { id: "swdio", label: "SWDIO (Data)", required: true, nameHint: /swdio|swd.*(io|dat)|(?:^|[\s_\-.])tms(?:$|[\s_\-.0-9])/i },
    ],
    options: [
      {
        id: "turnaround",
        label: "Turnaround",
        kind: "select",
        defaultValue: 1,
        choices: [
          { label: "1 cycle", value: 1 },
          { label: "2 cycles", value: 2 },
          { label: "3 cycles", value: 3 },
          { label: "4 cycles", value: 4 },
        ],
      },
      {
        id: "overrun_detection",
        label: "Overrun Detection",
        kind: "select",
        defaultValue: "auto",
        choices: [
          { label: "Auto (CTRL/STAT)", value: "auto" },
          { label: "Always On", value: "on" },
          { label: "Always Off", value: "off" },
        ],
      },
      {
        id: "strict_start",
        label: "Strict Start",
        kind: "boolean",
        defaultValue: false,
      },
      { id: "no_reply_data", label: "Data after no reply", kind: "boolean", defaultValue: false },
      { id: "target_sample", label: "Target sample", kind: "select", defaultValue: "falling",
        choices: [{label:"Falling edge",value:"falling"},{label:"Before next rise",value:"before_rise"}] },
      ...traceOptions,
    ],
    swappablePair: ["swclk", "swdio"],
  },
};

export function getNativeRowLabels(decoderId: string, baseName: string): string[] {
  if (decoderId === "spi") return [`${baseName} MOSI/MISO`, `${baseName} Transactions`];
  if (decoderId === "i2s") return [`${baseName} Left`, `${baseName} Right`];
  if (decoderId === "swd") return [`${baseName} Phases`, `${baseName} Transactions`];
  return [baseName];
}

export function getNativeDecoderSchema(decoderId: string): NativeDecoderSchema | null {
  if (decoderId in NATIVE_DECODER_SCHEMAS) {
    return NATIVE_DECODER_SCHEMAS[decoderId as NativeDecoderId];
  }
  return null;
}

// A channel can carry an RX/TX token without being a UART data wire.
const otherBusOrControl = /(?:^|[\s_.-])(?:can(?:fd)?|eth(?:ernet)?|spi|i2c|clk|clock|sck|ck|en|enable|rts|cts|dtr|dsr|reset)\d*(?:$|[\s_.#-])/i;
const serialName = /(?:us?art|serial)\d*/i;

function uartChannels(channels: ChannelConfig[]): Record<string, number> {
  const candidates = channels.filter(c => !otherBusOrControl.test(c.name));
  const [rxSlot, txSlot] = NATIVE_DECODER_SCHEMAS.uart.channels;
  const named = (slot: DecoderChannelSlot) => candidates.filter(c => slot.nameHint.test(c.name));
  const receivers = named(rxSlot);
  const transmitters = named(txSlot);
  const port = (c: ChannelConfig) => c.name.match(serialName)?.[0].toLowerCase();
  const rx = receivers.find(port) ?? receivers[0];
  if (rx) {
    const bus = port(rx);
    const tx = transmitters.find(c => c !== rx && port(c) === bus)
      ?? transmitters.find(c => c !== rx && (!bus || !port(c)));
    return tx ? { rx: rx.index, tx: tx.index } : { rx: rx.index };
  }
  // A lone TX uses the required data input. Never infer a second wire from activity.
  const data = transmitters.find(port) ?? transmitters[0] ?? candidates.find(port)
    ?? candidates.find(c => c.edgeCount > 0) ?? candidates[0];
  return data ? { rx: data.index } : {};
}

/**
 * Pick smart default channel assignments when adding a native protocol decoder:
 * 1. Match explicit channel names (`SCL`, `SDA`, `SPI_CLK`, `UART_RX`, ...).
 * 2. Otherwise prefer active channels (`edgeCount > 0`) in ascending index order
 *    (so adding I2C on an archive with only D0/D1 active immediately picks D0 & D1).
 * 3. Fall back to remaining channels clamped to the capture's channel count.
 */
export function pickDefaultDecoderChannels(
  decoderId: NativeDecoderId,
  channels: ChannelConfig[]
): Record<string, number> {
  const schema = NATIVE_DECODER_SCHEMAS[decoderId];
  if (channels.length === 0) return {};
  if (decoderId === "uart") return uartChannels(channels);

  const used = new Set<number>();
  const result: Record<string, number> = {};

  // Pass 1: name-hint matches
  for (const slot of schema.channels) {
    const match = channels.find(
      (c) => !used.has(c.index) && slot.nameHint.test(c.name)
    );
    if (match) {
      result[slot.id] = match.index;
      used.add(match.index);
    }
  }

  // Build fallback pool: active (toggling) channels first, then remaining channels
  const activePool = channels
    .filter((c) => !used.has(c.index) && c.edgeCount > 0)
    .map((c) => c.index);
  const idlePool = channels
    .filter((c) => !used.has(c.index) && c.edgeCount === 0)
    .map((c) => c.index);
  const pool = [...activePool, ...idlePool];

  for (const slot of schema.channels) {
    if (result[slot.id] !== undefined) continue;
    // For SPI, ensure at least MOSI is assigned if neither MOSI nor MISO matched
    const mustAssign =
      slot.required ||
      (decoderId === "spi" &&
        slot.id === "mosi" &&
        result.mosi === undefined &&
        result.miso === undefined);
    if (!mustAssign && activePool.length === 0 && pool.length === 0) continue;
    const next = pool.shift();
    if (next !== undefined) {
      result[slot.id] = next;
      used.add(next);
    } else if (mustAssign) {
      result[slot.id] = channels[0].index;
    }
  }

  return result;
}

export function getDefaultDecoderOptions(decoderId: NativeDecoderId): Record<string, unknown> {
  const schema = NATIVE_DECODER_SCHEMAS[decoderId];
  const opts: Record<string, unknown> = {};
  for (const field of schema.options) {
    opts[field.id] = field.defaultValue;
  }
  return opts;
}

export function formatAnalyzerChannelSummary(
  analyzer: AnalyzerInstance,
  channels: ChannelConfig[]
): string {
  const schema = getNativeDecoderSchema(analyzer.decoderId);
  const entries = schema
    ? schema.channels
        .filter((slot) => analyzer.channels[slot.id] !== undefined)
        .map((slot) => {
          const idx = analyzer.channels[slot.id];
          const ch = channels.find((c) => c.index === idx);
          const chLabel = ch && ch.name !== `D${idx}` ? `D${idx}(${ch.name})` : `D${idx}`;
          return `${slot.id.toUpperCase()}:${chLabel}`;
        })
    : Object.entries(analyzer.channels).map(([k, idx]) => `${k.toUpperCase()}:D${idx}`);
  return entries.join(" · ");
}

export function normalizeNativeOptions(
  decoderId: string,
  options: Record<string, unknown>
): Record<string, unknown> {
  const out = { ...options };
  if (decoderId === "uart" && out.baud === undefined && out.baud_rate !== undefined) {
    out.baud = out.baud_rate;
    delete out.baud_rate;
  }
  return out;
}
