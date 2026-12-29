import type { CaptureTab, DecodedFrame, ScriptDiagnostic } from "../types/studio";

export interface JsTemplateDef {
  id: string;
  name: string;
  fileName: string;
  kind: "js_hla" | "js_protocol";
  inputDecoder?: "i2c" | "spi" | "uart";
  source: string;
}

export const TMP102_HLA_SOURCE = `export const meta = {
  id: "tmp102-hla",
  name: "TMP102 Temp HLA",
  kind: "hla",
  input_decoder: "i2c"
};

export function decode(ctx) {
  let reading = false;
  let txStart = 0;
  let bytes = [];

  // A third byte may carry PEC. Wait for the read to end before publishing.
  function finishRead() {
    if (!reading || bytes.length !== 2) return;
    reading = false;
    const raw = ((bytes[0].fields.value << 8) | bytes[1].fields.value) >> 4;
    const tempC = raw * 0.0625;
    ctx.log(\`@\${txStart}  TMP102: \${tempC.toFixed(1)} °C (raw 0x\${raw.toString(16).toUpperCase()})\`);
    ctx.emit({
      start: txStart,
      end: bytes[1].end_sample,
      type: "temperature",
      label: \`TMP102: \${tempC.toFixed(1)} °C\`,
      severity: "info",
      fields: { celsius: tempC, raw_hex: "0x" + raw.toString(16).toUpperCase() }
    });
  }

  for (const f of ctx.frames) {
    if (["start", "repeated_start", "stop", "address"].includes(f.frame_type)) {
      finishRead();
      reading = false;
    }
    if (f.frame_type === "address") {
      reading = !f.fields.ten_bit && f.fields.address === 0x48 &&
        f.fields.rw === "read" && f.fields.ack === true;
      txStart = f.start_sample;
      bytes = [];
      if (f.fields.ack === false && !f.fields.special) {
        ctx.log(\`@\${f.start_sample}  WARN: NACK on addr 0x\${f.fields.address.toString(16).toUpperCase()}\`);
      }
    } else if (f.frame_type === "incomplete_byte" || f.fields.pec_ok === false) {
      reading = false;
    } else if (reading && f.frame_type === "data" && f.fields.pec_ok !== true) {
      if (bytes.length === 0 && f.fields.ack === false) reading = false;
      else if (bytes.length < 2) bytes.push(f);
    }
  }
  finishRead();
}`;

export const W25Q_FLASH_HLA_SOURCE = `export const meta = {
  id: "w25q-flash-hla",
  name: "W25Q Flash HLA",
  kind: "hla",
  input_decoder: "spi"
};

export function decode(ctx) {
  for (const f of ctx.frames) {
    if (f.frame_type !== "transaction" || f.fields.continuation || f.fields.alignment_unknown) continue;
    const mosi = f.fields.mosi_words || [];
    const miso = f.fields.miso_words || [];
    if (mosi[0] === 0x9f && miso.length >= 4) {
      const winbond = miso[1] === 0xef;
      const jedec = miso.slice(1, 4).map(b => b.toString(16).toUpperCase().padStart(2, "0")).join(" ");
      ctx.log(\`@\${f.start_sample}  JEDEC ID: 0x\${jedec.replace(/ /g, "")}\`);
      ctx.emit({
        start: f.start_sample,
        end: f.end_sample,
        type: "jedec_id",
        label: \`\${winbond ? "W25Q Flash" : "SPI Flash"}: JEDEC 0x\${jedec.replace(/ /g, "")}\`,
        severity: "info",
        fields: { cmd: "0x9F", manufacturer: winbond ? "Winbond (0xEF)" : "0x" + jedec.slice(0, 2), jedec }
      });
    }
  }
}`;

export const RAW_GLITCH_DECODER_SOURCE = `export const meta = {
  id: "glitch-detector",
  name: "Pulse Glitch Detector",
  kind: "protocol",
  channels: [{ id: "sig", name: "Signal", required: true }],
  options: [{ id: "max_us", name: "Max Glitch (µs)", default: 2.0 }]
};

export function decode(ctx) {
  const edges = ctx.edges("sig");
  const maxUs = Number(ctx.options.max_us ?? 2.0);
  for (let i = 0; i + 1 < edges.length; i++) {
    const dtSamples = edges[i + 1].sample - edges[i].sample;
    const widthUs = (dtSamples / ctx.sampleRate) * 1e6;
    if (widthUs > 0 && widthUs <= maxUs) {
      ctx.log(\`@\${edges[i].sample}  GLITCH \${widthUs.toFixed(2)} µs (\${dtSamples} Sa)\`);
      ctx.emit({
        start: edges[i].sample,
        end: edges[i + 1].sample,
        type: "glitch",
        label: \`\${widthUs.toFixed(1)} µs glitch\`,
        severity: "error",
        fields: { width_us: widthUs, samples: dtSamples, level: edges[i].level }
      });
    }
  }
}`;

