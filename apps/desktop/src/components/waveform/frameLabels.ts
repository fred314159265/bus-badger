import type { DecodedFrame, RadixFormat } from "../../types/studio";
import { formatCanPayloadBytes } from "../../utils/canTrace";

const SPI_RADIX_FRAME_TYPES = new Set(["mosi_word", "miso_word", "mosi", "miso", "transfer"]);

/** The text on a decoded frame, with its value in the chosen number format. */
export function formatFrameByRadix(frame: DecodedFrame, radix: RadixFormat): string {
  const protoUpper = frame.protocol.toUpperCase();
  if (protoUpper === "CAN" || protoUpper === "CAN FD") {
    if (radix === "hex") return frame.label;
    const rawData = frame.fields.data;
    if (!Array.isArray(rawData) || rawData.length === 0) return frame.label;
    const bytes = rawData.filter((v): v is number => typeof v === "number" && Number.isFinite(v));
    if (bytes.length === 0) return frame.label;
    const formatted = formatCanPayloadBytes(bytes, radix);
    const dataHex = typeof frame.fields.data_hex === "string" ? frame.fields.data_hex : "";
    // Only substitute the payload, even when the byte sequence occurs in the ID.
    return dataHex ? frame.label.replace(`] ${dataHex}`, () => `] ${formatted}`) : frame.label;
  }
  if (protoUpper === "SWD" && frame.frameType === "data" && typeof frame.fields.value === "number") {
    const uval = frame.fields.value >>> 0;
    const suffix =
      frame.fields.ignored === true
        ? " (ignored)"
        : frame.fields.parity_ok === false
          ? " (PARITY ERR)"
          : "";
    if (radix === "dec") return `${uval}${suffix}`;
    if (radix === "bin") return `${uval.toString(2).padStart(32, "0")}${suffix}`;
    return `0x${uval.toString(16).toUpperCase().padStart(8, "0")}${suffix}`;
  }
  if (
    protoUpper === "I2S" &&
    (frame.frameType === "left" || frame.frameType === "right") &&
    typeof frame.fields.value === "number"
  ) {
    const tag = frame.frameType === "left" ? "L" : "R";
    const bits = typeof frame.fields.bits === "number" ? frame.fields.bits : 16;
    if (radix === "dec") {
      const signed =
        typeof frame.fields.signed === "number" ? frame.fields.signed : frame.fields.value;
      return `${tag}: ${signed}`;
    }
    if (radix === "bin") {
      return bits > 32
        ? `${tag}: ${frame.fields.value.toString(2)}`
        : `${tag}: ${(frame.fields.value >>> 0).toString(2).padStart(Math.max(1, bits), "0")}`;
    }
    // Preserve exact 64-bit Rust hex formatting when bits > 32 (avoid IEEE-754 precision loss).
    if (bits > 32) return frame.label;
    const digits = Math.max(1, Math.ceil(bits / 4));
    return `${tag}: 0x${(frame.fields.value >>> 0).toString(16).toUpperCase().padStart(digits, "0")}`;
  }

  const isSpi = SPI_RADIX_FRAME_TYPES.has(frame.frameType) || protoUpper === "SPI";
  if (frame.frameType === "transfer" && protoUpper === "SPI") {
    const values = spiValues(frame, radix);
    if (values.length) return values.map(({ wire, value }) => wire + " " + value).join("  ");
  }
  const rawVal =
    frame.fields.value ??
    (frame.frameType.includes("mosi") ? frame.fields.mosi : undefined) ??
    (frame.frameType.includes("miso") ? frame.fields.miso : undefined) ??
    frame.fields.mosi ??
    frame.fields.miso;
  const val = typeof rawVal === "number" ? rawVal : undefined;
  if (
    val !== undefined &&
    (frame.frameType === "data" || frame.frameType === "byte" || isSpi)
  ) {
    const spiBits = isSpi
      ? typeof frame.fields.word_size === "number"
        ? frame.fields.word_size
        : typeof frame.fields.bits === "number"
          ? frame.fields.bits
          : 8
      : 8;
    const hexDigits = Math.max(1, Math.ceil(spiBits / 4));
    let formatted: string;
    if (radix === "ascii") {
      if (val >= 0x20 && val <= 0x7e) formatted = `'${String.fromCharCode(val)}'`;
      else if (val === 0x0d) formatted = "\\r";
      else if (val === 0x0a) formatted = "\\n";
      else formatted = `0x${(val >>> 0).toString(16).toUpperCase().padStart(hexDigits, "0")}`;
    } else if (radix === "dec") {
      formatted = String(val);
    } else if (radix === "bin") {
      formatted = (val >>> 0).toString(2).padStart(Math.max(1, spiBits), "0");
    } else {
      formatted = `0x${(val >>> 0).toString(16).toUpperCase().padStart(hexDigits, "0")}`;
    }
    if (typeof frame.fields.rom === "string") {
      return frame.fields.crc_ok === false ? `CRC ERR ${formatted}` : `${formatted} ROM ${frame.fields.rom}`;
    }
    if (typeof frame.fields.ack === "boolean") {
      const pec = typeof frame.fields.pec_ok === "boolean" ? (frame.fields.pec_ok ? "PEC " : "!PEC ") : "";
      return `${pec}${formatted} ${frame.fields.ack ? "ACK" : "NACK"}`;
    }
    return formatted;
  }
  return frame.label;
}

