# Bus Badger Architecture

Bus Badger is a modern, cross-platform (macOS + Windows + Linux) open-source logic analyzer suite built around a **Rust core engine**, **Tauri v2 + React desktop UI** (Phase 3), **headless CLI (`bus-badger-cli`)**, and **native MCP server** for LLM-assisted hardware debugging and instant protocol decoder prototyping.

## Design Goals

1. **Daily-Driver Polish & Speed:** Saleae Logic 2–class UI ergonomics backed by an `O(bins)` multi-resolution summary pyramid so 100M+ sample captures zoom and pan smoothly at 60–120 fps without hiding 1-sample glitches.
2. **Blazing Rust Decoders + Instant LLM Decoders:**
   - **Tier 1 (Native Rust):** Zero-GIL, high-throughput streaming decoders (`uart`, `spi`, `i2c`, `can` classic + CAN FD, `onewire`, `i2s`, `swd`) implementing `ProtocolDecoder::decode_stream` over `EdgeCursor` / `EdgeWindow` with bounded edge memory, cancellation, progress reporting, and frame caps, emitting structured Saleae FrameV2-style `DecodedFrame` records and verified against a real-capture golden corpus (`crates/decoders/tests/fixtures/`).
   - **Tier 2 (Hot-Reload JS Decoders & HLAs):** Embedded pure-Rust JavaScript runtime (`boa_engine`) executing both raw edge-level protocol decoders and stacked **High-Level Analyzers (HLAs)** in-process with zero external Python/Node installation. An LLM or engineer can inspect raw edges, write a JS decoder, load it via CLI or MCP, and see decoded frames immediately.
   - **Tier 3 (Optional Future Bridge):** Subprocess-isolated `libsigrokdecode` bridge (following the `wavecrux-sigrok-bridge` pattern) for legacy long-tail sigrok Python decoders without license or build coupling.
3. **True Automation First:** One Rust core powers both the interactive GUI and headless automation (`bus-badger-cli` + `bus-badger-cli mcp`). The Desktop MCP Control Center receives live MCP tool-call activity from `bus-badger-cli mcp` over an NDJSON activity bridge and controls the shared live-hardware-capture safety policy (`Allow Live Hardware Capture` / `BUS_BADGER_MCP_ALLOW_LIVE_CAPTURE`); synthetic `demo` captures remain allowed when live hardware is disabled.
4. **Seamless Multi-Driver Hardware Layer:** Hardware drivers implement a clean async `LogicDriver` / `LogicDevice` trait with self-describing `DeviceCapabilities` (channels, Buffer vs. Stream presets, rate tables, adjustable `VTH`, trigger specs, RLE), decoupling hardware quirks from the UI, CLI, and MCP layers. Both USB drivers read the option `trigger_timeout_ms` (JSON integer, default 30000, at least 1000 in effect); `0` waits for the trigger until the capture is cancelled or the device fails, and is refused by the MCP server. Adjusted requests, such as a pre-trigger window larger than the device can hold, are reported through `take_capture_warnings`.

## Workspace Layout

```text
.
├── Cargo.toml
├── docs/
│   ├── research.md             # Ecosystem & DSLogic U2Basic research dossier
│   ├── hardware-bench/         # Test bench: wiring, setup per analyzer, tests, design
│   └── architecture.md         # This document
├── apps/
│   └── desktop/                # Tauri v2 + React + TypeScript + Canvas 2D desktop UI
└── crates/
    ├── core/                   # CaptureStore, SummaryPyramid, DecodedFrame, TriggerSpec, .sr / .vcd / .csv I/O
    ├── driver-api/             # LogicDriver & LogicDevice traits, DeviceCapabilities, DriverRegistry
    ├── drivers/                # Hardware & synthetic drivers (demo, dslogic, fx2lafw)
    ├── decoders/               # Tier-1 compiled Rust streaming decoders (uart, spi, i2c, can/can-fd, onewire, i2s, swd) + real-capture golden corpus
    ├── bench/                  # `bus-badger-bench`: drives an analyzer with known signals from Raspberry Pi Pico 2 boards and checks the result
    ├── script-runtime/         # Tier-2 embedded JS hot-reload decoder & HLA engine (boa_engine)
    ├── mcp/                    # Native JSON-RPC 2.0 MCP stdio server (`bus-badger-mcp`, 17 tools) + session manager
    └── cli/                    # `bus-badger-cli` binary (devices, capture, info, edges, decoders, decode, glitches, convert, doctor, firmware, mcp)
```

## Core Data Model

