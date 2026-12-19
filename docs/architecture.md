# Bus Badger Architecture

Bus Badger is a modern, cross-platform (macOS + Windows + Linux) open-source logic analyzer suite built around a **Rust core engine**, **Tauri v2 + React desktop UI** (Phase 3), **headless CLI (`bus-badger-cli`)**, and **native MCP server** for LLM-assisted hardware debugging and instant protocol decoder prototyping.

## Design Goals

1. **Daily-Driver Polish & Speed:** Saleae Logic 2–class UI ergonomics backed by an `O(bins)` multi-resolution summary pyramid so 100M+ sample captures zoom and pan smoothly at 60–120 fps without hiding 1-sample glitches.
2. **Blazing Rust Decoders + Instant LLM Decoders:**
   - **Tier 1 (Native Rust):** Zero-GIL, high-throughput decoders (`uart`, `spi`, `i2c`, and more) emitting structured Saleae FrameV2-style `DecodedFrame` records.
   - **Tier 2 (Hot-Reload JS Decoders & HLAs):** Embedded pure-Rust JavaScript runtime (`boa_engine`) executing both raw edge-level protocol decoders and stacked **High-Level Analyzers (HLAs)** in-process with zero external Python/Node installation. An LLM or engineer can inspect raw edges, write a JS decoder, load it via CLI or MCP, and see decoded frames immediately.
   - **Tier 3 (Optional Future Bridge):** Subprocess-isolated `libsigrokdecode` bridge (following the `wavecrux-sigrok-bridge` pattern) for legacy long-tail sigrok Python decoders without license or build coupling.
3. **True Automation First:** One Rust core powers both the interactive GUI and headless automation (`bus-badger-cli` + `bus-badger-cli mcp`), with a planned local IPC bridge so MCP clients can also drive the live GUI viewport and hot-load decoders onto screen.
4. **Seamless Multi-Driver Hardware Layer:** Hardware drivers implement a clean async `LogicDriver` / `LogicDevice` trait with self-describing `DeviceCapabilities` (channels, Buffer vs. Stream presets, rate tables, adjustable `VTH`, trigger specs, RLE), decoupling hardware quirks from the UI, CLI, and MCP layers.

## Workspace Layout

```text
.
├── Cargo.toml
├── docs/
│   ├── research.md             # Ecosystem & DSLogic U2Basic research dossier
│   └── architecture.md         # This document
├── crates/
│   ├── core/                   # CaptureStore, SummaryPyramid, DecodedFrame, TriggerSpec, .sr / .vcd / .csv I/O
│   ├── driver-api/             # LogicDriver & LogicDevice traits, DeviceCapabilities, DriverRegistry
│   ├── drivers/                # Hardware & synthetic drivers (demo now; dslogic nusb in Phase 2; fx2lafw/slogic later)
│   ├── decoders/               # Tier-1 compiled Rust decoders (uart, spi, i2c) + signal analysis stats/edges
│   ├── script-runtime/         # Tier-2 embedded JS hot-reload decoder & HLA engine (boa_engine)
│   ├── mcp/                    # Native JSON-RPC 2.0 MCP stdio server + session manager
│   └── cli/                    # `bus-badger-cli` binary (devices, capture, info, edges, decode, decoders, mcp)
└── app/                        # (Phase 3) Tauri v2 + React + TypeScript + WebGL2/Canvas2D desktop UI
```

## Core Data Model

### `CaptureStore` & `SummaryPyramid` (`bus-badger-core`)
- **Storage:** Planar per-channel bit-packed storage (`Vec<u64>` words per channel, 64 samples/word). Planar storage matches DSLogic's `LA_CROSS_DATA` hardware layout directly (zero transpose overhead on ingest!), uses only `1 bit / sample / channel` (~12.5 MB for 100M samples on 1 channel), and makes single-channel edge scanning `O(words)` using hardware `trailing_zeros()` / XOR word ops (`u64::trailing_zeros`).
- **Summary Pyramid:** Built incrementally in 32x reduction levels (`level 0 = 32 samples/bin`, `level 1 = 1024`, `level 2 = 32768`, ...). Each bin packs:
  - `min_level` (0 or 1),
  - `max_level` (0 or 1),
  - `has_transition` (bool),
  - `edge_count` (saturating `u16`).
  Querying `[start_sample, end_sample)` into `N` screen pixel bins picks the coarsest pyramid level `<= samples_per_bin` and reduces in `O(N)` time, guaranteeing narrow 1-sample glitches are always visible at any zoom level.

