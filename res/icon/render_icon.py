r"""Kurts Gadgets: app icon concepts A, B and C.

Re-runnable:  py -3.14 -I render_icon.py   (Pillow + numpy, nothing else)

Every concept is drawn as vector shapes AT EACH TARGET SIZE (16, 20, 24, 32,
40, 48, 64, 256 px), never by shrinking the 256 px picture. The small sizes have
their own hand-set geometry (whole-pixel centres and edges, thicker strokes,
fewer details). Anti-aliasing: each size is rasterised on a 16x / 8x / 4x finer
grid and box-averaged down, in premultiplied alpha, so edges that sit on whole
pixels stay crisp.

Writes, next to this script:
  kurtsgadgets_A.ico, kurtsgadgets_B.ico, kurtsgadgets_C.ico
      8 images each, 32-bit BGRA with alpha (BMP/DIB entries below 256 px,
      PNG entry at 256 px, the layout Windows' own icons use)
  concepts.png   preview sheet
and into _work\ : per-size PNGs plus 1x and 8x check sheets.
All of these are git-ignored. The app's icon is kurtsgadgets.ico: concept C (picked
2026-12-08). To change it, copy another kurtsgadgets_<X>.ico over kurtsgadgets.ico.

Coordinates below are in TARGET pixels: (0,0) is the top-left corner of the
icon, pixel k spans k..k+1, y grows down. Angles are degrees clockwise from
3 o'clock (screen convention), so 270 = 12 o'clock.
"""
import math
import struct
import io
from pathlib import Path

import numpy as np
from PIL import Image, ImageDraw, ImageFilter, ImageFont

HERE = Path(__file__).resolve().parent
WORK = HERE / "_work"
SIZES = [16, 20, 24, 32, 40, 48, 64, 256]

# ---------------------------------------------------------------- palette ---
NAVY = "#0a0e27"
PANEL = "#1c2454"
PANEL2 = "#2c3358"
TEXT = "#eef2fa"
GREEN = "#4ade80"
ORANGE = "#fb923c"
RED = "#f87171"
CYAN = "#22d3ee"
LBLUE = "#87CEFA"
GOLD = "#FFCC00"
SECOND = "#e8501e"   # the strip's own seconds-hand colour
GROOVE = "#10153a"   # the strip's dark bar groove


def rgb(h):
    h = h.lstrip("#")
    return np.array([int(h[i:i + 2], 16) / 255 for i in (0, 2, 4)], np.float32)


# Arc colours. Smooth sweep for the big sizes; three solid segments for the
# small ones (a blended sweep turns to mud at 16 px).
ARC_SMOOTH = [(0.00, GREEN), (0.38, GREEN), (0.60, GOLD), (0.79, ORANGE), (1.00, RED)]
ARC_START, ARC_END = 150.0, 390.0     # 240-degree dial, opening at the bottom


def arc_segments(gap_deg=0.0):
    """Green / orange / red thirds-ish for the small sizes (start, end, colour)."""
    # Boundaries on whole-pixel lines (straight up and straight right of the centre,
    # which sits on a pixel corner), so no pixel mixes two colours into khaki.
    b1, b2 = 270.0, 360.0
    g = gap_deg / 2
    return [(ARC_START, b1 - g, GREEN), (b1 + g, b2 - g, ORANGE), (b2 + g, ARC_END, RED)]


# ---------------------------------------------------------- geometry ---------
def pol(cx, cy, r, ang):
    a = math.radians(ang)
    return (cx + r * math.cos(a), cy + r * math.sin(a))


def arc_pts(cx, cy, r, a0, a1):
    n = max(6, int(abs(a1 - a0)) + 1)          # one point per degree
    return [pol(cx, cy, r, a0 + (a1 - a0) * i / (n - 1)) for i in range(n)]


def interp_stops(t, stops):
    pos = [p for p, _ in stops]
    cols = np.stack([rgb(c) for _, c in stops])
    return np.stack([np.interp(t, pos, cols[:, k]) for k in range(3)], -1).astype(np.float32)


