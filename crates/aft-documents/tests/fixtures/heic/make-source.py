#!/usr/bin/env python3
"""Draw a synthetic test card; convert it on a Mac with sips -s format heic."""

import struct
import sys
import zlib


GLYPHS = {
    "A": "01110/10001/10001/11111/10001/10001/10001",
    "B": "11110/10001/10001/11110/10001/10001/11110",
    "E": "11111/10000/10000/11110/10000/10000/11111",
    "I": "11111/00100/00100/00100/00100/00100/11111",
    "L": "10000/10000/10000/10000/10000/10000/11111",
    "N": "10001/11001/11001/10101/10011/10011/10001",
    "O": "01110/10001/10001/10001/10001/10001/01110",
    "R": "11110/10001/10001/11110/10100/10010/10001",
    "T": "11111/00100/00100/00100/00100/00100/00100",
}


def chunk(name, body):
    return struct.pack(">I", len(body)) + name + body + struct.pack(">I", zlib.crc32(name + body))


def draw(width, height):
    pixels = bytearray(b"\xff" * (width * height))

    def rect(x, y, w, h, shade):
        for row in range(y, y + h):
            pos = row * width + x
            pixels[pos:pos + w] = bytes([shade]) * w

    # Different corner tones expose an upside-down or mirrored raster.
    w, h = width // 8, height // 8
    rect(0, 0, w, h, 0)
    rect(width - w, 0, w, h, 80)
    rect(0, height - h, w, h, 160)
    rect(width - w, height - h, w, h, 220)

    scale = width // 56
    for line, word in enumerate(("ORBITAL", "LANTERN")):
        left = (width - (6 * len(word) - 1) * scale) // 2
        top = (height - 17 * scale) // 2 + line * 10 * scale
        for i, letter in enumerate(word):
            for y, row in enumerate(GLYPHS[letter].split("/")):
                for x, bit in enumerate(row):
                    if bit == "1":
                        rect(left + (6 * i + x) * scale, top + y * scale, scale, scale, 0)

    # RGB, so sips can write its usual HEIC representation on all Macs.
    rows = (b"\0" + b"".join(bytes([v]) * 3 for v in pixels[i:i + width])
            for i in range(0, len(pixels), width))
    return (b"\x89PNG\r\n\x1a\n"
            + chunk(b"IHDR", struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0))
            + chunk(b"IDAT", zlib.compress(b"".join(rows)))
            + chunk(b"IEND", b""))


with open(sys.argv[1], "wb") as out:
    out.write(draw(int(sys.argv[2]), int(sys.argv[3])))
