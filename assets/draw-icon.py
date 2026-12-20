# Draws the iBindle app icon (1024x1024 PNG), flat style.
#   pip install cairocffi pillow
#   python3 draw-icon.py icon-1024.png
# AppIcon.icns and icon-256.png are made from that PNG with Pillow (see DECISIONS.md).
import math
import sys

import cairocffi as cairo

S = 1024

BG = (0.29, 0.30, 0.72)  # indigo
STICK = (0.80, 0.55, 0.30)  # wood
CLOTH = (0.89, 0.25, 0.23)  # red
CLOTH_DARK = (0.72, 0.15, 0.16)  # folds, knot
DOT = (1.0, 0.95, 0.90)


def squircle(cr, x, y, w, h, r):
    k = 0.5523 * 1.25
    cr.new_path()
    cr.move_to(x + r, y)
    cr.line_to(x + w - r, y)
    cr.curve_to(x + w - r + r * k, y, x + w, y + r - r * k, x + w, y + r)
    cr.line_to(x + w, y + h - r)
    cr.curve_to(x + w, y + h - r + r * k, x + w - r + r * k, y + h, x + w - r, y + h)
    cr.line_to(x + r, y + h)
    cr.curve_to(x + r - r * k, y + h, x, y + h - r + r * k, x, y + h - r)
    cr.line_to(x, y + r)
    cr.curve_to(x, y + r - r * k, x + r - r * k, y, x + r, y)
    cr.close_path()


def draw(path):
    surf = cairo.ImageSurface(cairo.FORMAT_ARGB32, S, S)
    cr = cairo.Context(surf)
    cr.set_line_cap(cairo.LINE_CAP_ROUND)
    cr.set_line_join(cairo.LINE_JOIN_ROUND)

    squircle(cr, 100, 100, 824, 824, 185)
    cr.set_source_rgb(*BG)
    cr.fill()

    cr.translate(-85, -15)
    ax, ay, bx, by = 235, 668, 790, 330  # stick
    t = 0.84
    kx, ky = ax + (bx - ax) * t, ay + (by - ay) * t  # knot on the stick

    def sack_path():
        cr.new_path()
        cr.move_to(kx - 24, ky + 14)
        cr.curve_to(kx - 110, ky + 80, kx - 210, ky + 200, kx - 190, ky + 330)
        cr.curve_to(kx - 170, ky + 440, kx + 10, ky + 470, kx + 110, ky + 445)
        cr.curve_to(kx + 230, ky + 410, kx + 250, ky + 260, kx + 170, ky + 160)
        cr.curve_to(kx + 110, ky + 90, kx + 60, ky + 50, kx + 24, ky + 14)
        cr.close_path()

    # bundle
    sack_path()
    cr.set_source_rgb(*CLOTH)
    cr.fill_preserve()
    cr.save()
    cr.clip()
    cr.set_source_rgb(*DOT)
    for row, yy in enumerate(range(int(ky) - 20, int(ky) + 520, 62)):
        off = 31 if row % 2 else 0
        for xx in range(int(kx) - 360 + off, int(kx) + 300, 62):
            cr.arc(xx, yy, 10, 0, 2 * math.pi)
            cr.fill()
    cr.set_source_rgb(*CLOTH_DARK)
    cr.set_line_width(10)
    for dx, ex, ey in [(-14, -80, 170), (0, 10, 190), (14, 100, 160)]:
        cr.move_to(kx + dx, ky + 20)
        cr.curve_to(kx + dx, ky + 60, kx + ex, ky + ey - 60, kx + ex * 1.2, ky + ey)
        cr.stroke()
    cr.restore()

    # stick
    cr.move_to(ax, ay)
    cr.line_to(bx, by)
    cr.set_line_width(40)
    cr.set_source_rgb(*STICK)
    cr.stroke()

    # cloth corners above the knot
    def ear(sx, sy, tx, ty, w, bend):
        dx, dy = tx - sx, ty - sy
        L = math.hypot(dx, dy)
        nx, ny = -dy / L, dx / L
        mx, my = (sx + tx) / 2 + nx * bend, (sy + ty) / 2 + ny * bend
        tw = w * 0.42
        cr.new_path()
        cr.move_to(sx + nx * w, sy + ny * w)
        cr.curve_to(mx + nx * w * 1.1, my + ny * w * 1.1,
                    tx + nx * tw * 1.6, ty + ny * tw * 1.6, tx + nx * tw, ty + ny * tw)
        cr.line_to(tx - nx * tw, ty - ny * tw)
        cr.curve_to(tx - nx * tw * 1.6, ty - ny * tw * 1.6,
                    mx - nx * w * 0.7, my - ny * w * 0.7, sx - nx * w, sy - ny * w)
        cr.close_path()

    for args in [(kx - 8, ky - 6, kx - 95, ky - 140, 30, 18),
                 (kx + 8, ky - 6, kx + 130, ky - 95, 28, -18)]:
        ear(*args)
        cr.set_source_rgb(*CLOTH)
        cr.fill()

    cr.arc(kx, ky + 4, 40, 0, 2 * math.pi)
    cr.set_source_rgb(*CLOTH_DARK)
    cr.fill()

    surf.write_to_png(path)


draw(sys.argv[1])