class Canvas:
    """Premultiplied RGBA buffer at `ss` x the target size."""

    def __init__(self, n):
        self.n = n
        self.ss = 16 if n <= 32 else (8 if n <= 64 else 4)
        self.W = n * self.ss
        self.rgb = np.zeros((self.W, self.W, 3), np.float32)
        self.a = np.zeros((self.W, self.W), np.float32)
        c = (np.arange(self.W, dtype=np.float32) + 0.5) / self.ss
        self.X, self.Y = np.meshgrid(c, c)

    def mask(self):
        return Mask(self)

    def paint(self, m, color, alpha=1.0, clip=None):
        a = m.arr() if isinstance(m, Mask) else m
        if clip is not None:
            a = a * (clip.arr() if isinstance(clip, Mask) else clip)
        a = (a * alpha).astype(np.float32)
        col = rgb(color) if isinstance(color, str) else np.asarray(color, np.float32)
        a3 = a[..., None]
        self.rgb = col * a3 + self.rgb * (1 - a3)
        self.a = a + self.a * (1 - a)

    # colour fields ------------------------------------------------------
    def vgrad(self, y0, y1, stops):
        t = np.clip((self.Y - y0) / (y1 - y0), 0, 1)
        return interp_stops(t, stops)

    def conic(self, cx, cy, a0, a1, stops):
        ang = (np.degrees(np.arctan2(self.Y - cy, self.X - cx)) - a0) % 360
        span = a1 - a0
        gap_mid = span + (360 - span) / 2
        t = np.where(ang > gap_mid, 0.0, np.minimum(ang / span, 1.0))
        return interp_stops(t, stops)

    def result(self):
        n, s = self.n, self.ss
        c = self.rgb.reshape(n, s, n, s, 3).mean(axis=(1, 3))
        a = self.a.reshape(n, s, n, s).mean(axis=(1, 3))
        safe = np.where(a > 1e-6, a, 1)[..., None]
        c = np.where(a[..., None] > 1e-6, c / safe, 0)
        out = np.dstack([np.clip(c, 0, 1), np.clip(a, 0, 1)[..., None]])
        return Image.fromarray((out * 255 + 0.5).astype(np.uint8), "RGBA")


class Mask:
    """Binary coverage on the fine grid (anti-aliasing comes from the box-down)."""

    def __init__(self, cv):
        self.cv = cv
        self.im = Image.new("L", (cv.W, cv.W), 0)
        self.d = ImageDraw.Draw(self.im)

    def _t(self, pts):
        s = self.cv.ss
        return [(x * s - 0.5, y * s - 0.5) for x, y in pts]

    def poly(self, pts, fill=255):
        self.d.polygon(self._t(pts), fill=fill)
        return self

    def rect(self, x0, y0, x1, y1, fill=255):
        return self.poly([(x0, y0), (x1, y0), (x1, y1), (x0, y1)], fill)

    def circle(self, cx, cy, r, fill=255):
        n = int(min(720, max(32, 2 * math.pi * r * self.cv.ss / 2)))
        return self.poly([(cx + r * math.cos(2 * math.pi * i / n),
                           cy + r * math.sin(2 * math.pi * i / n)) for i in range(n)], fill)

    def rrect(self, x0, y0, x1, y1, r, fill=255):
        r = max(0.0, min(r, (x1 - x0) / 2, (y1 - y0) / 2))
        if r == 0:
            return self.rect(x0, y0, x1, y1, fill)
        pts = []
        for cx, cy, a0 in ((x1 - r, y0 + r, 270), (x1 - r, y1 - r, 0),
                           (x0 + r, y1 - r, 90), (x0 + r, y0 + r, 180)):
            pts += arc_pts(cx, cy, r, a0, a0 + 90)
        return self.poly(pts, fill)

    def ring(self, cx, cy, r_in, r_out, a0, a1, caps="butt", fill=255):
        self.poly(arc_pts(cx, cy, r_out, a0, a1) + arc_pts(cx, cy, r_in, a1, a0), fill)
        if caps == "round":
            rm, rw = (r_in + r_out) / 2, (r_out - r_in) / 2
            for a in (a0, a1):
                self.circle(*pol(cx, cy, rm, a), rw, fill)
        return self

    def stroke(self, pts, w, caps="round", fill=255):
        h = w / 2
        for (x0, y0), (x1, y1) in zip(pts, pts[1:]):
            L = math.hypot(x1 - x0, y1 - y0)
            nx, ny = -(y1 - y0) / L * h, (x1 - x0) / L * h
            self.poly([(x0 + nx, y0 + ny), (x1 + nx, y1 + ny),
                       (x1 - nx, y1 - ny), (x0 - nx, y0 - ny)], fill)
        for p in (pts if caps == "round" else pts[1:-1]):
            self.circle(p[0], p[1], h, fill)
        return self

    def arr(self):
        return np.asarray(self.im, np.float32) / 255

    def blurred(self, r):
        return np.asarray(self.im.filter(ImageFilter.GaussianBlur(r * self.cv.ss)), np.float32) / 255