export const UART_LINES_HLA_SOURCE = `export const meta = {
  id: "uart-lines-hla",
  name: "UART Text Lines HLA",
  kind: "hla",
  input_decoder: "uart"
};

export function decode(ctx) {
  let buf = "";
  let lineStart = -1;
  let lineEnd = 0;
  for (const f of ctx.frames) {
    if (f.frame_type !== "data") continue;
    const byte = f.fields.value;
    if (lineStart < 0) lineStart = f.start_sample;
    lineEnd = f.end_sample;
    if (byte === 0x0a) {
      const text = buf.replace(/\\r$/, "");
      ctx.log(\`@\${lineStart}  UART: "\${text}"\`);
      ctx.emit({
        start: lineStart,
        end: lineEnd,
        type: "text_line",
        label: text,
        severity: "info",
        fields: { text, length: text.length }
      });
      buf = "";
      lineStart = -1;
    } else if (byte >= 0x20 && byte <= 0x7e) {
      buf += String.fromCharCode(byte);
    }
  }
}`;

export const JS_TEMPLATES: JsTemplateDef[] = [
  {
    id: "tmp102-hla",
    name: "TMP102 I2C HLA",
    fileName: "tmp102_hla.js",
    kind: "js_hla",
    inputDecoder: "i2c",
    source: TMP102_HLA_SOURCE,
  },
  {
    id: "w25q-flash-hla",
    name: "W25Q SPI Flash HLA",
    fileName: "w25q_flash_hla.js",
    kind: "js_hla",
    inputDecoder: "spi",
    source: W25Q_FLASH_HLA_SOURCE,
  },
  {
    id: "uart-lines-hla",
    name: "UART Text Lines HLA",
    fileName: "uart_lines_hla.js",
    kind: "js_hla",
    inputDecoder: "uart",
    source: UART_LINES_HLA_SOURCE,
  },
  {
    id: "glitch-detector",
    name: "Raw Edge Glitch Decoder",
    fileName: "glitch_detector.js",
    kind: "js_protocol",
    source: RAW_GLITCH_DECODER_SOURCE,
  },
];

export function buildLlmDecoderPrompt(params: {
  tab: CaptureTab;
  source: string;
  upstreamFrames: DecodedFrame[];
  logs: string[];
  diagnostic: ScriptDiagnostic | null;
  scope: "cursor_ab" | "full" | "api_only";
}): string {
  const { tab, source, upstreamFrames, logs, diagnostic, scope } = params;
  const apiContract = `## Bus Badger JS Decoder / HLA API Contract
- Export \`meta\`: \`{ id, name, kind: "protocol" | "hla", input_decoder?: "i2c"|"spi"|"uart", channels?: [{id, name, required}], options?: [{id, name, default}] }\`
- Export \`decode(ctx)\`:
  - \`ctx.sampleRate\`: number (Hz), \`ctx.sampleCount\`: number, \`ctx.options\`: object
  - \`ctx.edges(ch, start?, end?, maxEdges?)\`: \`[{ sample, level }]\`
  - \`ctx.sampleAt(ch, sampleIndex)\`: \`0 | 1\`
  - \`ctx.frames\`: upstream decoded frames (for HLAs), each \`{ start_sample, end_sample, frame_type, label, fields, row, severity }\`
  - \`ctx.emit({ start, end, type, label, fields?, row?, severity?: "normal"|"info"|"warning"|"error" })\`
  - \`ctx.log(message)\` (prefix with \`@<sample>\` for clickable waveform jump links)`;

  if (scope === "api_only") return apiContract;

  const lo = Math.min(tab.cursorA.sample, tab.cursorB.sample);
  const hi = Math.max(tab.cursorA.sample, tab.cursorB.sample);
  const filteredUpstream =
    scope === "cursor_ab"
      ? upstreamFrames.filter((f) => f.endSample >= lo && f.startSample <= hi)
      : upstreamFrames.slice(0, 32);

  const sampleJson = JSON.stringify(
    filteredUpstream.slice(0, 24).map((f) => ({
      start_sample: f.startSample,
      end_sample: f.endSample,
      frame_type: f.frameType,
      label: f.label,
      fields: f.fields,
    })),
    null,
    2
  );

  const errBlock = diagnostic
    ? `\n## Latest Script Error\nKind: ${diagnostic.kind}${diagnostic.line ? ` (Line ${diagnostic.line}${diagnostic.column ? `:${diagnostic.column}` : ""})` : ""}\nMessage: ${diagnostic.message}\n`
    : "";

  const logBlock = logs.length > 0 ? `\n## Console Output\n${logs.slice(0, 12).join("\n")}\n` : "";

  return `${apiContract}

## Active Capture Context
- Tab: ${tab.title} (${tab.recordedSampleRate} Hz, ${tab.recordedSampleCount} samples, ${tab.channels.length} channels)
- Scope: ${scope === "cursor_ab" ? `Cursor A–B [${lo}..${hi}]` : "Full Capture"}
- Channels: ${tab.channels.map((c) => `D${c.index}=${c.name}`).join(", ")}
${errBlock}${logBlock}
## Sample Upstream Frames (${filteredUpstream.length} matched)
\`\`\`json
${sampleJson}
\`\`\`

## Current Script
\`\`\`javascript
${source}
\`\`\`

Please update or fix the Bus Badger JS decoder above and return the complete runnable script.`;
}
