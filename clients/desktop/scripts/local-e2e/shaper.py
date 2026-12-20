#!/usr/bin/env python3
"""A bad link for one test instance: point that instance at this instead of the relay.

  shaper.py --tcp 5073 --udp 4474 --relay 127.0.0.1:5072 --relay-quic 4473 \
            --up 800000 [--down 0] [--delay 0] [--conf link.json] \
            [--queue-ms N] [--loss-up P] [--loss-down P] [--down-split member|flow] \
            [--plan "30=down:300000;60=down:0"] [--stats stats.jsonl] [--real-ip 10.0.0.1]

Everything the instance sends to the relay — HTTP, the delivery socket, every call socket,
and every QUIC media connection — goes through ONE bucket of `--up` bits per second with an
unbounded queue behind it (the honest model of a bufferbloated home uplink: nothing is
dropped, everything is late). In a group call that is the member's shared uplink: all its
pair legs queue in it, in the order they were handed over. `--down` shapes the other
direction the same way, one bucket for the instance (`--down-split member`, the default) or
one per connection (`--down-split flow`: each pair leg's path on its own); 0 is unshaped.
`--delay` adds that many milliseconds each way.

QUIC: every client address (each QUIC endpoint: a group call has one per pair leg) gets an
upstream socket of its own, so the relay sees each leg as its own flow and answers reach the
endpoint they belong to (a NAT-like mapping). The previous version remembered one client
address and scrambled a group call's legs (member counts flapped, 7–13 s of audio lost per
30 s in a five-instance run on 0.1.69). Mappings idle for two minutes are let go.

The relay advertises its QUIC port in a JSON document fetched over HTTP, so the port in
that document is rewritten on the way through to the one this listens on (same number of
digits, so nothing else about the response changes).

`--queue-ms` bounds the queue (both directions) to that much time at the current rate: an
ordinary router. Datagrams past it are tail-dropped; TCP is not read until there is room.

`--tcp-window` (bytes, default 4096) is the receive buffer the instance's TCP connections are
accepted with, and this end reads them no further ahead than that (key "tcp_window" in
`--conf` sets it for connections accepted after the change; only `--tcp-window 0` gives the
old model). What a connection has sent and the shaper not yet taken into its queue is then a
few packets, as on a real path, where everything past a router's queue is dropped and the
sender keeps it. With the kernel's default buffer (which grows itself while it is read
quickly) and asyncio's, every connection carried a hidden buffer of its own beside the
queue — a connection pushed for 2 s past a 1 Mb/s uplink left 3.5 MB in the shaper, ~8 kB
with the default — in front of that leg's voice, where a real network holds none.
`--loss-up` / `--loss-down` drop that share of datagrams (QUIC only; 0..1).

`--conf` names a JSON file re-read four times a second: {"up": bps, "down": bps,
"delay_ms": n, "drop": bool, "queue_ms": n, "loss_up": p, "loss_down": p}; keys left out
keep their value. A rate of -1 is an outage (everything waits); 0 is unshaped. With
"drop": true an outage is a *dead* network instead of a stalled one: datagrams in that
direction are dropped, not held; TCP connections already open still wait (as their
retransmissions would carry them once the path is back), and ones opened during it go
nowhere. Edit it while a call is running to make the link collapse and recover —
{"up": -1, "down": -1, "drop": true} is a network gone silent both ways, {"up": -1,
"drop": true} an uplink that died alone.

`--plan` does the same on a timetable, seconds after start: "30=down:300000" drops the
downlink to 300 kb/s at 30 s; "30=down:300000;60=down:0,delay_ms:40" restores it at 60 s
and adds latency. Keys as in `--conf`.

`--stats` appends one JSON line a second: the queues (ms at the current rate) and, per
flow, the bytes it put up and got down in that second.

`--real-ip A.B.C.D` adds `X-Real-IP: A.B.C.D` to every HTTP request the instance sends (the
header the production reverse proxy sets). The relay keys its per-client rate limits on
it; without a proxy every local instance lands in one shared "unknown" bucket, and five
instances warming rosters together trip the 60/min KT-read limit (429) — an artefact of
running them all on one machine, not something one user on one address could do. Give
each instance its own address.

Bytes leave each direction in the order they were handed to it, whatever the host's load:
a TCP connection's bytes overtaking one another would be a corrupt stream, not a bad link.

Standard library only. `shaper_test.py` beside it checks it with plain UDP.
"""
import argparse
import asyncio
import collections
import json
import os
import random
import socket
import time