/** Never turn a CAN identifier into a misleading prefix such as "0" or "0x0…". */
export function fitCanSummary(
  label: string,
  fits: (text: string) => boolean
): string {
  if (fits(label)) return label;
  const id = label.match(/^0x[0-9A-F]+X?(?=\s|$)/i)?.[0];
  if (!id) {
    const first = label.split(" ", 1)[0];
    return fits(first) ? first : "";
  }
  const compact = id.replace(/^0x0*(?=[0-9A-F])/i, "");
  const headerEnd = label.indexOf("]");
  if (headerEnd !== -1) {
    const header = label.slice(0, headerEnd + 1);
    if (fits(header)) {
      // A wide summary can still show useful payload. Cut at a byte boundary.
      let lo = header.length;
      let hi = label.length;
      while (lo < hi) {
        const mid = Math.ceil((lo + hi) / 2);
        if (fits(label.slice(0, mid) + "…")) lo = mid;
        else hi = mid - 1;
      }
      const end = label.lastIndexOf(" ", lo);
      return end > header.length ? label.slice(0, end) + "…" : header;
    }
    const shortHeader = compact + header.slice(id.length);
    // Prefer an explicit hex ID over shortening it just to add a length.
    if (/ (FD|RTR)\b/.test(header) && fits(shortHeader)) return shortHeader;
  }
  const flags = label.slice(id.length).match(/^ (FD|RTR)\b/)?.[0] ?? "";
  return [id + flags, id, compact + flags, compact].find(fits) ?? "";
}

function spiValues(frame: DecodedFrame, radix: RadixFormat) {
  return ["mosi", "miso"].flatMap(key => {
    const value = frame.fields[key];
    if (typeof value !== "number") return [];
    const word = { ...frame, frameType: key, fields: { value, word_size: frame.fields.word_size } };
    return [{ wire: key.toUpperCase(), value: formatFrameByRadix(word, radix) }];
  });
}

/** Keep both directions in wire order. Never truncate a numeric word or show just a wire name. */
export function fitSpiLabel(
  frame: DecodedFrame, radix: RadixFormat, fits: (s: string) => boolean, canStack: boolean
): string[] {
  const f = frame.fields;
  if (frame.frameType === "transfer") {
    const words = spiValues(frame, radix);
    if (words.length) {
      const labelled = words.map(({ wire, value }) => wire + " " + value).join("  ");
      const values = words.map(w => w.value);
      const short = values.map(v => v.replace(/^0x/, ""));
      const single = [labelled, values.join("/"), short.join("/")].find(fits);
      if (single) return [single];
      return canStack && short.every(fits) ? short : [];
    }
  }
  const candidates = [frame.label];
  if (frame.frameType === "transaction" && typeof f.transaction === "number") {
    const id = "#" + f.transaction;
    const words = Array.isArray(f.mosi_words) ? f.mosi_words : f.miso_words;
    if (Array.isArray(words)) candidates.push(id + " · " + words.length + "w");
    candidates.push("CS" + id, id);
  } else if (typeof f.bits === "number" && typeof f.word_size === "number") {
    candidates.push(f.bits + "/" + f.word_size + "b", f.bits + "b");
  }
  const label = candidates.find(fits);
  return label ? [label] : [];
}
