# Plays exact signal patterns on GP0..GP15 of a Raspberry Pi Pico 2 (MicroPython).
#
# bus-badger-bench sends this file to the Pico every time it connects; nothing has to be
# installed on the Pico but the official MicroPython firmware. All protocol knowledge is on
# the PC. The Pico only plays a list of 32-bit words: levels of 16 pins in the low half, and
# how long to hold them (in system clock cycles, minus 3) in the high half. The PIO does the
# timing and DMA feeds it, so nothing here affects the signal once it plays.
#
# Commands are lines of text; every one is answered by a line "@ok <json>" or "@err <text>".

import binascii
import json
import machine
import os
import rp2
import sys
import time
import uctypes
from array import array

VERSION = 1
CLOCK = 150_000_000
PINS = 16
# Without a command for this long the pins are switched off, so that a crashed PC program
# cannot leave a Pico driving wires.
WATCHDOG_MS = 15_000

RP2350 = "RP2350" in sys.implementation._machine
PADS = 0x40038000 if RP2350 else 0x4001C000
CLEAR = 0x3000  # atomic "clear these bits" alias
PAD_INPUT_ENABLE = 1 << 6
PIO0_FDEBUG = 0x50200008
SM0_TXSTALL = 1 << 24
MAX_REPEATS = 64


def program(count):
    # Do not call the argument `pins`: that would hide the PIO name used below.
    @rp2.asm_pio(
        out_init=(rp2.PIO.OUT_LOW,) * count,
        out_shiftdir=rp2.PIO.SHIFT_RIGHT,
        autopull=True,
        pull_thresh=32,
        fifo_join=rp2.PIO.JOIN_TX,
    )
    def play():
        # Each word takes 3 + x cycles.
        wrap_target()
        out(pins, 16)
        out(x, 16)
        label("hold")
        jmp(x_dec, "hold")
        wrap()

    return play


