# /// script
# requires-python = ">=3.12"
# dependencies = ["resvg-py==0.5.0", "pillow==13.0.0"]
# ///
"""Build assets/icon/shattered-islands.ico from the SVGs next to it.

  uv run scripts/make_icon.py                 write the .ico
  uv run scripts/make_icon.py --check         exit 1 if the committed .ico differs
  uv run scripts/make_icon.py --preview DIR   write PNG previews and DIR/sheet.png

16, 20 and 24 px come from the hand-drawn small SVG; the larger sizes from the main one.
"""
import argparse
import io
import sys
from pathlib import Path

import resvg_py
from PIL import Image

ICON_DIR = Path(__file__).resolve().parent.parent / "assets" / "icon"
MAIN = ICON_DIR / "shattered-islands.svg"
SMALL = ICON_DIR / "shattered-islands-small.svg"
ICO = ICON_DIR / "shattered-islands.ico"
SIZES = [16, 20, 24, 32, 48, 64, 256]
SMALL_MAX = 24
BACKGROUNDS = {"dark": (0x20, 0x20, 0x20, 255), "light": (0xF3, 0xF3, 0xF3, 255)}


def render(size: int) -> Image.Image:
    """Render straight at `size` px (never downscale a bigger render)."""
    svg = SMALL if size <= SMALL_MAX else MAIN
    png = resvg_py.svg_to_bytes(svg_path=str(svg), width=size, height=size)
    return Image.open(io.BytesIO(bytes(png))).convert("RGBA")


def build_ico() -> bytes:
    imgs = [render(s) for s in SIZES]
    buf = io.BytesIO()
    imgs[-1].save(buf, format="ICO", sizes=[(s, s) for s in SIZES], append_images=imgs[:-1])
    data = buf.getvalue()
    with Image.open(io.BytesIO(data)) as ico:
        got = sorted(w for w, _ in ico.info["sizes"])
        assert got == SIZES, f"ico holds {got}, expected {SIZES}"
        for s, want in zip(SIZES, imgs):
            ico.size = (s, s)
            assert ico.convert("RGBA").tobytes() == want.tobytes(), f"{s}px entry is not the {s}px render"
    return data


def on_background(img: Image.Image, bg: tuple) -> Image.Image:
    canvas = Image.new("RGBA", img.size, bg)
    canvas.alpha_composite(img)
    return canvas


def preview(out: Path) -> None:
    if out.resolve().is_relative_to(ICON_DIR.parent.parent):
        sys.exit("--preview must write outside the repository")
    out.mkdir(parents=True, exist_ok=True)
    pad, scale = 16, 8
    rows = []
    for name, bg in BACKGROUNDS.items():
        tiles = {}
        for s in SIZES:
            img = on_background(render(s), bg)
            big = img.resize((s * scale, s * scale), Image.NEAREST)
            img.save(out / f"{name}-{s}-1x.png")
            big.save(out / f"{name}-{s}-8x.png")
            tiles[s] = (img, big)
        rows.append((bg, [tiles[s][1] for s in SIZES if s <= SMALL_MAX], [tiles[s][0] for s in SIZES]))
    width = max(sum(i.width + pad for i in r[1]) + pad for r in rows)
    width = max(width, max(sum(i.width + pad for i in r[2]) + pad for r in rows))
    height = sum(max(i.height for i in r[1]) + max(i.height for i in r[2]) + 3 * pad for r in rows)
    sheet = Image.new("RGBA", (width, height), (128, 128, 128, 255))
    y = 0
    for bg, zoomed, plain in rows:
        h = max(i.height for i in zoomed) + max(i.height for i in plain) + 3 * pad
        sheet.paste(Image.new("RGBA", (width, h), bg), (0, y))
        x, y2 = pad, y + pad
        for i in zoomed:
            sheet.paste(i, (x, y2))
            x += i.width + pad
        x, y2 = pad, y2 + max(i.height for i in zoomed) + pad
        for i in plain:
            sheet.paste(i, (x, y2))
            x += i.width + pad
        y += h
    sheet.save(out / "sheet.png")


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    mode = ap.add_mutually_exclusive_group()
    mode.add_argument("--check", action="store_true", help="exit 1 if the committed .ico differs")
    mode.add_argument("--preview", metavar="DIR", type=Path, help="write previews to DIR")
    args = ap.parse_args()
    if args.preview:
        preview(args.preview)
        return 0
    data = build_ico()
    if args.check:
        if not ICO.is_file() or ICO.read_bytes() != data:
            print(f"{ICO} is out of date; run: uv run scripts/make_icon.py", file=sys.stderr)
            return 1
        return 0
    ICO.write_bytes(data)
    return 0


if __name__ == "__main__":
    sys.exit(main())
