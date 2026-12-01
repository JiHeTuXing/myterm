"""Generate the myterm app icon.

The tile is a rounded white square carrying a red `>` and a red cursor. It is
drawn at 512 and shrunk by the application at run time, but it is also drawn
*differently* for the smallest size - an icon that reads at 512 does not read at
16, and the previous version proved it: at 16px the chevron and the cursor
merged into one smudge.

So there are two masters:

  assets/icon.png        512px, full detail. Shrunk by `src/icon.rs`, and the
                         source of the .ico on Windows and the .png on Linux.
  assets/icon-16.png     16px, drawn at 16 rather than shrunk to it: strokes
                         widened, the cursor reduced to a solid bar, the corner
                         radius brought down so the silhouette does not eat the
                         drawing.

Both invariants the Rust tests check still hold:

1. `the_picture_ships_already_clean` - every transparent pixel already wears a
   colour the opaque tile has. After compositing we matte the air with the same
   frontier walk the app does at load time.
2. `the_prompt_survives_at_the_smallest_size` - shrunk to 16px the red chevron
   must still own > 32 pixels.
"""
from PIL import Image, ImageDraw
from collections import deque
from pathlib import Path

ROOT = Path(__file__).resolve().parent

# A white tile with a red prompt.
#
# White rather than a pure #fff: a flat white tile on a white desktop loses its
# own silhouette, so the gradient runs a few points warm toward the bottom and
# the hairline rim does the rest. The red is the signal colour of the
# application - the same one the terminal uses for a failed command - and it is
# what makes the mark legible at 16px against the light taskbar it lands on.
TOP = (255, 255, 255)
BOTTOM = (236, 240, 245)

RED = (214, 40, 40)
INK = (190, 28, 36)