IDLE_FLOW_S = 120.0


class Link:
    def __init__(self, args):
        self.rate = {"up": args.up, "down": args.down}
        self.delay = args.delay / 1000.0
        self.queue_ms = args.queue_ms
        self.loss = {"up": args.loss_up, "down": args.loss_down}
        self.conf = args.conf
        self.tcp_window = args.tcp_window
        self.drop = False
        self.flows = {}  # name -> [up bytes, down bytes] this second
        self.up = self.down = None

    def dead(self, direction):
        """Datagrams this way go nowhere: an outage on a network that drops, not queues."""
        return self.drop and self.rate[direction] < 0

    def lose(self, direction):
        return self.loss[direction] > 0 and random.random() < self.loss[direction]

    def apply(self, conf, why):
        self.rate["up"] = conf.get("up", self.rate["up"])
        self.rate["down"] = conf.get("down", self.rate["down"])
        self.delay = conf.get("delay_ms", self.delay * 1000.0) / 1000.0
        self.drop = bool(conf.get("drop", self.drop if why == "plan" else False))
        self.queue_ms = conf.get("queue_ms", self.queue_ms)
        self.loss["up"] = conf.get("loss_up", self.loss["up"])
        self.loss["down"] = conf.get("loss_down", self.loss["down"])
        self.tcp_window = conf.get("tcp_window", self.tcp_window)
        print(f"[{time.time():.3f}] link ({why}): {self.rate} delay {self.delay * 1000:.0f} ms"
              f"{' drop' if self.drop else ''}"
              f"{f' queue {self.queue_ms} ms' if self.queue_ms else ''}"
              f"{f' loss {self.loss}' if any(self.loss.values()) else ''}"
              f" tcp window {self.tcp_window or 'default'}", flush=True)

    async def watch(self):
        seen = None
        while True:
            await asyncio.sleep(0.25)
            if not self.conf:
                continue
            try:
                stamp = os.stat(self.conf).st_mtime
                if stamp == seen:
                    continue
                seen = stamp
                with open(self.conf) as f:
                    conf = json.load(f)
                self.apply(conf, "conf")
            except (OSError, ValueError):
                pass

    def count(self, flow, direction, n):
        c = self.flows.setdefault(flow, [0, 0])
        c[0 if direction == "up" else 1] += n


def parse_plan(text):
    """ "30=down:300000;60=down:0,delay_ms:40" -> [(30.0, {"down": 300000}), …] """
    steps = []
    for step in filter(None, (s.strip() for s in (text or "").split(";"))):
        at, _, rest = step.partition("=")
        conf = {}
        for kv in filter(None, rest.split(",")):
            k, _, v = kv.partition(":")
            k, v = k.strip(), v.strip()
            conf[k] = v.lower() in ("1", "true", "yes") if k == "drop" else float(v)
            if k in ("up", "down", "queue_ms"):
                conf[k] = int(conf[k])
        steps.append((float(at), conf))
    return sorted(steps, key=lambda s: s[0])


async def run_plan(link, steps):
    start = asyncio.get_event_loop().time()
    for at, conf in steps:
        await asyncio.sleep(max(0.0, start + at - asyncio.get_event_loop().time()))
        link.apply(conf, "plan")


