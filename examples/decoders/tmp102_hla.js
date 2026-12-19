// Example Bus Badger Tier-2 High-Level Analyzer (HLA)
// Decodes TMP102 temperature readings stacked on top of the native Rust `i2c` decoder.
//
// Try it with:
//   bus-badger-cli capture -o demo.sr
//   bus-badger-cli decode demo.sr --script examples/decoders/tmp102_hla.js --input-channel scl=5 --input-channel sda=6

const meta = {
  id: "tmp102-hla",
  name: "TMP102 Temperature Sensor HLA",
  description: "Decodes 12-bit Celsius temperature readings from I2C traffic at address 0x48",
  kind: "hla",
  input_decoder: "i2c",
  options: [
    { id: "address", name: "7-bit I2C Address", default: 0x48 }
  ]
};

function decode(ctx) {
  const targetAddr = ctx.options.address ?? 0x48;
  let inTargetRead = false;
  let dataBytes = [];

  for (const frame of ctx.frames) {
    if (frame.frame_type === "address") {
      inTargetRead = (frame.fields.address === targetAddr && frame.fields.rw === "read");
      dataBytes = [];
    } else if (frame.frame_type === "data" && inTargetRead) {
      dataBytes.push(frame);
      if (dataBytes.length === 2) {
        const msb = dataBytes[0].fields.value;
        const lsb = dataBytes[1].fields.value;
        let raw12 = ((msb << 8) | lsb) >> 4;
        if (raw12 & 0x800) {
          raw12 -= 4096; // sign-extend 12-bit two's complement
        }
        const celsius = raw12 * 0.0625;
        ctx.emit({
          start: dataBytes[0].start_sample,
          end: dataBytes[1].end_sample,
          type: "temperature",
          label: `${celsius.toFixed(2)} °C`,
          fields: {
            address: `0x${targetAddr.toString(16).toUpperCase()}`,
            raw_hex: `0x${msb.toString(16).padStart(2, "0")}${lsb.toString(16).padStart(2, "0")}`,
            celsius
          }
        });
        dataBytes = [];
      }
    } else if (frame.frame_type === "stop") {
      inTargetRead = false;
      dataBytes = [];
    }
  }
}
