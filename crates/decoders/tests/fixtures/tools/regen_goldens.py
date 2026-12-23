#!/usr/bin/env python3
"""Regenerate the golden expectation files in ../golden/ from libsigrokdecode output.

The oracle is libsigrokdecode (the sigrok protocol decoders), NOT Bus Badger. This script only
re-shapes the oracle's annotation stream into Bus Badger's normalised golden format; it never
looks at a capture and contains no protocol decoding of its own. (One exception, for SWD: two
things the oracle reports are kept out of the events; see `convert_swd`.)

Input is the annotation dump format written by sigrok-test's `runtc` helper, one annotation per
line:

    <start>-<end> <decoder>: <class>: "<text>" ["<shorter text>" ...]

Those dumps are what the sigrok project itself checks its decoders against
(https://github.com/sigrokproject/sigrok-test, `decoder/test/<pd>/*.output`).

Usage:

    git clone https://github.com/sigrokproject/sigrok-test
    git -C sigrok-test checkout fc52cda196a4ee9fa536393dacd58eacde1f0754
    python3 regen_goldens.py /path/to/sigrok-test

Only the Python standard library is needed. sigrok-test is GPL-3.0-or-later and is deliberately
not vendored; only decoded facts (values and sample numbers) end up in the golden files.
"""

import ast
import json
import os
import re
import sys

SIGROK_TEST_COMMIT = "fc52cda196a4ee9fa536393dacd58eacde1f0754"
SIGROK_DUMPS_COMMIT = "0ad13477abc959d37fc9a5acbd23901c371c9c76"

HERE = os.path.dirname(os.path.abspath(__file__))
GOLDEN_DIR = os.path.join(HERE, "..", "golden")

LINE_RE = re.compile(r'^(\d+)-(\d+) ([a-z0-9_]+): ([a-z0-9-]+): (.*)$')


def read_annotations(path):
    out = []
    with open(path, encoding="utf-8") as fh:
        for raw in fh:
            raw = raw.rstrip("\n")
            if not raw:
                continue
            m = LINE_RE.match(raw)
            if not m:
                raise SystemExit(f"{path}: cannot parse line: {raw!r}")
            # runtc does not escape anything: every text is wrapped in double quotes and
            # the texts are separated by a single space.
            body = m.group(5)
            if len(body) < 2 or body[0] != '"' or body[-1] != '"':
                raise SystemExit(f"{path}: cannot parse texts: {raw!r}")
            texts = body[1:-1].split('" "')
            out.append((int(m.group(1)), int(m.group(2)), m.group(4), texts))
    return out


# ---------------------------------------------------------------------------------------------
# UART
# ---------------------------------------------------------------------------------------------

def uart_value(text, fmt):
    if fmt == "hex":
        return int(text, 16)
    if len(text) == 1:
        return ord(text)
    m = re.fullmatch(r"\[([0-9A-Fa-f]+)\]", text)
    if not m:
        raise SystemExit(f"unexpected uart data text {text!r}")
    return int(m.group(1), 16)


def convert_uart(anns, case):
    line = case["line"]  # "rx" or "tx": which sigrok UART line the capture was decoded as
    fmt = case.get("format", "ascii")
    events = []
    cur = None
    for ss, es, cls, texts in anns:
        if not cls.startswith(line + "-"):
            continue
        kind = cls[len(line) + 1:]
        if kind == "start":
            cur = {"k": "data", "s": ss, "framing_ok": True}
        elif kind == "data" and cur is not None:
            cur["v"] = uart_value(texts[0], fmt)
        elif kind == "parity-ok" and cur is not None:
            cur["parity_ok"] = True
        elif kind == "parity-err" and cur is not None:
            cur["parity_ok"] = False
        elif kind == "warning":
            if texts[0] != "Frame error":
                raise SystemExit(f"unexpected uart warning {texts!r}")
            if cur is not None and "v" in cur:
                cur["framing_ok"] = False
            else:
                # sigrok reports a "Frame error" for a start edge whose start bit does not
                # sample low. No frame follows.
                events.append({"k": "false_start", "s": ss})
        elif kind == "stop" and cur is not None:
            cur["e"] = es
            events.append(cur)
            cur = None
        elif kind == "break":
            events.append({"k": "break", "s": ss, "e": es})
    return events


# ---------------------------------------------------------------------------------------------
# SPI
# ---------------------------------------------------------------------------------------------