class Pipe:
    """One direction: a leaky bucket with no burst credit, then the path's latency.

    A packet goes into the bucket when it arrived, or when the bucket is next free if that
    is later, and is through it when its own bits have been sent — never at whenever the
    loop happens to wake. (Its sleeps wake on whole milliseconds; counted from the wake,
    every packet shorter than that lost the rest of one, and a nominal 8 Mbit/s carried
    about 5 of 1200-byte QUIC packets. Handed on at the wake, packets the loop was late
    for would leave together, faster than the link.) Everything pushed into one pipe
    queues in hand-over order, whichever connection it belongs to."""

    def __init__(self, link, direction):
        self.link, self.direction = link, direction
        self.queue = asyncio.Queue()
        self.queued = 0
        # Through the bucket and not yet handed on, oldest first: (when, deliver, data).
        self.out = collections.deque()
        self.timer = None
        self.task = asyncio.ensure_future(self.run())

    def queue_ms(self):
        rate = self.link.rate[self.direction]
        if rate == 0:
            return 0.0
        if rate < 0:
            return float("inf") if self.queued else 0.0
        return self.queued * 8000.0 / rate

    def full(self):
        rate = self.link.rate[self.direction]
        limit = self.link.queue_ms
        return bool(limit) and rate > 0 and self.queued * 8000 > rate * limit

    def push(self, data, deliver, flow=None):
        self.queued += len(data)
        self.queue.put_nowait((data, deliver, asyncio.get_event_loop().time(), flow))

    def push_datagram(self, data, deliver, flow=None):
        if self.link.dead(self.direction) or self.link.lose(self.direction) or self.full():
            return
        self.push(data, deliver, flow)

    async def run(self):
        loop = asyncio.get_event_loop()
        free_at = loop.time()
        last = loop.time()
        while True:
            data, deliver, arrived, flow = await self.queue.get()
            through = None
            while True:
                rate = self.link.rate[self.direction]
                if rate < 0:  # outage: nothing is banked for after it
                    await asyncio.sleep(0.02)
                    arrived = loop.time()
                    free_at = max(free_at, arrived)
                    continue
                now = loop.time()
                start = max(free_at, arrived)
                if rate > 0 and start > now:
                    await asyncio.sleep(start - now)
                    continue
                if rate > 0:
                    free_at = start + len(data) * 8.0 / rate
                    through = free_at
                break
            self.queued -= len(data)
            if flow:
                self.link.count(flow, self.direction, len(data))
            # Latency never lets a later packet out before an earlier one.
            at = max((through if through is not None else loop.time()) + self.link.delay, last)
            last = at
            self.out.append((at, deliver, data))
            if self.timer is None:
                self.hand_on()

    def hand_on(self):
        """Hand on, in order, every packet whose time has come; wake for the next.

        Only from the head of `out`. Each packet used to get a timer of its own, or be handed
        on at once if its time had already passed — and when this process was paused for a
        millisecond or two while the pipe had a backlog (a busy host), a packet whose time
        had passed went out at once ahead of earlier ones whose timers had not yet run: one
        TCP connection's bytes out of order, a corrupt stream (a WebSocket the relay closed
        mid-call)."""
        loop = asyncio.get_event_loop()
        self.timer = None
        now = loop.time()
        while self.out and self.out[0][0] <= now:
            _, deliver, data = self.out.popleft()
            try:
                deliver(data)
            except Exception as e:  # one far end gone wrong must not stall the pipe
                print(f"[{time.time():.3f}] hand-on failed: {e!r}", flush=True)
        if self.out:
            self.timer = loop.call_at(self.out[0][0], self.hand_on)


class RealIp:
    """Adds `X-Real-IP` to each HTTP/1.1 request head in a client→relay byte stream.
    Request bodies (Content-Length or chunked) pass untouched; after an `Upgrade`
    (the WebSocket) everything is raw."""

    def __init__(self, ip):
        self.line = f"X-Real-IP: {ip}\r\n".encode()
        self.buf, self.mode, self.left = b"", "head", 0

    def feed(self, data):
        self.buf += data
        out = []
        while self.buf:
            if self.mode == "raw":
                out.append(self.buf)
                self.buf = b""
            elif self.mode == "body":
                take = self.buf[: self.left]
                out.append(take)
                self.buf, self.left = self.buf[len(take):], self.left - len(take)
                if not self.left:
                    self.mode = "head"
            elif self.mode == "chunked":
                end = self.buf.find(b"\r\n")
                if end < 0:
                    break
                size = int(self.buf[:end].split(b";")[0] or b"0", 16)
                if size == 0:  # last chunk, then trailers up to an empty line
                    stop = self.buf.find(b"\r\n\r\n")
                    if stop < 0:
                        break
                    out.append(self.buf[: stop + 4])
                    self.buf, self.mode = self.buf[stop + 4:], "head"
                    continue
                need = end + 2 + size + 2
                if len(self.buf) < need:
                    break
                out.append(self.buf[:need])
                self.buf = self.buf[need:]
            else:
                end = self.buf.find(b"\r\n\r\n")
                if end < 0:
                    break
                head, self.buf = self.buf[: end + 2], self.buf[end + 4:]
                out.append(head + self.line + b"\r\n")
                low = head.lower()
                if b"\r\nupgrade:" in low:
                    self.mode = "raw"
                elif b"transfer-encoding: chunked" in low:
                    self.mode = "chunked"
                elif b"\r\ncontent-length:" in low:
                    n = int(low.split(b"\r\ncontent-length:")[1].split(b"\r\n")[0].strip())
                    if n:
                        self.mode, self.left = "body", n
        return b"".join(out)


