#!/usr/bin/env python3
"""Generate the VCI Bridge desktop app icons from assets/vcibridge.svg.

    python3 scripts/make_icons.py    # writes scripts/vcibridge.ico and scripts/VCIBridge.icns

Needs `rsvg-convert` (librsvg) to rasterise the master SVG, plus macOS
`iconutil` for the .icns bundle. Re-run after editing assets/vcibridge.svg;
the outputs are committed.
"""
import os
import shutil
import struct
import subprocess
import sys
import tempfile

HERE = os.path.dirname(os.path.abspath(__file__))
SVG = os.path.normpath(os.path.join(HERE, "..", "assets", "vcibridge.svg"))


def render_png(size, margin_ratio):
    """Rasterise assets/vcibridge.svg into a size x size PNG with transparent margin."""
    inset = round(size * margin_ratio)
    inner = max(1, size - 2 * inset)
    cmd = [
        "rsvg-convert",
        "--format", "png",
        "--width", str(inner),
        "--height", str(inner),
        "--page-width", str(size),
        "--page-height", str(size),
        "--left", str(inset),
        "--top", str(inset),
        SVG,
    ]
    return subprocess.check_output(cmd)


def main():
    if not os.path.isfile(SVG):
        sys.exit(f"missing master SVG: {SVG}")
    if not shutil.which("rsvg-convert"):
        sys.exit("rsvg-convert not found (install librsvg, e.g. `brew install librsvg`)")

    # Windows .ico: PNG-compressed entries (tight margin so taskbar/Start icons stay bold).
    ico_sizes = [16, 24, 32, 48, 64, 256]
    entries = [render_png(s, 0.04 if s >= 64 else 0.0) for s in ico_sizes]
    header = struct.pack("<HHH", 0, 1, len(ico_sizes))
    offset = 6 + 16 * len(ico_sizes)
    dirs = b""
    for s, data in zip(ico_sizes, entries):
        dirs += struct.pack("<BBBBHHII", s % 256, s % 256, 0, 0, 1, 32, len(data), offset)
        offset += len(data)
    with open(os.path.join(HERE, "vcibridge.ico"), "wb") as f:
        f.write(header + dirs + b"".join(entries))
    print("wrote scripts/vcibridge.ico")

    # macOS .icns via iconutil (Apple HIG ~9.7% icon-grid margin at >=64 px).
    if sys.platform != "darwin":
        print("skipping .icns (needs macOS iconutil)")
        return
    cache = {}

    def get_mac(size):
        if size not in cache:
            cache[size] = render_png(size, 0.097 if size >= 64 else 0.04)
        return cache[size]

    with tempfile.TemporaryDirectory() as tmp:
        iconset = os.path.join(tmp, "VCIBridge.iconset")
        os.mkdir(iconset)
        for base in (16, 32, 128, 256, 512):
            for scale in (1, 2):
                name = f"icon_{base}x{base}{'@2x' if scale == 2 else ''}.png"
                with open(os.path.join(iconset, name), "wb") as f:
                    f.write(get_mac(base * scale))
        subprocess.run(
            ["iconutil", "-c", "icns", iconset, "-o", os.path.join(HERE, "VCIBridge.icns")],
            check=True,
        )
    print("wrote scripts/VCIBridge.icns")


if __name__ == "__main__":
    main()
