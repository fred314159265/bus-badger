# Design

The code is in `crates/bench`.

| File | Task |
|---|---|
| `signal.rs` | Patterns: levels of 16 pins and how long they last, in cycles of 6.67 ns |
| `encode/` | Turns protocol traffic into patterns, and lists the frames a decoder must report |
| `integrity.rs` | Random pulses |
| `suite.rs` | The list of tests, made from the analyzer's capabilities |
| `rig.rs`, `pico.rs` | The real bench and the simulated one |
| `firmware/player.py` | Plays patterns on the Pico |
| `align.rs` | Compares a capture with its pattern |
| `judge.rs` | Checks triggers, glitches, frames and wiring |
| `run.rs`, `main.rs` | Runs the tests, reports, compares |

## Decisions

**The Pico only plays; the computer does the thinking.** A Pico with a UART program would send what *it* believes to be a UART signal, with its own rounding and bugs. Here it plays a list of levels and durations, and every edge is known to one clock cycle. A new test needs no new firmware.

**MicroPython instead of our own firmware.** Users install an official file once and need no toolchain. The timing does not depend on Python: the PIO hardware plays the pattern, and DMA feeds it. If the DMA ever came too late, the PIO would notice, and the test would be INCONCLUSIVE.

**Compare the raw capture before anything else.** If a decoder reports the wrong byte, the first question is whether the capture was right. The bench always answers that first.

**Encoders are independent of the decoders.** They share no code. To keep a common misunderstanding from going unnoticed, `tests/encoders_vs_real_captures.rs` compares the encoders with recordings of real devices, whose contents were determined by sigrok.

**A pattern for a trigger starts when the analyzer waits.** The driver reports that it waits for the trigger, and 0.2 seconds later the Pico plays. The command-line program does not say when it is ready, so with `--via-cli` the bench waits 4 seconds instead.

**Tests come from the capabilities.** A new analyzer, mode or rate is tested as soon as its driver reports it.

## How a capture is compared

The Pico and the analyzer have separate clocks, and a capture starts at a random point of the repeating pattern. So the sample number of an edge is a straight line of its time in the pattern, with unknown start and a slope that is known to 200 ppm.

Sampling delays every edge by up to one sample. In a correct capture all edges therefore lie in a band one sample wide. If samples were lost or repeated, the edges after that point lie on a shifted line, and the band becomes too wide. `align.rs` finds the position in the pattern, pairs up all edges, and measures the band separately for rising and falling edges of every channel. It allows 1.05 samples plus 5 ns for differences in delay. With random signals it also compares the average delay of the channels, which finds a channel that is late by less than one sample.

## What it can and cannot detect

`tests/fault_detection.rs` measures this with simulated faults. Runs are 8 channels and 60,000 samples:

| Fault | Up to 100 MHz | 200 MHz | 400 MHz |
|---|---|---|---|
| 4 or more samples lost or repeated | always | always | always |
| 2 samples | always | always in these runs | about half |
| 1 sample | in these runs, but not guaranteed | rarely | no |

- One lost sample can look like a small difference between the two clocks. Real faults are much larger: USB packets are 512 bytes.
- 5 ns are two samples at 400 MHz. That is the price of tolerating ordinary wires.
- The loss of exactly one repetition of the pattern is invisible. The patterns are longer than a USB packet and not a round number of samples.
- The shortest pulse is 53 ns. Shorter ones would test the wires.
- Analog properties such as input capacitance, bandwidth or overvoltage are not tested, and the threshold only roughly.
- If the Pico had a gap while it plays a pattern once (the trigger tests), it could not tell, and the test would blame the analyzer. With repeating patterns it can.
- Of a decoded frame, the end is not checked, and the start only to within about a bit or, for I2S, a word.
- Decoders: not covered are SPI without chip select or with one data line, I2C 10-bit reads, I2S with other bit orders or clock edges and its error frames, CAN stuff errors, and SWD with a bad request or bad write data.
- Glitch search: only the mode with a maximum width; not single samples or the comparison with the usual width.
- Also not covered: memory limits and disk spooling, external clock, input filter, continuous capture until the user stops it, protocols on real open-drain buses, and the desktop app.

## Safety

- A Pico's pins are off after power-up, after `stop`, and after 15 seconds without a command. If the bench crashes, the wires are released.
- All Picos are switched off before any pattern is loaded, and the bench refuses to let two of them drive one channel.
- Patterns are sent with a checksum. A damaged one is not played.
- Early RP2350 chips (stepping A2, erratum E9) can hold an input at about 2 V. The bench only uses outputs, and switches the input circuits off.

## What has been tested

| Part | How |
|---|---|
| Comparison, checks, reports | Automatic tests with a simulated bench, with and without faults; all suites pass on five simulated analyzers. The simulation has the real drivers check every capture setting |
| Encoders | Against recordings of real devices |
| Player and serial protocol | On real MicroPython 1.29.0 in an emulator of the RP2040: 400,000 steps exact to the cycle, no gap between repetitions, pins off after `stop` |
| **Not yet: a real Pico 2** | The player's RP2350 settings, the pattern length it can hold |
| Capture settings | The captures of the `full` suite (188 at that time) made on a DSLogic U2Basic (revision 1) with nothing connected: every setting is accepted, every capture without a trigger is complete, and triggers on edges time out as they should |
| **Not yet: a signal on a real analyzer** | The accuracy allowed for trigger positions, wire delays at 200 and 400 MHz |

If a limit turns out to be too tight on real hardware, change it where it is defined (`Tolerance` in `align.rs`, the trigger check in `judge.rs`) and write down why.

## Later

- Let the Pico's own UART, SPI and I2C hardware talk, for traffic we did not generate ourselves.
- Real SWD between the two Picos.
- Pico B as an independent witness that records what Pico A plays.
- Unplugging by a USB hub that can switch its ports off.