async def tcp_side(reader, writer, pipe, flow, rewrite=None, inject=None):
    try:
        while True:
            while pipe.full():
                await asyncio.sleep(0.002)
            data = await reader.read(1200)
            if not data:
                break
            if inject:
                data = inject.feed(data)
                if not data:
                    continue
            if rewrite:
                data = data.replace(rewrite[0], rewrite[1])
            pipe.push(data, lambda d: None if writer.is_closing() else writer.write(d), flow)
    except (ConnectionError, asyncio.CancelledError):
        pass
    finally:
        # Close the far side once this connection's last bytes have left: the close goes
        # through the same pipe behind them (a pipe is shared by the instance's connections,
        # so waiting for it to be empty could wait for as long as any other one is busy).
        def close(_):
            try:
                writer.close()
            except Exception:
                pass

        async def close_later():
            await asyncio.sleep(0.2)
            pipe.push(b"", close)

        asyncio.ensure_future(close_later())


def tcp_handler(link, relay, rewrite, split, real_ip=None):
    async def handle(client_reader, client_writer):
        # A connection opened into a dead network never reaches the far end: its SYN is
        # lost, and so are the retries. (The kernel here has already completed the
        # handshake locally, so it is the bytes that go nowhere.) Without this every
        # attempt made during an outage was replayed to the relay when the link came back
        # — a burst no real network produces, and one that trips the relay's rate limits.
        if link.dead("up") or link.dead("down"):
            try:
                while await client_reader.read(4096):
                    pass
            except (ConnectionError, asyncio.CancelledError):
                pass
            client_writer.close()
            return
        # (Set again here, not only on the listening socket: a change in `--conf` applies
        # from the next connection.)
        sock = client_writer.get_extra_info("socket")
        if sock is not None and link.tcp_window:
            sock.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, link.tcp_window)
        try:
            relay_reader, relay_writer = await asyncio.open_connection(*relay)
        except OSError:
            client_writer.close()
            return
        peer = client_writer.get_extra_info("peername")
        flow = f"tcp:{peer[1] if peer else '?'}"
        # One bucket for everything this instance sends (a pipe per connection, each
        # drawing on the same rate, would each get the whole of it).
        down = Pipe(link, "down") if split == "flow" else link.down
        try:
            await asyncio.gather(
                tcp_side(client_reader, relay_writer, link.up, flow,
                         inject=RealIp(real_ip) if real_ip else None),
                tcp_side(relay_reader, client_writer, down, flow, rewrite),
            )
        finally:
            if down is not link.down:
                asyncio.get_event_loop().call_later(5, down.task.cancel)

    return handle


class Front(asyncio.DatagramProtocol):
    """The instance's QUIC sockets talk to this. One `Back` per client address, each its
    own upstream socket (see the module doc)."""

    def __init__(self, link, relay, split):
        self.link, self.relay, self.split = link, relay, split
        self.transport, self.backs = None, {}

    def connection_made(self, transport):
        self.transport = transport

    def datagram_received(self, data, addr):
        back = self.backs.get(addr)
        if back is None:
            back = Back(self, addr)
            self.backs[addr] = back
            loop = asyncio.get_event_loop()
            loop.create_task(loop.create_datagram_endpoint(lambda: back, remote_addr=self.relay))
        back.seen = time.monotonic()
        if back.transport:
            back.send_up(data)
        else:
            back.pending.append(data)

    def reap(self):
        """Let mappings idle for IDLE_FLOW_S go, as a NAT would."""
        now = time.monotonic()
        for addr, back in list(self.backs.items()):
            if now - back.seen > IDLE_FLOW_S:
                del self.backs[addr]
                back.close()


class Back(asyncio.DatagramProtocol):
    def __init__(self, front, client):
        self.front, self.client, self.link = front, client, front.link
        self.transport, self.pending, self.seen = None, [], time.monotonic()
        self.flow = f"udp:{client[1]}"
        self.down = Pipe(self.link, "down") if front.split == "flow" else self.link.down

    def connection_made(self, transport):
        self.transport = transport
        for d in self.pending:
            self.send_up(d)
        self.pending = []

    def send_up(self, data):
        transport = self.transport
        self.link.up.push_datagram(data, transport.sendto, self.flow)

    def datagram_received(self, data, _addr):
        self.seen = time.monotonic()
        front, client = self.front, self.client
        self.down.push_datagram(data, lambda d: front.transport.sendto(d, client), self.flow)

    def close(self):
        if self.transport:
            self.transport.close()
        if self.down is not self.link.down:
            self.down.task.cancel()


