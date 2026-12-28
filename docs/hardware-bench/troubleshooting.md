# Troubleshooting

## Nothing is found

| Message | What to do |
|---|---|
| `no logic analyzer found` | Run `bus-badger-cli doctor`. It names the usual causes: driver, permissions, missing firmware. |
| `no Pico with MicroPython found` | Is it a data cable? Is MicroPython installed ([step 1](README.md#1-put-micropython-on-each-pico-once))? If a USB drive appears, the Pico is waiting for its firmware. |
| `could not open …` | Close Thonny and other serial programs. On Linux, check that you are in the `dialout` group. |
| `MicroPython did not answer` | Unplug the Pico and plug it in again. If that does not help, install MicroPython again. |
| `more than two Picos found` | Other MicroPython boards are connected. Name the right ones: `--pico PORT --pico PORT`. |
| `several analyzers are connected` | Choose one with `--device ID`. |

## The wiring check lists problems

| Message | Likely cause |
|---|---|
| Every channel is always low | No ground connection, or the analyzer's leads are not plugged in completely |
| One channel is always low or high | That wire is loose, or its resistor is missing |
| `D2 shows GP9` and `D9 shows GP2` | These two wires are swapped |
| `D1 shows GP0`, `D2 shows GP1`, … | The analyzer counts from 1, and the wires are shifted by one |
| Two neighbours show `something else` | They touch, often on the breadboard |
| `Pico B: D8 …`, while Pico A is fine | The wire between Pico B and that channel |
| Many channels show `something else` | Bad ground connection; use more and shorter ground wires |

## Tests fail

Start with the group that fails and the first line of the message. Later lines are often a consequence.

| What fails | Likely cause |
|---|---|
| `integrity/` only at 100 MHz and above, single edges missing or extra | Signal quality: shorter wires, more ground wires, the resistors |
| `integrity/stream-…` at the highest rates, "the capture ended early" or "samples are missing" | USB is too slow: use a port on the computer itself, close other programs. If it still happens at rates the analyzer is specified for, it is a bug. |
| "about 512 samples are missing", or another round number | A lost block. This is what the bench is looking for. |
| "sample rate is off" | Wrong clock setting in the driver, or a defective crystal |
| `threshold/` only at 0.8 V or 2.3 V | Close to the levels of the signal; noise or a poor ground |
| `trigger/` | The trigger settings or the marked position, if `integrity/` passes in the same mode |
| `decode/` with a message about frames | The decoder, or the bench's idea of the protocol. Open the `.sr` file and look. |
| `glitch/` with "was not reported" | The glitch search. The glitch is in the capture, otherwise the message would be about edges. |
| A test that fails one time in three | Real, but hard to catch. Run it again with `--only NAME --attempts 20`. |

To rule out the bench, run the same suite with `--simulate`, or swap the two Picos. If the failure moves with the Pico, it is the Pico.

## INCONCLUSIVE

| Message | What to do |
|---|---|
| `the Pico could not play the signal without a gap` | Should not happen. Unplug the Pico and plug it in again; if it stays, it is a bug in the bench. |
| `lost the connection to the Pico` | Loose USB cable, or the computer went to sleep |
| `stopped by itself` | The computer was busy or asleep for more than 15 seconds, and the Pico switched its pins off |

## Report a problem

Attach the report directory (`report.md`, `report.json` and the `.sr` files). `report.json` contains the analyzer's USB id and may contain its serial number, and the Pico's id; remove them if you do not want to share them.