# ------------------------------------------------------------- the tile ------
# size: (margin, corner radius, rim width). Small sizes use the whole square.
TILE = {16: (0, 3.0, 1.0), 20: (0, 3.75, 1.0), 24: (0, 4.5, 1.0), 32: (1, 5.5, 1.0),
        40: (1, 7.0, 1.0), 48: (2, 8.0, 1.0), 64: (2, 11.0, 1.25), 256: (8, 46.0, 3.0)}


def draw_tile(cv):
    n = cv.n
    m, r, rw = TILE[n]
    x0 = y0 = m
    x1 = y1 = n - m
    tile = cv.mask().rrect(x0, y0, x1, y1, r)
    top = "#1a2254" if n >= 40 else "#151c46"
    cv.paint(tile, cv.vgrad(y0, y1, [(0, top), (1, NAVY)]))
    # A lighter rim so the dark tile still has an edge on a dark background.
    rim = cv.mask().rrect(x0, y0, x1, y1, r).rrect(x0 + rw, y0 + rw, x1 - rw, y1 - rw,
                                                   max(r - rw, 0.5), fill=0)
    cv.paint(rim, cv.vgrad(y0, y1, [(0, "#4b5794"), (1, "#222b5e")]))
    return tile


# ======================================================== CONCEPT A ==========
# Gauge dial: green -> orange -> red arc, white needle, white hub.
A_SMALL = {
    #       centre      outer r  stroke  needle angle/len/width(base,tip)  hub
    16: dict(cx=8, cy=10, ro=7.0, w=2.0, ang=315, nlen=4.0, nw=(1.6, 1.1), hub=1.5),
    20: dict(cx=10, cy=12, ro=8.5, w=2.5, ang=315, nlen=4.9, nw=(1.9, 1.2), hub=1.85),
    24: dict(cx=12, cy=14, ro=10.0, w=3.0, ang=315, nlen=5.9, nw=(2.2, 1.3), hub=2.2),
    32: dict(cx=16, cy=18, ro=13.0, w=3.5, ang=310, nlen=8.2, nw=(3.2, 1.4), hub=3.0),
}


def a_params(n):
    if n in A_SMALL:
        p = dict(A_SMALL[n])
        p.update(smooth=(n >= 32), caps="butt" if n < 32 else "round",
                 glow=0, ticks=False, face=False, shadow=False, dot=(n >= 32), tail=0)
        return p
    return dict(cx=n / 2, cy=0.57 * n, ro=0.38 * n, w=0.10 * n, ang=305,
                nlen=0.38 * n - 0.10 * n - 0.03 * n, nw=(max(0.055 * n, 2.8), max(0.018 * n, 1.3)),
                hub=0.062 * n, tail=0.05 * n if n >= 64 else 0,
                smooth=True, caps="round", glow=0.03 * n if n >= 48 else 0,
                ticks=n >= 64, face=n >= 48, shadow=n >= 48, dot=True)


def draw_arc(cv, tile, p, glow_alpha=0.55):
    cx, cy, ro, w = p["cx"], p["cy"], p["ro"], p["w"]
    ri = ro - w
    if p["smooth"]:
        arc = cv.mask().ring(cx, cy, ri, ro, ARC_START, ARC_END, caps=p["caps"])
        col = cv.conic(cx, cy, ARC_START, ARC_END, ARC_SMOOTH)
        if p.get("glow"):
            cv.paint(arc.blurred(p["glow"]), col, alpha=glow_alpha, clip=tile)
        cv.paint(arc, col, clip=tile)
    else:
        gap = p.get("gap_px", 0.0) / ((ri + ro) / 2) * 180 / math.pi
        for a0, a1, c in arc_segments(gap):
            cv.paint(cv.mask().ring(cx, cy, ri, ro, a0, a1), c, clip=tile)


def needle_poly(cx, cy, ang, length, wb, wt, tail):
    ux, uy = math.cos(math.radians(ang)), math.sin(math.radians(ang))
    vx, vy = -uy, ux
    bx, by = cx - ux * tail, cy - uy * tail
    tx, ty = cx + ux * length, cy + uy * length
    return [(bx + vx * wb / 2, by + vy * wb / 2), (tx + vx * wt / 2, ty + vy * wt / 2),
            (tx - vx * wt / 2, ty - vy * wt / 2), (bx - vx * wb / 2, by - vy * wb / 2)], (tx, ty)