def convert_spi(anns, case):
    words = {}
    order = []
    last_bit = {}
    transfers = {}
    t_order = []
    bit_starts = {"mosi": [], "miso": []}
    for ss, es, cls, texts in anns:
        line, kind = cls.split("-", 1)
        if kind == "bit":
            bit_starts[line].append(ss)
        elif kind == "data":
            if ss not in words:
                words[ss] = {"k": "word", "s": ss}
                order.append(ss)
            words[ss][line] = int(texts[0], 16)
            if bit_starts[line]:
                # Start of the last-sampled bit of this word (= the last sampling clock edge).
                last_bit[ss] = max(bit_starts[line])
                bit_starts[line] = []
        elif kind == "transfer":
            key = (ss, es)
            if key not in transfers:
                transfers[key] = {"k": "transfer", "s": ss, "e": es}
                t_order.append(key)
            transfers[key][line] = [int(t, 16) for t in texts[0].split()]
    events = []
    for ss in order:
        w = words[ss]
        if ss in last_bit:
            w["last"] = last_bit[ss]
        events.append(w)
    events.extend(transfers[k] for k in t_order)
    events.sort(key=lambda e: (e["s"], 0 if e["k"] == "word" else 1))
    return events


# ---------------------------------------------------------------------------------------------
# I2C
# ---------------------------------------------------------------------------------------------

def convert_i2c(anns, case):
    events = []
    pending = None
    for ss, es, cls, texts in anns:
        if cls == "start":
            events.append({"k": "start", "s": ss})
        elif cls == "repeat-start":
            events.append({"k": "repeated_start", "s": ss})
        elif cls == "stop":
            events.append({"k": "stop", "s": ss})
        elif cls in ("address-read", "address-write"):
            m = re.fullmatch(r"Address (read|write): ([0-9A-Fa-f]+)", texts[0])
            if not m:
                continue  # The one-bit "Read"/"Write" annotation for the R/W bit.
            pending = {"k": "address", "s": ss, "addr": int(m.group(2), 16), "rw": m.group(1)}
        elif cls in ("data-read", "data-write"):
            m = re.fullmatch(r"Data (read|write): ([0-9A-Fa-f]+)", texts[0])
            pending = {"k": "data", "s": ss, "v": int(m.group(2), 16)}
        elif cls in ("ack", "nack") and pending is not None:
            pending["ack"] = cls == "ack"
            pending["ack_s"] = ss  # SCL rising edge of the 9th clock
            events.append(pending)
            pending = None
    return events


# ---------------------------------------------------------------------------------------------
# CAN
# ---------------------------------------------------------------------------------------------

def convert_can(anns, case):
    events = []
    cur = None
    for ss, es, cls, texts in anns:
        t = texts[0] if texts else ""
        if cls == "sof":
            cur = {"k": "frame", "s": ss, "ext": False, "fd": False, "rtr": False, "data": [],
                   "warnings": []}
        elif cur is None:
            continue
        elif cls == "id":
            cur["id"] = int(re.search(r"\(0x([0-9a-f]+)\)", t).group(1), 16)
        elif cls == "full-id":
            cur["id"] = int(re.search(r"\(0x([0-9a-f]+)\)", t).group(1), 16)
            cur["ext"] = True
        elif cls == "rtr":
            cur["rtr"] = "remote frame" in t
        elif cls == "reserved-bit":
            if t.startswith("Flexible data format: 1"):
                cur["fd"] = True
            elif t.startswith("Bit rate switch: "):
                cur["brs"] = t.endswith(": 1")
            elif t.startswith("Error state indicator: "):
                cur["esi"] = t.endswith(": 1")
        elif cls == "dlc":
            cur["dlc"] = int(t.rsplit(" ", 1)[1])
        elif cls == "data":
            cur["data"].append(int(t.rsplit("0x", 1)[1], 16))
        elif cls == "crc-sequence":
            # For a CAN FD frame the oracle does not take the CRC field apart: its value is
            # the whole field as transmitted (stuff count, parity, CRC-17 or CRC-21, and the
            # fixed stuff bits in between), 27 or 32 bits, first bit most significant.
            cur["crc"] = int(t.rsplit("0x", 1)[1], 16)
            if cur["fd"]:
                cur["crc_type"] = t.split(" ", 1)[0]
        elif cls == "ack-slot":
            cur["ack"] = t.endswith(": ACK")
        elif cls == "warning":
            cur["warnings"].append(t)
        elif cls == "eof":
            cur["e"] = es
            if not cur["warnings"]:
                del cur["warnings"]
            events.append(cur)
            cur = None
    return events


# ---------------------------------------------------------------------------------------------
# 1-Wire (link layer bits grouped into bytes; ROM command names from the network layer)
# ---------------------------------------------------------------------------------------------

