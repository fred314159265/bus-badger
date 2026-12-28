<p align="center">
  <img src="assets/icon.svg" width="72" height="72" alt="Bus Badger logo">
</p>

<h1 align="center">Bus Badger</h1>

<p align="center">
  <strong>A fast, modern open-source logic analyzer for Windows, macOS, and Linux.</strong><br>
  Capture signals, hunt glitches, decode protocols, write live JavaScript analyzers, and automate your bench with CLI &amp; AI tools.
</p>

<p align="center">
  <a href="https://github.com/fred314159265/bus-badger/releases/latest"><img src="https://img.shields.io/github/v/release/fred314159265/bus-badger?label=Download" alt="Download Latest Release"></a>
  <a href="https://github.com/fred314159265/bus-badger/actions/workflows/ci.yml"><img src="https://github.com/fred314159265/bus-badger/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <a href="LICENSE-MIT"><img src="https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg" alt="License: MIT OR Apache-2.0"></a>
</p>

<p align="center">
  <img src="assets/screenshot-ui.png" alt="Bus Badger desktop UI showing UART, SPI, I2C, stacked JavaScript High-Level Analyzers, and glitch detection" width="100%">
</p>

---

## Why Bus Badger?

Open-source logic analyzer tools have long forced a trade-off between aging, sluggish interfaces or closed-source vendor ecosystems. **Bus Badger** gives embedded engineers and hardware hobbyists a fast, modern workbench with no vendor lock-in:

- **Smooth zooming that never hides a glitch** — Pan and zoom effortlessly across millions of samples without lag. Even when zoomed all the way out, single-sample spikes and runt pulses stay visible, and the built-in **Glitch Hunter** automatically flags and jumps straight to signal anomalies.
- **Built-in protocol decoding + live JavaScript analyzers** — Decode **UART, SPI, I2C, CAN / CAN FD, 1-Wire, I2S, and SWD** right out of the box, or stack custom **High-Level Analyzers (HLAs)** written in plain JavaScript (for example, turning raw I2C bytes into sensor temperatures or SPI transfers into flash commands). Edit scripts inside the built-in **JS Studio** or your favorite IDE (VS Code, Cursor, etc.) and see waveforms update automatically on save.
- **Built for AI assistants & test automation** — Every capture, decode, and glitch scan works identically from the desktop app, the command line, and a built-in **MCP server**. Point an AI coding assistant at Bus Badger to trigger captures, inspect waveforms, hunt glitches, and iterate on custom protocol decoders automatically.
- **Keep your existing captures & workflows** — Fully compatible with standard sigrok/PulseView `.sr` capture files (while preserving your channel groups, markers, cursors, and decoders), plus one-click export to **VCD**, **CSV**, and annotated **PNG** screenshots.
- **Unsaved captures survive a crash** — The desktop app keeps a local backup of every capture with unsaved work and offers to restore it on the next launch after a crash, power cut or forced quit. Backups are deleted when you save the capture or close it without saving.
- **Ready to try with or without hardware** — Includes light and dark themes, multi-tab captures, 16-stage triggers, edge-snapping timing cursors, and a built-in **Demo Simulator** so you can explore the full UI before plugging anything in.

---

## Supported Hardware

Bus Badger connects directly to USB logic analyzers without requiring separate sigrok/libusb runtime installs:

| Hardware | Channels | Max Sample Rate | Notes |
|---|---|---|---|
| **DreamSourceLab DSLogic Plus** *(Rev 1, 2 & 3)* | 16 ch | Up to 400 MHz (buffer) / 100 MHz (stream) | 256 Mbit on-board memory, adjustable logic threshold (VTH), 16-stage hardware triggers. Firmware bundled. |
| **DreamSourceLab DSLogic U2Basic** *(Rev 1, 2 & 3)* | 16 ch | Up to 100 MHz (buffer & stream) | 64 Mbit on-board memory, adjustable logic threshold (VTH), 16-stage hardware triggers. Firmware bundled. |
| **Cypress FX2LP / `fx2lafw` Analyzers** *(8-ch & 16-ch)* | 8 ch / 16 ch | Up to 24 MHz (8 ch) / 12 MHz (16 ch) | Supports inexpensive Saleae Logic clones, generic CY7C68013A boards, sigrok `fx2lafw` boards, and CWAV USBee AX/SX/DX. |
| **Built-in Demo Simulator** | 8 ch *(16 ch in browser preview)* | Configurable | No hardware needed — generates live UART, SPI, I2C, and PWM traffic with injected glitches for instant testing. |

> **Test your own analyzer:** the [hardware bench](docs/hardware-bench/README.md) checks an analyzer and Bus Badger with known signals from one or two Raspberry Pi Pico 2 boards.