def concept_A(cv):
    n = cv.n
    p = a_params(n)
    tile = draw_tile(cv)
    cx, cy, ro, w = p["cx"], p["cy"], p["ro"], p["w"]
    ri = ro - w
    if p["face"]:   # soft dial face inside the arc
        face = cv.mask().circle(cx, cy, ri - 0.02 * n)
        cv.paint(face, cv.vgrad(cy - ri, cy + ri, [(0, "#222b62"), (1, "#0e1333")]), alpha=0.85, clip=tile)
    draw_arc(cv, tile, p)
    if p["ticks"]:
        tk = cv.mask()
        for i in range(9):
            a = ARC_START + i * (ARC_END - ARC_START) / 8
            tk.stroke([pol(cx, cy, ri - 0.035 * n, a), pol(cx, cy, ri - 0.075 * n, a)],
                      0.014 * n, caps="round")
        cv.paint(tk, TEXT, alpha=0.38, clip=tile)
    wb, wt = p["nw"]
    pts, tip = needle_poly(cx, cy, p["ang"], p["nlen"], wb, wt, p["tail"])
    if p["shadow"]:
        sh = cv.mask().poly([(x + 0.012 * n, y + 0.02 * n) for x, y in pts]).circle(
            cx + 0.012 * n, cy + 0.02 * n, p["hub"])
        cv.paint(sh.blurred(0.02 * n), "#000000", alpha=0.45, clip=tile)
    nd = cv.mask().poly(pts).circle(tip[0], tip[1], wt / 2).circle(cx, cy, p["hub"])
    cv.paint(nd, TEXT, clip=tile)
    if p["dot"]:
        cv.paint(cv.mask().circle(cx, cy, p["hub"] * 0.42), NAVY, clip=tile)


# ======================================================== CONCEPT B ==========
# Mini docked strip: a tall rounded panel at the right edge with a clock, a bar
# meter and a line graph stacked in it, like the real app.
def b_layout(n):
    """Returns the boxes for the strip in target pixels."""
    # Small sizes: one widget per band with a clear navy row between them; the
    # bar meter becomes one horizontal bar (vertical 1-px bars turn to mush).
    if n == 16:
        return dict(panel=(8, 1, 15, 15, 2.0), border=0, pad=1,
                    clock=(11.5, 4.5, 2.5), hands=1.0,
                    hbar=(9, 8, 14, 10, 13), graph=(9, 11.5, 14, 13.6), gw=1.1, garea=0.0,
                    win=(1, 1, 7, 15, 1.5))
    if n == 20:
        return dict(panel=(10, 1, 19, 19, 2.5), border=0, pad=1,
                    clock=(14.5, 5.5, 3.5), hands=1.0,
                    hbar=(11, 11, 18, 13, 16), graph=(11, 14.6, 18, 17.6), gw=1.25, garea=0.0,
                    win=(1, 1, 9, 19, 2.0))
    if n == 24:
        return dict(panel=(12, 1, 23, 23, 3.0), border=0, pad=1,
                    clock=(17.5, 6.5, 4.5), hands=1.0,
                    hbar=(13, 13, 22, 15, 19), graph=(13, 17.2, 22, 21.4), gw=1.4, garea=0.25,
                    win=(1, 1, 11, 23, 2.5))
    s = n / 256.0     # proportional design from the 256 px master layout
    d = dict(panel=(144 * s, 22 * s, 234 * s, 234 * s, 18 * s), border=max(1.0, 3 * s), pad=12 * s,
             clock=(189 * s, 66 * s, 31 * s), hands=max(1.25, 7 * s), hbar=None,
             bars=(157 * s, 112 * s, 221 * s, 152 * s), nbars=4, bargap=6 * s,
             graph=(157 * s, 168 * s, 221 * s, 218 * s), gw=max(1.5, 5.5 * s), garea=0.28,
             win=(22 * s, 22 * s, 130 * s, 234 * s, 14 * s))
    if n == 32:
        d.update(panel=(17, 3, 30, 29, 3.5), border=1.0,
                 clock=(23.5, 9, 4.5), hands=1.0,
                 bars=(19, 15, 28, 20), nbars=3, bargap=1,
                 graph=(19, 21.8, 28, 27), gw=1.5, win=(3, 3, 15, 29, 2.5))
    if n == 40:
        d.update(panel=(21, 3, 37, 37, 4), clock=(29, 11, 5.5), hands=1.5,
                 bars=(24, 19, 34, 25), nbars=3, bargap=1,
                 graph=(24, 27, 34, 34), gw=1.75, win=(3, 3, 19, 37, 3))
    if n == 48:
        d.update(panel=(26, 4, 44, 44, 4.5), clock=(35, 13, 6.5), hands=1.75,
                 bars=(29, 23, 41, 30), nbars=4, bargap=1,
                 graph=(29, 32.5, 41, 41), gw=2.0, win=(4, 4, 23, 44, 3.5))
    return d


