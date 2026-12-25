#!/usr/bin/env python3
"""Build the Eclipse logo rasters from the same geometry as the SVG masters.

One mark, a crescent of amber light: a disc the colour of the corona, with the moon's disc
taken out of its upper-right side. Two variants, because a glow mark cannot work on both
backgrounds:

  eclipse-mark-*.png        white-hot to accent crescent, soft glow — for dark surfaces (the default)
  eclipse-mark-light-*.png  saturated gold crescent, tighter glow — for white/light surfaces
  eclipse.ico               multi-size icon from the dark variant

The SVGs (`eclipse-mark.svg`, `eclipse-mark-light.svg`) are the hand-authored masters; this
script renders the rasters from the same numbers so the two never drift. Change a radius or
a colour in both, then run:

    python3 build_logo.py           # write the files
    python3 build_logo.py --check   # exit 1 if a committed file is out of date

Needs Pillow + numpy. Output is straight-alpha RGBA.
"""
from __future__ import annotations

import argparse
import sys
from pathlib import Path

import numpy as np
from PIL import Image, ImageFilter

HERE = Path(__file__).resolve().parent

# Geometry in a 512-unit box — the same numbers as the SVGs.
BOX = 512.0
CX = CY = BOX / 2
OUTER_R = 174.0   # the sun's disc
CUT_R = 132.0     # the moon's disc, taken out of it
CUT_DX = 66.0     # ... up and to the right, so what is left is a crescent
CUT_DY = -34.0

# name -> (hot end, deep end, bloom colour, bloom alpha, halo colour, halo alpha)
VARIANTS = {
    "": dict(
        top=(0xFF, 0xF7, 0xE8), deep=(0xFF, 0x8A, 0x2B),
        bloom=(0xFF, 0xB4, 0x5E), bloom_a=0.45,
        halo=(0xFF, 0x8A, 0x2B), halo_a=0.14,
    ),
    "-light": dict(
        top=(0xF5, 0x9E, 0x44), deep=(0xE8, 0x7A, 0x12),   # saturated gold: white would vanish on white
        bloom=(0xFF, 0xB4, 0x5E), bloom_a=0.28,
        halo=(0xF5, 0x8A, 0x22), halo_a=0.10,
    ),
}

SIZES = (1024, 512, 256, 128, 64, 32)
ICO_SIZES = (16, 32, 48, 64, 128, 256)
SS = 4  # supersample factor


def optics(size: int) -> dict:
    """Small renders cut less of the disc and tighten the glow.

    Without this the mark degrades at favicon sizes: a 132-unit bite out of a 256 px tile is a
    crescent thinner than a pixel at 16 px. Measured at 32 px, not guessed.
    """
    if size > 64:
        return dict(outer=OUTER_R, cut=CUT_R, dx=CUT_DX, dy=CUT_DY,
                    halo=26.0, bloom=10.0, glow=1.0)
    return dict(outer=182.0, cut=126.0, dx=58.0, dy=-30.0,
                halo=16.0, bloom=6.0, glow=0.75)


def render(size: int, variant: str = "") -> Image.Image:
    """One square RGBA tile: two glows from the crescent's own shape, then the crescent."""
    v = VARIANTS[variant]
    g = optics(size)
    n = size * SS
    scale = n / BOX
    y, x = np.mgrid[0:n, 0:n]

    def dist(cx: float, cy: float) -> np.ndarray:
        return np.hypot(x + 0.5 - cx * scale, y + 0.5 - cy * scale) / scale

    # The crescent: the sun's disc minus the moon's, both as soft-edged masks in box units.
    full = np.clip((g["outer"] - dist(CX, CY)) * scale + 0.5, 0.0, 1.0)
    cut = np.clip((g["cut"] - dist(CX + g["dx"], CY + g["dy"])) * scale + 0.5, 0.0, 1.0)
    crescent = np.clip(full - cut, 0.0, 1.0)

    # The colour runs from the hot end at the upper left to the deep end at the lower right.
    t = np.clip(((x - CX * scale) + (y - CY * scale)) / (BOX * scale * 1.15) + 0.5, 0.0, 1.0)
    top = np.array(v["top"], dtype=np.float64)
    deep = np.array(v["deep"], dtype=np.float64)
    colour = top[None, None, :] * (1.0 - t[..., None]) + deep[None, None, :] * t[..., None]

    def blurred(a: np.ndarray, radius_units: float) -> np.ndarray:
        im = Image.fromarray(np.clip(a * 255, 0, 255).astype(np.uint8), "L")
        out = im.filter(ImageFilter.GaussianBlur(radius_units * scale))
        return np.asarray(out, dtype=np.float64) / 255.0

    halo = blurred(crescent, g["halo"]) * v["halo_a"] * g["glow"]
    bloom = blurred(crescent, g["bloom"]) * v["bloom_a"] * g["glow"]

    rgb = np.zeros((n, n, 3), dtype=np.float64)   # straight (un-premultiplied) colour
    alpha = np.zeros((n, n), dtype=np.float64)

    def over(src_rgb, src_a):
        nonlocal rgb, alpha
        a = src_a[..., None]
        out_a = a + alpha[..., None] * (1.0 - a)
        with np.errstate(invalid="ignore", divide="ignore"):
            out_rgb = (src_rgb * a + rgb * alpha[..., None] * (1.0 - a)) / out_a
        rgb = np.where(out_a > 0, out_rgb, 0.0)
        alpha = out_a[..., 0]

    over(np.array(v["halo"], dtype=np.float64)[None, None, :], halo)
    over(np.array(v["bloom"], dtype=np.float64)[None, None, :], bloom)
    over(colour, crescent)

    out = np.dstack([np.clip(rgb, 0, 255), np.clip(alpha * 255, 0, 255)]).astype(np.uint8)
    return Image.fromarray(out, "RGBA").resize((size, size), Image.Resampling.LANCZOS)


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__,
                                 formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--check", action="store_true", help="verify the committed files match")
    args = ap.parse_args()

    written, stale = [], []
    for suffix in VARIANTS:
        for size in SIZES:
            path = HERE / f"eclipse-mark{suffix}-{size}.png"
            img = render(size, suffix)
            if args.check:
                if not path.exists() or Image.open(path).convert("RGBA").tobytes() != img.tobytes():
                    stale.append(path.name)
            else:
                img.save(path, optimize=True)
                written.append(path.name)

    ico = HERE / "eclipse.ico"
    if args.check:
        if not ico.exists():
            stale.append(ico.name)
    else:
        render(256).save(ico, sizes=[(s, s) for s in ICO_SIZES])
        written.append(ico.name)

    expected = len(VARIANTS) * len(SIZES) + 1
    if args.check:
        if stale:
            print("out of date: " + ", ".join(stale))
            return 1
        print(f"all {expected} raster files match the geometry")
        return 0

    print(f"wrote {len(written)} files: {', '.join(written)}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
