#!/usr/bin/env python3
"""Crop the design squircle and emit a macOS .icns."""

from __future__ import annotations

import shutil
import subprocess
import sys
from pathlib import Path

from PIL import Image, ImageDraw, ImageFilter

ROOT = Path(__file__).resolve().parents[1]
SOURCE = ROOT / "assets" / "app-icon-source.png"
MASTER = ROOT / "assets" / "AppIcon-1024.png"
ICNS = ROOT / "assets" / "AppIcon.icns"
ICONSET = ROOT / "assets" / "AppIcon.iconset"

# Measured from the 1024 design稿: squircle sits inset from the gray canvas.
SQUIRCLE_BOX = (170, 170, 854, 854)
SQUIRCLE_RADIUS = 100
CANVAS = 1024
CONTENT = 824  # Apple macOS icon grid


def ensure_pillow() -> None:
    try:
        import PIL  # noqa: F401
    except ImportError as exc:
        raise SystemExit("需要 Pillow：python3 -m pip install pillow") from exc


def build_master() -> Image.Image:
    src = Image.open(SOURCE).convert("RGBA")
    crop = src.crop(SQUIRCLE_BOX)
    mask = Image.new("L", crop.size, 0)
    draw = ImageDraw.Draw(mask)
    draw.rounded_rectangle(
        (0, 0, crop.size[0] - 1, crop.size[1] - 1),
        radius=SQUIRCLE_RADIUS,
        fill=255,
    )
    mask = mask.filter(ImageFilter.GaussianBlur(0.7))
    crop.putalpha(mask)

    canvas = Image.new("RGBA", (CANVAS, CANVAS), (0, 0, 0, 0))
    icon = crop.resize((CONTENT, CONTENT), Image.Resampling.LANCZOS)
    origin = (CANVAS - CONTENT) // 2
    canvas.paste(icon, (origin, origin), icon)
    canvas.save(MASTER)
    return canvas


def write_iconset(master: Image.Image) -> None:
    if ICONSET.exists():
        shutil.rmtree(ICONSET)
    ICONSET.mkdir(parents=True)
    sizes = [16, 32, 128, 256, 512]
    for size in sizes:
        master.resize((size, size), Image.Resampling.LANCZOS).save(
            ICONSET / f"icon_{size}x{size}.png"
        )
        master.resize((size * 2, size * 2), Image.Resampling.LANCZOS).save(
            ICONSET / f"icon_{size}x{size}@2x.png"
        )


def main() -> None:
    ensure_pillow()
    if not SOURCE.is_file():
        raise SystemExit(f"找不到设计稿: {SOURCE}")
    master = build_master()
    write_iconset(master)
    subprocess.check_call(["iconutil", "-c", "icns", str(ICONSET), "-o", str(ICNS)])
    shutil.rmtree(ICONSET)
    print(f"wrote {MASTER}")
    print(f"wrote {ICNS}")


if __name__ == "__main__":
    sys.exit(main())