def draw_clock(cv, tile, cx, cy, r, hw, n):
    cv.paint(cv.mask().circle(cx, cy, r), TEXT, clip=tile)
    if n >= 40:   # quarter ticks
        tk = cv.mask()
        for a in (270, 0, 90, 180):
            tk.stroke([pol(cx, cy, r * 0.88, a), pol(cx, cy, r * 0.70, a)], max(0.8, hw * 0.55), caps="butt")
        cv.paint(tk, "#5b6690", clip=tile)
    # Three o'clock at every size: minute hand up, hour hand right (an "L").
    # (10:10 hands read as a tick mark in a circle.)
    if n <= 32:
        # pixel-snapped: the centre sits on a pixel centre, hands are 1 px wide
        h = cv.mask()
        h.rect(cx - hw / 2, cy - r + 1.0, cx + hw / 2, cy + hw / 2)
        h.rect(cx - hw / 2, cy - hw / 2, cx + r - (1.0 if n <= 24 else 1.5), cy + hw / 2)
        cv.paint(h, NAVY, clip=tile)
        return
    hands = cv.mask()
    hands.stroke([(cx, cy), pol(cx, cy, r * 0.52, 0)], hw * 1.15)     # hour
    hands.stroke([(cx, cy), pol(cx, cy, r * 0.74, 270)], hw)          # minute
    cv.paint(hands, NAVY, clip=tile)
    if n >= 48:
        sec = cv.mask().stroke([pol(cx, cy, r * 0.22, 310), pol(cx, cy, r * 0.80, 130)], hw * 0.45)
        cv.paint(sec, SECOND, clip=tile)
        cv.paint(cv.mask().circle(cx, cy, hw * 0.75), SECOND, clip=tile)


def concept_B(cv):
    n = cv.n
    L = b_layout(n)
    tile = draw_tile(cv)
    if L["win"]:    # the maximized window that fits beside the strip
        x0, y0, x1, y1, r = L["win"]
        cv.paint(cv.mask().rrect(x0, y0, x1, y1, r), "#141a40" if n >= 48 else "#1d265c", clip=tile)
        tb = max(2.0, (y1 - y0) * 0.09) if n >= 48 else (2.0 if n <= 24 else 3.0)
        cv.paint(cv.mask().rrect(x0, y0, x1, y1, r).rect(x0, y0 + tb, x1, y1, fill=0),
                 "#232c5e" if n >= 48 else "#303d7a", clip=tile)
        if n >= 48:   # faint content lines
            ln = cv.mask()
            lh = max(1.0, (y1 - y0) * 0.035)
            for i, f in enumerate((0.78, 0.6, 0.7, 0.45, 0.66, 0.52)):
                yy = y0 + tb + (y1 - y0) * (0.08 + i * 0.12)
                if yy + lh > y1 - (y1 - y0) * 0.05:
                    break
                ln.rrect(x0 + (x1 - x0) * 0.12, yy, x0 + (x1 - x0) * (0.12 + 0.76 * f), yy + lh, lh / 2)
            cv.paint(ln, "#2a3468", clip=tile)
    # the strip panel
    x0, y0, x1, y1, r = L["panel"]
    cv.paint(cv.mask().rrect(x0, y0, x1, y1, r),
             cv.vgrad(y0, y1, [(0, "#2a3470"), (1, "#1c2454")]), clip=tile)
    if L["border"]:
        b = L["border"]
        bd = cv.mask().rrect(x0, y0, x1, y1, r).rrect(x0 + b, y0 + b, x1 - b, y1 - b, max(r - b, 0.5), fill=0)
        cv.paint(bd, "#4a5796", clip=tile)
    # 1: clock
    draw_clock(cv, tile, *L["clock"], L["hands"], n)
    # 2: bar meter
    if L["hbar"]:   # small sizes: one horizontal bar on its groove
        hx0, hy0, hx1, hy1, fill_to = L["hbar"]
        cv.paint(cv.mask().rect(hx0, hy0, hx1, hy1), GROOVE, clip=tile)
        cv.paint(cv.mask().rect(hx0, hy0, fill_to, hy1), GREEN, clip=tile)
    else:           # per-core bars, one of them busy
        bx0, by0, bx1, by1 = L["bars"]
        k, g = L["nbars"], L["bargap"]
        bw = (bx1 - bx0 - g * (k - 1)) / k
        fr = [0.62, 1.0, 0.45] if k == 3 else [0.55, 0.92, 0.38, 0.7]
        cols = [GREEN, ORANGE, GREEN] if k == 3 else [GREEN, ORANGE, GREEN, GREEN]
        for i in range(k):
            xa = bx0 + i * (bw + g)
            cv.paint(cv.mask().rect(xa, by0, xa + bw, by1), GROOVE, clip=tile)
            top = by1 - (by1 - by0) * fr[i]
            cv.paint(cv.mask().rect(xa, top, xa + bw, by1), cols[i], clip=tile)
    # 3: line graph with a soft area under it
    gx0, gy0, gx1, gy1 = L["graph"]
    ys = [0.85, 0.2, 0.62, 0.0] if n <= 24 else [0.8, 0.42, 0.62, 0.15, 0.4, 0.0]
    pts = [(gx0 + (gx1 - gx0) * i / (len(ys) - 1), gy0 + (gy1 - gy0) * f) for i, f in enumerate(ys)]
    if L["garea"]:
        area = cv.mask().poly(pts + [(gx1, gy1), (gx0, gy1)])
        cv.paint(area, CYAN, alpha=L["garea"], clip=tile)
    cv.paint(cv.mask().stroke(pts, L["gw"]), CYAN, clip=tile)


