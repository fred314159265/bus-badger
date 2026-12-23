# Product

<!-- impeccable:product-schema 1 -->

## Platform

web

## Stack

delegated: Tauri v2 desktop shell (Rust backend directly calling `bus-badger-core`, `bus-badger-drivers`, `bus-badger-decoders`, `bus-badger-script-runtime`) with a React + TypeScript + Vite frontend and a dedicated Canvas 2D waveform viewport for 60–120 fps zooming/panning over millions of samples.

## Users

Embedded systems engineers, firmware developers, and hardware hobbyists debugging digital buses (UART, SPI, I2C, PWM, custom protocols) on the bench, often pairing a physical USB logic analyzer (such as DreamSourceLab DSLogic U2Basic / Plus) with CLI/MCP automation and LLM-assisted custom protocol decoder authoring.

## Product Purpose

Bus Badger is a fast, modern, open-source logic analyzer suite (`MIT OR Apache-2.0`) built as a daily-driver replacement for aging Qt/C++ sigrok/PulseView/DSView tools. Success means an engineer can plug in a logic analyzer (or load a `.sr` / demo capture), inspect multi-million-sample waveforms with zero-lag zoom and glitch preservation, decode protocols natively in Rust at high speed, and iterate on custom JavaScript decoders/HLAs with instant hot-reload—either interactively in the desktop app or headlessly via CLI/MCP.

## Positioning

Combines three capabilities rarely found together in open-source logic analyzers:
1. **Glitch-preserving planar Rust capture engine** (`bus-badger-core`) with O(bins) multi-resolution summary pyramids so single-sample glitches never disappear when zoomed out.
2. **Two-tier decoding:** compiled native Rust decoders (UART, SPI, I2C, CAN / CAN FD, 1-Wire, I2S, SWD) plus an embedded zero-dependency JavaScript engine (`boa_engine`) for instant hot-reload custom decoders and stacked High-Level Analyzers (HLAs) that an engineer or LLM can write and test in seconds.
3. **First-class headless automation & hardware abstraction:** pluggable pure-Rust `nusb` drivers (starting with DSLogic U2Basic/Plus + bundled MIT bitstreams and synthetic Demo driver) shared identically between GUI, CLI, and MCP server.

## Operating Context

Used on desktop workstations (Windows, macOS, Linux) alongside oscilloscopes, soldering irons, serial terminals, and code editors—often on bright lab benches or dimly lit desks, frequently split-screen beside an IDE or schematic viewer. Engineers constantly switch between:
- Configuring acquisition (device, sample rate, sample depth, Stream vs Buffer mode, logic threshold VTH, RLE, multi-stage triggers).
- Zooming/panning digital waveforms, measuring pulse widths/frequencies/duty cycles with timing cursors, and hunting single-sample glitches.
- Filtering/searching decoded protocol frames (e.g., jumping straight to a UART framing error, I2C NACK, or SPI transaction) and iterating on a JS decoder script live against the active capture.

## Capabilities and Constraints

- **Implemented backend crates:** `bus-badger-core` (planar bit-packed storage, summary pyramids, `.sr` load/save, VCD/CSV export), `bus-badger-driver-api`, `bus-badger-drivers` (`demo`, pure-Rust `nusb` `dslogic` for all 6 U2Basic/Plus PIDs, and `fx2lafw`), `bus-badger-decoders` (Tier-1 Rust: UART, SPI, I2C, CAN / CAN FD, 1-Wire, I2S, SWD), `bus-badger-script-runtime` (JS raw decoders + stacked HLAs with `ctx.log` capture), `bus-badger-mcp` (17 deterministic tools, plus resources and prompts), `bus-badger-cli`.
- **Performance constraint:** Waveform viewport must stay responsive at 60+ fps across millions of samples using `query_bins` / `pack_bins` (4-byte packed summary bins) without passing raw sample arrays over IPC.
- **Shipped UI direction:** Dual dark/light themes, collapsible right inspector (`RightInspector.tsx`), and dockable bottom protocol/script workbench (`BottomWorkbench.tsx`). Remaining visual checks need a live desktop run (CSP styling, empty start-up screen, groups panel, command palette layout).

## Brand Commitments

- Name: **Bus Badger**
- License: `MIT OR Apache-2.0`
- Tone: Sharp, dependable, high-craft engineering instrument—never toy-like or cluttered.

## Evidence on Hand

- Synthetic `demo` capture scenario (`8` channels at `1 MHz`, `200,000` samples): `D0` UART (`"Hello Bus Badger!\r\n"` at 115200 8N1), `D1–D4` SPI Flash JEDEC ID (`MOSI: 0x9F`, `MISO: 0xEF 0x40 0x18`), `D5–D6` I2C TMP102 temperature read (`0x48` -> `25.5°C` via stacked JS HLA), `D7` PWM with injected single-sample glitch.
- Pure-Rust DSLogic driver metadata & capability sheets for DSLogic U2Basic (`16ch`, Stream/Buffer, VTH `0.0–5.0V` or `0.0–2.5V`, 16-stage triggers) and DSLogic Plus (`400 MHz` quarter-mode, `256 Mbit` SDRAM, RLE).

## Product Principles

1. **The waveform owns the screen:** Acquisition chrome, decoders, and inspectors serve the signal canvas and yield space cleanly when not needed.
2. **Truthful precision at every zoom level:** Single-sample glitches, trigger offsets (`T`), framing errors, and NACK warnings stay unmistakably legible whether viewing 200 ms or 50 ns.
3. **Instant decode & script iteration:** Adding a native decoder or editing a JS HLA gives sub-second visual feedback on the waveform and frame table without restarting or re-capturing.
4. **Hardware-agnostic controls:** Capture settings dynamically adapt to each driver's self-describing `DeviceCapabilities` (presets, VTH range, RLE, trigger stages).
