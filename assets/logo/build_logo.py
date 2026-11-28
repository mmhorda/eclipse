#!/usr/bin/env python3
"""Build the Eclipse logo rasters from the same geometry as the SVG masters.

Two variants, because a glow mark cannot work on both backgrounds:

  eclipse-mark-*.png        white-hot ring + amber corona — for dark surfaces (the default)
  eclipse-mark-light-*.png  saturated gold ring, tighter glow — for white/light surfaces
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
from PIL import Image

HERE = Path(__file__).resolve().parent

# Geometry in a 512-unit box — the same numbers as the SVGs.
BOX = 512.0
CX = CY = BOX / 2
DISC_R = 147.0
RING_R = 151.5
RING_W = 9.0
BLOOM_R = 166.0
BLOOM_W = 30.0
HALO_R = 173.0
HALO_W = 64.0
DISC = (0x05, 0x06, 0x0D)   # near-black, faint blue cast

# name -> (ring colour, ring alpha, bloom colour, bloom alpha, halo colour, halo alpha)
VARIANTS = {
    "": dict(
        ring=(0xFF, 0xF7, 0xE8), ring_a=1.0,
        bloom=(0xFF, 0xB4, 0x5E), bloom_a=0.45,
        halo=(0xFF, 0x8A, 0x2B), halo_a=0.12,
    ),
    "-light": dict(
        ring=(0xE8, 0x7A, 0x12), ring_a=1.0,     # saturated gold: white would vanish on white
        bloom=(0xFF, 0xB4, 0x5E), bloom_a=0.30,
        halo=(0xF5, 0x8A, 0x22), halo_a=0.10,
    ),
}

SIZES = (1024, 512, 256, 128, 64, 32)
ICO_SIZES = (16, 32, 48, 64, 128, 256)
SS = 4  # supersample factor


def optics(size: int) -> dict:
    """Small renders get a thicker ring, a smaller disc and a tighter glow.

    Without this the mark degrades at favicon sizes: the black disc merges into a dark
    background and a 9-unit ring lands on ~0.5 px. Measured at 32 px, not guessed.
    """
    if size > 64:
        return dict(disc=DISC_R, ring_w=RING_W, bloom_w=BLOOM_W, halo_w=HALO_W, glow=1.0)
    return dict(disc=138.0, ring_w=17.0, bloom_w=20.0, halo_w=44.0, glow=0.7)


def soft_ring(d: np.ndarray, centre: float, width: float, edge: float) -> np.ndarray:
    """A symmetric annulus: 1 in the middle of the band, 0 outside, soft `edge` on both sides."""
    inner, outer = centre - width / 2, centre + width / 2
    return np.minimum(np.clip((d - inner) / edge, 0, 1), np.clip((outer - d) / edge, 0, 1))


def render(size: int, variant: str = "") -> Image.Image:
    """One square RGBA tile: halo, bloom, ring, then the disc on top."""
    v = VARIANTS[variant]
    g = optics(size)
    n = size * SS
    scale = n / BOX
    y, x = np.mgrid[0:n, 0:n]
    d = np.hypot(x + 0.5 - CX * scale, y + 0.5 - CY * scale) / scale  # in box units

    rgb = np.zeros((n, n, 3), dtype=np.float64)   # straight (un-premultiplied) colour
    alpha = np.zeros((n, n), dtype=np.float64)

    def over(colour, src_a):
        nonlocal rgb, alpha
        a = src_a[..., None]
        out_a = a + alpha[..., None] * (1.0 - a)
        with np.errstate(invalid="ignore", divide="ignore"):
            out_rgb = (np.array(colour, dtype=np.float64) * a
                       + rgb * alpha[..., None] * (1.0 - a)) / out_a
        rgb = np.where(out_a > 0, out_rgb, 0.0)
        alpha = out_a[..., 0]

    ring_r = g["disc"] + (RING_R - DISC_R)  # keep the ring on the disc edge
    over(v["halo"], soft_ring(d, ring_r + 21, g["halo_w"], g["halo_w"] * 0.45)
         * v["halo_a"] * g["glow"])
    over(v["bloom"], soft_ring(d, ring_r + 15, g["bloom_w"], g["bloom_w"] * 0.30)
         * v["bloom_a"] * g["glow"])
    over(v["ring"], soft_ring(d, ring_r, g["ring_w"], max(1.4, g["ring_w"] * 0.22)) * v["ring_a"])
    over(DISC, np.clip((g["disc"] - d) * scale + 0.5, 0.0, 1.0))  # hard disc, 1px edge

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