# ======================================================== CONCEPT C ==========
# "Live gauge": the same traffic-light arc, but the needle is a rising line
# graph whose last point is a knob sitting on the dial. Live chart + gauge.
C_SMALL = {
    16: dict(cx=8, cy=10, ro=7.0, w=2.0, kang=318, knob=1.6, ring=0.75, lw=1.35,
             pts=[(3.3, 13.4), (5.8, 10.8), (7.9, 12.2)], base=14.6, area=0.0),
    20: dict(cx=10, cy=12, ro=8.5, w=2.5, kang=318, knob=2.0, ring=0.85, lw=1.6,
             pts=[(3.6, 16.4), (6.8, 13.0), (9.6, 14.6)], base=17.4, area=0.0),
    24: dict(cx=12, cy=14, ro=10.0, w=3.0, kang=318, knob=2.5, ring=1.0, lw=1.85,
             pts=[(4.2, 19.2), (8.0, 15.2), (11.4, 17.0)], base=20.5, area=0.35),
    32: dict(cx=16, cy=18, ro=13.0, w=3.25, kang=318, knob=3.2, ring=1.2, lw=2.1,
             pts=[(5.6, 24.9), (10.4, 19.7), (14.6, 22.3)], base=26.5, area=0.38),
}


def c_params(n):
    if n in C_SMALL:
        p = dict(C_SMALL[n])
        p.update(smooth=(n >= 32), caps="butt" if n < 32 else "round", glow=0, ticks=False)
        return p
    s = n / 256.0
    return dict(cx=128 * s, cy=146 * s, ro=97 * s, w=22 * s, kang=318,
                knob=max(12.5 * s, 3.4), ring=max(5.5 * s, 1.3),
                lw=max(2.25, 9 * s),
                pts=[(56 * s, 196 * s), (84 * s, 166 * s), (106 * s, 180 * s), (134 * s, 140 * s),
                     (154 * s, 152 * s)],
                base=218 * s, area=0.5, smooth=True, caps="round",
                glow=0.035 * n if n >= 48 else 0, ticks=False)


def concept_C(cv):
    n = cv.n
    p = c_params(n)
    tile = draw_tile(cv)
    cx, cy, ro, w = p["cx"], p["cy"], p["ro"], p["w"]
    ri = ro - w
    rm = (ri + ro) / 2
    kx, ky = pol(cx, cy, rm, p["kang"])
    pts = p["pts"] + [(kx, ky)]
    # a cyan glow under the graph line that fades out downwards (no hard bottom)
    if p["area"]:
        inner = cv.mask().circle(cx, cy, ri - max(0.75, 0.02 * n))
        area = cv.mask().poly(pts + [(kx, p["base"]), (pts[0][0], p["base"])])
        line_y = np.interp(cv.X, [q[0] for q in pts], [q[1] for q in pts])
        ramp = np.clip(1 - (cv.Y - line_y) / (0.24 * n), 0, 1) ** 1.3
        cv.paint(area.arr() * inner.arr() * ramp, CYAN, alpha=p["area"], clip=tile)
    draw_arc(cv, tile, p, glow_alpha=0.5)
    # graph line (white), with a navy keyline under it where it crosses the arc
    lw = p["lw"]
    if n >= 48:
        sh = cv.mask().stroke(pts, lw).circle(kx, ky, p["knob"])
        cv.paint(sh.blurred(0.018 * n), "#000000", alpha=0.45, clip=tile)
    cv.paint(cv.mask().stroke(pts[-2:], lw + 2 * p["ring"] * 0.8), NAVY, clip=tile)
    cv.paint(cv.mask().stroke(pts, lw), TEXT, clip=tile)
    # knob on the dial: navy ring cut into the arc, white disc, level-colour core
    cv.paint(cv.mask().circle(kx, ky, p["knob"] + p["ring"]), NAVY, clip=tile)
    if n >= 48:
        cv.paint(cv.mask().circle(kx, ky, p["knob"] + p["ring"]).blurred(0.03 * n), ORANGE, alpha=0.6, clip=tile)
        cv.paint(cv.mask().circle(kx, ky, p["knob"] + p["ring"]), NAVY, clip=tile)
    cv.paint(cv.mask().circle(kx, ky, p["knob"]), TEXT, clip=tile)
    if n >= 32:
        cv.paint(cv.mask().circle(kx, ky, p["knob"] * 0.45), ORANGE, clip=tile)


