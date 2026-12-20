#!/usr/bin/env python3
"""Check shaper.py with plain sockets — no app, no relay: a socket standing in for the
relay's QUIC port counts (and echoes) what arrives, one for its TCP port reads and discards.

  python3 shaper_test.py            # every check, ~30 s; exit status 0 = all passed

Checks: the shared uplink carries its rate (within 3 %) for several client addresses at
once; every client address gets its own upstream socket and its own answers back (a
group call's legs are not scrambled); a `--plan` rate change and a `--conf` dead network
take effect mid-flood; `--down-split flow` keeps one leg's flooded path off another's,
`member` does not; `--real-ip` adds its header to request heads only; a TCP connection
pushed past the uplink leaves the shaper holding its queue and a few packets, not a
buffer of its own; a shaped pipe paused mid-backlog still hands one connection's bytes on in
order. Standard library only.
"""
import json
import os
import socket
import subprocess
import sys
import tempfile
import threading
import time

HERE = os.path.dirname(os.path.abspath(__file__))


def free_port(kind):
    s = socket.socket(socket.AF_INET, kind)
    s.bind(("127.0.0.1", 0))
    port = s.getsockname()[1]
    s.close()
    return port


class FarEnd:
    """The relay's QUIC port, as far as the shaper can tell: records arrivals, and echoes
    each datagram to whoever sent it when `echo` is set."""

    def __init__(self, echo=False):
        self.sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        self.sock.bind(("127.0.0.1", 0))
        self.port = self.sock.getsockname()[1]
        self.echo = echo
        self.got = []  # (time, addr, bytes)
        self.lock = threading.Lock()
        threading.Thread(target=self.run, daemon=True).start()

    def run(self):
        while True:
            try:
                data, addr = self.sock.recvfrom(4096)
            except OSError:
                return
            with self.lock:
                self.got.append((time.monotonic(), addr, data))
            if self.echo:
                self.sock.sendto(data, addr)

    def bps(self, t0, frm, to):
        with self.lock:
            n = sum(len(d) for t, _, d in self.got if t0 + frm <= t < t0 + to)
        return n * 8.0 / (to - frm)


class Shaper:
    def __init__(self, far, *extra, relay="127.0.0.1:9"):
        udp = free_port(socket.SOCK_DGRAM)
        # The QUIC port rewrite wants the two ports the same length; ephemeral ones are.
        assert len(str(udp)) == len(str(far.port))
        self.udp = udp
        self.tcp = free_port(socket.SOCK_STREAM)
        self.proc = subprocess.Popen(
            [sys.executable, os.path.join(HERE, "shaper.py"), "--tcp",
             str(self.tcp), "--udp", str(udp), "--relay",
             relay, "--relay-quic", str(far.port), *map(str, extra)],
            stdout=subprocess.PIPE, text=True)
        line = self.proc.stdout.readline()
        assert line.startswith("shaper:"), line
        threading.Thread(target=self.drain, daemon=True).start()

    def drain(self):
        for _ in self.proc.stdout:
            pass

    def stop(self):
        self.proc.terminate()
        self.proc.wait()


def flood(socks, port, bps, secs, tag=None):
    start = time.monotonic()
    sent, k = 0.0, 0
    pkt = b"\x5a" * 1200
    while time.monotonic() - start < secs:
        due = (time.monotonic() - start) * bps / 8.0
        while sent < due:
            socks[k % len(socks)].sendto(tag(k) if tag else pkt, ("127.0.0.1", port))
            k += 1
            sent += 1200
        time.sleep(0.001)


def clients(n):
    out = []
    for _ in range(n):
        s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        s.bind(("127.0.0.1", 0))
        out.append(s)
    return out


def within(got, want, share):
    return abs(got - want) <= want * share


FAILED = []


def check(ok, what):
    print(("ok    " if ok else "FAIL  ") + what, flush=True)
    if not ok:
        FAILED.append(what)


def rate_is_carried():
    for rate in (1_500_000, 3_000_000, 10_000_000):
        far = FarEnd()
        sh = Shaper(far, "--up", rate, "--queue-ms", 100)
        try:
            socks = clients(4)
            t0 = time.monotonic()
            flood(socks, sh.udp, rate * 1.25, 3.0)
            time.sleep(0.2)
            got = far.bps(t0, 1.0, 3.0)
            sources = {a for _, a, _ in far.got}
            check(within(got, rate, 0.03),
                  f"{rate // 1000} kb/s shared by 4 flows carried {got:.0f} b/s "
                  f"({(got / rate - 1) * 100:+.2f} %)")
            check(len(sources) == 4, f"the relay saw {len(sources)} flows of 4")
        finally:
            sh.stop()


