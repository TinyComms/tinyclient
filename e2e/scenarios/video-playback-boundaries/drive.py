"""Play synthetic files through the installed desktop player's normal IPC."""
import json
import os
from pathlib import Path
import struct
import subprocess
import sys
import tempfile
import threading
import time

app = Path(os.environ["E2E_APP_DIR"]).resolve()
if app.suffix == ".app":
    app = app / "Contents" / "MacOS"
player = app / ("mediad.exe" if sys.platform == "win32" else "mediad")
out = Path(os.environ["E2E_OUT"]).resolve()
t0 = float(os.environ.get("E2E_T0") or time.time())


def play(clip):
    # Keep stdin open until the player ends. Closing the pipe means Stop.
    request = json.dumps(dict(player="open", path=str(clip), at=0, video=True,
                              rate=100, muted=True)).encode()
    env = dict(os.environ, TINYCLIENT_DIR=str(clip.parent))
    frames = 0
    ended = False
    with subprocess.Popen([str(player), "--play"], stdin=subprocess.PIPE,
                          stdout=subprocess.PIPE, env=env) as proc:
        timeout = threading.Timer(15, proc.kill)
        timeout.start()
        try:
            proc.stdin.write(struct.pack(">I", len(request)) + request)
            proc.stdin.flush()
            while True:
                head = proc.stdout.read(4)
                if not head:
                    break
                event = json.loads(proc.stdout.read(struct.unpack(">I", head)[0]))
                if event["player"] == "frame":
                    frames += 1
                elif event["player"] == "ended":
                    ended = True
                else:
                    print(clip.name, event)
            return proc.wait() == 0 and ended and frames >= 12, frames
        finally:
            timeout.cancel()
            if proc.poll() is None:
                proc.kill()


def main():
    passed = True
    with tempfile.TemporaryDirectory() as tmp:
        for name in ("muxed.webm", "short-audio.mp4"):
            clip = Path(tmp) / name
            args = [os.environ.get("E2E_FFMPEG") or "ffmpeg", "-v", "error", "-f",
                    "lavfi", "-i", "testsrc2=size=160x96:rate=24:duration=2"]
            if name.endswith(".mp4"):
                args += ["-f", "lavfi", "-i", "anullsrc=r=48000:cl=stereo:d=0.3",
                         "-c:a", "aac", "-c:v", "libx264"]
            else:
                args += ["-c:v", "libvpx"]
            subprocess.run(args + ["-pix_fmt", "yuv420p", str(clip)], check=True, timeout=20)
            ok, frames = play(clip)
            passed &= ok
            step = f"Play {name} through the picture tail ({frames} frames)"
            print(step, ok)
            with (out / "steps.jsonl").open("a", encoding="utf-8") as log:
                print(json.dumps(dict(step=step, ok=ok, t=round(time.time() - t0, 2))), file=log)
    return 0 if passed else 1


if __name__ == "__main__":
    sys.exit(main())
