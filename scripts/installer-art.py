#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2026 Dávid Sárosi
# SPDX-License-Identifier: AGPL-3.0-only
"""The Windows installer's pictures (PLAN.md §M28 D5), drawn from the
logo's shapes (.github/logo.svg: a dark rounded square, a dashed ring, a
ring, the core, one dot on the ring):

    packaging/windows/nucleus.ico   the icon: Programs and Features, the
                                    Start menu's shortcuts (16–256 px)
    packaging/windows/banner.bmp    the dialogs' top band (493×58): white
                                    under the title, the logo at the right
    packaging/windows/dialog.bmp    the welcome and last pages (493×312):
                                    the logo's rings on a dark band at the
                                    left, white under the text

The files are kept in the repository (no Pillow where the installer is
built); run this after a change to the logo, with Pillow:

    python3 scripts/installer-art.py [<out dir>]
"""
import math
import pathlib
import sys

from PIL import Image, ImageDraw

DARK = (4, 8, 11)
CYAN = (34, 211, 238)
SS = 8  # drawn this many times larger, then scaled down (smooth edges)


def ring(d, cx, cy, r, width, colour, dash=None):
    """A circle's outline; dash=(on, off) in the same units as r."""
    box = (cx - r, cy - r, cx + r, cy + r)
    if not dash:
        d.ellipse(box, outline=colour, width=max(1, round(width)))
        return
    on, off = dash
    step = (on + off) / r  # radians per dash and gap
    a = 0.0
    while a < 2 * math.pi - 1e-9:
        end = min(a + on / r, 2 * math.pi)
        d.arc(box, math.degrees(a), math.degrees(end), fill=colour, width=max(1, round(width)))
        a += step


def dot(d, cx, cy, r, colour):
    d.ellipse((cx - r, cy - r, cx + r, cy + r), fill=colour)


def blend(colour, alpha, under):
    return tuple(round(c * alpha + u * (1 - alpha)) for c, u in zip(colour, under))


def logo(d, cx, cy, u, under=DARK, square=True, halo=0):
    """The logo centred at (cx, cy), u pixels to the svg's unit (32 wide);
    halo: that many more dashed rings outside, fainter each."""
    if square:
        h = 16 * u
        d.rounded_rectangle((cx - h, cy - h, cx + h, cy + h), radius=8 * u, fill=DARK)
    for i in range(halo, 0, -1):
        ring(d, cx, cy, (12 + 6 * i) * u, u, blend(CYAN, 0.4 / (i + 1), under), dash=(2 * u, 2.5 * u))
    ring(d, cx, cy, 12 * u, u, blend(CYAN, 0.4, under), dash=(2 * u, 2.5 * u))
    ring(d, cx, cy, 8 * u, 1.5 * u, blend(CYAN, 0.8, under))
    dot(d, cx, cy, 4 * u, CYAN)
    dot(d, cx + 8 * u, cy, 1.6 * u, CYAN)


def icon(size):
    img = Image.new("RGBA", (size * SS, size * SS), (0, 0, 0, 0))
    logo(ImageDraw.Draw(img), size * SS / 2, size * SS / 2, size * SS / 32)
    return img.resize((size, size), Image.LANCZOS)


def picture(w, h, draw):
    img = Image.new("RGB", (w * SS, h * SS), (255, 255, 255))
    draw(ImageDraw.Draw(img), SS)
    return img.resize((w, h), Image.LANCZOS)


def banner(d, s):
    # The title and its line are at the left (WixUI's own text): the logo
    # at the right, 40 px, centred in the 58 px band.
    logo(d, (493 - 29) * s, 29 * s, 40 / 32 * s)


def dialog(d, s):
    # The text starts at 180 px (135 dialog units): a 164 px dark band.
    band = 164
    d.rectangle((0, 0, band * s, 312 * s), fill=DARK)
    logo(d, band / 2 * s, 128 * s, 3.4 * s, square=False, halo=2)
    d.rectangle((band * s, 0, (band + 1) * s, 312 * s), fill=blend(CYAN, 0.5, DARK))


def main():
    out = pathlib.Path(sys.argv[1] if len(sys.argv) > 1 else
                       pathlib.Path(__file__).resolve().parent.parent / "packaging" / "windows")
    sizes = [256, 64, 48, 32, 24, 16]
    icons = [icon(n) for n in sizes]
    icons[0].save(out / "nucleus.ico", sizes=[(n, n) for n in sizes], append_images=icons[1:])
    picture(493, 58, banner).save(out / "banner.bmp")
    picture(493, 312, dialog).save(out / "dialog.bmp")
    for name in ("nucleus.ico", "banner.bmp", "dialog.bmp"):
        print(out / name, (out / name).stat().st_size)


if __name__ == "__main__":
    main()
