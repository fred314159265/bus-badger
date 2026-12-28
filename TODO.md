# Bus Badger — TODO & Engineering Roadmap

## High Priority — Bug Reporting, Crash Diagnostics & Feedback Loop

> Goal: Make it effortless for users hitting a bug, USB driver hiccup, decoder mismatch, or crash to give us actionable, privacy-safe reproducers—and close the loop back to fixes.

- [x] **In-App "Report Bug / Export Diagnostics" Flow (`apps/desktop`)**
  - Add a top-level Help / Bug Report action that generates a single self-contained `.zip` diagnostic bundle containing:
    - `bus-badger doctor --json` output (OS, arch, Rust/app version, detected USB VID:PIDs, driver bindings, firmware presence—no usernames/paths or serial numbers unless opted in).
    - Recent desktop backend + WebView error logs (ring buffer).
    - Optional **sanitized reproducer slice**: trimmed `.sr` capture around the active viewport or Cursor A–B range + `bus-badger-session.json` (with explicit preview & opt-in checkbox before attaching).
  - Pre-fill a GitHub Issue URL with environment summary + pasteable reproduction steps / CLI command.
- [x] **Crash Handling & Recovery (Rust Panic Hook + React ErrorBoundary)**
  - Install a Rust panic hook in `bus-badger-desktop` and `bus-badger-cli` that writes a structured crash report (`crash-<timestamp>.json`, sanitized backtrace + last command/device state) to the local diagnostics directory without silently swallowing crashes.
  - Wrap the desktop UI in a React `ErrorBoundary` that preserves unsaved JS scripts / session metadata and offers one-click **Copy Crash Report** / **Reload Bus Badger** / **Open GitHub Issue**.
  - On next launch after an unexpected crash, surface a non-intrusive banner offering to inspect & submit the pending crash bundle (never auto-uploaded without explicit user consent).
- [x] **CLI Support Bundle (`bus-badger doctor --bundle <path.zip>`)**
  - Package system/USB/firmware/decoder diagnostics + optional `.sr` test capture into a shareable zip for headless CLI & MCP users.
- [x] **GitHub Issue & Feedback Templates (`.github/ISSUE_TEMPLATE/`)**
  - Structured forms for:
    - *Hardware / USB Driver Issue* (device model, VID:PID, OS, Zadig/udev status, `bus-badger doctor` output).
    - *Protocol Decoder Bug* (decoder ID, options, expected vs decoded frames, minimal `.sr` attachment).
    - *Desktop UI / Crash Report* (theme, OS, crash bundle).
- [ ] **Closing the Loop With Reporters**
  - Turn every reported decoder or USB protocol bug into a deterministic regression test (synthetic waveform in `bus-badger-decoders` or simulated USB exchange in `bus-badger-drivers`) before closing the issue.
  - Document a clear triage & release-notes attribution flow so reporters see the exact version/commit containing their fix.

---

## Protocol Decoders (Tier-1 Native Rust)

- [x] `uart` (5–9 bit, parity, framing error detection, polarity inversion)
- [x] `spi` (CPOL/CPHA 0–3, 4–32 bit words, LSB/MSB, active-high/low or no CS)
- [x] `i2c` (7-bit & 10-bit address, optional glitch filter, START/Sr/STOP, address NACK warning)
- [x] `can` (CAN 2.0A/B, bit-stuffing check, ISO 11898-1 CRC-15, RTR, ACK slot)
- [x] `onewire` (Standard & Overdrive, Reset/Presence, ROM command decoding)
- [x] `i2s` (Philips / left-justified / right-justified audio framing)
- [x] CAN FD inside `can` (Flexible Data-Rate BRS switching & 17/21-bit CRC)
- [x] `swd` (ARM Serial Wire Debug: line reset, JTAG/SWD select, DP register names & AP bank/address tracking, ACK & parity)
- [ ] `jtag` (IEEE 1149.1 TAP state machine)
- [ ] `usb-ls-fs` (NRZI + bit-stuffing + PID/CRC5/CRC16)

## Hardware Drivers (`bus-badger-drivers`)

- [x] `demo` (multi-protocol synthetic capture with injected runt pulses)
- [x] `dslogic` (DSLogic U2Basic & Plus via pure-Rust `nusb` + bundled MIT FPGA bitstreams)
- [x] `fx2lafw` (Cypress FX2LP 8ch 24 MHz & 16ch 12 MHz clones)
- [x] Hardware bench (`crates/bench`, [docs](docs/hardware-bench/README.md)): one or two Raspberry Pi Pico 2 play known signals, every captured edge, trigger and decoded frame is checked
- [ ] First run of the hardware bench on real Picos; adjust its limits where needed
- [ ] Real-hardware validation pass on DSLogic U2Basic & FX2LP once bench hardware is attached
- [ ] `pico-logic` (Raspberry Pi Pico / RP2040 sigrok-pico CDC/bulk driver)
- [ ] `kingst-la` (Kingst LA1010 / LA2016)

## Desktop App, Testing & Automation

- [x] Native Tauri v2 open/save dialogs for `.sr` (with `bus-badger-session.json` sidecar), `.vcd`, `.csv`
- [x] Live external `.js` decoder watcher (VS Code / Cursor / Claude Code hot-reload)
- [x] GitHub Actions CI across Ubuntu, macOS, and Windows
- [x] Vitest automated frontend unit tests in `apps/desktop` (wired into CI)
- [x] Live MCP-to-Desktop activity stream bridge (NDJSON tailer + Tauri `mcp-activity` event)
- [x] Release packaging workflow (`.msi` / `.dmg` / `.AppImage` + signed artifacts) (code signing & notarization still pending)
- [x] Automatic backup of unsaved captures, offered for restore on the next launch
- [ ] Back up captures that are still running (Repeat and Continuous runs are backed up when they end)
- [x] Keyboard-first command palette (`Ctrl+K` / `Cmd+K`) for jumping to markers, frames, glitches, and actions