### Structured Protocol Frames (`DecodedFrame`)
Every Tier-1 Rust decoder and Tier-2 JS decoder/HLA emits uniform structured frames:
- `start_sample: u64`, `end_sample: u64`
- `frame_type: String` (e.g. `"data"`, `"address"`, `"start"`, `"stop"`, `"error"`, `"transaction"`)
- `label: String` (short waveform bubble text, e.g. `"0x48 W"`, `"'H' (0x48)"`)
- `fields: BTreeMap<String, serde_json::Value>` (typed metadata for Data Table columns, search, and HLA stacking)
- `row: u8` (annotation lane / stacking row)
- `severity: FrameSeverity` (`Normal`, `Info`, `Warning`, `Error`)

## Tier-2 Hot-Reload JS Decoder & HLA API (`bus-badger-script-runtime`)

A Tier-2 script is a plain JavaScript snippet defining `meta` and `decode(ctx)`:

### Raw Edge-Level Protocol Decoder
```js
const meta = {
  id: "my-custom-proto",
  name: "My Custom Protocol",
  kind: "protocol",
  channels: [{ id: "data", name: "Data", required: true }],
  options: [{ id: "min_pulse_us", name: "Min Pulse (us)", default: 5 }]
};

function decode(ctx) {
  // ctx.sampleRate, ctx.sampleCount, ctx.options
  // ctx.edges("data") -> [{ sample, level }, ...]
  // ctx.sampleAt("data", sampleIndex) -> 0 | 1
  // ctx.emit({ start, end, type, label, fields, row, severity })
  const edges = ctx.edges("data");
  for (let i = 0; i + 1 < edges.length; i++) {
    if (edges[i].level === 1 && edges[i + 1].level === 0) {
      const widthUs = ((edges[i + 1].sample - edges[i].sample) / ctx.sampleRate) * 1e6;
      if (widthUs >= (ctx.options.min_pulse_us ?? 5)) {
        ctx.emit({
          start: edges[i].sample,
          end: edges[i + 1].sample,
          type: "pulse",
          label: `${widthUs.toFixed(1)}us`,
          fields: { width_us: widthUs }
        });
      }
    }
  }
}
```

### Stacked High-Level Analyzer (HLA)
```js
const meta = {
  id: "tmp102-hla",
  name: "TMP102 Temp Sensor HLA",
  kind: "hla",
  input_decoder: "i2c",
  options: [{ id: "address", name: "I2C Address", default: 0x48 }]
};

function decode(ctx) {
  // ctx.frames -> array of upstream DecodedFrame objects from `i2c` / `spi` / `uart`
  for (const f of ctx.frames) {
    if (f.frame_type === "data") {
      ctx.emit({
        start: f.start_sample,
        end: f.end_sample,
        type: "register",
        label: `REG 0x${f.fields.value.toString(16).padStart(2, "0")}`,
        fields: { raw: f.fields.value }
      });
    }
  }
}
```

## Roadmap
- **Phase 1 (Current):** Core engine, `.sr`/`.vcd`/`.csv` I/O, `DriverRegistry` + `DemoDriver`, Tier-1 Rust decoders (`uart`, `spi`, `i2c`), Tier-2 JS/HLA hot-reload runtime, `bus-badger-cli`, and headless MCP stdio server.
- **Phase 2:** Clean-room pure-Rust `nusb` driver for DreamSourceLab DSLogic U2Basic (`0x2A0E:0x0029`, `0x0031`, `0x0035`) & DSLogic Plus (DSL v2 control packets, MIT `.bin` FPGA bitstreams, `VTH` DAC scaling, Buffer + Stream + RLE, 16-stage hardware triggers, `dsl_secuCheck()`).
- **Phase 3:** Tauri v2 + React + TypeScript + WebGL2/Canvas2D desktop GUI with Saleae-class dark/light UX, virtualized Protocol Data Table, live JS decoder editor, and MCP live-GUI bridge.
- **Phase 4:** macOS & Windows CI installers, expanded Tier-1 decoders (`can`, `i2s`, `onewire`, `swd`, `ws2812`), additional hardware drivers (`fx2lafw`, `sipeed-slogic`, `rp2040/rp2350`), and optional `libsigrokdecode` subprocess bridge.
