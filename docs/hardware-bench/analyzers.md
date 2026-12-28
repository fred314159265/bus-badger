# Setup for each analyzer

All analyzers are wired the same way: GP*n* to channel *n*, as shown in [wiring.md](wiring.md). This page covers what differs. The bench reads modes, rates and channel counts from the driver, so you do not have to configure anything.

| Analyzer | Channels to wire | Threshold tests | Hardware trigger | Resistors |
|---|---|---|---|---|
| [DSLogic Plus](#dslogic-plus-and-u2basic) | D0–D15 | yes | yes | recommended |
| [DSLogic U2Basic](#dslogic-plus-and-u2basic) | D0–D15 | yes | yes | recommended |
| [8-channel "24 MHz" clones, sigrok 8ch](#8-channel-fx2-analyzers) | D0–D7 | no | no, in software | needed |
| [USBee AX, USBee SX](#usbee-ax-sx-and-dx) | D0–D7 | no | no, in software | needed |
| [16-channel FX2, sigrok 16ch](#16-channel-fx2-analyzers) | D0–D15 | no | no, in software | needed |
| [USBee DX](#usbee-ax-sx-and-dx) | D0–D15 | no | no, in software | needed |
| [CY7C68013A development board](#cy7c68013a-development-boards) | D0–D15 | no | no, in software | needed |

`cargo run --release -p bus-badger-bench -- devices` shows which one you have.

## DSLogic Plus and U2Basic

- Wire channels 0–15 of the probe leads to D0–D15 in the tables.
- Connect as many of the ground leads as you can, at least two. At 100 MHz and above this matters more than anything else.
- Leave the clock and trigger leads (`CLK`, `TI`, `TO` or similar) unconnected.
- The bench sets the threshold to 1.5 V, about half of the Pico's 3.3 V.
- The U2Basic goes up to 100 MHz. The Plus has two faster modes that use only the first channels: D0–D7 at 200 MHz and D0–D3 at 400 MHz.
- Use a USB port of the computer itself, not a hub. Streaming at the highest rates needs all of USB 2.0.

| Model | Revision | USB id | Threshold range | Memory |
|---|---|---|---|---|
| Plus | 1 (Spartan-6) | `2a0e:0020` | up to 5 V | 256 Mbit |
| Plus | 2 (PGL12) | `2a0e:0030` | up to 2.5 V | 256 Mbit |
| Plus | 3 (PGL12-2) | `2a0e:0034` | up to 2.5 V | 256 Mbit |
| U2Basic | 1 (Spartan-6) | `2a0e:0029` | up to 5 V | 64 Mbit |
| U2Basic | 2 (PGL12) | `2a0e:0031` | up to 2.5 V | 64 Mbit |
| U2Basic | 3 (PGL12-2) | `2a0e:0035` | up to 2.5 V | 64 Mbit |

Revisions 2 and 3 cannot be set above the signal, so the test `threshold/4.5V` does not exist for them.

## FX2 analyzers in general

These boards connect the analyzer's inputs to the FX2 chip directly or through a simple buffer. That has three consequences:

- **Fit the resistors.** If the analyzer has no power and a Pico still drives it, current flows into the inputs.
- **Plug the analyzer in first and unplug it last.**
- The threshold is fixed, so the threshold tests do not exist.

**Firmware.** Most of them need firmware each time they are plugged in. Bus Badger uploads it, but you have to install it once: `cargo run --release -p bus-badger-cli -- firmware install`.

The upload happens at the first `check` or `run`, not with `devices`. The analyzer then disconnects and comes back, sometimes with another USB id, and the bench waits for it. If you use `--device`, look up the id again with `devices` afterwards.

**Trigger.** The computer looks for the trigger in the data, so the trigger tests check Bus Badger and not the analyzer.

**Rates.** At most 24 MHz with 8 channels and 12 MHz with 16. Some fast decoder tests are skipped for that reason.

### 8-channel FX2 analyzers

USB ids `0925:3881` (the small "24 MHz 8CH" boxes) and `1d50:608c`.

- Wire pins 1–10 of Pico A only.
- **Check how the channels are labelled.** Many boxes count from `CH1` to `CH8`. Then `CH1` is D0 and `CH8` is D7.
- Leave the `CLK` pin and any `5V` or `VCC` pin unconnected.

### 16-channel FX2 analyzers

USB ids `0925:3882` and `1d50:608d`.

- Wire all 16 channels. If the box counts from 1, then `CH1` is D0 and `CH16` is D15.
- If D0–D7 work and D8–D15 are always low, the box may really have 8 channels.

### USBee AX, SX and DX

USB ids `08a9:0014` (AX), `08a9:0009` (SX) and `08a9:0015` (DX).

- AX and SX: signals 0–7 are D0–D7. Leave analog inputs unconnected.
- DX: signals 0–F are D0–D15. Leave the two analog inputs unconnected.
- Leave `TRG` and `CLK` unconnected.

### CY7C68013A development boards

USB id `04b4:8613` (a board without its own EEPROM contents).

| Board pin | Channel | Board pin | Channel |
|---|---|---|---|
| PB0–PB7 | D0–D7 | PD0–PD7 | D8–D15 |

- The pins may be labelled `FD0`–`FD15` instead; `FD`*n* is D*n*.
- The chip runs at 3.3 V. Do not connect the board's `5V` or `3V3` pins to a Pico.
- Bus Badger treats this board as a 16-channel analyzer.

## Another analyzer

Any analyzer with a Bus Badger driver works without changes to the bench, as long as the driver names its channels `D0`, `D1` and so on, or returns all of them. The tests are made from the capabilities that the driver reports. Add a simulated version in `crates/bench/src/rig.rs` (`simulated_device`) so that the automatic tests cover it, and a section here.