def convert_onewire(anns, case, network_anns):
    rom_cmds = {}
    for ss, es, cls, texts in network_anns:
        m = re.fullmatch(r"ROM command: 0x([0-9a-f]{2}) '(.*)'", texts[0])
        if m:
            rom_cmds[ss] = m.group(2)

    events = []
    bits = []          # (start, value) of the current reset-delimited segment
    dropped = False    # the oracle dropped a slot in this segment; later bits are misaligned

    def flush():
        nonlocal bits, dropped
        for i in range(0, len(bits) - 7, 8):
            group = bits[i:i + 8]
            value = sum(b << n for n, (_, b) in enumerate(group))
            ev = {"k": "byte", "s": group[0][0], "last": group[-1][0], "v": value}
            if group[0][0] in rom_cmds:
                ev["cmd"] = rom_cmds[group[0][0]]
            events.append(ev)
        if dropped:
            # Marks the point after which sigrok's bit stream for this segment is incomplete.
            events.append({"k": "oracle_dropped_slots", "s": dropped})
        bits = []
        dropped = False

    for ss, es, cls, texts in anns:
        t = texts[0] if texts else ""
        if cls == "reset":
            flush()
            events.append({"k": "reset", "s": ss, "reset_e": es})
        elif cls == "presence":
            events[-1]["presence"] = t in ("Presence: true", "Slave presence detected")
        elif cls == "bit":
            if not dropped:
                bits.append((ss, int(t.rsplit(" ", 1)[1])))
        elif cls == "warning" and t == "Time slot not long enough":
            # sigrok discards a slot whose successor starts < 60 us later ("Don't output
            # invalid bit"). Everything after this in the segment is no longer a full bit
            # stream, so stop collecting bytes for it.
            if not dropped:
                dropped = ss
    flush()
    return events


# ---------------------------------------------------------------------------------------------
# I2S
# ---------------------------------------------------------------------------------------------

def convert_i2s(anns, case):
    events = []
    for ss, es, cls, texts in anns:
        if cls in ("left", "right"):
            # "Left channel: f6780000"
            events.append({"k": cls, "s": ss, "e": es, "v": int(texts[0].rsplit(" ", 1)[1], 16)})
        elif cls == "warnings":
            events.append({"k": "warning", "s": ss, "e": es, "text": texts[0]})
        else:
            raise SystemExit(f"unexpected i2s annotation class {cls!r}")
    return events


# ---------------------------------------------------------------------------------------------
# SWD
# ---------------------------------------------------------------------------------------------

PYTHON_LINE_RE = re.compile(r"^(\d+)-(\d+) swd: (\[.*\])$")

# Events that start on the same sample are stored in this order.
SWD_ORDER = {"line_reset": 0, "jtag_to_swd": 1, "request": 2, "transaction": 3, "ack": 4,
             "data": 5, "parity_error": 6}


def read_swd_python(path):
    """The decoder's second output (`.python`): one line per transaction and line reset."""
    out = []
    with open(path, encoding="utf-8") as fh:
        for raw in fh:
            raw = raw.rstrip("\n")
            if not raw:
                continue
            m = PYTHON_LINE_RE.match(raw)
            if not m:
                raise SystemExit(f"{path}: cannot parse line: {raw!r}")
            ptype, pdata = ast.literal_eval(m.group(3))
            out.append((int(m.group(1)), int(m.group(2)), ptype, pdata))
    return out


def convert_swd(anns, case, packets):
    """Annotations and transaction packets of the swd decoder, merged into one event list.

    Two things the oracle says are left out of the events, because they are not facts about
    the capture (tests/golden_corpus.rs explains both and tests the first):

    * Its reading of the data phase that follows a WAIT or FAULT response when overrun
      detection is on. It reads that phase one clock early. The ACK and the transaction are
      flagged `data_phase` instead, and what the oracle reported is kept, outside the events,
      under `oracle_ignored_data_phases`.
    * The data value of a transaction that was not acknowledged with OK. No data was
      transferred; the oracle repeats the value of the transaction before.
    """
    events = []
    ignored = []
    with_ignored_phase = set()
    request = None
    ack = None
    in_ignored_phase = False
    for ss, es, cls, texts in anns:
        text = texts[0]
        if cls == "reset":
            events.append({"k": "line_reset", "s": ss, "e": es})
        elif cls == "enable":
            events.append({"k": "jtag_to_swd", "s": ss, "e": es})
        elif cls in ("read", "write"):
            request = {"k": "request", "s": ss, "e": es, "dir": cls, "text": text}
            events.append(request)
            in_ignored_phase = False
        elif cls == "ack":
            ack = {"k": "ack", "s": ss, "e": es, "ack": text}
            events.append(ack)
        elif cls == "data":
            if ack["ack"] in ("WAIT", "FAULT"):
                ack["data_phase"] = True
                with_ignored_phase.add(request["s"])
                ignored.append({"request_s": request["s"], "ack": ack["ack"],
                                "s": ss, "e": es, "v": int(text, 16)})
                in_ignored_phase = True
            else:
                events.append({"k": "data", "s": ss, "e": es, "v": int(text, 16)})
        elif cls == "parity":
            # "<expected><received>", at the clock edge of the parity bit.
            if in_ignored_phase:
                ignored[-1]["parity_s"] = ss
                ignored[-1]["parity_text"] = text
            else:
                events.append({"k": "parity_error", "s": ss, "text": text})
        else:
            raise SystemExit(f"unexpected swd annotation class {cls!r}")

    resets = {(e["s"], e["e"]) for e in events if e["k"] == "line_reset"}
    for ss, es, ptype, pdata in packets:
        if ptype == "LINE_RESET":
            # The same line resets as in the annotations.
            if (ss, es) not in resets:
                raise SystemExit(f"LINE_RESET packet {ss}-{es} has no reset annotation")
            continue
        addr, data, ack_text = pdata
        port, direction = ptype.split("_")
        ev = {"k": "transaction", "s": ss, "port": port, "dir": direction.lower(),
              "addr": addr, "ack": ack_text}
        if ack_text == "OK":
            ev["e"] = es
            ev["data"] = data
        elif ss in with_ignored_phase:
            ev["data_phase"] = True
        else:
            ev["e"] = es
        events.append(ev)

    events.sort(key=lambda e: (e["s"], SWD_ORDER[e["k"]]))
    return events, {"oracle_ignored_data_phases": ignored} if ignored else {}


