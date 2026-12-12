import unittest

import native_linux


def word(text, x, y):
    return {"text": text, "x": x, "y": y, "width": 60, "height": 18}


def timeline():
    return [word("Bea", 500, 25), word("Today", 740, 160)]


class LinuxPaneTests(unittest.TestCase):
    def test_sidebar_preview_cannot_certify_the_conversation(self):
        words = [word("opened-history-cache-commit-rose", 90, 210),
                 *timeline(), word("Can't", 420, 230), word("decrypt", 490, 230)]
        self.assertIs(native_linux.conversation_marker(words, "opened-history-cache-commit-rose", "Bea"), False)

    def test_body_marker_survives_ocr_word_and_line_splits(self):
        words = [*timeline(), word("opened-history-", 420, 220),
                 word("cache-commit-rose", 420, 245)]
        self.assertIs(native_linux.conversation_marker(words, "opened-history-cache-commit-rose", "Bea"), True)

    def test_partial_body_marker_does_not_pass(self):
        words = [*timeline(), word("opened-history-cache-commit", 420, 220)]
        self.assertIs(native_linux.conversation_marker(words, "opened-history-cache-commit-rose", "Bea"), False)

    def test_missing_or_wrong_peer_and_missing_divider_are_setup_incomplete(self):
        title, divider = timeline()
        for words in ([title], [divider], [word("Ada", 500, 25), divider]):
            self.assertIsNone(native_linux.conversation_marker(words, "opened-history-cache-commit-rose", "Bea"))

    def test_yesterday_works_also_on_builds_that_show_an_intro(self):
        words = [word("Bea", 500, 25), word("This", 420, 120), word("Yesterday", 740, 160),
                 word("opened-history-cache-commit-rose", 420, 220)]
        self.assertIs(native_linux.conversation_marker(words, "opened-history-cache-commit-rose", "Bea"), True)

    def test_sender_anchors_the_message_when_ocr_misses_the_small_day_label(self):
        words = [word("Bea", 500, 25), word("Bea", 420, 190),
                 word("opened-history-cache-commit-rose", 420, 220)]
        self.assertIs(native_linux.conversation_marker(words, "opened-history-cache-commit-rose", "Bea"), True)


if __name__ == "__main__":
    unittest.main()
