# Open-Source Logic Analyzer & Sigrok Ecosystem Research Dossier (2025–2026)

> **Target Hardware:** DreamSourceLab **DSLogic U2Basic**  
> **Goal:** Map the current state of sigrok, its international and Chinese/Asian forks, modern non-sigrok open-source logic analyzers & waveform viewers, and DSLogic U2Basic hardware/driver realities to decide whether to fork, build fresh, or amalgamate the best components.

---

## 1. Executive Summary: State of the Landscape

1. **Upstream sigrok is functionally stalled.** Across `libsigrok`, `libsigrokdecode`, `pulseview`, and `sigrok-cli`, official tarball releases froze in 2019–2021, `sigrok.org` suffered server/storage loss in April 2025 (Bugzilla is retired/404), **zero commits landed on upstream `master` during 2026**, and 215+ pull requests sit unmerged. Linux/Homebrew/Buildroot packagers now carry the patches keeping Qt6, Boost ≥ 1.89, `glibmm-2.68`, SWIG 4.4–4.5, CMake 4.0, and Python 3.12–3.15 compiling.
2. **Upstream `libsigrok` and `sigrok-cli` do NOT support DSLogic U2Basic.** DreamSourceLab shipped three U2Basic hardware revisions (`0x2A0E:0x0029`, `0x0031`, `0x0035`) using a newer **DSL v2 USB wire protocol**, EEPROM auto-boot (`0xC2`), FPGA-generation-dependent `VTH` DAC scaling, and (on Pango FPGA boards `0x0031`/`0x0035`) a mandatory EEPROM security challenge (`dsl_secuCheck()`). Upstream `libsigrok` only supports legacy v1 DSL devices.
3. **The center of innovation has moved to three active ecosystems:**
   - **Modernized Qt 6 DSView & PulseView forks (many from China & community maintainers):** `Schildkroet/DSView`, `PXLogic/PXView`, `Doukeyi-X/ALL-LOGIC`, `WeActStudio.U3LogicAnalyzer`, `sipeed/SLogic` (`SLogicView`), and `mrcodetastic/pulseview2`.
   - **Clean-room Rust & Web/WASM rewrites:** `oxrok` (full Rust rewrite of `libsigrok` + all 111 `libsigrokdecode` decoders + `egui` UI), `Edgewise` / `WebScope` (Rust/Pyodide + JS HLAs), `SLogicWeb` (WebGL2 + WebUSB + Pyodide), and `tickwave` (checkpointed streaming decoder engine).
   - **GPU-accelerated waveform engines:** `ngscopeclient` (Vulkan compute), `Bitoscope` (C++23/Vulkan/Cap'n Proto/LuaJIT), `Surfer` / `Weft` / `WaveCrux` / `NovyWave` (`wellen` + `egui`/GPUI/WebGPU + license-isolated `wavecrux-sigrok-bridge`).
4. **AI / CLI / MCP automation is a 2026 breakout trend:** Nearly every active 2026 fork (`Schildkroet/DSView`, `PXView`, `WeActStudio.U3LogicAnalyzer`, `ALL-LOGIC`, `oxrok`, `Scopy v2.2`, `KenosInc/sigrok-mcp-server`, `dslogic-mcp`) added headless CLI/JSON-RPC or MCP server control for automated bench testing and AI-assisted debugging.

---

## 2. DSLogic U2Basic: Hardware, Driver & Licensing Deep Dive

### 2.1 Hardware Revisions (All VID `0x2A0E`, USB 2.0 Type-C, 16 Channels)

Reseller listings frequently confuse U2Basic with the discontinued DSLogic Basic (`256 Kbit` BRAM) or DSLogic Plus (`256 Mbit` SDRAM / 400 MHz). Verified from [`DSView/libsigrok4DSL/hardware/DSL/dsl.h`](https://raw.githubusercontent.com/DreamSourceLab/DSView/master/libsigrok4DSL/hardware/DSL/dsl.h):

| Revision | USB VID:PID | FPGA | USB MCU | Onboard SDRAM | Bitstream (`DSView/res/`) | Special Flags |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| **Rev 1 (~2020)** | `0x2A0E:0x0029` | Xilinx Spartan-6 `XC6SLX9` | Cypress FX2LP `CY7C68013A` | **64 Mbit (8 MB)** (`W9864G6KH-6`) | `DSLogicU2Basic.bin` | `VTH \| BUF` |
| **Rev 2 (~2023)** | `0x2A0E:0x0031` | PangoMicro `PGL12G` | Cypress FX2LP `CY7C68013A` | **64 Mbit (8 MB)** | `DSLogicU2Basic-pgl12.bin` | `+ MAX25_VTH \| SECURITY` |
| **Rev 3 (~2024+)** | `0x2A0E:0x0035` | PangoMicro `PGL12G` (rev PCB) | Cypress FX2LP `CY7C68013A` | **64 Mbit (8 MB)** | `DSLogicU2Basic-pgl12-2.bin` | `+ MAX25_VTH \| SECURITY` |

* **Sample Rates:**
  * **Buffer Mode (`DSL_BUFFER100x16`):** Up to **100 MHz @ 16 ch** (4 M samples/ch raw in 64 Mbit SDRAM; up to 16 G samples with FPGA hardware RLE on sparse signals). Stock U2Basic disables 200 MHz/8ch and 400 MHz/4ch buffer presets.
  * **Stream Mode (`DSL_STREAM*`):** **20 MHz @ 16 ch**, **25 MHz @ 12 ch**, **50 MHz @ 6 ch**, **100 MHz @ 3 ch** (host RAM bounded, ~40 MB/s USB 2.0 sustained ceiling).
* **Electrical Specs:** Adjustable threshold `0.0–5.0 V` in `0.1 V` steps (`0.5–5.0 V` rated), `250 kΩ // ~20 pF` (unshielded fly wires), `±30 V` withstand. Note the DAC formula split: Spartan-6 (`0x0029`) scales by `vth / 3.3 * (1.5 / 2.5) * 255`; Pango (`0x0031`/`0x0035`) scales by `vth / 3.3 * (1.0 / 2.0) * 255`.
* **EEPROM Auto-Boot (`0xC2`):** U2Basic boots its FX2 firmware directly from its 128 Kbit I²C EEPROM (`M24128`) and enumerates directly with its final PID — **only the `.bin` FPGA bitstream is uploaded by the host** (no `.fw` file exists or is needed).
* **Hardware Mod Note (U2Basic → Plus):** U2Basic shares the DSLogic Plus PCB architecture; swapping to 256 Mbit `-6`/`-6A` SDRAM + changing only the PID byte in EEPROM (keeping the Pango security table intact!) unlocks Plus modes, though unshielded DuPont wires limit signal integrity above ~100 MHz.

### 2.2 `libsigrok4DSL` vs. Upstream `libsigrok` & Packaging Realities

| Feature | `libsigrok4DSL` (DSView) | Upstream `libsigrok` |
| :--- | :--- | :--- |
| U2Basic PIDs (`0029`, `0031`, `0035`) | **Full** | **None** (also rejects `iProduct = "USB-based DSL Instrument v2"`) |
| USB Wire Protocol | **DSL v2** (`CMD_CTL_WR`/`RD`, 25 `DSL_CTL_*` targets, TLV `DSL_setting`) | **DSL v1** (incompatible framing) |
| Pango `SECURITY` Handshake | **Full** (`dsl_secuCheck()`) | **None** (Pango boards won't capture without it) |
| FPGA Hardware RLE & Buffer Abort | **Full** | Broken / unhandled |
| Hardware Triggers | **16-stage advanced** + simple + serial + lane replication | Stage-0 simple only (half-mode trigger & 32-bit depth overflow bugs open in PRs `#327`/`#328`) |
| Sample Packet Layout | **Planar `LA_CROSS_DATA`** (64-sample per-channel blocks; leaves `unitsize` unset!) | Interleaved sample-major bytes |
| Windows Headless Bug | `libusb_get_pollfds()` breaks GLib `g_poll()` outside Qt unless patched with dummy `fd=-1` 10 ms poll source | N/A (doesn't support U2Basic) |

* **Windows USB Quirks:** U2Basic reports `iSerial = 0`, so Windows binds WinUSB per physical USB port; Windows Update occasionally hijacks VID `0x2A0E` with an `HP Printer(BIDI)` driver.
* **Bitstream Licensing (`MIT`!):** All prebuilt FPGA `.bin` bitstreams in [`DSView/res/`](https://github.com/DreamSourceLab/DSView/tree/master/DSView/res) are explicitly licensed under the **MIT License** ([`DSView/res/license.txt`](https://raw.githubusercontent.com/DreamSourceLab/DSView/master/DSView/res/license.txt)), meaning third-party open-source tools (even MIT/Apache/Rust ones) can legally bundle and redistribute the U2Basic bitstreams with attribution — while `DSView` and `libsigrok4DSL` themselves are **GPL-3.0-or-later**.
* **Clean-room Driver Feasibility:** The entire DSL v2 wire protocol is open in `dsl.h`/`dsl.c`/`command.c`. A standalone clean-room Rust (`nusb`) or C++ logic-only driver for U2Basic/Plus is **~1,000–2,000 LOC** (none exists yet; existing CLI tools like [`LISTENAI/dsview-cli`](https://github.com/LISTENAI/dsview-cli), [`fankai777/pydsview`](https://github.com/fankai777/pydsview), and [`chenyingchun0312/logic-agent`](https://github.com/chenyingchun0312/logic-agent) wrap patched `libsigrok4DSL`).

---

## 3. Chinese & Asian Forks and Projects

| Project | Repo | Base Codebase | Stack | License | Activity | Key Innovations | U2Basic Support |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| **DreamSourceLab DSView** | [`DreamSourceLab/DSView`](https://github.com/DreamSourceLab/DSView) | Hard fork of sigrok/PulseView (`libsigrok4DSL`) | C/C++, Python 3, Qt 5 | GPL-3.0+ | **Stalled** (Nov 2024; shifted to closed `DSWave`) | Official U2Basic/DSL host; Buffer+Stream, `.dsl` archives, LA+DSO | **Native Tier-1** |
| **Schildkroet DSView** *(via `mrehkopf/DSView`)* | [`Schildkroet/DSView`](https://github.com/Schildkroet/DSView) | Fork of DSView (`libsigrok4DSL`) | C/C++, Python 3, **Qt 6** (+Qt 5) | GPL-3.0+ | **Very Active** (Dec 2026) | Clean **Qt 6 + Wayland** port, `--headless`/`dsview-ctl` JSON-RPC, Catppuccin themes, DPO persistence, new/faster decoders, Inno Setup auto-WinUSB | **Native Tier-1** (best drop-in upgrade) |
| **PXLogic PXView** | [`PXLogic/PXView`](https://github.com/PXLogic/PXView) + [`PXLogic/libsigrok`](https://github.com/PXLogic/libsigrok) | DSView 1.3.1 UI re-architected onto **`libsigrok` 0.6.0 fork** | C/C++, Python 3, **Qt 6**, `mimalloc`, `nlohmann_json` | GPL-3.0+ | **Very Active** (`v1.6.8`, Dec 2026) | **215+ C-accelerated decoders (API v4)**, 89+ `libsigrok` drivers, HTTP MCP (`10110`) + WebSocket (`10430`), `--headless`, glitch histogram, hotplug reconnect | **Partial / Unverified** (adds U2Basic PIDs in `libsigrok` fork, lacks full DSView v2/Pango/trigger parity) |
| **Doukeyi-X ALL-LOGIC** | [`Doukeyi-X/ALL-LOGIC`](https://github.com/Doukeyi-X/ALL-LOGIC) | Fork of DSView (`libsigrok4DSL`) | C/C++, Python 3, **Qt 6** | GPL-3.0+ | **Active** (`v1.4.0`, Oct 2026) | Multi-vendor `libsigrok4DSL`: DSL + CH32H417 + Sipeed SLogic + PXLogic32U3 + ATK-Logic + nanoDLA; multithreaded `LA_CROSS_DATA` transpose; MCP server | **Native Tier-1** retained |
| **WeActStudio U3LogicAnalyzer** | [`WeActStudio/WeActStudio.U3LogicAnalyzer`](https://github.com/WeActStudio/WeActStudio.U3LogicAnalyzer) | Monolithic fork of PulseView + `libsigrok` + `sigrok-cli` (from Q2H2 OSHWHub CH32H417) | C/C++17, **Qt 6**, static `fluentui3style` | GPL-3.0+ | **Active** (Nov 2026) | Statically linked **Fluent UI `QStyle`**, bundled `u3logicanalyzer-cli`, zero-dep **C stdio MCP server**, clean `.dmg`/`.deb`/AppImage/NSIS packaging, auto-WinUSB libusb driver | **No** (drivers stripped to CH32H417/fx2/demo) |
| **Sipeed SLogic Suite** (`SLogicView`, `AllLogic`, `ngscopeclient`, `libslogic`) | [`sipeed/SLogic`](https://github.com/sipeed/SLogic) | Unified superproject wrapping PulseView (`slogicview`), DSView (`ALL-LOGIC`), `ngscopeclient`, `libsigrok` | C/C++, Qt, Vulkan (`ngscopeclient`) | GPL-3.0 / BSD-3 | **Very Active** (`v2.3.3`, Oct 2026) | Canonical `libslogic` core; **~5 ms bounded async USB transfer ring** fixing xHCI/usbfs drops; Windows `WaitForMultipleObjectsEx` fix; reworked dark PulseView UI; zero-Zadig WinUSB; 3.8x faster 4-ch decode | **No** (Sipeed PIDs only; top reference for USB streaming & UI) |
| **Sipeed SLogicWeb** | [`sipeed/SLogicWeb`](https://github.com/sipeed/SLogicWeb) | Custom browser MSO/LA | TypeScript, **WebGL2**, **WebUSB**, OPFS, **Pyodide** | GPL-3.0+ | **Very Active** (Dec 2026) | **O(bins) multi-resolution pyramid** uploaded as WebGL2 textures, crash-safe OPFS disk recording, 130+ unmodified sigrok decoders in Pyodide Worker, `.sr` v2 I/O | **No** directly (extensible via `DeviceProfile`/WebUSB or local WS bridge) |
| **Bitoscope** | [`megabyte1024/bitoscope`](https://github.com/megabyte1024/bitoscope) | From-scratch engine (CH569/FNIRSI focus) | C++23, **Vulkan**, Dear ImGui, Cap'n Proto, HDF5, LuaJIT | Open-source | **Active** | Out-of-process driver/decoder IPC, **4x–30x RLE/bus RAM compression** for 1B+ samples @ 5 Gbps, LuaJIT + C ABI decoders | **No** (strong post-Qt architecture reference) |
| **Alientek ATK-Logic** | [`alientek-openedv/atk-logic`](https://github.com/alientek-openedv/atk-logic) | Sigrok-derived custom Qt host | C++, Qt (QMake) | GPL-3.0+ | Dormant | DL16 vendor host (driver reverse-integrated into `ALL-LOGIC`) | **No** |
| **MuseLab nanoDLA** | [`wuxx/nanoDLA`](https://github.com/wuxx/nanoDLA) | Open FX2 hardware + upstream PulseView | Upstream sigrok / `fx2lafw` | GPL-2.0+/3.0 | Stable | Open-source alternative to pirated Saleae FX2 clones | **No** |
| **KingstVIS + Community** | Closed binary + [`KintstvisMcp`](https://github.com/andy-qingcai/KintstvisMcp) / `kingst-la2016` | Proprietary Qt host; open `libsigrok` driver & Python MCP | Proprietary Qt / Python / C | Proprietary / Open wrappers | Active community | TCP `23367` socket API + 28-tool MCP; open `libsigrok` driver for LA2016 | **No** |

---

## 4. International Direct Sigrok Forks & Cross-Language Ports

| Project | Repo / URL | Relationship to sigrok | Stack | License | Activity | Key Improvements | U2Basic Support |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| **PulseView2** | [`mrcodetastic/pulseview2`](https://github.com/mrcodetastic/pulseview2) | Direct fork of `pulseview` (submitted as `pulseview#142`) | C++17, **Qt 6** (`≥ 6.2`), `libsigrokcxx` | GPL-3.0+ | **Very Active** (`1.0.0`, Dec 2026) | Qt 6 + Win/macOS arm64/Ubuntu CI builds; live hover pulse HUD; overview minimap; searchable Protocol Decoder Table; "Compress Idle Intervals"; pixel-bucketed LOD annotations; ZIP `.pv2` workspaces | Only if paired with a U2Basic-capable `libsigrok` |
| **nemanjan00/libsigrok** | [`nemanjan00/libsigrok`](https://github.com/nemanjan00/libsigrok) | Drop-in `libsigrok` aggregator fork | C / C++ | GPL-3.0+ | **Active** (2026) | Merges `saleae-logic-pro`, Sipeed SLogic, DSLogic U3Pro16/32 & Rigol DHO/MHO fixes while keeping `libsigrokcxx` ABI | Legacy/U3Pro fixes only (no U2Basic) |
| **victorstoica114/pulseview** | [`victorstoica114/pulseview`](https://github.com/victorstoica114/pulseview) | Fork of `pulseview` & `libsigrok` | C++ / Qt | GPL-3.0+ | **Active** (Dec 2026) | FNIRSI DLA-32 Plus driver, generator controls, decoder lifetime & OOM fixes | No |
| **SmuView** | [`knarfS/smuview`](https://github.com/knarfS/smuview) | Official sister GUI on `libsigrokcxx` | C++ / Qt 5 + `pybind11` | GPL-3.0+ | **Active** (Nov 2026) | PSU/DMM/SMU/LCR bench automation (`SmuScript`), live XY plots | No (not an LA GUI) |
| **oxrok & oxrok-ui** | [`oxrok/oxrok`](https://github.com/oxrok/oxrok) | **Clean-room Rust rewrite** of `libsigrok`, `sigrok-cli`, `libsigrokdecode`, + GUI | Pure Rust (`nusb`, `egui`, RustPython / PyO3) | GPL-3.0+ | **Very Active** (`v0.3.0-alpha.9`, Dec 2026; 1,599 commits) | Zero C sigrok deps; 91 driver modules; **all 111 `libsigrokdecode` 0.5.3 PDs natively ported to Rust** + Python fallback; extended triggers; `oxrok mcp`; USB/IP emulator harness. *(Caveat: bulk-translated via LLM; only ~8 drivers verified on real hardware)* | Only legacy DSL v1 ported so far (needs ~1.5k LOC DSL v2/Pango driver) |
| **Edgewise** | [`mtharrison/edgewise`](https://github.com/mtharrison/edgewise) | Independent LA (`.sr` I/O, `fx2lafw`, `sigrok-cli` fallback) | Rust (`nusb`) + Electron/React | **MIT** | **Active** (2026) | 32-ary summary trees (60 fps), 9 fast native Rust decoders, one-click signal auto-ID, Myers cross-capture diffing, timing contracts, causal pipeline tracer | Via CLI subprocess or new `nusb` driver |
| **WebScope** | [`manicken/WebScope`](https://github.com/manicken/WebScope) | Fork of Edgewise; browser UI + WS capture server | Vanilla JS + **Pyodide WASM** + Node/Rust backend | Dual GPL-3.0 & MIT | **Active** (2026) | Runs unmodified single & stacked sigrok Python PDs client-side in Pyodide + **stackable JS HLAs** on top of `OUTPUT_PYTHON`; remote Pi capture | Easy via `dsview-cli` / Rust backend |
| **LISTENAI/dsview-cli** | [`LISTENAI/dsview-cli`](https://github.com/LISTENAI/dsview-cli) | Headless Rust CLI wrapping `libsigrok4DSL` + `libsigrokdecode4DSL` | Rust + C FFI | GPL-3.0+ | **Active** (PR #12 adds `0x0035`) | True `sigrok-cli` equivalent for DSLogic hardware; exports CSV/VCD/DSL + runs protocol decoders | **Yes** (`0029`/`0031`, `0035` via PR #12) |
| **pydsview** | [`fankai777/pydsview`](https://github.com/fankai777/pydsview) | Python `cffi` wrapper over patched `libsigrok4DSL` | Python + C shim | GPL-3.0+ | **Active** | Bundles Windows DLL + all 3 MIT U2Basic bitstreams + Windows headless `fd=-1` poll fix; outputs NumPy/CSV/VCD/DSL | **Yes (all 3 revs)** |
| **KenosInc/sigrok-mcp-server** | [`KenosInc/sigrok-mcp-server`](https://github.com/KenosInc/sigrok-mcp-server) | Go stdio MCP wrapper over `sigrok-cli` | Go 1.25+ | **MIT** | **Active** (Nov 2026) | 11 structured MCP tools for AI agents (inspired WeAct's C MCP server) | Only if pointed at a U2Basic-capable CLI |
| **NeoSigrok** | [`philipmohr.de/neosigrok`](https://philipmohr.de/neosigrok/) | Native macOS Apple Silicon GUI over C `libsigrok` via Rust FFI | Rust + Tauri 2 + React | GPL-3.0 planned | WIP (unreleased) | Self-contained macOS bundle + Rust change-mask pyramid (~3% overhead) | Same as `libsigrok` |
| **Iguazu** | [`signalspec/iguazu`](https://github.com/signalspec/iguazu) | Offline viewer converting `.sr` → chunked `.izs` | Rust (`egui` + WASM) | **MPL-2.0** | **Active** | Streamable random-access `.izs` format, rich packet schemas, spectrograms | Offline `.sr` only |

---

## 5. Non-Sigrok Open-Source Logic Analyzers & High-Performance Waveform Viewers

### 5.1 Full Open-Source Mixed-Signal & Logic Analyzer Suites

| Project | Repo | Stack | License | Activity | Architectural Strengths & Integration Notes |
| :--- | :--- | :--- | :--- | :--- | :--- |
| **ngscopeclient / libscopehal** | [`ngscopeclient/scopehal-apps`](https://github.com/ngscopeclient/scopehal-apps) | C++20, Dear ImGui, **Vulkan 1.2** compute shaders | **BSD-3-Clause** (bridge dual BSD/GPL) | **Very Active** (Dec 2026) | GPU-rendered `AcceleratorBuffer` (up to 4 gigapoints), DAG filter/decoder graph, native C++ decoders. Has `scopehal-sigrok-bridge` (`libsigrok4DSL` over TCP `twinlan`) isolating GPL, but bridge suffers bitrot & buffered-only/single-edge limits. |
| **gusmanb/logicanalyzer** | [`gusmanb/logicanalyzer`](https://github.com/gusmanb/logicanalyzer) | C# / .NET, Avalonia UI, `pythonnet` | GPL-3.0 | **Active** (5.1k stars; v6.5 2025–2026) | Great RP2040/RP2350 burst/daisy-chain UX + clean-room C#→Python bridge running non-stacked sigrok `pd.py` decoders. Uncompressed `UInt128[]` + CPU `DrawingContext` isn't built for 100M+ streaming samples. |
| **Scopy (v2)** | [`analogdevicesinc/scopy`](https://github.com/analogdevicesinc/scopy) | C++, **Qt 6**, Qwt, GNU Radio, `libiio`, `libsigrokdecode` | GPL-3.0 | **Very Active** (`v2.2.1`, 2026) | Clean Qt 6 plugin architecture, `--script` CLI + opt-in MCP server, embeds `libsigrokdecode` with mixed-signal overlay; heavy `libiio`/GNU Radio coupling. |
| **Tickwave** | [`Escapement-Project/tickwave`](https://github.com/Escapement-Project/tickwave) | Rust (`egui` + WASM + Web Custom Elements) | **Apache-2.0 / MIT** | **Active** (`v0.2.0`, Dec 2026) | Block-indexed `.tickwave` streaming format (imports `.sr`/VCD/Saleae) + **turn-based, checkpointed protocol decoder host** (`crates/decode`) enabling non-blocking windowed decoding at any timestamp. |

### 5.2 Modern Waveform Viewers (Rendering & Memory Blueprints)

| Viewer | Repo | UI / GPU Stack | Data Engine | License | Performance Pattern Worth Borrowing |
| :--- | :--- | :--- | :--- | :--- | :--- |
| **Surfer** | [`surfer-project/surfer`](https://gitlab.com/surfer-project/surfer) | Rust, `egui`/`eframe` (Native + WASM + VS Code) | `wellen` (Rust, BSD-3) | **EUPL-1.2** | Lazy per-signal LZ4/delta decompression + cached `generate_draw_commands` per viewport |
| **Weft** | [`lukad/weft`](https://github.com/lukad/weft) | Rust, **GPUI** (Vulkan/Metal) | `wellen` | **Apache-2.0 / MIT** | Opens 720 MB / 50M-change VCD in ~350 ms; native GPU-accelerated retained UI + external decoder executables |
| **WaveCrux** | [`Ferrite-Engineering/wavecrux`](https://github.com/Ferrite-Engineering/wavecrux) | Flutter (Desktop/Web/Mobile) | `wellen` (`dart:ffi`/WASM) | **Apache-2.0** (Open Core) | Gold-standard **`wavecrux-sigrok-bridge`**: spawns GPLv3 `libsigrokdecode` in a separate process over JSON pipes with CI symbol-leak verification (`nm`/`dumpbin`) |
| **NovyWave** | [`NovyWave/NovyWave`](https://github.com/NovyWave/NovyWave) | Rust, Tauri + **Fast2D** (WebGPU/WebGL via `lyon`) | Native Rust / Wasmtime | **MIT** | Peak-preserving per-pixel decimation so 1-sample glitches never disappear when zoomed out |
| **VaporView** | [`Lramseyer/vaporview`](https://github.com/Lramseyer/vaporview) | TypeScript VS Code, single HTML5 Canvas | `wellen` WASM Worker | **GPL-3.0** | Replaced SVG DOM with single merged Canvas fed asynchronously by WASM worker |

### 5.3 Protocol Decoder & UX Lessons (Including Saleae Logic 2 Benchmark)

To surpass stock PulseView / DSView, modern tools converge on **five UX & architecture pillars**:
1. **O(bins) Multi-Resolution Summary Pyramid on Ingest** (`SLogicWeb`, `Edgewise`, `NeoSigrok`, `NovyWave`): Never iterate raw transitions per frame; store packed min/max/edge pyramids so zooming across 100M+ samples stays locked at 60–120 fps without hiding 1-sample glitches.
2. **Two-Tier Protocol Decoding (Native Fast Core + Python/JS HLAs + `libsigrokdecode` Compatibility):** Compiled Rust/C decoders for high-rate everyday buses (`oxrok`, `PXView`, `Edgewise`) + Saleae-style lightweight **High-Level Analyzers (HLAs)** (`WebScope` JS HLAs) + compatibility with sigrok's 130+ Python decoders (either direct GPL linking, RustPython, Pyodide, or `wavecrux-sigrok-bridge` subprocess isolation).
3. **Checkpointed / Windowed Non-Blocking Decoding (`tickwave`):** Resume decoding from periodic state checkpoints near the visible viewport instead of freezing the UI while linearly re-decoding 50M samples under CPython's GIL.
4. **Synchronized Searchable Transaction Table & Capture Intelligence:** Live hover pulse HUD (`pulseview2`), synchronized searchable Protocol Table with `0x`/`0b` smart filtering (Saleae / `pulseview2`), capture diffing & timing contracts (`Edgewise`), and `.pv2`-style self-contained workspace archives.
5. **First-Class Headless CLI + Script/MCP API:** Unified core library powering both the GUI, a `sigrok-cli`-compatible CLI, and an MCP/JSON-RPC control server (`Schildkroet/DSView`, `PXView`, `WeActStudio`, `oxrok`).

---

## 6. Strategic Options for Building Our Project (With DSLogic U2Basic First-Class Support)

| Path | Approach | Pros | Cons / Risks | Best Fit If... |
| :--- | :--- | :--- | :--- | :--- |
| **Option A: Modernize & Amalgamated Qt 6 Fork** *(Base: `Schildkroet/DSView` or `Doukeyi-X/ALL-LOGIC`)* | Fork `Schildkroet/DSView` (Qt 6 + Tier-1 U2Basic + JSON-RPC/headless), pull in ideas/code from `WeActStudio` (`fluentui3style`, C MCP), `pulseview2` (hover HUD, `.pv2`, LOD decoder table), `PXView` (C-accelerated decoders), and `sipeed/libslogic` (USB async ring fixes). | **Day-1 100% working DSLogic U2Basic** (all 3 revs, 16-stage triggers, RLE, Buffer+Stream); proven GPL-3.0 ecosystem; lowest risk to ship fast. | Inherits C++/Qt/CMake/GLib/Python complexity and legacy `libsigrok4DSL` `LA_CROSS_DATA` architecture; CPU-bound Qt painting unless refactored. | You want a rock-solid, dramatically improved daily-driver GUI + CLI for your U2Basic quickly, with incremental architectural upgrades. |
| **Option B: Rust-First Sigrok Amalgamation** *(Base: `oxrok` + clean-room DSL v2 `nusb` driver + `egui`/`wgpu` pyramid viewer)* | Build on or fork `oxrok` (or pair a new clean-room Rust DSL v2 driver + `oxrok` decoders with `tickwave` / `egui` + `wgpu` pyramid rendering & MIT U2Basic `.bin` bitstreams). | Single-binary Rust build (zero Qt/Boost/GLib/SWIG/Python-C-API pain); **111 native Rust decoders** (no GIL!) + Python fallback; cross-platform `nusb` USB; unified CLI + GUI + MCP; GPU rendering at 100M+ samples. | Requires writing & bench-testing the **~1,500 LOC DSL v2 + Pango `SECU` driver** on your physical U2Basic (high reward, real hardware testing needed); `oxrok`'s LLM-ported drivers need audit where used. | You want a clean, fast, modern next-gen open-source replacement for both `sigrok-cli` and `PulseView` in Rust, using your U2Basic as the first hardware-verified Tier-1 device. |
| **Option C: Decoupled Browser / Tauri WebGPU Hybrid** *(Base: `SLogicWeb` / `WebScope` + Rust `nusb` or `dsview-cli` backend)* | Local lightweight Rust daemon (driving U2Basic via `libsigrok4DSL` or native `nusb`) streaming chunks over WebSocket/IPC to a WebGL2/WebGPU UI (`SLogicWeb` pyramid + `WebScope` Pyodide & JS HLAs + `Edgewise` diffing). | Gorgeous modern UI velocity (TypeScript/WebGL2), zero-install remote capture (e.g., Raspberry Pi on the bench → laptop browser), native JS HLAs + full sigrok Python decoders via Pyodide. | Browser/Electron/Tauri memory & WebSocket serialization overhead at peak streaming rates; two-language stack (Rust + TS). | You prioritize modern Saleae-class UI/UX, rapid iteration, remote bench capture, and scriptable JS HLAs. |
| **Option D: Upstream-Friendly Driver + Viewer Bridge** *(Patch `PXView` / `nemanjan00/libsigrok` + `pulseview2` or `WaveCrux`)* | Port full DSL v2 + Pango U2Basic support into `libsigrok` (`PXLogic/libsigrok` or `nemanjan00/libsigrok`) so `pulseview2`, `sigrok-cli`, and `WaveCrux`/`ngscopeclient` all gain U2Basic support. | Helps the broadest upstream community; unlocks `pulseview2` and `sigrok-cli` natively. | Medium-high friction mapping DSL v2's planar blocks, 16-stage triggers, and RLE onto upstream `libsigrok`'s older C abstractions; doesn't fix PulseView's core rendering engine alone. | You want maximum community upstream impact rather than owning a standalone flagship app. |
