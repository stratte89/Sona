#!/usr/bin/env python3
"""Small host-side tools of the Windows 10 VM gate. Standard library only.

  vmtools.py monitor SOCKET COMMAND      run one QEMU human-monitor command
  vmtools.py ppm2png IN.ppm OUT.png      convert a QEMU screendump to PNG
  vmtools.py wav-report FILE.wav         describe what the guest played
"""

import array
import math
import operator
import socket
import struct
import sys
import time
import zlib


def monitor(path, command):
    """Sends one command to QEMU's human monitor on a Unix socket and prints the reply."""
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as sock:
        sock.settimeout(10)
        sock.connect(path)

        def read_until_prompt():
            data = b""
            deadline = time.time() + 30
            while not data.rstrip().endswith(b"(qemu)") and time.time() < deadline:
                chunk = sock.recv(4096)
                if not chunk:
                    break
                data += chunk
            return data

        read_until_prompt()
        sock.sendall(command.encode() + b"\n")
        reply = read_until_prompt()
    text = reply.decode(errors="replace").replace("\r", "")
    for line in text.splitlines():
        # The monitor echoes the command with terminal escapes; keep only the reply.
        if line.strip() and "(qemu)" not in line and "\x1b" not in line and line.strip() != command:
            print(line)


def ppm2png(source, target):
    """Converts a binary PPM (P6, 8-bit) to an RGB PNG."""
    with open(source, "rb") as f:
        data = f.read()
    fields = []
    pos = 0
    while len(fields) < 4:
        while data[pos:pos + 1].isspace():
            pos += 1
        if data[pos:pos + 1] == b"#":
            pos = data.index(b"\n", pos) + 1
            continue
        end = pos
        while not data[end:end + 1].isspace():
            end += 1
        fields.append(data[pos:end])
        pos = end
    pos += 1
    if fields[0] != b"P6" or int(fields[3]) != 255:
        raise SystemExit(f"{source}: not an 8-bit P6 image")
    width, height = int(fields[1]), int(fields[2])
    stride = width * 3
    pixels = data[pos:pos + stride * height]
    raw = b"".join(b"\x00" + pixels[y * stride:(y + 1) * stride] for y in range(height))

    def chunk(kind, body):
        return struct.pack(">I", len(body)) + kind + body + struct.pack(">I", zlib.crc32(kind + body))

    png = b"\x89PNG\r\n\x1a\n"
    png += chunk(b"IHDR", struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0))
    png += chunk(b"IDAT", zlib.compress(raw, 6))
    png += chunk(b"IEND", b"")
    with open(target, "wb") as f:
        f.write(png)


def wav_report(path):
    """Summarises a QEMU wav-audiodev recording of the guest's sound card output.

    QEMU writes the header when it opens the file and fixes the sizes only on a clean
    exit, so the sizes are ignored and everything after the header is read as samples.
    Only the first 10 minutes are analysed, so that a long soak recording stays cheap.
    """
    with open(path, "rb") as f:
        header = f.read(44)
        if len(header) < 44 or header[:4] != b"RIFF" or header[8:12] != b"WAVE":
            print(f"{path}: not a WAV file")
            return
        channels, rate = struct.unpack("<HI", header[22:28])
        bits = struct.unpack("<H", header[34:36])[0]
        data = f.read(600 * rate * channels * bits // 8)
    if bits != 16:
        print(f"{path}: {bits}-bit samples, only 16-bit is analysed")
        return
    samples = array.array("h")
    samples.frombytes(data[:len(data) // (2 * channels) * 2 * channels])
    if sys.byteorder != "little":
        samples.byteswap()
    left = samples[::channels]
    frames = len(left)
    print(f"guest sound card output: {frames / rate:.1f} s of {channels} ch, {rate} Hz, {bits}-bit")
    if frames == 0:
        print("the guest never ran its sound card")
        return
    # Left channel, in one-second windows: how many are audible, and the loudest one.
    audible = 0
    best = (0, 0.0)
    for start in range(0, frames, rate):
        window = left[start:start + rate]
        if max(max(window), -min(window)) > 328:  # peak above -40 dBFS
            audible += 1
        energy = sum(map(operator.mul, window, window)) / len(window)
        if energy > best[1]:
            best = (start, energy)
    start, energy = best
    window = left[start:start + rate]
    rms = math.sqrt(energy) / 32768
    level = 20 * math.log10(rms) if rms > 0 else float("-inf")
    peak = max(max(window), -min(window)) / 32768
    crossings = sum(1 for a, b in zip(window, window[1:]) if (a < 0) != (b < 0))
    hertz = crossings / 2 / (len(window) / rate)
    print(f"audible one-second windows: {audible} of {math.ceil(frames / rate)}")
    print(f"loudest second starts at {start / rate:.1f} s: RMS {level:.1f} dBFS, peak {peak:.3f}, "
          f"about {hertz:.0f} Hz by zero crossings")


def main(argv):
    if len(argv) == 4 and argv[1] == "monitor":
        monitor(argv[2], argv[3])
    elif len(argv) == 4 and argv[1] == "ppm2png":
        ppm2png(argv[2], argv[3])
    elif len(argv) == 3 and argv[1] == "wav-report":
        wav_report(argv[2])
    else:
        raise SystemExit(__doc__)


if __name__ == "__main__":
    main(sys.argv)
