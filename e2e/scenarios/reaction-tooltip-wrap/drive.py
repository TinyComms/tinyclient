#!/usr/bin/env python3
"""Read a reaction tooltip whose reactor names wrap, in the real window.

Starts this build's GUI-shot binary with its made-up chat (`--demo`), opens the Foray carpool at
the message whose car reaction names You, Ines, Tomasz and three others, and has the shot harness
show that chip's tooltip (`TINYCLIENT_SHOT_REACTION_TIP`). The window saves a PNG and quits.

The driver measures the tooltip's own fill in the PNG: the names take two lines above the faint
hint. A build whose flex layout measures the wrapped names as one line puts the hint over the
second line and draws a card only about 56 points tall; the fixed card leaves room for both name
lines, the 4 point gap and the hint. A build without the shot hook draws no tooltip at all.

Env from the lab: E2E_OUT, E2E_T0, E2E_APP_DIR.
"""

import json
import os
import subprocess
import sys
import tempfile
import time
from pathlib import Path

from PIL import Image

OUT = Path(os.environ["E2E_OUT"]).resolve()
APP = Path(os.environ["E2E_APP_DIR"]).resolve()
T0 = float(os.environ.get("E2E_T0") or time.time())
NO_WINDOW = 0x08000000

# Where the shot hook anchors the tooltip, and the size the shot asks the window for.
ANCHOR = (380, 260)
WINDOW = (1000, 720)
# Graphite (dark) and Paper (light): the default tooltip fill in each polarity.
TOOLTIP_FILLS = {(0x2B, 0x32, 0x3D), (0xEC, 0xED, 0xF0)}
# 8 top + two 16-point name lines + 4 gap + 14 hint + 8 bottom = 66 points. The broken card
# measured the names as one 22-point face row, for 56 points.
MIN_HEIGHT = 62


def step(words, ok):
    print(("[ok] " if ok else "[FAILED] ") + words, flush=True)
    with (OUT / "steps.jsonl").open("a", encoding="utf-8") as out:
        out.write(json.dumps({"t": round(time.time() - T0, 2), "step": words, "ok": bool(ok)}) + "\n")
    if not ok:
        raise SystemExit(1)


def main():
    OUT.mkdir(parents=True, exist_ok=True)
    (OUT / "steps.jsonl").write_text("", encoding="utf-8")
    tinyclient = APP / "tinyclient.exe"
    if not tinyclient.is_file():
        step("tinyclient is in E2E_APP_DIR", False)
        return 1

    with tempfile.TemporaryDirectory(prefix="reaction-tooltip-", ignore_cleanup_errors=True) as folder:
        data = Path(folder)
        png = OUT / "reaction-tooltip-wrap.png"
        env = {k: v for k, v in os.environ.items() if not k.startswith("TINYCLIENT_SHOT_")}
        env.update(
            TINYCLIENT_DIR=str(data),
            TINYCLIENT_LOG_LEVEL="info",
            TINYCLIENT_SHOT_REACTION_TIP="m19:🚗",
        )
        with (OUT / "tinyclient.log").open("wb") as log:
            done = subprocess.run(
                [
                    str(tinyclient),
                    "--shot",
                    str(png),
                    "--demo",
                    "--open-id",
                    "g-carpool",
                    "--hide-sidebar",
                    "--size",
                    "%dx%d" % WINDOW,
                    "--settle",
                    "2000",
                ],
                cwd=data,
                env=env,
                stdin=subprocess.DEVNULL,
                stdout=log,
                stderr=log,
                timeout=60,
                creationflags=NO_WINDOW,
            )
        step("the window draws the reaction tooltip shot", done.returncode == 0 and png.is_file())

        image = Image.open(png).convert("RGB")
        scale = image.width / WINDOW[0]
        left, top = round(ANCHOR[0] * scale), round(ANCHOR[1] * scale)
        fill = image.getpixel((left + round(10 * scale), top + round(10 * scale)))
        step(f"the tooltip is drawn in its own fill ({fill})", fill in TOOLTIP_FILLS)

        width = round(280 * scale)
        rows = []
        for y in range(top, min(image.height, top + round(150 * scale))):
            count = sum(1 for x in range(left, min(image.width, left + width)) if image.getpixel((x, y)) == fill)
            if count > width // 2:
                rows.append(y)
        height = (rows[-1] - rows[0] + 1) / scale if rows else 0.0
        step(f"the tooltip leaves room for the wrapped names and the hint ({height:.1f} points)", height >= MIN_HEIGHT)
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except (OSError, subprocess.TimeoutExpired) as error:
        print(error, file=sys.stderr)
        sys.exit(1)
