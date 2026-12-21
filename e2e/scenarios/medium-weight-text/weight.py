#!/usr/bin/env python3
"""How heavy Medium text is drawn, from the pixels of a tinyclient window capture.

A profile with no accounts opens on the sign-in page: a card with one row per network. Each row
holds the network's name (13 px Semibold) and a "Sign in" button whose label is 13 px Medium,
both in the main text color. A real Medium is lighter than Semibold. A Regular face thickened in
place of a missing Medium (Segoe UI has none) comes out heavier than Semibold, and its strokes
run into each other.

`stroke` is the mean width of one stroke crossing, in pixels: along each pixel row through the
middle of a line, a run of inked pixels is one crossing of a stem or a bowl, and its width is the
sum of the coverage of its pixels. Strokes that run into each other make one wide crossing.
Coverage is measured against the line's own background and darkest pixel, so the exact text
color does not change it. The text must be darker than the card, though: the driver opens the
profile in the Light (Paper) theme whatever the host's Windows theme.

    python weight.py capture.png         prints what it found and the Medium/Semibold ratio
    python weight.py --json capture.png  the same as one JSON object, for the driver
"""

import json
import statistics
import sys

from PIL import Image


def luminance(pixel):
    r, g, b = pixel[:3]
    return 0.2126 * r + 0.7152 * g + 0.0722 * b


class Capture:
    def __init__(self, path):
        image = Image.open(path).convert("RGB")
        self.width, self.height = image.size
        data = list(image.getdata())
        self.lum = [[luminance(data[y * self.width + x]) for x in range(self.width)] for y in range(self.height)]


def card_columns(cap):
    """The card's x range: the span most rows share of one uniform, slightly grey color."""
    spans = {}
    for y in range(0, cap.height, 4):
        row = cap.lum[y]
        best, start = None, None
        for x in range(1, cap.width + 1):
            same = x < cap.width and abs(row[x] - row[x - 1]) < 1.0 and 200 < row[x] < 252
            if same and start is None:
                start = x - 1
            elif not same and start is not None:
                if best is None or x - start > best[1] - best[0]:
                    best = (start, x)
                start = None
        if best and best[1] - best[0] > cap.width // 5:
            spans[best] = spans.get(best, 0) + 1
    if not spans:
        raise ValueError("no light sign-in card found: is the window in the Light theme?")
    # Rows through text break the run; the most common span is the card's empty background.
    (left, right), _ = max(spans.items(), key=lambda item: (item[1], item[0][1] - item[0][0]))
    return left, right


def card_rows(cap, left, right):
    """The card's network rows: the bands between its full-width divider lines."""
    inner = range(left + 2, right - 2)
    dividers = []
    for y in range(1, cap.height - 1):
        line = [cap.lum[y][x] for x in inner]
        above = [cap.lum[y - 1][x] for x in inner]
        if statistics.median(line) < statistics.median(above) - 4 and max(line) - min(line) < 6:
            dividers.append(y)
    rows = [(a + 1, b) for a, b in zip(dividers, dividers[1:]) if b - a > 20]
    # The card's bottom edge is not found as a divider, so the last band can run on past the card
    # to the next line below it, or to the window's edge: only bands as tall as a row are rows.
    if rows:
        usual = statistics.median(b - a for a, b in rows)
        rows = [(a, b) for a, b in rows if b - a < 1.5 * usual]
    if len(rows) < 3:
        raise ValueError(f"expected the card's network rows, found {rows}")
    return rows


def text_lines(cap, x0, x1, top, bottom):
    """Lines of text in a box: runs of rows that hold ink, leaving out rows that are mostly ink
    (a button's border). Each is (top, bottom, left, right, background)."""
    background = statistics.median(cap.lum[y][x] for y in range(top, bottom) for x in range(x0, x1))
    lines, start = [], None
    for y in range(top, bottom + 1):
        if y < bottom:
            inked = [x for x in range(x0, x1) if background - cap.lum[y][x] > 30]
            text = 2 <= len(inked) < (x1 - x0) // 2
        else:
            text = False
        if text and start is None:
            start = y
        elif not text and start is not None:
            if y - start >= 5:
                # A column inked on nearly every row is a button's side border, not a glyph.
                inked = {x: sum(background - cap.lum[r][x] > 30 for r in range(start, y)) for x in range(x0, x1)}
                columns = [x for x, rows in inked.items() if 0 < rows < 0.8 * (y - start)]
                if columns:
                    lines.append((start, y, columns[0], columns[-1] + 1, background))
            start = None
    return lines


def stroke(cap, line):
    top, bottom, x0, x1, background = line
    darkest = min(cap.lum[y][x] for y in range(top, bottom) for x in range(x0, x1))
    depth = background - darkest
    middle = range(top + (bottom - top) // 3, bottom - (bottom - top) // 3)
    crossings = []
    for y in middle:
        run = 0.0
        for x in range(x0, x1 + 1):
            coverage = max(0.0, (background - cap.lum[y][x]) / depth) if x < x1 else 0.0
            if coverage > 0.1:
                run += coverage
            elif run:
                crossings.append(run)
                run = 0.0
    return statistics.mean(crossings)


def measure(path):
    cap = Capture(path)
    left, right = card_columns(cap)
    width = right - left
    names, labels = [], []
    for top, bottom in card_rows(cap, left, right):
        text = text_lines(cap, left + int(0.12 * width), right - int(0.22 * width), top, bottom)
        button = text_lines(cap, right - int(0.20 * width), right - int(0.02 * width), top, bottom)
        # The first row's button is the primary one, a light label on blue: not measured.
        if text and button and button[0][4] > 150:
            names.append(round(stroke(cap, text[0]), 2))
            labels.append(round(stroke(cap, button[0]), 2))
    if len(labels) < 3:
        raise ValueError(f"expected at least three rows with a name and a Sign in label, found {len(labels)}")
    semibold, medium = statistics.median(names), statistics.median(labels)
    return {
        "card": [left, right],
        "semibold_names": names,
        "medium_labels": labels,
        "semibold": round(semibold, 2),
        "medium": round(medium, 2),
        "ratio": round(medium / semibold, 3),
    }


if __name__ == "__main__":
    if sys.argv[1:2] == ["--json"]:
        print(json.dumps(measure(sys.argv[2])))
    else:
        for path in sys.argv[1:]:
            print(path, measure(path))
