<img src="assets/icon.svg" width="64" height="64" alt="">

# Bus Badger

[![CI](https://github.com/fred314159265/bus-badger/actions/workflows/ci.yml/badge.svg)](https://github.com/fred314159265/bus-badger/actions/workflows/ci.yml)
[![Release](https://github.com/fred314159265/bus-badger/actions/workflows/release.yml/badge.svg)](https://github.com/fred314159265/bus-badger/releases)

A modern, cross-platform open-source logic analyzer suite built in **Rust**, **Tauri v2**, and **React 19**, engineered for high-speed native protocol decoding, instant LLM-writable JavaScript decoders & High-Level Analyzers (HLAs), pure-Rust USB hardware drivers, and first-class CLI & MCP automation.

Licensed under **MIT OR Apache-2.0**.

## Download Pre-Built Binaries

Download ready-to-run installers and standalone CLI binaries from [**GitHub Releases**](https://github.com/fred314159265/bus-badger/releases/latest):

| Platform | Desktop App | Standalone CLI + MCP |
|---|---|---|
| **Windows (x64)** | `.exe` (NSIS installer) / `.msi` | `bus-badger-cli-windows-x64.zip` |
| **macOS (Apple Silicon)** | `.dmg` (`aarch64`) | `bus-badger-cli-macos-arm64.tar.gz` |
| **macOS (Intel)** | `.dmg` (`x64`) | `bus-badger-cli-macos-x64.tar.gz` |
| **Linux (x64)** | `.AppImage` / `.deb` | `bus-badger-cli-linux-x64.tar.gz` |

> To cut a new release automatically, push a version tag (e.g. `git tag v0.1.0 && git push origin v0.1.0`) or run the **Release Binaries** workflow manually from the GitHub Actions tab.

## Highlights

- **Bit-Packed Planar Storage, `O(bins)` Summary Pyramids & Glitch Detection (`bus-badger-core`):**
  - Peak- and glitch-preserving multi-resolution waveform pyramids built on ingest for smooth 60 FPS zooming over millions of samples.
  - Built-in glitch & runt-pulse scanner (`single_sample`, `max_width_samples`, and `runt_ratio` relative to channel median pulse width).
  - Full sigrok `.sr` ZIP v2 read/write (with PulseView-compatible `bus-badger-session.json` sidecar restoring channels, markers, cursors, and decoders) plus `.vcd` and `.csv` export.
- **Pure-Rust USB Hardware Drivers (`bus-badger-driver-api` & `bus-badger-drivers`):**
  - Clean async `LogicDriver` / `LogicDevice` traits with self-describing device capabilities.
  - **`demo`:** Synthetic mixed-protocol generator (UART + SPI + I2C + PWM with injected runt pulses) for hardware-free testing.
  - **`dslogic`:** Pure-Rust `nusb` driver for **DreamSourceLab DSLogic U2Basic** (`2A0E:0029/0031/0035`) and **DSLogic Plus** (`2A0E:0020/0030/0034`) with bundled MIT-licensed FPGA bitstreams (overrideable via `BUS_BADGER_FIRMWARE_DIR`).
  - **`fx2lafw`:** Pure-Rust `nusb` driver for Cypress FX2LP logic analyzers (Saleae Logic 8ch / Lcsoft / Sigrok FX2 clones — 8ch up to 24 MHz and 16ch wide mode up to 12 MHz) with Cypress `0xA0` Intel HEX firmware upload support.
- **Two-Tier Protocol Decoding:**
  - **Tier 1 (`bus-badger-decoders`):** Compiled native Rust decoders (`uart`, `spi`, `i2c`, `can`, `onewire`) emitting structured frames.
  - **Tier 2 (`bus-badger-script-runtime`):** Zero-dependency embedded JavaScript engine (`boa_engine`) for instant hot-reload protocol decoders and Saleae-style stacked High-Level Analyzers (HLAs) with `ctx.log` and line/column diagnostics.
- **Desktop Workbench (`apps/desktop` — Tauri v2 + React 19 + Canvas 2D):**
  - Light and dark instrument themes, multi-tab captures, 16-stage trigger matrix, cursor edge snapping, Glitch Hunter, and live USB device discovery.
  - Native `.sr` open/save (with `bus-badger-session.json` sidecar restore), `.vcd` / `.csv` export, and annotated PNG snapshots.
  - Lazy-loaded CodeMirror 6 **JS Studio** (minimised by default, pop-out synced window, and live `.js` external file watcher so edits in VS Code / Cursor / Claude Code hot-reload waveforms automatically).
  - Live **MCP Control Center** that streams tool calls from `bus-badger mcp` in real time over an NDJSON activity bridge.
- **CLI & Headless MCP (`bus-badger-cli` & `bus-badger-mcp`):**
  - Scriptable CLI (`devices`, `doctor`, `capture`, `info`, `glitches`, `decode`, `eval-js`, `export`, `mcp`).
  - Native JSON-RPC 2.0 stdio MCP server exposing **12 tools** (`list_devices`, `capture`, `load_capture`, `save_capture`, `export_capture`, `get_capture_info`, `get_waveform_summary`, `find_edges`, `find_glitches`, `list_decoders`, `decode`, `eval_js_decoder`) so AI agents can capture waveforms, detect glitches, and iterate on custom decoders automatically.

## Quick Start

### CLI & Workspace Tests

```bash
# Build workspace & run all tests
cargo test --workspace

# Run environment, driver, firmware & decoder diagnostics
cargo run -p bus-badger-cli -- doctor

# List available drivers & connected USB logic analyzers
cargo run -p bus-badger-cli -- devices

# Capture from a connected DSLogic or FX2 analyzer
cargo run -p bus-badger-cli -- capture --device dslogic --mode buffer --rate 100000000 --samples 1000000 --vth 1.65 --channels 0,1,2,3 --trigger 0=r -o hw.sr
cargo run -p bus-badger-cli -- capture --device fx2lafw --rate 24000000 --samples 500000 -o fx2.sr

# Or capture synthetic mixed-protocol traffic without hardware
cargo run -p bus-badger-cli -- capture --device demo --rate 1000000 --samples 200000 -o capture.sr

# Inspect channels, scan for glitches, and decode protocols
cargo run -p bus-badger-cli -- info capture.sr
cargo run -p bus-badger-cli -- glitches capture.sr --mode single-sample
cargo run -p bus-badger-cli -- decode capture.sr --decoder uart --channel rx=0 --option baud=115200
cargo run -p bus-badger-cli -- decode capture.sr --decoder spi --channel clk=1 --channel mosi=2 --channel miso=3 --channel cs=4
cargo run -p bus-badger-cli -- decode capture.sr --decoder i2c --channel scl=5 --channel sda=6

# Export to VCD or CSV
cargo run -p bus-badger-cli -- export capture.sr --format vcd -o capture.vcd

# Start the headless MCP server over stdio
cargo run -p bus-badger-cli -- mcp
```

### Desktop Application (`apps/desktop`)

```bash
cd apps/desktop
npm install

# Run automated frontend unit tests (Vitest)
npm test

# Browser UI preview (uses synthetic fallback when outside Tauri)
npm run dev

# Full native Tauri v2 desktop app (live USB, native file dialogs, JS file watcher)
npx tauri dev
```

## USB Hardware Setup Notes

- **macOS:** Works out of the box via native IOKit (zero kernel drivers required).
- **Windows:** Uses native WinUSB via `nusb`. If a vendor driver or `libusbK`/`libusb-win32` is bound, use [Zadig](https://zadig.akeo.ie/) once to bind **WinUSB** to your device:
  - DSLogic U2Basic / Plus: VID `2A0E`
  - FX2LP / Saleae Logic clones: VID `0925` (PID `3881`), `04B4` (`8613`), `1D50` (`608C`), `21A9` (`1001`)
- **Linux:** Add udev rules for VID `2a0e` (DSLogic) and/or your FX2 VID (`0925`, `04b4`, `1d50`, `21a9`) with `MODE="0666"` and reload udev.
- **FX2 Firmware:** Place `fx2lafw-*.fw` files in `BUS_BADGER_FIRMWARE_DIR` (or standard sigrok firmware paths such as `/usr/share/sigrok-firmware` or `%LOCALAPPDATA%\sigrok-firmware`) if your FX2 clone enumerates unprogrammed. DSLogic FPGA bitstreams are bundled automatically.

## Documentation

- [Roadmap & TODO (including Bug Reporting / Crash Diagnostics)](TODO.md)
- [Architecture Overview](docs/architecture.md)
- [Sigrok & Logic Analyzer Ecosystem Research Dossier](docs/research.md)
