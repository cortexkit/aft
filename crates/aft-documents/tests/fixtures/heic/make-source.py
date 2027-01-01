#!/usr/bin/env python3
"""Draw a synthetic card: make-source.py FILE WIDTH HEIGHT [EXIF_ORIENTATION].

Convert the resulting PNG to HEIC on a Mac with sips -s format heic.
"""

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


def draw(width, height, orientation):
    pixels = bytearray(b"\xff" * (width * height * 3))

    def rect(x, y, w, h, color):
        if isinstance(color, int):
            color = (color,) * 3
        span = bytes(color) * w
        for row in range(y, y + h):
            pos = (row * width + x) * 3
            pixels[pos:pos + len(span)] = span

    # Different corner tones expose an upside-down or mirrored raster.
    w, h = width // 8, height // 8
    rect(0, 0, w, h, 0)
    rect(width - w, 0, w, h, 80)
    rect(0, height - h, w, h, 160)
    rect(width - w, height - h, w, h, 220)
    rect(2 * w, h, w, h, (224, 42, 72))

    scale = width // 56
    for line, word in enumerate(("ORBITAL", "LANTERN")):
        left = (width - (6 * len(word) - 1) * scale) // 2
        top = (height - 17 * scale) // 2 + line * 10 * scale
        for i, letter in enumerate(word):
            for y, row in enumerate(GLYPHS[letter].split("/")):
                for x, bit in enumerate(row):
                    if bit == "1":
                        rect(left + (6 * i + x) * scale, top + y * scale, scale, scale, 0)

    stride = width * 3
    rows = (b"\0" + pixels[i:i + stride] for i in range(0, len(pixels), stride))
    exif = (b"II" + struct.pack("<HIH", 42, 8, 1)
            + struct.pack("<HHIHHI", 0x0112, 3, 1, orientation, 0, 0))
    return (b"\x89PNG\r\n\x1a\n"
            + chunk(b"IHDR", struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0))
            + chunk(b"sRGB", b"\x00")
            + (chunk(b"eXIf", exif) if orientation != 1 else b"")
            + chunk(b"IDAT", zlib.compress(b"".join(rows)))
            + chunk(b"IEND", b""))


with open(sys.argv[1], "wb") as out:
    orientation = int(sys.argv[4]) if len(sys.argv) > 4 else 1
    out.write(draw(int(sys.argv[2]), int(sys.argv[3]), orientation))
