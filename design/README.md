# Hafen brand kit

The H forms a ship's bow. Use the flat mark for print and small graphics, and the shaded tile
for the macOS app. The SVGs contain outlined lettering so they work without installed fonts.

![Hafen social card](marketing/social.png)

## App

- [Hafen.icns](app/Hafen.icns) is ready for the macOS bundle's Resources directory.
  Set `CFBundleIconFile` to `Hafen.icns` when packaging the app.
- [Hafen.svg](app/Hafen.svg) and [Hafen.png](app/Hafen.png) are the 1024 px masters.
  Keep the transparent margins. The 16 and 32 px exports use a simplified flat tile.
- [Hafen.iconset](app/Hafen.iconset) contains all ten 1× and 2× exports.
  Rebuild the ICNS from this directory with `iconutil -c icns app/Hafen.iconset`.
- Use `HafenTemplate.png` and `HafenTemplate@2x.png` as a single 18 pt menu bar template
  image. Let macOS tint the alpha mask.

## Logos

Use [logo-on-light](brand/logo-on-light.svg) or [logo-on-dark](brand/logo-on-dark.svg)
with at least one vertical stroke width of clear space. For narrow placements, use
[blue](brand/mark-blue.svg), [ink](brand/mark-ink.svg) or [white](brand/mark-white.svg).
All five have transparent PNGs. The [favicon](brand/favicon.svg) has its own blue tile.

The lettering uses [Manrope ExtraBold](https://github.com/googlefonts/manrope) (SIL OFL 1.1).
Brand colors are ink `#061835`, blue `#005DDD`, mint `#55F6D5` and white.
UI tokens belong in `crates/hafen-ui` (PLAN.md, chapter 10).

## Marketing

| Use | PNG | SVG |
| --- | --- | --- |
| Link preview | [1200 × 630](marketing/social.png) | [Source](marketing/social.svg) |
| GitHub repository preview | [1280 × 640](marketing/github.png) | [Source](marketing/github.svg) |
| Social post | [1080 × 1080](marketing/square.png) | [Source](marketing/square.svg) |
| Profile header | [1500 × 500](marketing/banner.png) | [Source](marketing/banner.svg) |
| Avatar, suitable for circular cropping | [1024 × 1024](marketing/avatar.png) | |

When changing the artwork, copy `brand/favicon.svg` to both `docs/public/favicon.svg` and
`docs/src/assets/hafen.svg`, and `marketing/social.png` to `docs/public/hafen-social.png`
from the repository root using the files in `design/`.
