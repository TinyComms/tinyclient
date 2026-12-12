"""Scope receiver OCR to the opened peer's timeline, including older app builds."""


def conversation_marker(words, marker, peer):
    # The fixture has one freshly delivered message. A matching Inbox preview
    # alone must never certify it, even when the preview is lower on screen.
    titles = [word for word in words if word["text"].casefold() == peer.casefold()
              and word["x"] >= 300 and word["y"] < 130]
    if not titles:
        return None
    title = min(titles, key=lambda word: word["y"])
    # The header includes navigation buttons before the name, the body only
    # an avatar. Use the author too when OCR misses the small centered date.
    left = max(300, title["x"] - 8 * title["height"])
    anchors = [word for word in words if word["y"] > title["y"] + title["height"] and (
        (word["text"].casefold() in ("today", "yesterday") and word["x"] > title["x"])
        or (word["text"].casefold() == peer.casefold() and left <= word["x"] <= title["x"])
    )]
    if not anchors:
        return None
    anchor = min(anchors, key=lambda word: word["y"])
    text = "".join(word["text"] for word in words
                   if word["x"] >= left and word["y"] > anchor["y"] + anchor["height"])
    return marker.casefold() in "".join(text.split()).casefold()