async def report(link, front, stats_path):
    while True:
        await asyncio.sleep(1)
        if front:
            front.reap()
        if stats_path:
            line = {
                "t": round(time.time(), 3),
                "up_queue_ms": round(link.up.queue_ms(), 1),
                "down_queue_ms": round(link.down.queue_ms(), 1),
                "flows": link.flows,
            }
            with open(stats_path, "a") as f:
                f.write(json.dumps(line) + "\n")
        link.flows = {}
        up = link.up.queued
        if up > 2000 and int(time.time()) % 5 == 0:
            rate = link.rate["up"]
            wait = f", {up * 8.0 / rate:.1f} s behind" if rate > 0 else ""
            print(f"[{time.strftime('%H:%M:%S')}] uplink queue {up // 1000} kB{wait}", flush=True)


async def main():
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawTextHelpFormatter)
    p.add_argument("--tcp", type=int, required=True, help="port to listen on for HTTP/WebSocket")
    p.add_argument("--udp", type=int, help="port to listen on for QUIC")
    p.add_argument("--relay", default="127.0.0.1:5072", help="the relay's host:port")
    p.add_argument("--relay-quic", type=int, default=4473, help="the relay's QUIC port")
    p.add_argument("--up", type=int, default=0, help="uplink bits per second (0 = unshaped)")
    p.add_argument("--down", type=int, default=0, help="downlink bits per second (0 = unshaped)")
    p.add_argument("--delay", type=float, default=0, help="one-way latency, ms")
    p.add_argument("--queue-ms", type=int, default=0, help="queue limit, ms at the rate (0 = unbounded)")
    p.add_argument("--tcp-window", type=int, default=4096,
                   help="receive buffer of accepted TCP connections, bytes (0 = the kernel's)")
    p.add_argument("--loss-up", type=float, default=0.0, help="share of datagrams lost going up")
    p.add_argument("--loss-down", type=float, default=0.0, help="share of datagrams lost coming down")
    p.add_argument("--down-split", choices=("member", "flow"), default="member",
                   help="one downlink for the instance, or a path per connection")
    p.add_argument("--conf", help="JSON file to re-read for live changes")
    p.add_argument("--plan", help='timed changes, e.g. "30=down:300000;60=down:0"')
    p.add_argument("--stats", help="append a JSON line a second: queues and bytes per flow")
    p.add_argument("--real-ip", help="add X-Real-IP: <this> to every HTTP request (per-client rate limits)")
    args = p.parse_args()

    host, port = args.relay.rsplit(":", 1)
    link = Link(args)
    link.up, link.down = Pipe(link, "up"), Pipe(link, "down")
    rewrite = None
    if args.udp:
        was, now = str(args.relay_quic).encode(), str(args.udp).encode()
        assert len(was) == len(now), "the two QUIC ports must have the same number of digits"
        rewrite = (b'"port":' + was, b'"port":' + now)
    loop = asyncio.get_event_loop()
    listener = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    listener.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    if args.tcp_window:
        # Before listen: the window an accepted connection starts with comes from here.
        listener.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, args.tcp_window)
    listener.bind(("127.0.0.1", args.tcp))
    # `limit`: the readers of the instance's connections hold at most twice this before they
    # stop reading (asyncio's default, 64 kB, holds 128 kB).
    limit = max(1200, args.tcp_window) // 2 if args.tcp_window else 2 ** 16
    await asyncio.start_server(tcp_handler(link, (host, int(port)), rewrite, args.down_split, args.real_ip),
                               sock=listener, limit=limit)
    front = None
    if args.udp:
        front = Front(link, (host, args.relay_quic), args.down_split)
        await loop.create_datagram_endpoint(lambda: front, local_addr=("127.0.0.1", args.udp))
    print(f"shaper: http://127.0.0.1:{args.tcp} -> {args.relay}, up {args.up} bit/s", flush=True)
    await asyncio.gather(link.watch(), report(link, front, args.stats),
                         run_plan(link, parse_plan(args.plan)))


if __name__ == "__main__":
    try:
        asyncio.run(main())
    except KeyboardInterrupt:
        pass
