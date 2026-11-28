# Eclipse logo

A total eclipse: a black disc, a ring of corona hugging its edge, warm light bleeding into
the dark. Two variants, because a glow mark cannot work on both backgrounds.

| File | Use |
|---|---|
| `eclipse-mark.svg` | **Master**, dark surfaces: white-hot ring, amber corona. Use this for docs, the site, anywhere scalable on a dark background. |
| `eclipse-mark-light.svg` | **Master**, light surfaces: saturated gold ring (white would vanish on white), tighter glow. |
| `eclipse-mark-{1024,512,256,128,64,32}.png` | Rasters of the dark variant, transparent background. |
| `eclipse-mark-light-{…}.png` | Rasters of the light variant, transparent background. |
| `eclipse.ico` | Multi-size Windows/favicon icon (16–256 px), dark variant. |
| `eclipse-render.png` | The original illustration — a photoreal totality, generated locally with Qwen-Image 2.1. For headers and social cards, **not** for UI. |
| `build_logo.py` | Regenerates every raster from the same geometry as the SVGs. |

## Which file where

- **Web/UI on a dark theme:** `eclipse-mark.svg`.
- **Web/UI on a light theme:** `eclipse-mark-light.svg`.
- **Favicon:** `eclipse.ico`, or the 32/64 px PNGs if you prefer explicit sizes.
- **README, social card, anything that should look photographic:** `eclipse-render.png`.
- **The terminal interface:** none of these. `crates/eclipse-cli/src/tui/logo.rs` recomputes the
  mark into truecolor half-blocks from the same geometry, because a TUI has no image protocol.
  If you change a radius or a colour here, change it there too; it carries the same `optics()`
  compromise, and more of it, since a terminal cell is a coarse pixel.

## Regenerating

The SVGs are the masters; the rasters are generated so the two cannot drift.

```sh
cd assets/logo
python3 build_logo.py           # needs Pillow + numpy
python3 build_logo.py --check   # exit 1 if a committed raster is out of date
```

If you change a radius or a colour, change it in `build_logo.py` **and** in both SVGs, then
regenerate. `--check` is the guard that catches the day you forget.

### Small sizes are optically tuned, not scaled

The mark is geometry, so a 9-unit ring at 32 px would be half a pixel. `optics()` in the
script therefore widens the ring (9 → 17 units), shrinks the disc (147 → 138) and tightens
the glow for sizes ≤ 64 px. The SVGs are not optically tuned — below ~48 px use the rasters
or the `.ico`, which are.

## Colours

| | dark variant | light variant |
|---|---|---|
| disc | `#05060D` | `#05060D` |
| ring | `#FFF7E8` | `#E87A12` |
| bloom | `#FFB45E` | `#FFB45E` |
| halo | `#FF8A2B` | `#F58A22` |

Background the mark is designed against: `#0B0E1A` (dark), `#FAFAF8` (light).

## Licence

The logo and these assets are part of Eclipse and licensed under the
[Apache License 2.0](../../LICENSE), same as the code.
