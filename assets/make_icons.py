"""Generates the app icon and the four tray icons (one per memory-pressure level).

Run from the repo root: python3 assets/make_icons.py   (needs Pillow)
"""

from pathlib import Path

from PIL import Image, ImageDraw

SIZES = [16, 20, 24, 32, 40, 48, 64, 256]
SS = 8  # supersampling factor

# name: (fill, border, glyph)
ICONS = {
    "memguard": ("#2563EB", "#1E3A8A", "#FFFFFF"),
    "tray-ok": ("#16A34A", "#14532D", "#FFFFFF"),
    "tray-moderate": ("#EAB308", "#713F12", "#1F2937"),
    "tray-low": ("#EA580C", "#7C2D12", "#FFFFFF"),
    "tray-critical": ("#DC2626", "#7F1D1D", "#FFFFFF"),
}


def bezier(p0, p1, p2, p3, steps=40):
    out = []
    for i in range(steps + 1):
        t = i / steps
        a, b, c, d = (1 - t) ** 3, 3 * (1 - t) ** 2 * t, 3 * (1 - t) * t**2, t**3
        out.append(tuple(a * p0[k] + b * p1[k] + c * p2[k] + d * p3[k] for k in (0, 1)))
    return out


def shield(inset=0.0):
    """Shield outline in 0..1 coordinates, shrunk by `inset`."""
    l, r, top, shoulder, mid, tip = 0.12 + inset, 0.88 - inset, 0.05 + inset, 0.17 + inset, 0.50, 0.96 - inset
    pts = [(l, shoulder), (0.5, top), (r, shoulder), (r, mid)]
    pts += bezier((r, mid), (r, 0.75), (0.68, 0.87), (0.5, tip))
    pts += bezier((0.5, tip), (0.32, 0.87), (l, 0.75), (l, mid))
    return pts


def render(size, fill, border, glyph):
    n = size * SS
    img = Image.new("RGBA", (n, n), (0, 0, 0, 0))
    d = ImageDraw.Draw(img)
    scale = lambda pts: [(x * n, y * n) for x, y in pts]
    # A thicker border at small sizes keeps the outline visible on any taskbar.
    edge = 0.07 if size <= 24 else 0.045
    d.polygon(scale(shield()), fill=border)
    d.polygon(scale(shield(edge)), fill=fill)
    # Memory chip: body plus three pins per side (pins dropped below 24 px).
    x0, y0, x1, y1 = 0.33, 0.30, 0.67, 0.66
    d.rounded_rectangle([x0 * n, y0 * n, x1 * n, y1 * n], radius=0.05 * n, fill=glyph)
    if size >= 24:
        for i in range(3):
            y = y0 + 0.06 + i * 0.11
            d.rectangle([(x0 - 0.07) * n, y * n, x0 * n, (y + 0.05) * n], fill=glyph)
            d.rectangle([x1 * n, y * n, (x1 + 0.07) * n, (y + 0.05) * n], fill=glyph)
        d.rounded_rectangle(
            [(x0 + 0.08) * n, (y0 + 0.08) * n, (x1 - 0.08) * n, (y1 - 0.08) * n],
            radius=0.02 * n,
            fill=fill,
        )
    return img.resize((size, size), Image.LANCZOS)


def main():
    out = Path(__file__).resolve().parent
    for name, colors in ICONS.items():
        imgs = [render(s, *colors) for s in SIZES]
        imgs[-1].save(out / f"{name}.ico", sizes=[(s, s) for s in SIZES], append_images=imgs[:-1])
        if name == "memguard":
            imgs[-1].save(out / "memguard.png")


if __name__ == "__main__":
    main()
