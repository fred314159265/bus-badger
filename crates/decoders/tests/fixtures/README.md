# Decoder test fixtures

Real logic-analyzer captures plus what an independent implementation decodes from them.
`tests/golden_corpus.rs` runs Bus Badger's decoders over every capture and compares the result
with the stored expectation.

## Captures (`<protocol>/*.sr`)

All captures are unmodified copies from the sigrok project's example-dump collection,
[sigrok-dumps](https://github.com/sigrokproject/sigrok-dumps) (also `git://sigrok.org/sigrok-dumps`),
at commit `0ad13477abc959d37fc9a5acbd23901c371c9c76`.

**Licence.** The sigrok-dumps `README` states, under "Copyright and license":

> Unless noted otherwise, all dump files are hereby released into the public domain by their authors.

The repository has no `COPYING`/`LICENSE` file; that sentence is the whole licence statement.
None of the directories the files below come from carries a note saying otherwise (checked at
the commit above), so they are redistributed here as public-domain material.

The SWD files are renamed: upstream has an `init_write_0xabbabeeb.sr` for each of two debug
adapters, so the copies here carry the adapter in their name. Their contents are unmodified
(the SHA-256 is that of the upstream file).

| File | Upstream path | Captured from (per upstream README) | SHA-256 |
| --- | --- | --- | --- |
| `uart/hello_world_8n1_115200.sr` | `uart/hello_world/8n1/hello_world_8n1_115200.sr` | Olimex STM32-H103 USART1 TX, ChronoVu LA8 @ 1 MHz | `e72b96efdb30ef33e1a7a2a4e1bd814cd47d5474b67a1d5adb68d4c5ad47ab24` |
| `uart/hello_world_7o1_115200.sr` | `uart/hello_world/7o1/hello_world_7o1_115200.sr` | same setup, 7 data bits, odd parity | `d495c6d1f0c5359a799e80aaa313e8202b67427614a5f229742fcf922d8e0107` |
| `uart/es51978.sr` | `uart/cyrustek_es51978/es51978.sr` | ISO-TECH IDM103N multimeter (Cyrustek ES51978), OpenBench Logic Sniffer @ 100 kHz | `1875f27cd50f8443b6bc9916ffb9ce6d446e7b0b760abb86820f8f3faa019ecb` |
| `uart/uart_count_19200_9n1.sr` | `uart/counter/uart_count_19200_9n1.sr` | ATmega328P counter, 9 data bits, ASIX Sigma2 @ 500 kHz | `09fb0dad97567da390cc930ce706e9d6e7d571bbd49a1c317be2f6cb4702ed74` |
| `uart/trekstor_ebr30_a_uart.sr` | `uart/trekstor_ebr30_a/trekstor_ebr30_a_uart.sr` | TrekStor EBR30-a e-book reader boot log (contains a break and line garbage), ChronoVu LA8 @ 1 MHz | `72f765245443bb100acdf083d0bb50d75d209a73c0ab731a6b0af53cc582eb82` |
| `spi/spi_atmega32_00.sr` | `spi/spi_atmega32/spi_atmega32_00.sr` | ATmega32 SPI master, mode 0, Saleae Logic @ 500 kHz | `c4a3a2086f43a4e6068c64a0b817d5d2dad72836a2a92efa4df55dd7498015cb` |
| `spi/mx25l1605d_probe.sr` | `spi/mx25l1605d/mx25l1605d_probe.sr` | Macronix MX25L1605D flash probed by flashrom, ChronoVu LA8 @ 25 MHz | `caf3ce2b2c54c06c77d81f1a8e60b7789688bdfc1792da4b0fb0818e4cd074f0` |
| `spi/cc1101-burst-read.sr` | `spi/cc1101/cc1101-burst-read.sr` | TI CC1101 transceiver, Saleae Logic clone @ 16 MHz | `e71816cbb60a01ee0e8909a8579ce29fa28e44c281886f0ec8f7acd5879d1e1a` |
| `spi/spi-count-lsb.sr` | `spi/spi-count-lsb.sr` | LSB-first counter; no upstream README, hardware unknown | `a38a1aa5a59de19ec5f1d498b9192c888c54835dda11aa5fe84f9b7336697d45` |
| `spi/16bit_spi.sr` | `spi/wordwidths/16bit_spi.sr` | one 16-bit word; no upstream README, hardware unknown | `4eee0f54fa7eba8481d859d83b4f00c28732f98a1a41f9b0b3156b3ea3fc4675` |
| `i2c/rtc_ds1307_200khz.sr` | `i2c/rtc_dallas_ds1307/rtc_ds1307_200khz.sr` | Dallas DS1307 RTC, OpenBench Logic Sniffer @ 200 kHz (2 samples per SCL period) | `963b2d1d34a7a1dedbbe04c59b70de305d4c19f8ae9789a8029ce2495795b96d` |
| `i2c/wii_nunchuk_init.sr` | `i2c/wii_nunchuk/wii_nunchuk_init.sr` | Nintendo Wii Nunchuk, Saleae Logic @ 1 MHz | `8098ab5f61d7e77a8b8a4f58999ba62f863a79bd269fb3ce16b08375fa279921` |
| `i2c/bh1750_hresolutionmode.sr` | `i2c/rohm_bh1750/bh1750_hresolutionmode.sr` | Rohm BH1750FVI light sensor, Saleae Logic clone @ 500 kHz | `ff0a676d460693faa3371a09583038d0fb5400892e1486ae0d4d63a7ec7f7dd3` |
| `can/mcp2515dm-bm-125kbits_msg_222_5bytes.sr` | `can/microchip_mcp2515dm-bm/…` (same name) | Microchip MCP2515DM-BM demo board, CAN_RX pin, Saleae Logic @ 4 MHz | `033d80cd98bc312f298154a3274442d57b7c6ed9bc7d5ea46554581929e4587b` |
| `can/mcp2515dm-bm-125kbits_extmsg_11223344_7bytes.sr` | `can/microchip_mcp2515dm-bm/…` (same name) | same board, 29-bit identifier | `80ab32e2f1247daba2ced33d6c9e4325d281eea9e2191c5f10f8ed820a0d8916` |
| `can/mcp2515dm-bm-125kbits_bus_load_25percent.sr` | `can/microchip_mcp2515dm-bm/…` (same name) | same board, mixed traffic | `0e7e80c7d9e65cdead5f19edb39075a9e3bd252d6db588b01a12c7944d593386` |
| `can/nmea2000_fuel_flow_gps_snippet.sr` | `can/nmea2000/lowrance_ep_60r_garmin_gps_17x/nmea2000_fuel_flow_gps_snippet.sr` | NMEA 2000 network (Lowrance EP-60R, Garmin GPS 17x), 250 kbit/s sampled at only 500 kHz | `df00b0ecd153a19594c0eb470e4883dfe8940ad45017f9e1d09ec9f8dbce17ee` |
| `can/can_fd_std_without_brs_8.sr` | `can/can_fd/arbitrary_traffic/can_fd_std_without_brs_8.sr` | PEAK PCAN-USB Pro FD (ISO CAN FD), DSLogic Plus @ 100 MHz; one CAN FD frame, 11-bit id, 8 data bytes, 1 Mbit/s throughout | `4a0e9e108436c47fc72160abb37100c9192b8727807abf99499001862ee2cd7d` |
| `can/can_fd_std_brs_8.sr` | `can/can_fd/arbitrary_traffic/can_fd_std_brs_8.sr` | same setup, 11-bit id, 8 bytes, bit-rate switch to 2 Mbit/s | `cb6226f3586b877a27138042fefab5c09e2ed9150f9655bbb63f50791b23e6de` |
| `can/can_fd_std_without_brs_64.sr` | `can/can_fd/arbitrary_traffic/can_fd_std_without_brs_64.sr` | same setup, 11-bit id, 64 bytes (CRC-21), no bit-rate switch | `f9a66029e8ed40e17d65fbc43ebdf0ec4689d65d5d024ec5015eec2226875303` |
| `can/can_fd_std_brs_64.sr` | `can/can_fd/arbitrary_traffic/can_fd_std_brs_64.sr` | same setup, 11-bit id, 64 bytes, bit-rate switch | `7a09d28f20bd9d1e12143f04e0f886c202d66258921fb441d4b2efce56d8bb1d` |
| `can/can_fd_ext_without_brs_8.sr` | `can/can_fd/arbitrary_traffic/can_fd_ext_without_brs_8.sr` | same setup, 29-bit id, 8 bytes (CRC-17), no bit-rate switch | `b604dedae1caf1865368949db0748eed582b8c9f2ba20cf5d5fdb7c91d258a09` |
| `can/can_fd_ext_brs_8.sr` | `can/can_fd/arbitrary_traffic/can_fd_ext_brs_8.sr` | same setup, 29-bit id, 8 bytes, bit-rate switch | `3b76ed98e0870ad273107490b96b781dc32f260ba83d97f50e523c9d2a1b4f2a` |
| `can/can_fd_ext_without_brs_64.sr` | `can/can_fd/arbitrary_traffic/can_fd_ext_without_brs_64.sr` | same setup, 29-bit id, 64 bytes, no bit-rate switch | `632c168ebfabf54b681486d1ce99c5aa909d891e291f58793992937d9ca40981` |
| `can/can_fd_ext_brs_64.sr` | `can/can_fd/arbitrary_traffic/can_fd_ext_brs_64.sr` | same setup, 29-bit id, 64 bytes, bit-rate switch | `6863caab59fe2b96649c14d3b662cccff000b58814b856d6082316baef1300f8` |
| `onewire/ds18b20.sr` | `onewire/owfs/ds18b20.sr` | DS18B20 + DS28EA00 on a DS2480B master (OWFS), Tektronix TLA 613 @ 1 MHz | `e8a2dc557441233c50d58d1f731bd2e1a8716f6e71667497e406707527c45fa1` |
| `onewire/owdir.sr` | `onewire/owfs/owdir.sr` | same setup, Search ROM bus enumeration | `1a000d302fc0fd0073ab1d75ca79602a971575391cbfe0bd5b29fc7cebb61030` |
| `onewire/ds28ea00.sr` | `onewire/owfs/ds28ea00.sr` | same setup, DS28EA00 temperature read | `2dd2de938bfd33e9e630b6bd52f8b9e9d9a35a56e233afb26dce822a9e5dee37` |
| `onewire/2xds18b20.sr` | `onewire/ds18b20/2xds18b20.sr` | two DS18B20 on an STM32F103 bit-banged master, Saleae Logic clone @ 1 MHz | `8f9c7fe5e016e157974631f9ee41abdb2d368c99ed67d22da3c90f2639f2a2b4` |
| `i2s/2ch-32bit-8khz.sr` | `i2s/2ch-32bit-8khz/2ch-32bit-8khz.sr` | I2S master playing a speech recording on one channel (the other disconnected), 32-bit slots at 8 kHz, EE Electronics ESLA201A @ 12 MHz | `f2bbf92c5254a308287111046e99183aaf53361a70bd910f3649e39ea2026f90` |
| `i2s/2ch-32bit-8khz-no-samplerate.sr` | `i2s/2ch-32bit-8khz/2ch-32bit-8khz-no-samplerate.sr` | the first tenth of the same recording, saved without a sample rate in its metadata | `4c1ac7ef52efa2a69bbf5043d73a1dd98ef42a3b77c7d98667d7ecb27fdae2d9` |
| `swd/ftdi_init_noreply.sr` | `swd/ftdi_openocd/init_noreply.sr` | OpenOCD 0.9.0-dev with an FTDI adapter (Olimex ARM-USB-TINY-H, "SWD resistor hack") and no target connected: line reset, JTAG-to-SWD, two requests nobody answers; 4 MHz | `2576bcca4b27a99b33a80eb2a41a72e0ae23a8eb05044f107178ee4b0bd9ff02` |
| `swd/ftdi_init_write_0xabbabeeb.sr` | `swd/ftdi_openocd/init_write_0xabbabeeb.sr` | same adapter, target Nordic nRF51822: connect, then write 0xABBABEEB to RAM | `63598d748560764eda3946ca40a544777f8e29329c547e78b49395cb9703c28f` |
| `swd/ftdi_init_wait_fault.sr` | `swd/ftdi_openocd/init_wait_fault.sr` | same setup, a flash fill that provokes a WAIT and, with overrun detection on, 51 FAULT responses | `e027202bd5a8c1d51f654c32058fbaff2ba0937ac28eead135174d665773b04f` |
| `swd/stlink_init_write_0xabbabeeb.sr` | `swd/stlink_openocd/init_write_0xabbabeeb.sr` | OpenOCD 0.9.0-dev with an ST-LINK/V2, target Nordic nRF51822: SWD-to-JTAG and JTAG-to-SWD sequences, connect, RAM write; 8 MHz | `dbbc1a02e5a4b9c6997d7c458c9b6590fee0d3cebb5f4e337fb749e30398b8d7` |
| `swd/stlink_wait_retry.sr` | `swd/stlink_openocd/wait_retry.sr` | same setup, starts in the middle of a session; 15 WAIT responses without overrun detection, each retried | `d1e33af9dd6558ac27bc116be4362be885e091995d6511bfa12e5e4cfb978c9f` |

## Demo capture (`demo/demo_mixed_4mhz.sr`)

Not a real capture: it is the output of Bus Badger's own built-in demo driver (synthetic UART on
D0, SPI on D1..D4, I2C on D5/D6, PWM with glitches on D7), 400 000 samples at 4 MHz. It was
written with

