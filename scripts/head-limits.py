#!/usr/bin/env python3
"""Bound the four head joints so a runaway policy cannot wind the harness off.

The HD-1910 is a multi-turn position servo -- phase bit 4 reports the full angle, so a
present position of 7947 is normal -- and with no limit written the head can be driven
past a full turn. That tore the head wiring out once already.

Two things here are not obvious and both cost a debugging session on 2026-12-08:

1. **Registers 9..12 must be written as one 4-byte packet.** Two separate 2-byte writes
   (minimum, then maximum) are acknowledged and read back correctly, then revert at the
   next power-up. Only the single packet commits.

2. **Verify with the servo's own REBOOT (0x08), not a read-back.** The read-back has
   said "0" for a value that was gone after the next power cycle. REBOOT reloads every
   EEPROM cell into the running register exactly as a power-up does, in one second.

Values are absolute counts derived from the joint zero, not from wherever the head
happens to be sitting -- the head sags before the bus is released, so neck_pitch read
1819 one minute and 1691 the next. Home is 0 deg for yaw/roll (raw 2048) and +20 deg for
the two pitch joints (raw 2048 - 20 * 11.3778 ~= 1820).

Spans are the tighter side of the shipped model's range (`robot_walk.xml`):
neck_pitch -90..+60, head_pitch -90..+90, head_yaw -170..+170, head_roll -25..+25.

  sudo systemctl stop robotd          # the bus must be free
  sudo python3 head-limits.py --verify
  sudo python3 head-limits.py --apply
  sudo systemctl start robotd
"""
import sys
import time

PORT = "/dev/ttyS2"
READ = 0x02
WRITE = 0x03
REBOOT = 0x08
PING = 0x01
LOCK = 55
MIN_ADDR = 9

COUNTS_PER_DEG = 4096.0 / 360.0
HOME_RAW = {30: 1820, 31: 1820, 32: 2048, 33: 2048}
SPANS = {30: (60.0, "neck_pitch"), 31: (70.0, "head_pitch"),
         32: (170.0, "head_yaw"), 33: (25.0, "head_roll")}


class Bus:
    def __init__(self, port):
        import termios
        import tty
        self.fd = open(port, "r+b", buffering=0)
        tty.setraw(self.fd)
        a = termios.tcgetattr(self.fd)
        a[4] = a[5] = termios.B1000000
        termios.tcsetattr(self.fd, termios.TCSANOW, a)

    def tx(self, sid, instr, params=()):
        body = [sid, len(params) + 2, instr] + list(params)
        self.fd.write(bytes([0xFF, 0xFF] + body + [(~sum(body)) & 0xFF]))
        self.fd.flush()

    def rx(self, timeout=0.06):
        import select
        buf = b""
        end = time.time() + timeout
        while time.time() < end:
            r, _, _ = select.select([self.fd], [], [], 0.006)
            if r:
                buf += self.fd.read(64)
                if len(buf) >= 6:
                    break
        return buf

    def ping(self, sid):
        self.rx(0.012)
        self.tx(sid, PING)
        b = self.rx()
        return bool(b) and len(b) > 2 and b[2] == sid

    def read_word(self, sid, addr):
        self.rx(0.012)
        self.tx(sid, READ, [addr, 2])
        b = self.rx()
        if len(b) < 6 or b[0] != 0xFF:
            return None
        p = b[5:5 + b[3] - 2]
        return (p[0] | (p[1] << 8)) if len(p) == 2 else None

    def write_bytes(self, sid, addr, data):
        self.rx(0.012)
        self.tx(sid, WRITE, [addr] + list(data))
        b = self.rx()
        return bool(b) and len(b) > 4 and b[4] == 0

    def reboot(self, sid):
        self.rx(0.012)
        self.tx(sid, REBOOT)
        self.rx(0.2)


def target(sid):
    deg = SPANS[sid][0]
    span = int(round(deg * COUNTS_PER_DEG))
    home = HOME_RAW[sid]
    return max(0, home - span), min(4095, home + span)


def main():
    apply_ = "--apply" in sys.argv
    bus = Bus(PORT)
    print("%-4s %-11s %8s %8s %8s  %6s  %s"
          % ("id", "joint", "home", "min", "max", "span", "verdict"))
    bad = 0
    for sid in sorted(SPANS):
        _, name = SPANS[sid]
        lo, hi = target(sid)
        if not bus.ping(sid):
            print("%-4d %-11s OFFLINE" % (sid, name))
            bad += 1
            continue
        if apply_:
            bus.write_bytes(sid, LOCK, [0])
            time.sleep(0.03)
            bus.write_bytes(sid, MIN_ADDR, [lo & 0xFF, lo >> 8, hi & 0xFF, hi >> 8])
            time.sleep(0.06)
            bus.write_bytes(sid, LOCK, [1])
            time.sleep(0.08)
        bus.reboot(sid)
        time.sleep(1.3)
        got_lo = bus.read_word(sid, MIN_ADDR)
        got_hi = bus.read_word(sid, MIN_ADDR + 2)
        good = got_lo == lo and got_hi == hi
        if not good:
            bad += 1
        print("%-4d %-11s %8d %8d %8d  %+5.0f  %s"
              % (sid, name, HOME_RAW[sid], got_lo, got_hi, SPANS[sid][0],
                 "ok" if good else "MISMATCH (want %d..%d)" % (lo, hi)))
    print()
    if apply_:
        print("written, verified across a servo reboot" if bad == 0
              else "%d servo(s) did not take" % bad)
    else:
        print("dry run (still verified by reboot); add --apply to write" if bad == 0
              else "%d servo(s) differ from the intended values" % bad)
    return 0 if bad == 0 else 1


if __name__ == "__main__":
    sys.exit(main())
