"""Render the icon set a Linux desktop expects.

The package used to install one 256px file and let the desktop scale it down.
The desktop's scaler is a box filter, and at 16px the chevron and the cursor
merged into one smudge - the application itself never had that problem because
it draws each size from the master that suits it.

This writes the same sizes the application paints, from the same two masters,
so the menu entry, the taskbar and the window all show the same drawing:

  16, 24        from assets/icon-16.png, which is drawn at that size
  32 and up     a shrink of assets/icon.png

It deliberately mirrors `src/icon.rs` rather than sharing code with it: the
packaging step runs before the binary exists, and the two masters plus a
Lanczos resize are simple enough to keep in step by hand. `icon.rs`'s own tests
are what guard the result.

    python3 build/render_icons.py OUTDIR
"""
import sys
from pathlib import Path

from PIL import Image

SIZES = (16, 24, 32, 48, 64, 128, 256)

# Matches `SMALL_BELOW` in src/icon.rs.
SMALL_BELOW = 24

ROOT = Path(__file__).resolve().parent.parent
LARGE = ROOT / "assets" / "icon.png"
SMALL = ROOT / "assets" / "icon-16.png"


def main():
    if len(sys.argv) != 2:
        sys.exit(__doc__)
    out = Path(sys.argv[1])

    large = Image.open(LARGE).convert("RGBA")
    small = Image.open(SMALL).convert("RGBA")

    for size in SIZES:
        art = small if size < SMALL_BELOW else large
        rendered = art.resize((size, size), Image.LANCZOS)
        target = out / f"{size}x{size}" / "apps"
        target.mkdir(parents=True, exist_ok=True)
        path = target / "myterm.png"
        rendered.save(path)
        print(f"{path.relative_to(out.parent.parent)}  ({size}px)")


if __name__ == "__main__":
    main()
