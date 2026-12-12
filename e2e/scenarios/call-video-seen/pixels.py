"""Recognize the four corners and number strip in the sender's full-screen card."""
import subprocess

COLORS = ("#dc2734", "#24be60", "#3265e4", "#f4cf31")
CORNERS = ((20, 20), (80, 20), (20, 80), (80, 80))
BIT_CENTERS = (35, 41, 47, 53, 59, 65)


def _rgb(ffmpeg, source, at, filters, size):
    seek = ["-ss", str(at)] if at is not None else []
    frame = subprocess.run(
        [ffmpeg, "-nostdin", "-v", "error", "-filter_threads", "1", *seek, "-i", str(source),
         "-vf", filters, "-frames:v", "1", "-threads", "1", "-f", "rawvideo", "-"],
        check=True, capture_output=True, timeout=8,
    ).stdout
    if len(frame) != size:
        raise ValueError("no complete frame at the requested time")
    return frame


def card_anywhere(ffmpeg, source, at=None):
    """Detect the card even when it moved into a tile or the window's corner.

    The card has two aligned vertical seams, red/green over blue/yellow. Look at
    multiple pixels on either side, away from compression around the boundary.
    A stale or tiny card counts even if the number in the middle is unreadable.
    """
    width, height = 480, 270
    frame = _rgb(ffmpeg, source, at, f"scale={width}:{height},format=rgb24", 3 * width * height)
    red, green, blue, yellow = (bytes.fromhex(code[1:]) for code in COLORS)

    def near(offset, color):
        return (abs(frame[offset] - color[0]) <= 55
                and abs(frame[offset + 1] - color[1]) <= 55
                and abs(frame[offset + 2] - color[2]) <= 55)

    top = {}
    for y in range(height):
        for x in range(4, width - 4):
            i = 3 * (y * width + x)
            if near(i - 12, red) and near(i + 12, green) and near(i - 6, red) and near(i + 6, green):
                top.setdefault(x, y)
            elif (x in top and y - top[x] >= 4 and near(i - 12, blue) and near(i + 12, yellow)
                  and near(i - 6, blue) and near(i + 6, yellow)):
                return True
    return False


def read_card(ffmpeg, source, rect, at=None):
    """Read from a PNG or from the recording at 'at'. The rectangle is fractional."""
    x, y, width, height = rect
    if min(x, y) < 0 or min(width, height) <= 0 or x + width > 1.001 or y + height > 1.001:
        raise ValueError("video rectangle must fit inside the recorded frame")
    filters = f"crop=iw*{width}:ih*{height}:iw*{x}:ih*{y},scale=100:100,format=rgb24"
    frame = _rgb(ffmpeg, source, at, filters, 30000)

    def sample(x, y):
        offsets = [3 * (row * 100 + col) for row in range(y - 1, y + 2)
                   for col in range(x - 1, x + 2)]
        return [sum(frame[i + channel] for i in offsets) / len(offsets) for channel in range(3)]

    for (x, y), color in zip(CORNERS, COLORS):
        rgb = bytes.fromhex(color[1:])
        if any(abs(a - b) > 55 for a, b in zip(sample(x, y), rgb)):
            return False, None
    number = 0
    for bit, x in enumerate(BIT_CENTERS):
        pixel = sample(x, 61)
        if min(pixel) > 185:
            number |= 1 << bit
        elif max(pixel) > 65:
            return True, None
    return True, number