def legs_are_not_scrambled():
    far = FarEnd(echo=True)
    sh = Shaper(far, "--up", 2_000_000)
    try:
        socks = clients(3)
        got = {i: [] for i in range(3)}

        def listen(i):
            socks[i].settimeout(1.0)
            while True:
                try:
                    data, _ = socks[i].recvfrom(4096)
                except OSError:
                    return
                got[i].append(data[0])

        threads = [threading.Thread(target=listen, args=(i,), daemon=True) for i in range(3)]
        for t in threads:
            t.start()
        for k in range(150):
            socks[k % 3].sendto(bytes([k % 3]) * 200, ("127.0.0.1", sh.udp))
            time.sleep(0.004)
        for t in threads:
            t.join()
        mixed = [i for i in range(3) if any(b != i for b in got[i])]
        check(not mixed and all(len(got[i]) == 50 for i in range(3)),
              f"each of 3 client addresses got its own answers back "
              f"({[len(got[i]) for i in range(3)]} of 50, scrambled: {mixed})")
    finally:
        sh.stop()


def rates_change_mid_flood():
    far = FarEnd()
    conf = tempfile.NamedTemporaryFile("w", suffix=".json", delete=False)
    json.dump({}, conf)
    conf.close()
    sh = Shaper(far, "--up", 4_000_000, "--queue-ms", 50, "--plan", "1.5=up:1000000",
                "--conf", conf.name)
    try:
        t0 = time.monotonic()

        def kill_then_restore():
            time.sleep(3.0)
            with open(conf.name, "w") as f:
                json.dump({"up": -1, "drop": True}, f)
            time.sleep(0.8)
            with open(conf.name, "w") as f:
                json.dump({"up": 1000000}, f)

        threading.Thread(target=kill_then_restore, daemon=True).start()
        flood(clients(2), sh.udp, 5_000_000, 4.6)
        time.sleep(0.2)
        before, after = far.bps(t0, 0.5, 1.5), far.bps(t0, 2.0, 3.0)
        dead, back = far.bps(t0, 3.4, 3.7), far.bps(t0, 4.2, 4.6)
        check(within(before, 4e6, 0.04), f"4 Mb/s before the plan's change: {before:.0f}")
        check(within(after, 1e6, 0.04), f"1 Mb/s after it: {after:.0f}")
        check(dead == 0, f"nothing through a dead network (--conf): {dead:.0f}")
        check(within(back, 1e6, 0.15), f"1 Mb/s once it is back: {back:.0f}")
    finally:
        sh.stop()
        os.unlink(conf.name)