CONCEPTS = {
    "A": ("Gauge dial", concept_A),
    "B": ("Mini docked strip", concept_B),
    "C": ("Live gauge (graph needle)", concept_C),
}


# ------------------------------------------------------------- .ico I/O ------
def dib_entry(im):
    """32-bit BGRA DIB with a 1-bit AND mask (transparent where alpha == 0)."""
    w, h = im.size
    a = np.asarray(im.convert("RGBA"))
    xor = np.ascontiguousarray(a[::-1][..., [2, 1, 0, 3]]).tobytes()
    row = ((w + 31) // 32) * 4
    bits = np.packbits((a[::-1][..., 3] == 0).astype(np.uint8), axis=1)
    andm = np.zeros((h, row), np.uint8)
    andm[:, :bits.shape[1]] = bits
    andb = andm.tobytes()
    hdr = struct.pack("<IiiHHIIiiII", 40, w, h * 2, 1, 32, 0, len(xor) + len(andb), 0, 0, 0, 0)
    return hdr + xor + andb


def png_entry(im):
    b = io.BytesIO()
    im.save(b, "PNG", optimize=True)
    return b.getvalue()


def write_ico(path, images):
    sizes = sorted(images)
    blobs = [png_entry(images[s]) if s >= 256 else dib_entry(images[s]) for s in sizes]
    out = struct.pack("<HHH", 0, 1, len(sizes))
    off = 6 + 16 * len(sizes)
    for s, b in zip(sizes, blobs):
        d = 0 if s >= 256 else s
        out += struct.pack("<BBBBHHII", d, d, 0, 0, 1, 32, len(b), off)
        off += len(b)
    path.write_bytes(out + b"".join(blobs))


def verify_ico(path, images):
    """Parse the directory back by hand, then decode every entry with Pillow
    and compare it pixel-for-pixel with what was rendered."""
    data = path.read_bytes()
    res, typ, cnt = struct.unpack_from("<HHH", data, 0)
    assert (res, typ) == (0, 1), "not an icon file"
    found = []
    for i in range(cnt):
        w, h, cc, r0, planes, bpp, ln, off = struct.unpack_from("<BBBBHHII", data, 6 + 16 * i)
        w, h = w or 256, h or 256
        assert off + ln <= len(data) and bpp == 32 and planes == 1
        kind = "PNG" if data[off:off + 8] == b"\x89PNG\r\n\x1a\n" else "DIB"
        found.append((w, h, kind, ln))
    assert sorted(w for w, _, _, _ in found) == SIZES, found
    ico = Image.open(path)
    assert sorted(ico.ico.sizes()) == [(s, s) for s in SIZES]
    worst = 0
    for s in SIZES:
        got = np.asarray(ico.ico.getimage((s, s)).convert("RGBA"), np.int16)
        want = np.asarray(images[s], np.int16)
        worst = max(worst, int(np.abs(got - want).max()))
    return found, worst


# ---------------------------------------------------------- preview sheet ----
def font(sz, bold=False):
    f = "C:/Windows/Fonts/seguisb.ttf" if bold else "C:/Windows/Fonts/segoeui.ttf"
    try:
        return ImageFont.truetype(f, sz)
    except OSError:
        return ImageFont.load_default()


DARK, LIGHT = (32, 32, 32, 255), (243, 243, 243, 255)


def preview_sheet(all_imgs, path):
    show = [256, 64, 48, 32, 24, 16]
    gap, pad = 18, 18
    block_w = pad * 2 + sum(show) + gap * (len(show) - 1)
    zoom = [(16, DARK), (16, LIGHT), (24, DARK), (24, LIGHT)]
    zoom_w = sum(s * 8 + pad * 2 for s, _ in zoom) + gap * 3
    label_w = 210
    row_h = 256 + pad * 2 + 22
    head = 76
    W = label_w + block_w * 2 + gap * 2 + zoom_w + pad
    H = head + row_h * len(all_imgs) + gap * (len(all_imgs) - 1) + pad
    sheet = Image.new("RGBA", (W, H), (22, 24, 34, 255))
    d = ImageDraw.Draw(sheet)
    d.text((pad, 10), "Kurts Gadgets - icon concepts", font=font(24, True), fill=(238, 242, 250))
    d.text((label_w, 48), "actual size on dark (#202020)", font=font(15), fill=(170, 178, 200))
    d.text((label_w + block_w + gap, 48), "actual size on light (#f3f3f3)", font=font(15), fill=(170, 178, 200))
    d.text((label_w + block_w * 2 + gap * 2, 48), "16 px and 24 px at 8x (nearest neighbour)",
           font=font(15), fill=(170, 178, 200))
    y = head
    for key, imgs in all_imgs.items():
        d.text((pad, y + 10), key, font=font(44, True), fill=(238, 242, 250))
        d.text((pad, y + 70), CONCEPTS[key][0], font=font(15), fill=(190, 198, 220))
        x = label_w
        for bg in (DARK, LIGHT):
            d.rounded_rectangle([x, y, x + block_w - 1, y + row_h - 1], 10, fill=bg)
            xx = x + pad
            for s in show:
                yy = y + pad + (256 - s) // 2
                sheet.alpha_composite(imgs[s], (xx, yy))
                lab = str(s)
                tw = d.textlength(lab, font=font(12))
                d.text((xx + (s - tw) / 2, y + pad + 256 + 4), lab, font=font(12),
                       fill=(150, 150, 150) if bg == DARK else (110, 110, 110))
                xx += s + gap
            x += block_w + gap
        for s, bg in zoom:
            bw = s * 8 + pad * 2
            d.rounded_rectangle([x, y, x + bw - 1, y + row_h - 1], 10, fill=bg)
            big = imgs[s].resize((s * 8, s * 8), Image.NEAREST)
            sheet.alpha_composite(big, (x + pad, y + pad + (256 - s * 8) // 2))
            x += bw + gap
        y += row_h + gap
    sheet.save(path)


def check_sheets(all_imgs):
    """_work\\actual_1x.png: every size at 1x on both backgrounds.
    _work\\small_8x.png: 16/20/24/32 at 8x on both backgrounds."""
    pad = 6
    W = pad + sum(s + pad for s in SIZES)
    rows = len(all_imgs) * 2
    im = Image.new("RGBA", (W, rows * (256 + pad) + pad), (60, 60, 60, 255))
    y = pad
    for key, imgs in all_imgs.items():
        for bg in (DARK, LIGHT):
            x = pad
            ImageDraw.Draw(im).rectangle([0, y - 2, W, y + 256 + 2], fill=bg)
            for s in SIZES:
                im.alpha_composite(imgs[s], (x, y + 256 - s))
                x += s + pad
            y += 256 + pad
    im.save(WORK / "actual_1x.png")
    small = [16, 20, 24, 32]
    z = 8
    W = pad + sum(s * z + pad for s in small) * 2
    im = Image.new("RGBA", (W, len(all_imgs) * (32 * z + pad) + pad), (60, 60, 60, 255))
    y = pad
    for key, imgs in all_imgs.items():
        x = pad
        for bg in (DARK, LIGHT):
            for s in small:
                ImageDraw.Draw(im).rectangle([x, y, x + s * z - 1, y + s * z - 1], fill=bg)
                im.alpha_composite(imgs[s].resize((s * z, s * z), Image.NEAREST), (x, y))
                x += s * z + pad
        y += 32 * z + pad
    im.save(WORK / "small_8x.png")


# ------------------------------------------------------------------ main -----
def main():
    WORK.mkdir(exist_ok=True)
    all_imgs = {}
    for key, (name, fn) in CONCEPTS.items():
        imgs = {}
        for s in SIZES:
            cv = Canvas(s)
            fn(cv)
            imgs[s] = cv.result()
            imgs[s].save(WORK / f"{key}_{s}.png")
        all_imgs[key] = imgs
        ico = HERE / f"kurtsgadgets_{key}.ico"
        write_ico(ico, imgs)
        found, worst = verify_ico(ico, imgs)
        print(f"{ico.name}: {len(found)} images "
              + ", ".join(f"{w}({k})" for w, _, k, _ in found)
              + f"; {ico.stat().st_size:,} bytes; max pixel diff on read-back = {worst}")
    preview_sheet(all_imgs, HERE / "concepts.png")
    check_sheets(all_imgs)
    print("concepts.png written")


if __name__ == "__main__":
    main()
