"""Exercise the real ffmpeg reader with small, synthetic captures of the test card."""
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

from pixels import BIT_CENTERS, COLORS, card_anywhere, read_card


class CardDetection(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.image = Path(folder.name) / "frame.ppm"
        self.ffmpeg = os.environ.get("E2E_FFMPEG", "ffmpeg")

    def capture(self, rect, number=13, colors=COLORS):
        width, height = 960, 540
        left, top, w, h = rect
        rgb = [bytes.fromhex(c[1:]) for c in colors]
        frame = bytearray(b"\x20\x20\x20" * width * height)
        for y in range(h):
            for x in range(w):
                color = rgb[2 * (y >= h // 2) + (x >= w // 2)]
                if 33 <= y * 100 / h < 66 and 30 <= x * 100 / w < 70:
                    color = b"\x00" * 3
                    if 58 <= y * 100 / h < 64:
                        for bit, center in enumerate(BIT_CENTERS):
                            if abs(x * 100 / w - center) <= 2 and number & (1 << bit):
                                color = b"\xff" * 3
                offset = ((top + y) * width + left + x) * 3
                frame[offset:offset + 3] = color
        self.image.write_bytes(f"P6\n{width} {height}\n255\n".encode() + frame)
        return [left / width, top / height, w / width, h / height]

    def test_moving_number_decodes_in_focused_rectangle(self):
        for number in (0, 13, 63):
            rect = self.capture((80, 50, 800, 440), number)
            self.assertEqual(read_card(self.ffmpeg, self.image, rect), (True, number))
            self.assertTrue(card_anywhere(self.ffmpeg, self.image))

    def test_stale_thumbnail_outside_focused_rectangle_is_still_visible(self):
        self.capture((822, 431, 96, 54))
        self.assertEqual(read_card(self.ffmpeg, self.image, [0, 0, .7, .7]), (False, None))
        self.assertTrue(card_anywhere(self.ffmpeg, self.image))

    def test_thumbnail_survives_recording_compression(self):
        self.capture((50, 390, 136, 76))
        recording = self.image.with_suffix(".mp4")
        subprocess.run(
            [self.ffmpeg, "-nostdin", "-v", "error", "-i", str(self.image),
             "-c:v", "libx264", "-pix_fmt", "yuv420p", str(recording)],
            check=True, timeout=8,
        )
        self.assertTrue(card_anywhere(self.ffmpeg, recording, at=0))

    def test_unrelated_colors_and_blank_screen_are_clear(self):
        self.capture((95, 213, 160, 90), colors=COLORS[::-1])
        self.assertFalse(card_anywhere(self.ffmpeg, self.image))
        self.capture((0, 0, 0, 0))
        self.assertFalse(card_anywhere(self.ffmpeg, self.image))


if __name__ == "__main__":
    unittest.main()