# ---------------------------------------------------------------------------------------------
# Digest of a whole dump, for cases whose golden file stores only the first events
# ---------------------------------------------------------------------------------------------

def canonical_line(event):
    """One event as canonical JSON (sorted keys, no spaces) plus a newline."""
    return json.dumps(event, sort_keys=True, separators=(",", ":")) + "\n"


def fnv1a64(data):
    h = 0xCBF29CE484222325
    for b in data:
        h ^= b
        h = (h * 0x100000001B3) & 0xFFFFFFFFFFFFFFFF
    return h


def digest_of(events):
    text = "".join(canonical_line(e) for e in events)
    return {"events": len(events), "fnv1a64": "%016x" % fnv1a64(text.encode("utf-8"))}


# ---------------------------------------------------------------------------------------------
# Case table
# ---------------------------------------------------------------------------------------------
# `oracle` documents how libsigrokdecode was invoked for the dump (from sigrok-test's test.conf)
# and the equivalent sigrok-cli command line. `channels`/`options` are Bus Badger's.

DUMPS = "sigrok-dumps@" + SIGROK_DUMPS_COMMIT[:12]

CASES = [
    # ---- UART ----
    dict(name="uart_hello_world_8n1_115200", proto="uart", capture="uart/hello_world_8n1_115200.sr",
         upstream="uart/hello_world/8n1/hello_world_8n1_115200.sr",
         output="uart/hello_world_8n1_115200.output", line="tx",
         pd="uart:tx=0:baudrate=115200:format=ascii",
         channels={"rx": 0}, options={"baud": 115200}),
    dict(name="uart_hello_world_7o1_115200", proto="uart", capture="uart/hello_world_7o1_115200.sr",
         upstream="uart/hello_world/7o1/hello_world_7o1_115200.sr",
         output="uart/hello_world_7o1_115200.output", line="tx",
         pd="uart:tx=0:baudrate=115200:parity=odd:data_bits=7:format=ascii",
         channels={"rx": 0}, options={"baud": 115200, "data_bits": 7, "parity": "odd"}),
    dict(name="uart_hello_world_7o1_115200_decoded_as_even", proto="uart",
         capture="uart/hello_world_7o1_115200.sr",
         upstream="uart/hello_world/7o1/hello_world_7o1_115200.sr",
         output="uart/hello_world_7o1_115200_parity_err.output", line="tx",
         pd="uart:tx=0:baudrate=115200:parity=even:data_bits=7:format=ascii",
         channels={"rx": 0}, options={"baud": 115200, "data_bits": 7, "parity": "even"}),
    dict(name="uart_es51978_2400_7o1", proto="uart", capture="uart/es51978.sr",
         upstream="uart/cyrustek_es51978/es51978.sr",
         output="uart/cyrustek_es51978.output", line="rx",
         pd="uart:rx=0:baudrate=2400:data_bits=7:parity=odd:format=ascii:rx_packet_delim=10",
         channels={"rx": 0}, options={"baud": 2400, "data_bits": 7, "parity": "odd"}),
    dict(name="uart_count_19200_9n1", proto="uart", capture="uart/uart_count_19200_9n1.sr",
         upstream="uart/counter/uart_count_19200_9n1.sr",
         output="uart/uart_count_19200_9n1_hex.output", line="tx", format="hex",
         pd="uart:tx=0:baudrate=19200:data_bits=9:format=hex:tx_packet_len=16",
         channels={"rx": 0}, options={"baud": 19200, "data_bits": 9}),
    dict(name="uart_trekstor_ebr30_a_break_and_garbage", proto="uart",
         capture="uart/trekstor_ebr30_a_uart.sr",
         upstream="uart/trekstor_ebr30_a/trekstor_ebr30_a_uart.sr",
         output="uart/trekstor.output", line="rx",
         pd="uart:rx=1:format=ascii",
         channels={"rx": 1}, options={"baud": 115200}),
    # ---- SPI ----
    dict(name="spi_atmega32_mode0", proto="spi", capture="spi/spi_atmega32_00.sr",
         upstream="spi/spi_atmega32/spi_atmega32_00.sr",
         output="spi/atmega32_00_mosi.output", pd="spi:cs=0:mosi=1:clk=2",
         annotation_filter="mosi-data", max_events=600,
         channels={"cs": 0, "mosi": 1, "clk": 2}, options={}),
    dict(name="spi_mx25l1605d_probe", proto="spi", capture="spi/mx25l1605d_probe.sr",
         upstream="spi/mx25l1605d/mx25l1605d_probe.sr",
         output="spi/mx25l1605d_probe.output", pd="spi:cs=0:miso=1:clk=2:mosi=3",
         channels={"cs": 0, "miso": 1, "clk": 2, "mosi": 3}, options={}),
    dict(name="spi_count_lsb_first", proto="spi", capture="spi/spi-count-lsb.sr",
         upstream="spi/spi-count-lsb.sr",
         output="spi/spi_count_mosi_lsb.output", pd="spi:cs=1:clk=0:mosi=2:bitorder=lsb-first",
         annotation_filter="mosi-data",
         channels={"cs": 1, "clk": 0, "mosi": 2}, options={"bit_order": "lsb"}),
    dict(name="spi_16bit_words", proto="spi", capture="spi/16bit_spi.sr",
         upstream="spi/wordwidths/16bit_spi.sr",
         output="spi/16bit_spi.output", pd="spi:cs=12:clk=7:miso=9:mosi=8:wordsize=16",
         channels={"cs": 12, "clk": 7, "miso": 9, "mosi": 8}, options={"word_size": 16}),
    dict(name="spi_cc1101_burst_read", proto="spi", capture="spi/cc1101-burst-read.sr",
         upstream="spi/cc1101/cc1101-burst-read.sr",
         output="spi/cc1101-burst-read.output", pd="spi:mosi=0:miso=2:clk=1:cs=5",
         channels={"mosi": 0, "miso": 2, "clk": 1, "cs": 5}, options={}),
    # ---- I2C ----
    dict(name="i2c_rtc_ds1307_200khz", proto="i2c", capture="i2c/rtc_ds1307_200khz.sr",
         upstream="i2c/rtc_dallas_ds1307/rtc_ds1307_200khz.sr",
         output="i2c/rtc_ds1307_200khz.output",
         pd="i2c:scl=0:sda=1", pd_extra="initial_pin scl=1 sda=1",
         # The capture was triggered on the SDA edge of the first START, so that edge is not
         # in the capture. sigrok-test tells the oracle the pre-capture pin levels
         # (initial_pin scl=1 sda=1), which makes it see a START at sample 0. Bus Badger has no
         # such hint and correctly reports nothing until the first START it can observe.
         compare_from=253,
         compare_from_reason="first START edge precedes the capture; the oracle was given "
                             "the pre-capture pin levels (initial_pin scl=1 sda=1)",
         channels={"scl": 0, "sda": 1}, options={}),
    dict(name="i2c_wii_nunchuk_init", proto="i2c", capture="i2c/wii_nunchuk_init.sr",
         upstream="i2c/wii_nunchuk/wii_nunchuk_init.sr",
         output="i2c/wii_nunchuk_init.output", pd="i2c:scl=0:sda=1",
         channels={"scl": 0, "sda": 1}, options={}),
    dict(name="i2c_bh1750_hresolutionmode", proto="i2c", capture="i2c/bh1750_hresolutionmode.sr",
         upstream="i2c/rohm_bh1750/bh1750_hresolutionmode.sr",
         output="i2c/bh1750_hresolutionmode.output", pd="i2c:scl=0:sda=1",
         channels={"scl": 0, "sda": 1}, options={}),
    # ---- CAN ----
    dict(name="can_mcp2515_125k_std_id222_5bytes", proto="can",
         capture="can/mcp2515dm-bm-125kbits_msg_222_5bytes.sr",
         upstream="can/microchip_mcp2515dm-bm/mcp2515dm-bm-125kbits_msg_222_5bytes.sr",
         output="can/mcp2515dm-bm-125kbits_msg_222_5bytes.output",
         pd="can:can_rx=2:nominal_bitrate=125000",
         channels={"rx": 2}, options={"bitrate": 125000}),
    dict(name="can_mcp2515_125k_ext_id11223344_7bytes", proto="can",
         capture="can/mcp2515dm-bm-125kbits_extmsg_11223344_7bytes.sr",
         upstream="can/microchip_mcp2515dm-bm/mcp2515dm-bm-125kbits_extmsg_11223344_7bytes.sr",
         output="can/mcp2515dm-bm-125kbits_extmsg_11223344_7bytes.output",
         pd="can:can_rx=2:nominal_bitrate=125000",
         channels={"rx": 2}, options={"bitrate": 125000}),
    dict(name="can_mcp2515_125k_bus_load_25percent", proto="can",
         capture="can/mcp2515dm-bm-125kbits_bus_load_25percent.sr",
         upstream="can/microchip_mcp2515dm-bm/mcp2515dm-bm-125kbits_bus_load_25percent.sr",
         output="can/mcp2515dm-bm-125kbits_bus_load_25percent.output",
         pd="can:can_rx=2:nominal_bitrate=125000",
         channels={"rx": 2}, options={"bitrate": 125000}),
    dict(name="can_nmea2000_250k_undersampled", proto="can",
         capture="can/nmea2000_fuel_flow_gps_snippet.sr",
         upstream="can/nmea2000/lowrance_ep_60r_garmin_gps_17x/nmea2000_fuel_flow_gps_snippet.sr",
         output="can/nmea2000_fuel_flow_gps_snippet.output",
         pd="can:can_rx=0:nominal_bitrate=250000",
         channels={"rx": 0}, options={"bitrate": 250000}),
    dict(name="can_fd_std_without_brs_8", proto="can", capture="can/can_fd_std_without_brs_8.sr",
         upstream="can/can_fd/arbitrary_traffic/can_fd_std_without_brs_8.sr",
         output="can/can_fd_std_without_brs_8.output",
         pd="can:can_rx=0:nominal_bitrate=1000000",
         channels={"rx": 0}, options={"bitrate": 1000000}),
    dict(name="can_fd_ext_brs_8", proto="can", capture="can/can_fd_ext_brs_8.sr",
         upstream="can/can_fd/arbitrary_traffic/can_fd_ext_brs_8.sr",
         output="can/can_fd_ext_brs_8.output",
         pd="can:can_rx=0:nominal_bitrate=1000000",
         channels={"rx": 0}, options={"bitrate": 1000000}),
    dict(name="can_fd_std_brs_8", proto="can", capture="can/can_fd_std_brs_8.sr",
         upstream="can/can_fd/arbitrary_traffic/can_fd_std_brs_8.sr",
         output="can/can_fd_std_brs_8.output",
         pd="can:can_rx=0:nominal_bitrate=1000000",
         channels={"rx": 0}, options={"bitrate": 1000000}),
    dict(name="can_fd_std_without_brs_64", proto="can", capture="can/can_fd_std_without_brs_64.sr",
         upstream="can/can_fd/arbitrary_traffic/can_fd_std_without_brs_64.sr",
         output="can/can_fd_std_without_brs_64.output",
         pd="can:can_rx=0:nominal_bitrate=1000000",
         channels={"rx": 0}, options={"bitrate": 1000000}),
    dict(name="can_fd_std_brs_64", proto="can", capture="can/can_fd_std_brs_64.sr",
         upstream="can/can_fd/arbitrary_traffic/can_fd_std_brs_64.sr",
         output="can/can_fd_std_brs_64.output",
         pd="can:can_rx=0:nominal_bitrate=1000000",
         channels={"rx": 0}, options={"bitrate": 1000000}),
    dict(name="can_fd_ext_without_brs_8", proto="can", capture="can/can_fd_ext_without_brs_8.sr",
         upstream="can/can_fd/arbitrary_traffic/can_fd_ext_without_brs_8.sr",
         output="can/can_fd_ext_without_brs_8.output",
         pd="can:can_rx=0:nominal_bitrate=1000000",
         channels={"rx": 0}, options={"bitrate": 1000000}),
    dict(name="can_fd_ext_without_brs_64", proto="can", capture="can/can_fd_ext_without_brs_64.sr",
         upstream="can/can_fd/arbitrary_traffic/can_fd_ext_without_brs_64.sr",
         output="can/can_fd_ext_without_brs_64.output",
         pd="can:can_rx=0:nominal_bitrate=1000000",
         channels={"rx": 0}, options={"bitrate": 1000000}),
    dict(name="can_fd_ext_brs_64", proto="can", capture="can/can_fd_ext_brs_64.sr",
         upstream="can/can_fd/arbitrary_traffic/can_fd_ext_brs_64.sr",
         output="can/can_fd_ext_brs_64.output",
         pd="can:can_rx=0:nominal_bitrate=1000000",
         channels={"rx": 0}, options={"bitrate": 1000000}),
    # ---- 1-Wire ----
    dict(name="onewire_owfs_ds18b20", proto="onewire", capture="onewire/ds18b20.sr",
         upstream="onewire/owfs/ds18b20.sr",
         output="onewire_link/ds18b20.output", network_output="onewire_network/ds18b20.output",
         pd="onewire_link:owr=0", channels={"owr": 0}, options={}),
    dict(name="onewire_owfs_owdir", proto="onewire", capture="onewire/owdir.sr",
         upstream="onewire/owfs/owdir.sr",
         output="onewire_link/owdir.output", network_output="onewire_network/owdir.output",
         pd="onewire_link:owr=0", channels={"owr": 0}, options={}),
    dict(name="onewire_owfs_ds28ea00", proto="onewire", capture="onewire/ds28ea00.sr",
         upstream="onewire/owfs/ds28ea00.sr",
         output="onewire_link/ds28ea00.output", network_output="onewire_network/ds28ea00.output",
         pd="onewire_link:owr=0", channels={"owr": 0}, options={}),
    dict(name="onewire_2xds18b20", proto="onewire", capture="onewire/2xds18b20.sr",
         upstream="onewire/ds18b20/2xds18b20.sr",
         output="onewire_link/2xds18b20.output", network_output="onewire_network/2xds18b20.output",
         pd="onewire_link:owr=0", channels={"owr": 0}, options={}),
    # ---- I2S ----
    # Both captures are the same recording; the first is its first tenth, saved without a
    # sample rate in its metadata. I2S is clocked, so the sample rate does not matter.
    dict(name="i2s_2ch_32bit_8khz_no_samplerate", proto="i2s",
         capture="i2s/2ch-32bit-8khz-no-samplerate.sr",
         upstream="i2s/2ch-32bit-8khz/2ch-32bit-8khz-no-samplerate.sr",
         output="i2s/2ch-32bit-8khz-no-samplerate.output", pd="i2s:sck=0:ws=1:sd=2",
         max_events=400, digest=True,
         channels={"sck": 0, "ws": 1, "sd": 2}, options={}),
    dict(name="i2s_2ch_32bit_8khz", proto="i2s", capture="i2s/2ch-32bit-8khz.sr",
         upstream="i2s/2ch-32bit-8khz/2ch-32bit-8khz.sr",
         output="i2s/2ch-32bit-8khz.output", pd="i2s:sck=0:ws=1:sd=2",
         max_events=400, digest=True,
         channels={"sck": 0, "ws": 1, "sd": 2}, options={}),
    # ---- SWD ----
    # Upstream has two files of each name (one per debug adapter), so the vendored copies
    # carry the adapter in their name. sigrok-test runs the decoder with
    # `initial_pin swclk=0 swdio=0`: a capture that starts with SWCLK high starts with a
    # rising edge.
    dict(name="swd_ftdi_init_noreply", proto="swd", capture="swd/ftdi_init_noreply.sr",
         upstream="swd/ftdi_openocd/init_noreply.sr",
         output="swd/ftdi_openocd/init_noreply.output", python_output="swd/ftdi_openocd/init_noreply.python",
         pd="swd:swclk=0:swdio=1", pd_extra="initial_pin swclk=0 swdio=0",
         channels={"swclk": 0, "swdio": 1}, options={}),
    dict(name="swd_ftdi_init_write_0xabbabeeb", proto="swd", capture="swd/ftdi_init_write_0xabbabeeb.sr",
         upstream="swd/ftdi_openocd/init_write_0xabbabeeb.sr",
         output="swd/ftdi_openocd/init_write_0xabbabeeb.output", python_output="swd/ftdi_openocd/init_write_0xabbabeeb.python",
         pd="swd:swclk=0:swdio=1", pd_extra="initial_pin swclk=0 swdio=0",
         channels={"swclk": 0, "swdio": 1}, options={}),
    dict(name="swd_ftdi_init_wait_fault", proto="swd", capture="swd/ftdi_init_wait_fault.sr",
         upstream="swd/ftdi_openocd/init_wait_fault.sr",
         output="swd/ftdi_openocd/init_wait_fault.output", python_output="swd/ftdi_openocd/init_wait_fault.python",
         pd="swd:swclk=0:swdio=1", pd_extra="initial_pin swclk=0 swdio=0",
         max_events=300, digest=True,
         channels={"swclk": 0, "swdio": 1}, options={}),
    dict(name="swd_stlink_init_write_0xabbabeeb", proto="swd", capture="swd/stlink_init_write_0xabbabeeb.sr",
         upstream="swd/stlink_openocd/init_write_0xabbabeeb.sr",
         output="swd/stlink_openocd/init_write_0xabbabeeb.output", python_output="swd/stlink_openocd/init_write_0xabbabeeb.python",
         pd="swd:swclk=0:swdio=1", pd_extra="initial_pin swclk=0 swdio=0",
         max_events=300, digest=True,
         channels={"swclk": 0, "swdio": 1}, options={}),
    dict(name="swd_stlink_wait_retry", proto="swd", capture="swd/stlink_wait_retry.sr",
         upstream="swd/stlink_openocd/wait_retry.sr",
         output="swd/stlink_openocd/wait_retry.output", python_output="swd/stlink_openocd/wait_retry.python",
         pd="swd:swclk=0:swdio=1", pd_extra="initial_pin swclk=0 swdio=0",
         max_events=300, digest=True,
         channels={"swclk": 0, "swdio": 1}, options={}),
]