def round_rect(draw, box, radius, fill=None, outline=None, width=1):
    """`ImageDraw.rounded_rectangle`, which Pillow only grew in 8.2.

    Kylin V10 ships Pillow 7.0, and the icon has to be regenerable on the
    machine it is built for. Composed from two rectangles and four corner
    circles, which is what the modern call draws anyway.
    """
    x0, y0, x1, y1 = [int(v) for v in box]
    r = max(0, min(int(radius), (x1 - x0) // 2, (y1 - y0) // 2))
    rects = [
        [x0 + r, y0, x1 - r, y1],
        [x0, y0 + r, x1, y1 - r],
    ]
    circles = [
        (x0 + r, y0 + r),
        (x1 - r, y0 + r),
        (x0 + r, y1 - r),
        (x1 - r, y1 - r),
    ]
    if fill is not None:
        for rect in rects:
            draw.rectangle(rect, fill=fill)
        for cx, cy in circles:
            draw.ellipse([cx - r, cy - r, cx + r, cy + r], fill=fill)
    if outline is not None:
        # Two concentric rings' worth of shape, painted as an arc set: the
        # straight sides are lines, the corners are arcs. Doing it this way
        # keeps the stroke width honest without needing a second image.
        draw.line([x0 + r, y0, x1 - r, y0], fill=outline, width=width)
        draw.line([x0 + r, y1, x1 - r, y1], fill=outline, width=width)
        draw.line([x0, y0 + r, x0, y1 - r], fill=outline, width=width)
        draw.line([x1, y0 + r, x1, y1 - r], fill=outline, width=width)
        for cx, cy, a0, a1 in (
            (x0 + r, y0 + r, 180, 270),
            (x1 - r, y0 + r, 270, 360),
            (x0 + r, y1 - r, 90, 180),
            (x1 - r, y1 - r, 0, 90),
        ):
            draw.arc(
                [cx - r, cy - r, cx + r, cy + r],
                start=a0,
                end=a1,
                fill=outline,
                width=width,
            )


def rounded_gradient(size, corner, top, bottom):
    """The tile face: a vertical gradient inside a rounded square."""
    grad = Image.new("RGBA", (size, size))
    gd = ImageDraw.Draw(grad)
    for y in range(size):
        t = y / max(size - 1, 1)
        gd.line(
            [(0, y), (size, y)],
            fill=(
                round(top[0] + (bottom[0] - top[0]) * t),
                round(top[1] + (bottom[1] - top[1]) * t),
                round(top[2] + (bottom[2] - top[2]) * t),
                255,
            ),
        )
    mask = Image.new("L", (size, size), 0)
    round_rect(ImageDraw.Draw(mask), [0, 0, size - 1, size - 1], corner, fill=255)
    face = Image.new("RGBA", (size, size), (0, 0, 0, 0))
    face.paste(grad, (0, 0), mask)
    return face, mask


def stroke(draw, p0, p1, width, color):
    """A line with round caps, so a joint reads as a corner and not a notch."""
    draw.line([p0, p1], fill=color, width=width)
    r = width / 2 - 0.5
    for (x, y) in (p0, p1):
        draw.ellipse([x - r, y - r, x + r, y + r], fill=color)


def matte(img):
    """Dress every transparent pixel in the colour of its opaque neighbour.

    The ring of half-covered pixels along the corners is the tile, not air, and
    on a light taskbar an unmatted edge is a black line along every arc. The app
    runs the same walk at load time; doing it here as well means the shipped
    file is already clean and that pass is a no-op.
    """
    size = img.size[0]
    px = img.load()
    alpha = [px[x, y][3] for y in range(size) for x in range(size)]

    def neighbours(i):
        x, y = i % size, i // size
        out = []
        if x > 0:
            out.append(i - 1)
        if x + 1 < size:
            out.append(i + 1)
        if y > 0:
            out.append(i - size)
        if y + 1 < size:
            out.append(i + size)
        return out

    frontier = deque(
        i
        for i in range(size * size)
        if alpha[i] == 255 and any(alpha[j] < 255 for j in neighbours(i))
    )
    walked = [False] * (size * size)
    while frontier:
        i = frontier.popleft()
        r, g, b, _ = px[i % size, i // size]
        for j in neighbours(i):
            if alpha[j] < 255 and not walked[j]:
                walked[j] = True
                px[j % size, j // size] = (r, g, b, px[j % size, j // size][3])
                frontier.append(j)


def draw_large():
    """512px master: the full composition."""
    size = 512
    corner = 104
    img, mask = rounded_gradient(size, corner, TOP, BOTTOM)

    # A faint red wash behind the chevron instead of the old dark-tile bloom.
    # On white, a bloom bright enough to read is a smudge; this one is barely
    # above the paper, and exists only so the mark does not sit on a flat field.
    glow = Image.new("RGBA", (size, size), (0, 0, 0, 0))
    gd = ImageDraw.Draw(glow)
    cx, cy = 236, 258
    for i, radius in enumerate(range(210, 60, -14)):
        alpha = int(2 + i * 0.5)
        gd.ellipse(
            [cx - radius, cy - radius, cx + radius, cy + radius],
            fill=(214, 40, 40, alpha),
        )
    img = Image.alpha_composite(img, glow)
    draw = ImageDraw.Draw(img)

    # The chevron. Smaller than it used to be and pulled toward the centre: the
    # old one spanned most of the tile, which left no margin and merged into a
    # blob below 48px. This one keeps a clear gutter on every side.
    x0, y0 = 128, 146
    span, weight = 138, 58
    stroke(draw, (x0, y0), (x0 + span, y0 + span), weight, RED)
    stroke(draw, (x0 + span, y0 + span), (x0, y0 + 2 * span), weight, RED)

    # The cursor: an upright bar, not a pill.
    #
    # A rounded bar beside a chevron reads as a full stop. An upright one reads
    # as the thing that blinks after a prompt, and stays legible when it is
    # three pixels wide.
    # Sized against the chevron's stroke, not against the tile: a bar thinner
    # than the chevron reads as a defect rather than as a cursor, and one much
    # longer than the chevron is tall looks like a stray line.
    bar_w = 52
    bar_x = x0 + span + 70
    bar_top = y0 + 2 * span - 118
    bar_bottom = y0 + 2 * span
    round_rect(draw, [bar_x, bar_top, bar_x + bar_w, bar_bottom], 8, fill=INK)

    # A hairline along the edge catches the light, so the tile reads as glass
    # rather than as a flat rectangle on a dark taskbar.
    rim = Image.new("RGBA", (size, size), (0, 0, 0, 0))
    round_rect(
        ImageDraw.Draw(rim),
        [1, 1, size - 2, size - 2],
        corner,
        outline=(120, 130, 145, 70),
        width=3,
    )
    img = Image.alpha_composite(img, rim)

    img.putalpha(mask)
    matte(img)
    return img


def draw_small():
    """16px master: drawn at 16, not shrunk to it.

    There is room for two strokes and nothing else. The chevron is widened until
    the gap between its arms is a single pixel, the cursor becomes a solid block
    at the chevron's foot, and the corner radius comes down - a 6px radius on a
    16px tile eats a third of the drawing, and the whole point is that the mark
    survives.
    """
    size = 16
    img, mask = rounded_gradient(size, 3, TOP, BOTTOM)
    draw = ImageDraw.Draw(img)

    stroke(draw, (4, 3), (9, 8), 3, RED)
    stroke(draw, (9, 8), (4, 13), 3, RED)
    draw.rectangle([11, 8, 13, 13], fill=INK)

    img.putalpha(mask)
    matte(img)
    return img


large = draw_large()
large.save(ROOT / "icon.png")
print("icon written", large.size)

small = draw_small()
small.save(ROOT / "icon-16.png")
print("small written", small.size)

# Sanity: emulate the 16px shrink the Rust test performs, and count the red.
shrunk = large.resize((16, 16), Image.BOX)
red = sum(
    1
    for r, g, b, a in shrunk.getdata()
    if a > 60 and (r - b) > 40 and r > 100
)
print("16px red pixels from the 512 master:", red, "(test needs > 32)")
