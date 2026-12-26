import type { DecodedFrame, RadixFormat } from "../../types/studio";

const SPI_RADIX_FRAME_TYPES = new Set(["mosi_word", "miso_word", "mosi", "miso", "transfer"]);

/** The text on a decoded frame, with its value in the chosen number format. */
export function formatFrameByRadix(frame: DecodedFrame, radix: RadixFormat): string {
  const protoUpper = frame.protocol.toUpperCase();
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
    if (typeof frame.fields.ack === "boolean") {
      return `${formatted} ${frame.fields.ack ? "ACK" : "NACK"}`;
    }
    return formatted;
  }
  return frame.label;
}