CONVERTERS = {"uart": convert_uart, "spi": convert_spi, "i2c": convert_i2c, "can": convert_can,
              "i2s": convert_i2s}


def main():
    if len(sys.argv) != 2:
        raise SystemExit(__doc__)
    test_root = os.path.join(sys.argv[1], "decoder", "test")
    os.makedirs(GOLDEN_DIR, exist_ok=True)
    for case in CASES:
        anns = read_annotations(os.path.join(test_root, case["output"]))
        extra = {}
        if case["proto"] == "onewire":
            net = read_annotations(os.path.join(test_root, case["network_output"]))
            events = convert_onewire(anns, case, net)
        elif case["proto"] == "swd":
            packets = read_swd_python(os.path.join(test_root, case["python_output"]))
            events, extra = convert_swd(anns, case, packets)
        else:
            events = CONVERTERS[case["proto"]](anns, case)

        doc = {
            "name": case["name"],
            "decoder": case["proto"],
            "capture": case["capture"],
            "channels": case["channels"],
            "options": case["options"],
            "oracle": {
                "implementation": "libsigrokdecode (sigrok protocol decoders)",
                "capture_source": f"{DUMPS}:{case['upstream']}",
                "expected_output_source":
                    f"sigrok-test@{SIGROK_TEST_COMMIT[:12]}:decoder/test/{case['output']}",
                "decoder_stack": case["pd"]
                    + (" -> onewire_network" if case["proto"] == "onewire" else "")
                    + (" (" + case["pd_extra"] + ")" if "pd_extra" in case else ""),
                "equivalent_sigrok_cli":
                    f"sigrok-cli -i {case['upstream']} -P {case['pd']}"
                    + (",onewire_network" if case["proto"] == "onewire" else "")
                    + " --protocol-decoder-samplenum -A "
                    + case["pd"].split(":", 1)[0]
                    + ("=" + case["annotation_filter"] if "annotation_filter" in case else ""),
                "generated_by": "tools/regen_goldens.py (re-shapes the oracle dump; see README.md)",
            },
        }
        if "compare_from" in case:
            # Oracle events before this sample have no counterpart (reason recorded alongside).
            doc["compare_from"] = case["compare_from"]
            doc["compare_from_reason"] = case["compare_from_reason"]
        max_events = case.get("max_events")
        if case.get("digest"):
            # The whole dump is still compared: by event count and a digest over every event
            # (see `digest_of`), while only the first `max_events` are stored in full.
            doc["oracle_digest"] = digest_of(events)
        if max_events is not None and len(events) > max_events:
            # Keep the golden file small: only the first `max_events` oracle events are stored,
            # and the test only compares our frames that start at or before `compare_until`.
            # Events that start on the same sample stay together.
            while max_events < len(events) and events[max_events]["s"] == events[max_events - 1]["s"]:
                max_events += 1
            events = events[:max_events]
            doc["compare_until"] = events[-1]["s"]
        doc.update(extra)
        doc["events"] = events

        path = os.path.join(GOLDEN_DIR, case["name"] + ".json")
        with open(path, "w", encoding="utf-8") as fh:
            head = json.dumps({k: v for k, v in doc.items() if k != "events"}, indent=2)
            fh.write(head[:-2] + ',\n  "events": [\n')
            fh.write(",\n".join("    " + json.dumps(e, separators=(",", ":")) for e in events))
            fh.write("\n  ]\n}\n")
        print(f"{case['name']}: {len(events)} events")


if __name__ == "__main__":
    main()