> **More hardware coming:** Bus Badger uses a clean pluggable driver interface. Want support for another logic analyzer? [Open an issue](https://github.com/fred314159265/bus-badger/issues) or check [TODO.md](TODO.md).

---

## Download & Install

Grab pre-built installers and standalone CLI binaries from [**GitHub Releases**](https://github.com/fred314159265/bus-badger/releases/latest):

| Platform | Desktop App | Standalone CLI + MCP |
|---|---|---|
| **Windows (x64)** | `.exe` installer / `.msi` | `bus-badger-cli-windows-x64.zip` |
| **macOS (Apple Silicon)** | `.dmg` (`aarch64`) | `bus-badger-cli-macos-arm64.tar.gz` |
| **macOS (Intel)** | `.dmg` (`x64`) | `bus-badger-cli-macos-x64.tar.gz` |
| **Linux (x64)** | `.AppImage` / `.deb` | `bus-badger-cli-linux-x64.tar.gz` |

> **macOS Gatekeeper note:** macOS builds are not yet signed or notarized with an Apple Developer ID. On Apple Silicon (and newer macOS versions), macOS may display *"Bus Badger is damaged and can't be opened. You should move it to the Bin."* after dragging the app into `/Applications`. Remove the quarantine flag in Terminal once after installing:
>
> ```bash
> xattr -cr "/Applications/Bus Badger.app"
> ```
>
> *(If macOS blocks the standalone CLI binary, run `xattr -d com.apple.quarantine bus-badger-cli` on it as well.)*

### USB Driver Setup

- **macOS:** Works out of the box — no extra drivers required.
- **Windows:** Uses Windows' built-in WinUSB driver. If your device is currently bound to a vendor driver or `libusbK`/`libusb-win32`, use [Zadig](https://zadig.akeo.ie/) once to switch it to **WinUSB**:
  - DSLogic U2Basic / Plus: VID `2A0E`
  - FX2LP / Saleae Logic clones: VID `0925` (`3881`/`3882`), `04B4` (`8613`), `1D50` (`608C`/`608D`), `08A9` (`0009`/`0014`/`0015`)
- **Linux:** Install the bundled udev rules once so your user can open the analyzer, then unplug and replug it. The rules use `TAG+="uaccess"` (access for the logged-in user, not world-writable) and are also shipped as [`packaging/linux/60-bus-badger.rules`](packaging/linux/60-bus-badger.rules):
  ```bash
  bus-badger-cli doctor --print-udev-rules | sudo tee /etc/udev/rules.d/60-bus-badger.rules >/dev/null
  sudo udevadm control --reload-rules && sudo udevadm trigger --subsystem-match=usb
  ```
- **Not sure what is wrong?** Run `bus-badger-cli doctor`. It tries to open every analyzer it finds and tells you which of these applies — no permission, in use by another program, wrong Windows driver, missing firmware — with the fix for each.
- **FX2 Firmware (FX2LP clones only):** DSLogic bitstreams are bundled automatically. When you first capture from a cold-booted FX2LP analyzer, the desktop app offers a one-click **Download & Install** prompt (SHA-256 verified from `sigrok.org`, plus a local file picker for offline benches) and caches the firmware permanently for automatic RAM upload. CLI users can run `bus-badger-cli firmware install`, or point `BUS_BADGER_FIRMWARE_DIR` to an existing folder containing `fx2lafw-*.fw`.

---

## Built-in Protocol Decoders & Custom JS Analyzers

### Built-in Decoders
- **UART** — Configurable baud rate, data bits, parity, stop bits, bit order, polarity, framing/parity error highlighting, and break detection.
- **SPI** — All 4 clock modes (CPOL/CPHA), 4–32 bit word sizes (UI/choices list 8, 16, 24, 32), active-low/high CS, MOSI/MISO transaction grouping, and incomplete-word warnings.
- **I2C** — START/Repeated START/STOP detection, 7-bit and 10-bit addressing, read/write direction, address NACK warnings, optional nanosecond glitch filter, and cut-short byte warnings.
- **CAN / CAN FD** — Classic CAN 2.0A/B (11-bit and 29-bit IDs, RTR, bit-stuffing validation, CRC-15, ACK checks, error/overload frames) and ISO CAN FD (FDF/BRS/ESI, configurable data-phase bitrate and sample point, payloads up to 64 bytes, stuff count, CRC-17/CRC-21 with fixed stuff bits).
- **1-Wire** — Standard and Overdrive speeds, Reset/Presence detection, ROM commands, and data bytes.
- **I2S** — Philips standard, left-justified, and right-justified digital audio framing, configurable word size (up to 64 bits or full slot), bit order, word-select polarity, and sampling clock edge.
- **SWD** — ARM Serial Wire Debug: line reset, JTAG/SWD select sequences, DP/AP requests with register bank tracking, turnaround and overrun-detection tracking, ACK (`OK`/`WAIT`/`FAULT`), and 32-bit data with parity verification.

### Custom JavaScript Decoders & High-Level Analyzers (HLAs)
Need to decode a proprietary sensor, custom RF packet, or application-layer protocol on top of SPI/I2C/UART? Write a small JavaScript file — no compiler or SDK setup required. See [`examples/decoders/tmp102_hla.js`](examples/decoders/tmp102_hla.js) for a complete example, or use the built-in **JS Studio** in the desktop app (which can even generate a ready-to-paste prompt for your favorite LLM).

---

## CLI & AI (MCP) Automation

The standalone `bus-badger-cli` binary gives you headless access to hardware capture, glitch scanning, and protocol decoding — great for automated hardware-in-the-loop testing or quick bench checks. Its eleven subcommands are `devices`, `capture`, `info`, `edges`, `decoders`, `decode`, `glitches`, `convert`, `doctor`, `firmware`, and `mcp`. Every subcommand except `mcp` accepts `--json` (for `firmware`, pass `--json` to `status`, `install`, or `import`; `doctor --print-udev-rules` conflicts with `--json`); with `--json`, failures are reported as a JSON document on stdout too:

```bash
# Check connected analyzers, firmware, and decoders
bus-badger-cli doctor
bus-badger-cli devices

# Capture from a DSLogic or FX2 analyzer (or use --device demo without hardware)
bus-badger-cli capture --device dslogic --mode buffer --rate 100000000 --samples 1000000 --vth 1.65 --channels 0,1,2,3 --trigger 0=r -o capture.sr
bus-badger-cli capture --device fx2lafw --rate 24000000 --samples 500000 -o fx2.sr
# -o is checked before the device is opened; an existing file is only replaced with --force.
# --trigger-timeout 2m changes how long to wait for the trigger (default 30s); 0 waits until Ctrl+C.

# Scan for glitches and decode protocols
bus-badger-cli glitches capture.sr --mode single-sample
# --limit is shared fairly between channels; the output (also --json: truncated, channels) says which channels have more
bus-badger-cli decode capture.sr --decoder uart --channel rx=0 --option baud=115200 --max-frames 50000 --progress auto
# decode streams frames with --max-frames, --progress auto|always|never, and clean Ctrl+C partial output for native decoders (exit 130; valid JSON with --json; a second Ctrl+C quits immediately for script decoders)

# Convert a capture to VCD or CSV (the format follows the file extension)
bus-badger-cli convert capture.sr capture.vcd

# Launch the MCP server for AI assistants (Claude Desktop, Cursor, etc.)
bus-badger-cli mcp
```

The MCP server (`bus-badger-mcp`, launched via `bus-badger-cli mcp`) exposes 17 deterministic tools: `list_devices`, `doctor`, `capture`, `load_capture`, `save_capture`, `get_capture_info`, `inspect_edges`, `query_waveform_bins`, `inspect_bus`, `measure_timing`, `find_glitches`, `list_decoders`, `run_decoder`, `export_decoded`, `load_script_decoder`, `delete_script_decoder`, and `manage_session`. It also provides the `bus-badger://docs/script-api` and `bus-badger://session/summary` resources, the `reverse_engineer_capture`, `write_js_decoder`, and `diagnose_hardware` prompts, and `initialize.instructions` with tool annotations — including recursive HLA-on-HLA stacking under sandboxed Boa JS execution limits.

When the desktop app is open alongside `bus-badger-cli mcp`, the built-in **Desktop MCP Control Center** streams live tool calls from the MCP server over an NDJSON activity bridge, and controls the shared live-hardware-capture safety policy through its **Allow Live Hardware Capture** switch. Live capture is **allowed by default**: until that switch has been turned off, or when the server runs on a machine where the desktop app has never set it, an MCP client may arm physical USB hardware. Turn the switch off, or set `BUS_BADGER_MCP_ALLOW_LIVE_CAPTURE=0` in the MCP server's environment, to forbid it. Synthetic `demo` captures remain allowed either way. `save_capture` and `export_decoded` refuse to replace an existing file unless called with `overwrite: true`. `find_glitches` scans every requested channel and names the noisy ones it had to cut short (`truncated_channels`). `capture` waits at most 24 hours for a trigger (`options.trigger_timeout_ms`, default 30000); an unlimited wait is not available over MCP.

---

## Building from Source

Requires the [Rust toolchain](https://rustup.rs/) and [Node.js](https://nodejs.org/) (for the desktop UI).

```bash
# Build the desktop frontend first (the desktop Rust crate embeds apps/desktop/dist)
(cd apps/desktop && npm install && npm run build)

# Build & test all Rust crates (core, drivers, decoders, CLI, MCP, desktop)
cargo test --workspace --locked

# Run the CLI directly from source
cargo run -p bus-badger-cli -- doctor

# Run the desktop app
cd apps/desktop
npm install
npx tauri dev          # Full desktop app (USB hardware, native dialogs, JS file watcher)
# or: npm run dev      # Browser-only UI preview using the built-in Demo Simulator
```

<details>
<summary>Cutting a release</summary>

Push a version tag (e.g. `git tag v0.1.0 && git push origin v0.1.0`) or run the **Release Binaries** workflow manually from the GitHub Actions tab to build installers and CLI archives for Windows, macOS, and Linux automatically.

</details>

---

## More Documentation

- [Roadmap & TODO](TODO.md)
- [Architecture Overview](docs/architecture.md)
- [Logic Analyzer Ecosystem Research](docs/research.md)

## License

Dual-licensed under **MIT** or **Apache-2.0**, at your option.