### `CaptureStore` & `SummaryPyramid` (`bus-badger-core`)
- **Storage:** Planar per-channel bit-packed storage (`Vec<u64>` words per channel, 64 samples/word). Planar storage matches DSLogic's `LA_CROSS_DATA` hardware layout directly (zero transpose overhead on ingest!), uses only `1 bit / sample / channel` (~12.5 MB for 100M samples on 1 channel), and makes single-channel edge scanning `O(words)` using hardware `trailing_zeros()` / XOR word ops (`u64::trailing_zeros`).
- **Summary Pyramid:** Built in 32x reduction levels (`level 0 = 1024 samples/bin`, `level 1 = 32768`, `level 2 = 1048576`, ...) via `CaptureStore::build_pyramids()` or lazily on query (with level 0 optionally precomputed during streaming compaction). Each `SummaryBin` stores `min`, `max`, `first`, `last`, and saturating `edge_count: u16`, with `has_transition()` derived (`min != max || edge_count > 0`) and packed into wire bins.
  Querying `[start_sample, end_sample)` into `N` screen pixel bins picks the coarsest pyramid level `<= samples_per_bin` and reduces in `O(N)` time, guaranteeing narrow 1-sample glitches are always visible at any zoom level.
- **Glitch Scan:** `scan_glitches_in_range` scans every requested channel and shares the result cap fairly (channels with few glitches keep all of theirs, noisy ones split the rest). It holds at most about one cap's worth of pulses, and reports truncation plus found/returned counts per channel; counting stops at 1,000,000 per channel, which is then marked as a lower bound.

### Structured Protocol Frames (`DecodedFrame`)
Every Tier-1 Rust decoder and Tier-2 JS decoder/HLA emits uniform structured frames:
- `start_sample: u64`, `end_sample: u64`
- `frame_type: String` (e.g. `"data"`, `"address"`, `"start"`, `"stop"`, `"error"`, `"transaction"`)
- `label: String` (short waveform bubble text, e.g. `"0x48 W"`, `"'H' (0x48)"`)
- `fields: BTreeMap<String, serde_json::Value>` (typed metadata for Data Table columns, search, and HLA stacking)
- `row: u8` (annotation lane / stacking row)
- `severity: FrameSeverity` (`Normal`, `Info`, `Warning`, `Error`)

## Tier-2 Hot-Reload JS Decoder & HLA API (`bus-badger-script-runtime`)

A Tier-2 script is a plain JavaScript snippet defining `meta` and `decode(ctx)`. The enumerable `ctx` members are `sampleRate`, `sampleCount`, `options`, `channels`, `frames` (for HLAs), `edges(ch, start?, end?, max?)`, `sampleAt(ch, idx)`, `sampleMaskAt(idx)` (integer bitmask of all channels at a sample), `emit({...})`, and `log(msg)` (captured into the run's logs).

Execution runs in Boa with no filesystem or network access and with resource limits: a 5,000 ms wall-clock deadline checked between bytecode slices and in every host callback, a global instruction budget, loop-iteration, recursion (128), and stack-size (8 KiB) limits, a 1,000,000-edge cap per `ctx.edges()` call, and caps on emitted frames (250,000; hitting it keeps the frames emitted so far and reports truncation), log entries/lengths, frame label/type lengths, and JSON field depth/width.

These limits bound ordinary script code, but the sandbox is in-process and is **not** a hard isolation boundary: a single long-running built-in call (for example `new Array(1e8).fill(0)` or a catastrophically backtracking regular expression) is not interrupted, JavaScript heap growth is not capped, and pathologically deep source nesting can overflow the native stack and abort the host process. Only run scripts you trust; closing these gaps requires running scripts in a separate process.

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
- **Phase 1 (shipped):** Core engine, `.sr`/`.vcd`/`.csv` I/O, `DriverRegistry` + `demo` driver, Tier-1 Rust streaming decoders (`uart`, `spi`, `i2c`, `can` classic + CAN FD, `onewire`, `i2s`, `swd`) with a real-capture golden corpus, Tier-2 JS/HLA hot-reload runtime, `bus-badger-cli` (11 subcommands), and headless MCP stdio server (`bus-badger-mcp`, 17 deterministic tools + resources + prompts).
- **Phase 2 (shipped):** Clean-room pure-Rust `nusb` drivers for DreamSourceLab DSLogic U2Basic (`0x2A0E:0x0029`, `0x0031`, `0x0035`) & DSLogic Plus and Cypress FX2LP/`fx2lafw` analyzers (DSL v2/FX2 control packets, bundled MIT `.bin`/`.fw` firmware, `VTH` DAC scaling, Buffer + Stream + RLE, 16-stage hardware triggers).
- **Phase 3 (shipped):** Tauri v2 + React + TypeScript + Canvas 2D desktop GUI (`apps/desktop/`) with Saleae-class dark/light UX, virtualized Protocol Data Table, live JS decoder editor (JS Studio), and the Desktop MCP Control Center streaming live MCP activity over the NDJSON bridge.
- **Phase 4 (future):** Expanded Tier-1 decoders (`jtag`, `usb-ls-fs`, `ws2812`), additional hardware drivers (`sipeed-slogic`, `rp2040/rp2350`), and optional `libsigrokdecode` subprocess bridge.