def ways_back_split_as_told():
    for split in ("flow", "member"):
        far = FarEnd()
        sh = Shaper(far, "--down", 500_000, "--down-split", split)
        try:
            a, b = clients(2)
            a.sendto(b"A", ("127.0.0.1", sh.udp))
            b.sendto(b"B", ("127.0.0.1", sh.udp))
            time.sleep(0.2)
            addr = {d: s for _, s, d in far.got}
            lat = []

            def listen():
                b.settimeout(2.5)
                while True:
                    try:
                        data, _ = b.recvfrom(4096)
                    except OSError:
                        return
                    lat.append((time.monotonic() - float(data.decode())) * 1000)

            t = threading.Thread(target=listen, daemon=True)
            t.start()

            def flood_a():
                start, sent = time.monotonic(), 0
                while time.monotonic() - start < 1.0:
                    while sent < (time.monotonic() - start) * 1_000_000 / 8:
                        far.sock.sendto(b"\x09" * 1000, addr[b"A"])
                        sent += 1000
                    time.sleep(0.001)

            threading.Thread(target=flood_a, daemon=True).start()
            for _ in range(20):
                far.sock.sendto(f"{time.monotonic():.6f}".encode(), addr[b"B"])
                time.sleep(0.05)
            t.join()
            lat.sort()
            p90 = lat[(len(lat) - 1) * 9 // 10] if lat else float("inf")
            if split == "flow":
                check(len(lat) == 20 and p90 < 20,
                      f"per flow: B's path untouched by A's flood (p90 {p90:.1f} ms)")
            else:
                check(len(lat) == 20 and p90 > 150,
                      f"per member: B queued behind A on one downlink (p90 {p90:.1f} ms)")
        finally:
            sh.stop()


def tcp_holds_no_hidden_buffer():
    """A TCP connection pushed harder than the uplink: what it has sent and the relay not yet
    got is the uplink's queue and a few packets (`--tcp-window`), not a buffer of its own —
    with `--tcp-window 0` (the kernel's and asyncio's defaults) about 200 kB."""
    import fcntl
    import struct
    sink = socket.socket()
    sink.bind(("127.0.0.1", 0))
    sink.listen(4)
    got = [0]

    def drain():
        while True:
            try:
                conn, _ = sink.accept()
            except OSError:
                return
            while True:
                data = conn.recv(65536)
                if not data:
                    break
                got[0] += len(data)

    threading.Thread(target=drain, daemon=True).start()
    rate, queue_ms = 1_000_000, 500
    queue = rate * queue_ms // 8000
    for window, at_most, at_least in ((None, queue + 16_000, 0), (0, None, queue + 100_000)):
        far = FarEnd()
        extra = ["--up", rate, "--queue-ms", queue_ms]
        if window is not None:
            extra += ["--tcp-window", window]
        sh = Shaper(far, *extra, relay=f"127.0.0.1:{sink.getsockname()[1]}")
        try:
            c = socket.create_connection(("127.0.0.1", sh.tcp))
            c.setblocking(False)
            start, pushed, before = time.monotonic(), 0, got[0]
            while time.monotonic() - start < 2.0:
                try:
                    pushed += c.send(b"\x5a" * 1200)
                except BlockingIOError:
                    time.sleep(0.002)
            outq = struct.unpack("i", fcntl.ioctl(c, 0x5411, b"\0\0\0\0"))[0]  # SIOCOUTQ
            held = pushed - outq - (got[0] - before)
            ok = (at_most is None or held <= at_most) and held >= at_least
            check(ok, f"TCP, --tcp-window {'default' if window is None else window}: the shaper "
                      f"held {held // 1000} kB of a connection (queue {queue // 1000} kB)")
            c.close()
        finally:
            sh.stop()
    sink.close()


def real_ip_is_added():
    """--real-ip: every request head gets the header (bodies, chunked bodies and the
    WebSocket's frames after an Upgrade pass untouched), whatever the read boundaries."""
    sys.path.insert(0, HERE)
    sys.dont_write_bytecode = True  # no __pycache__ beside the scripts
    from shaper import RealIp
    reqs = (b"GET /a HTTP/1.1\r\nHost: x\r\n\r\n"
            b"POST /b HTTP/1.1\r\nContent-Length: 5\r\n\r\nhello"
            b"POST /c HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n0\r\n\r\n"
            b"GET /ws HTTP/1.1\r\nUpgrade: websocket\r\n\r\n\x81\x05hello")
    for step in (1, 7, 1200):
        r = RealIp("10.0.0.3")
        out = b"".join(r.feed(reqs[i:i + step]) for i in range(0, len(reqs), step))
        check(out.count(b"\r\nX-Real-IP: 10.0.0.3\r\n") == 4 and out.endswith(b"\x81\x05hello")
              and b"\r\n\r\nhelloPOST" in out and len(out) == len(reqs) + 4 * len(b"X-Real-IP: 10.0.0.3\r\n"),
              f"--real-ip: header in each of 4 request heads, bodies intact (reads of {step} B)")


def bytes_leave_in_order():
    """A shaped pipe hands its bytes on in the order they were handed to it, also when this
    process is paused for a moment — a busy host's scheduler, a garbage collection — while
    the pipe has a backlog. A TCP connection's chunks overtaking one another is a corrupt
    byte stream: on a WebSocket, frames the far end cannot parse, and the connection closed
    (what dropped the sharer's WebSocket legs on the five-instance rig)."""
    sys.path.insert(0, HERE)
    sys.dont_write_bytecode = True
    import argparse
    import asyncio
    from shaper import Link, Pipe

    class Paused(asyncio.Queue):
        """Taking a packet off the queue, now and then, while the scheduler has this process
        off the CPU for a few milliseconds."""
        n = 0

        def get_nowait(self):
            Paused.n += 1
            if Paused.n % 7 == 0:
                time.sleep(0.004)
            return super().get_nowait()

    async def run(rate, delay_ms):
        args = argparse.Namespace(up=rate, down=0, delay=delay_ms, queue_ms=0, loss_up=0.0,
                                  loss_down=0.0, conf=None, tcp_window=4096)
        link = Link(args)
        pipe = Pipe(link, "up")
        pipe.queue = Paused()
        got = []
        for i in range(300):
            pipe.push(i.to_bytes(4, "big") * 300, got.append, "tcp:1")
        for _ in range(400):
            await asyncio.sleep(0.01)
            if len(got) == 300:
                break
        pipe.task.cancel()
        return [int.from_bytes(d[:4], "big") for d in got]

    for rate, delay_ms in ((10_000_000, 0), (10_000_000, 20), (0, 20)):
        order = asyncio.run(run(rate, delay_ms))
        swapped = sum(1 for a, b in zip(order, order[1:]) if b < a)
        check(order == list(range(300)),
              f"a paused shaper keeps one connection's bytes in order (up {rate} bit/s, delay "
              f"{delay_ms} ms: {len(order)} of 300 handed on, {swapped} overtaken)")


if __name__ == "__main__":
    bytes_leave_in_order()
    real_ip_is_added()
    rate_is_carried()
    legs_are_not_scrambled()
    rates_change_mid_flood()
    ways_back_split_as_told()
    tcp_holds_no_hidden_buffer()
    print("all passed" if not FAILED else f"{len(FAILED)} FAILED", flush=True)
    sys.exit(1 if FAILED else 0)
