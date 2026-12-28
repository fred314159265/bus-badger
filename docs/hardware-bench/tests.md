# Tests

To see the list for your analyzer (it assumes two Picos of the newer type):

```bash
cargo run --release -p bus-badger-bench -- list --suite full
```

Every test compares the whole capture with the signal that was played, edge by edge on every channel. Triggers, glitches and decoders are checked on top of that, and only if the capture itself is right. So a FAIL in `decode/` whose first line is about edges is not the decoder's fault.

## Groups

| Group | What is played and captured | What must be right |
|---|---|---|
| `integrity/` | Random pulses on all channels, in every mode at every rate from 20 kHz. `-longest` fills the whole memory, or streams for 5 seconds or 200 million samples | No sample lost, repeated or on the wrong channel; the sample rate; no channel later than the others |
| `channels/` | The same with only some channels switched on: the last, a mix, all odd ones | The right channels, in the right order |
| `rle/` | Hardware compression, up to twice what the memory holds uncompressed | The same data. A capture may end when the memory is full, but not earlier than without compression, and not because of a USB fault |
| `threshold/` | Threshold from 0.8 V to 2.3 V, and 4.5 V | The signal is seen; at 4.5 V all channels are low |
| `trigger/` | Rising, falling, either edge, high and low on the first, a middle and the last channel; levels that are there from the start; an edge while another channel is high; three stages; the third occurrence; 0, 10, 50 and 90 % before the trigger; with compression | Triggers on the right event although similar ones come first; the position in the capture |
| `recovery/` | A capture right after one whose trigger never came; 50 captures in a row | The wait ends with a timeout, not another error; every capture is complete and correct |
| `glitch/` | Normal pulses mixed with glitches of 1.4 samples, but at least 53 ns | The glitch search finds each one, with the right width and level, and nothing else |
| `decode/` | Protocol traffic, see below | Every frame: type, start, contents, warnings and errors; nothing invented |
| `two-clocks/` | Pico A on D0–D7 and Pico B on D8–D15, unrelated in time | Both are recorded correctly |
| `random/` | Random mode, rate, channels, length and compression | As `integrity/` |

## Protocols

| Decoder | Good traffic | Errors sent on purpose |
|---|---|---|
| UART | 9600 baud to 3 Mbaud; 5, 7, 8 and 9 data bits; even, odd and no parity; 1 and 2 stop bits; MSB first; inverted | Wrong parity, missing stop bit, break |
| SPI | All 4 modes, 100 kHz to 7.5 MHz, words of 8 to 32 bits, LSB first, CS active high | Transfers that end in the middle of a word |
| I2C | 10 kHz to 1 MHz, writes, reads, repeated start, 7- and 10-bit addresses | No acknowledge, a byte cut short |
| CAN | 125 kbit/s to 1 Mbit/s, both id lengths, remote frames, much bit stuffing | Wrong CRC, no acknowledge, wrong form |
| CAN FD | Up to 5 Mbit/s data rate, 0 to 64 bytes, with and without rate switching | Wrong CRC, no acknowledge |
| 1-Wire | Standard and overdrive | No device present |
| I2S | Philips, left- and right-justified, 16 to 32 bits | |
| SWD | 100 kHz to 4 MHz, line reset, JTAG-to-SWD, reads and writes | `WAIT`, `FAULT`, wrong parity |

## Suites

| Suite | Tests (DSLogic U2Basic / 8-channel FX2) | Use it |
|---|---|---|
| `smoke` | 44 / 24 | After a change, and to try the bench |
| `full` | 199 / 93 | Before a release, and after a change to a driver |
| `soak` | 259 / 153 per round | Overnight, with `--minutes` |

The captures of a `full` run take about 2 minutes on a DSLogic and half a minute on an FX2. Sending the signals and checking the results comes on top; how long that takes on real hardware has not been measured yet.

## Seeds

The random part of every signal depends only on the seed and the name of the test. The same seed gives the same signals on every computer, and adding a test does not change the others. `soak` with `--minutes` uses the next seed for every round. To repeat round 7 of a run that started with seed 1, use `--seed 7`.

## Manual checks

These need hands, or the desktop app, and are not automated. Do them before a release:

- [ ] Unplug the analyzer during a long stream (`integrity/…-longest`). The capture ends with a clear message, and what was recorded until then is kept.
- [ ] Plug it in again. The next capture works without restarting anything.
- [ ] Unplug the analyzer while it waits for a trigger. The wait ends with a clear message.
- [ ] Start a capture while another program uses the analyzer. The message says so.
- [ ] Let the computer sleep during a capture and wake it up. The app is usable afterwards.
- [ ] In the desktop app: capture, change rate and mode, capture again, stop a continuous capture. Compare with a `.sr` file from the bench.
- [ ] FX2 analyzers: the first capture after plugging in, when the firmware is uploaded.
