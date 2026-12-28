# Hardware bench

The bench tests Bus Badger together with a real logic analyzer. One or two Raspberry Pi Pico 2 boards play signals that the computer knows exactly. The analyzer records them, and `bus-badger-bench` checks every edge, trigger and decoded frame against what was sent.

```
bus-badger-bench ──USB──> Pico(s) ──wires──> logic analyzer ──USB──> bus-badger-bench
 makes the signal          play it             records it              compares the two
```

> **Status:** the complete bench has only been run against simulated analyzers and an emulated Pico so far. The first run on real hardware is still to come, and some limits may need adjusting. See [What has been tested](design.md#what-has-been-tested).

| Document | Contents |
|---|---|
| [wiring.md](wiring.md) | Parts, pin tables, diagrams for one and two Picos |
| [analyzers.md](analyzers.md) | Setup for each supported analyzer |
| [tests.md](tests.md) | What is tested, the suites, manual checks |
| [troubleshooting.md](troubleshooting.md) | What to do when the wiring check or a test fails |
| [design.md](design.md) | How it works, what it can and cannot detect |

## Set up

You need the [Rust toolchain](https://rustup.rs/) and this repository.

### 1. Put MicroPython on each Pico (once)

1. Download the current `.uf2` file for your board: [Pico 2](https://micropython.org/download/RPI_PICO2/) (choose the normal, not the RISC-V, version) or [Pico](https://micropython.org/download/RPI_PICO/). The bench was developed with 1.29.0.
2. Hold the BOOTSEL button while plugging the Pico in. A USB drive appears.
3. Copy the `.uf2` file onto it. The drive disappears and the Pico restarts.

Nothing else is installed. The bench sends its own program to the Pico each time it connects.

On Linux your user needs access to serial ports, usually through the `dialout` group: `sudo usermod -aG dialout $USER`, then log in again. The analyzer needs a udev rule, and on Windows it may need the WinUSB driver; see [USB Driver Setup](../../README.md#usb-driver-setup).

### 2. Wire it up

Unplug everything, then follow [wiring.md](wiring.md) and the section for your analyzer in [analyzers.md](analyzers.md). In short: GP0 to D0, GP1 to D1 and so on, plus ground.

### 3. Check that everything is found

Plug in the analyzer first, then the Picos. Close the Bus Badger app and Thonny, because only one program can use a device at a time.

```bash
cargo run --release -p bus-badger-bench -- devices
cargo run --release -p bus-badger-bench -- check
```

`check` lets every pin identify itself and names each wire that is loose or in the wrong place. With two Picos it also finds out which one is A and which is B, so it does not matter which you plug in first.

## Run tests

```bash
# The most important tests, a few minutes
cargo run --release -p bus-badger-bench -- run

# Everything: every mode, rate, trigger condition and decoder option
cargo run --release -p bus-badger-bench -- run --suite full

# Everything plus random combinations, with a new seed each round, for 8 hours
cargo run --release -p bus-badger-bench -- run --suite soak --minutes 480

# Only some tests
cargo run --release -p bus-badger-bench -- run --suite full --only trigger/ --only decode/can

# Through the command-line program instead of the driver
cargo build --release -p bus-badger-cli
cargo run --release -p bus-badger-bench -- run --via-cli target/release/bus-badger-cli
```

Every run starts with the wiring check and stops there if a wire is wrong. `--minutes` is the time after which no new round starts; a round that has begun is finished.

Without hardware, `--simulate dslogic-plus` runs the tests on a simulated bench, except the longest captures.

### Results

| Result | Meaning |
|---|---|
| PASS | Everything matched. |
| FAIL | The capture, trigger, glitch search or decoder was wrong. The test is tried three times; one failure is enough, and the report says how many there were. |
| INCONCLUSIVE | The bench itself had a problem, for example a Pico stopped answering. It says nothing about Bus Badger. |
| SKIP | This analyzer or this bench cannot run the test. The report says why. |

Reports go to `bench-results/<time>-<analyzer>/`, with `--minutes` to a directory `seed-<n>` in there for each round: `report.md` to read, `report.json` for programs, and the capture of each failed test as an `.sr` file that Bus Badger can open.

The exit code is 0 if everything passed, 1 if something failed, and 2 if the bench is not usable, a result is inconclusive, or no test could be run.

## Find regressions

Keep the report of a version you trust, and compare later runs with it:

```bash
cargo run --release -p bus-badger-bench -- compare bench-results/<old> bench-results/<new>
```

Use the same suite and seed for both, otherwise the tests are not the same. The exit code is 1 if anything got worse. That includes tests that fail more often than before and tests that are no longer run.

After changing a decoder or the glitch search, check the saved captures again. This needs no hardware:

```bash
cargo run --release -p bus-badger-bench -- replay bench-results/<run>
```

A capture is skipped if this version of the bench plays another signal in that test.
