# Wiring

## Parts

| Part | Quantity | Notes |
|---|---|---|
| Raspberry Pi Pico 2, with headers | 1 or 2 | The first Pico also works, with shorter test signals. The bench runs it at 150 MHz, more than the 133 MHz it was first specified for, and raises its core voltage to 1.15 V for that. |
| Logic analyzer | 1 | See [analyzers.md](analyzers.md). |
| Resistors, 330 Ω | 8, 16 or 24 | One per wire that carries a signal: 8 or 16 for Pico A, 8 more for Pico B. 220 Ω is fine for Pico A, 470 Ω for Pico B. Do not go lower. |
| Breadboard and jumper wires | | Under about 15 cm; shorter is better at 100 MHz and above. |
| USB data cables | 1 per board | Some cables only charge. |

The bench needs one Pico. The second adds a test with two unrelated clocks and needs a 16-channel analyzer.

**What the resistors are for.** They limit the current when two outputs meet through a wrong wire, or when a Pico drives a board that has no power. They also damp ringing. They protect against a short mistake, not for hours: with all channels high, a Pico can still push more current into an unpowered analyzer than it should. That is why rule 4 matters as well. With a DSLogic and a single Pico you can start with plain wires. Fit them if you use two Picos or an FX2 analyzer.

## Rules

1. **Connect ground first**, with at least two wires. Without a common ground nothing works reliably.
2. **Never connect 3V3, VBUS or VSYS.** Every board is powered by its own USB cable.
3. **Unplug USB before changing wires.**
4. **Give the analyzer power first and take it away last.** With two Picos, plug in both before you start a test, and unplug both together.
5. **Connect nothing else** to the Pico pins that are in use. The bench drives all of them.
6. The signals are 3.3 V. Do not use an analyzer or level shifter that needs 5 V signals.

## One Pico

![One Pico wired to a logic analyzer](one-pico.svg)

Pin numbers count from the USB end, down the left side with the USB connector at the top. All the wires are on that side.

| Pico A pin | Name | Analyzer | | Pico A pin | Name | Analyzer |
|--:|---|---|---|--:|---|---|
| 1 | GP0 | D0 | | 11 | GP8 | D8 |
| 2 | GP1 | D1 | | 12 | GP9 | D9 |
| 3 | GND | GND | | 13 | GND | GND |
| 4 | GP2 | D2 | | 14 | GP10 | D10 |
| 5 | GP3 | D3 | | 15 | GP11 | D11 |
| 6 | GP4 | D4 | | 16 | GP12 | D12 |
| 7 | GP5 | D5 | | 17 | GP13 | D13 |
| 8 | GND | GND | | 18 | GND | GND |
| 9 | GP6 | D6 | | 19 | GP14 | D14 |
| 10 | GP7 | D7 | | 20 | GP15 | D15 |

For an analyzer with 8 channels, wire only the left half of the table (pins 1–10).

Put each resistor close to the Pico, between its pin and the wire to the analyzer.

## Two Picos

![Two Picos wired to a logic analyzer](two-picos.svg)

Pico A stays exactly as above. Pico B goes to D8–D15 as well:

| Pico B pin | Name | Analyzer |
|--:|---|---|
| 1 | GP0 | D8 |
| 2 | GP1 | D9 |
| 3 | GND | GND |
| 4 | GP2 | D10 |
| 5 | GP3 | D11 |
| 6 | GP4 | D12 |
| 7 | GP5 | D13 |
| 8 | GND | GND |
| 9 | GP6 | D14 |
| 10 | GP7 | D15 |

So D8–D15 have a wire from each Pico. The bench never lets both drive the same channel: a Pico switches its pins off when it starts, when it is told to stop, and when it hears nothing from the computer for 15 seconds. The resistors are the second line of defence, so do not leave them out here.

You do not have to mark the boards. The wiring check finds out which is which.

## Check it

```bash
cargo run --release -p bus-badger-bench -- check
```

If it lists problems, see [troubleshooting.md](troubleshooting.md).