```
bus-badger-cli capture --device demo --rate 4000000 --samples 400000 --output demo_mixed_4mhz.sr
```

SHA-256 `5c676ea7e2d712272067eb1445e7c4e2836e77c303b271ae3895a331a1e6b9c2`. There is no oracle
for it; `tests/streaming.rs` uses it (together with every capture above) only to pin decoder
output, including decoders deliberately pointed at signals that are not theirs.

## Expectations (`golden/*.json`)

The oracle is **libsigrokdecode**, the sigrok project's protocol decoders: a separate code base
(Python) that shares nothing with Bus Badger's decoders.

How the expectations were produced, exactly:

* They are derived from the expected-output dumps that the sigrok project keeps for its own
  decoder regression tests: [sigrok-test](https://github.com/sigrokproject/sigrok-test) at
  commit `fc52cda196a4ee9fa536393dacd58eacde1f0754`, `decoder/test/<pd>/*.output`. Those dumps
  are libsigrokdecode's annotation stream for the same sigrok-dumps captures.
* `sigrok-cli` was **not** run locally to produce them (it could not be installed on the
  machine the fixtures were prepared on). Each golden file records the decoder stack and options
  the dump was produced with, and the `sigrok-cli` command line that is equivalent to it, under
  `oracle`.
* `tools/regen_goldens.py` re-shapes a dump into the format below. It never reads a capture
  and contains no protocol logic, with one exception that is spelled out below (SWD: two
  things the oracle reports are kept out of the events). sigrok-test itself
  (GPL-3.0-or-later) is not vendored; only decoded facts — values and sample numbers — are
  stored here.

To regenerate: `python3 tools/regen_goldens.py /path/to/sigrok-test` (commit above).

### Format

```jsonc
{
  "name": "...",              // file stem
  "decoder": "uart",          // Bus Badger decoder id
  "capture": "uart/x.sr",     // relative to this directory
  "channels": { "rx": 0 },    // Bus Badger channel mapping used for the comparison
  "options": { "baud": 115200 },
  "oracle": { ... },          // provenance of the expectation (see above)
  "compare_from": 253,        // optional: oracle events before this sample have no counterpart
  "compare_from_reason": "…", //           and why
  "compare_until": 94351,     // optional: the dump was truncated to keep the file small
  "oracle_digest": { "events": 16932, "fnv1a64": "…" },
                              // optional, with compare_until: count and digest of the WHOLE dump
  "oracle_ignored_data_phases": [ ... ],
                              // SWD only: see the event vocabulary below
  "events": [ ... ]           // the oracle's decoded facts, one per line
}
```

Event vocabulary (`k` is the kind; `s`/`e` are start/end sample numbers as the oracle reports
them):

| Decoder | Event | Meaning |
| --- | --- | --- |
| uart | `data` | `s` start-bit start, `e` stop-bit end, `v` value, `parity_ok` (when parity is enabled), `framing_ok` |
| uart | `break` | break condition from `s` to `e` |
| uart | `false_start` | the oracle reported a frame error for a start edge that did not hold low (no frame) |
| spi | `word` | `s` first sampling clock edge, `last` last sampling clock edge (when the dump has per-bit annotations), `mosi` / `miso` |
| spi | `transfer` | chip-select window `s`..`e`, `mosi` / `miso` word lists |
| i2c | `start`, `repeated_start`, `stop` | `s` sample of the SDA edge |
| i2c | `address` | `s` SCL rising edge of the first bit, `ack_s` SCL rising edge of the ACK clock, `addr` (7-bit), `rw`, `ack` |
| i2c | `data` | as above with `v` |
| can | `frame` | `s` start of SOF, `e` end of EOF, `id`, `ext`, `rtr`, `dlc`, `data`, `crc` (received CRC field), `ack`, `fd`, `warnings` (oracle form warnings). CAN FD frames add `brs`, `esi` and `crc_type` (`CRC-17` / `CRC-21`), and their `crc` is the whole CRC field as the oracle reports it: stuff count, its parity bit, the CRC and the fixed stuff bits, 27 or 32 bits read as one number |
| onewire | `reset` | `s` falling edge of the reset pulse, `reset_e` its rising edge, `presence` |
| onewire | `byte` | eight link-layer bits grouped LSB-first after a reset: `s` first slot start, `last` last slot start, `v`, `cmd` (ROM command name from the oracle's network layer) |
| onewire | `oracle_dropped_slots` | from sample `s` until the next reset the oracle discarded time slots, so it provides no bit stream there |
| i2s | `left`, `right` | one word: `s` falling SCK edge before its first bit, `e` falling SCK edge after its last bit, `v` value |
| i2s | `warning` | an oracle warning annotation (`text`) over `s`..`e` |
| swd | `line_reset`, `jtag_to_swd` | `s` first rising SWCLK edge of the sequence, `e` its last (for a line reset: the first clock with SWDIO low) |
| swd | `request` | `s` rising edge of the start bit, `e` rising edge of the park bit, `dir` (`read` / `write`), `text` (the oracle's name for the register, e.g. `R CTRL/STAT`, `W AP4`) |
| swd | `ack` | `s`/`e` falling edges of the first and third ACK bit, `ack` (`OK`, `WAIT`, `FAULT`, `NOREPLY`, `ERROR`), `data_phase` (present when the oracle went on to read a data phase after WAIT or FAULT) |
| swd | `data` | `s`/`e` clock edges of the first and last data bit, `v` |
| swd | `parity_error` | `s` clock edge of the parity bit, `text` (expected bit, then received bit) |
| swd | `transaction` | from the oracle's second output (`*.python`): `s` rising edge of the start bit, `e` clock edge of the last bit, `port` (`DP` / `AP`), `dir`, `addr`, `ack`, and `data` when the ACK is OK |

`oracle_digest` lets a long dump be compared in full without storing it. It is used for the
decoders whose positions are compared exactly (I2S, SWD): the golden file stores the first events
as usual, plus the number of events in the whole dump and the FNV-1a 64-bit digest of all of
them, each written as one line of canonical JSON (keys sorted, no spaces, `\n`-terminated).
The test converts our frames into the same event shape and must arrive at the same count and
digest.

For SWD two things the oracle reports are deliberately not in the events, and the script
leaves them out (it is the only protocol knowledge in it): the oracle's reading of the data
phase that follows a WAIT or FAULT response, which it starts one clock early, and the data
value of a transaction that was not acknowledged with OK, where it repeats the value of the
transaction before. The first is kept verbatim under `oracle_ignored_data_phases` (request
start, ACK, and the data and parity annotations as the oracle printed them), and a test
compares it with what the capture really holds. SWD events from the two oracle outputs are
merged and ordered by start sample, then by kind in the order of the table above (with
`transaction` after `request`).

How each event is matched against Bus Badger's frames — including every place where the two
tools deliberately differ and the position tolerances — is documented in
`tests/golden_corpus.rs`.

## Frame snapshots (`snapshots/frames.json`)

`tests/streaming.rs` decodes the demo capture and every golden case three times each (whole
capture, a window in the middle, a window over the tail) and compares the complete frame list —
every field of every frame — with this file. Per case it stores the frame count and one FNV-1a
64-bit digest per block of 64 frames, so a mismatch is reported with the block it falls in
without storing the frames themselves.

The file was recorded from the decoders' original batch implementations, immediately before they
were replaced by the streaming implementations, so it is what keeps the two provably identical.
It says nothing about whether the frames are *correct*; that is the golden corpus' job.

After an intended change in decoder output, re-record with
`BUS_BADGER_UPDATE_SNAPSHOTS=1 cargo test -p bus-badger-decoders --test streaming` and review the
diff of this file together with the golden-corpus results.
