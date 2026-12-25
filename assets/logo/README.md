# Eclipse logo

An eclipse caught as a crescent of amber light: the sun's disc with the moon's taken out of
its upper-right side, glowing into the dark. Two variants, because a glow mark cannot work on
both backgrounds.

| File | Use |
|---|---|
| `eclipse-mark.svg` | **Master**, dark surfaces: white-hot to accent crescent, soft glow. Use this for docs, the site, anywhere scalable on a dark background. |
| `eclipse-mark-light.svg` | **Master**, light surfaces: saturated gold crescent (white would vanish on white), tighter glow. |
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
- **The terminal interface:** none of these. There is no `tui/logo.rs` — the wordmark is block
  letters drawn by `wordmark()` in `crates/eclipse-cli/src/tui/view.rs`, and the mark beside the
  header line is the single character `◐` in `palette::ACCENT` (`header_line()` in the same file).
  A terminal cell is a coarse pixel, so the ring is one glyph rather than a rendering.
- **The dashboard:** `eclipse-mark.svg`'s *geometry*, served as `GET /logo.svg` — but not its
  colours. `mark_svg()` in `crates/eclipse-web/src/app.rs` substitutes this file's four literals with
  `eclipse_core::palette`'s `ACCENT`, `WORDMARK_TOP` and `BG`, so the brand is written down in one
  place and the file keeps the radii, the filters and the layering. `eclipse.ico` is embedded and
  served as `GET /favicon.ico`. Change a radius here and the dashboard follows on the next build;
  change a colour here and it does not, on purpose.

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

The mark is geometry, so a 132-unit bite out of a 512 unit tile leaves a crescent thinner than
a pixel at 16 px. `optics()` in the script therefore cuts less at sizes ≤ 64 px (the moon's
disc 132 → 126, offset 66,−34 → 58,−30) and tightens the glow. The SVGs are not optically
tuned — below ~48 px use the rasters or the `.ico`, which are.

## Colours

| | dark variant | light variant |
|---|---|---|
| crescent, hot end | `#FFF7E8` | `#F59E44` |
| crescent, deep end | `#FF8A2B` | `#E87A12` |
| bloom | `#FFB45E` | `#FFB45E` |
| halo | `#FF8A2B` | `#F58A22` |
| the cut (mask) | `#05060D` | `#05060D` |

The cut is a mask, not a filled disc: the mark is transparent where the moon is, so it reads on
any background. Background the mark is designed against: `#0B0E1A` (dark), `#FAFAF8` (light).

## Licence

The logo and these assets are part of Eclipse and licensed under the
[Apache License 2.0](../../LICENSE), same as the code.