class Player:
    def __init__(self):
        if not RP2350:
            # Made for 133 MHz; more needs 1.15 V instead of 1.10 V (register VREG).
            machine.mem32[0x40064000] = 0xC1
            time.sleep_ms(1)
        machine.freq(CLOCK)
        self.led = machine.Pin("LED", machine.Pin.OUT, value=0)
        self.sm = None
        self.data = rp2.DMA()
        self.restart = rp2.DMA()
        self.addresses = array("I", [0] * (MAX_REPEATS + 1))
        self.words = 0
        self.expected_crc = 0
        self.received = 0
        self.endless = False
        self.last_command = time.ticks_ms()
        self.release()
        # The largest block that leaves MicroPython room to work.
        size = 65536
        while True:
            try:
                self.buffer = bytearray(size * 4)
                spare = bytearray(40_000)
                del spare
                break
            except MemoryError:
                self.buffer = None
                size -= 4096
                if size < 8192:
                    raise
        self.capacity = size
        self.view = memoryview(self.buffer)
        self.timer = machine.Timer(-1, period=1000, callback=self.watchdog)

    def watchdog(self, _):
        if self.sm and time.ticks_diff(time.ticks_ms(), self.last_command) > WATCHDOG_MS:
            self.release()

    def release(self):
        """Stop, and disconnect all pins."""
        # The channel that restarts the other one goes first.
        self.restart.active(0)
        self.data.active(0)
        self.restart.active(0)
        if self.sm:
            self.sm.active(0)
            self.sm = None
        rp2.PIO(0).remove_program()
        for n in range(PINS):
            machine.Pin(n, machine.Pin.IN, None)
            # Early RP2350 chips (erratum E9) leak into floating pins while the input is on.
            machine.mem32[PADS + 4 + 4 * n + CLEAR] = PAD_INPUT_ENABLE
        self.led.value(0)

    def hello(self):
        return {
            "version": VERSION,
            "board": sys.implementation._machine,
            "micropython": os.uname().release,
            "id": binascii.hexlify(machine.unique_id()).decode(),
            "clock": machine.freq(),
            "words": self.capacity,
        }

    def load(self, words, crc):
        """Announce a pattern; `data` lines follow."""
        words = int(words)
        if not 0 < words <= self.capacity:
            raise ValueError("pattern does not fit")
        self.release()
        self.words = words
        self.expected_crc = int(crc)
        self.received = 0

    def chunk(self, offset, text):
        offset = int(offset)
        if offset != self.received:
            raise ValueError("expected offset %d" % self.received)
        chunk = binascii.a2b_base64(text)
        end = offset + len(chunk)
        if end > self.words * 4:
            raise ValueError("too much data")
        self.view[offset:end] = chunk
        self.received = end

    def arm(self, pins):
        """Drive GP0..GP<pins-1> at the levels the pattern starts with."""
        pins = int(pins)
        if pins not in (8, 16):
            raise ValueError("8 or 16 pins")
        if self.received != self.words * 4 or not self.words:
            raise ValueError("no complete pattern")
        if binascii.crc32(self.view[: self.words * 4]) != self.expected_crc:
            raise ValueError("pattern was damaged on the way")
        self.release()
        self.sm = rp2.StateMachine(0, program(pins), freq=machine.freq(), out_base=machine.Pin(0))
        # One short step with the first levels; then the PIO waits for more, holding them.
        self.sm.put(self.view[0] | self.view[1] << 8)
        self.sm.active(1)

    def play(self, repeats):
        """Play the pattern `repeats` times, or without end (0)."""
        repeats = int(repeats)
        if not self.sm:
            raise ValueError("not armed")
        if not 0 <= repeats <= MAX_REPEATS:
            raise ValueError("too many repeats")
        if self.data.active() or self.restart.active():
            raise ValueError("already playing")
        address = uctypes.addressof(self.buffer)
        # One channel feeds the PIO. When it is done, it starts the other one, which starts
        # it again by writing its read address; writing 0 there ends the chain.
        for i in range(MAX_REPEATS + 1):
            self.addresses[i] = address if repeats == 0 or i < repeats - 1 else 0
        self.restart.config(
            read=self.addresses,
            write=self.data.registers[15:16],  # AL3_READ_ADDR_TRIG
            count=1,
            ctrl=self.restart.pack_ctrl(inc_read=repeats != 0, inc_write=False),
        )
        self.endless = repeats == 0
        self.data.config(
            read=self.buffer,
            write=self.sm,
            count=self.words,
            ctrl=self.data.pack_ctrl(
                inc_write=False, treq_sel=0, chain_to=self.restart.channel, high_pri=True
            ),
            trigger=True,
        )
        self.led.value(1)
        time.sleep_us(20)
        # The PIO was waiting until now; from here on it must never run dry.
        machine.mem32[PIO0_FDEBUG] = SM0_TXSTALL

    def status(self):
        stalled = bool(machine.mem32[PIO0_FDEBUG] & SM0_TXSTALL)
        return {"on": self.sm is not None, "starved": self.endless and self.sm is not None and stalled}

    def levels(self):
        """What GP0..GP15 see from outside, with their own output off."""
        self.release()
        value = 0
        for n in range(PINS):
            value |= machine.Pin(n, machine.Pin.IN, None).value() << n
        self.release()
        return value

    def run(self):
        commands = {
            "hello": self.hello,
            "load": self.load,
            "data": self.chunk,
            "arm": self.arm,
            "play": self.play,
            "stop": self.release,
            "status": self.status,
            "levels": self.levels,
            "ping": lambda: None,
        }
        while True:
            words = sys.stdin.readline().split()
            if not words:
                continue
            self.last_command = time.ticks_ms()
            try:
                result = commands[words[0]](*words[1:])
                print("@ok", json.dumps(result))
            except Exception as e:
                print("@err", type(e).__name__, e)


player = Player()
try:
    player.run()
finally:
    player.timer.deinit()
    player.release()
    player.data.close()
    player.restart.close()
