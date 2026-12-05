#!/usr/bin/env python3
"""A headset whose name says "virtual" is hardware: a call where nobody chose uses it.

Starts this build's mediad the way chatd does (frames on stdin and stdout) and reads the device
list it hands chatd for the device menu: once at start, and once more when the menu opens. No
lab machine has a headset whose name says "virtual", so the driver writes a list and names it
in TINYCLIENT_MEDIAD_DEVICES, the stand-in for the system's list. Nothing is opened: the sound
is the usual stand-in (TINYCLIENT_MEDIAD_AUDIO=null).

The list is as systems give real devices. A USB sound adapter with a headset plugged into it,
which Linux lists as "Virtual 7.1 Ch Sound", is the system default on both sides. A webcam and
a VB-Audio cable are beside it.

Passes only when the adapter is listed as hardware and is the one device on each side that a
call uses when nobody chose, the cable is still listed as software, and the open menu lists the
same again. On a build from before the fix the word "virtual" alone made the adapter software,
and such a build does not read the stand-in either: its list never names the headset, so this
driver fails there on the step that looks for it.

What it does not prove: a real adapter carrying a real call. The stand-in is a list, not a
device. The flag the menu shows is set by the same choice a call makes over the system's list.

Env from the lab: E2E_OUT, E2E_T0, E2E_APP_DIR.
"""

import json
import os
import queue
import struct
import subprocess
import sys
import threading
import time

OUT = os.environ.get("E2E_OUT", "")
T0 = float(os.environ.get("E2E_T0") or time.time())
APP = os.environ.get("E2E_APP_DIR", "")

PATIENCE = 20.0

FAILED = False
STEPS = ""

ADAPTER = "Virtual 7.1 Ch Sound, USB Audio"

# The system's list, as Linux and Windows name these devices: the adapter a headset is plugged
# into, a webcam, and a cable.
DEVICES = {
    "inputs": [
        {"id": "adapter", "name": ADAPTER, "driver": "hw:CARD=1,DEV=0"},
        {"id": "webcam", "name": "Microphone (USB Video Device)"},
        {"id": "cable-in", "name": "CABLE Input (VB-Audio Virtual Cable)", "driver": "VB-Audio Virtual Cable"},
    ],
    "outputs": [
        {"id": "adapter", "name": ADAPTER, "driver": "hw:CARD=1,DEV=0"},
        {"id": "cable-out", "name": "CABLE Output (VB-Audio Virtual Cable)", "driver": "VB-Audio Virtual Cable"},
    ],
    "default_input": "adapter",
    "default_output": "adapter",
}


def now():
    return time.time() - T0


def step(words, ok):
    global FAILED
    if not ok:
        FAILED = True
    line = '{"t": %s, "step": "%s", "ok": %s}' % (round(now(), 1), words.replace('"', "'"), "true" if ok else "false")
    print(("[ok] " if ok else "[FAILED] ") + words, flush=True)
    if STEPS:
        with open(STEPS, "a", encoding="utf-8") as handle:
            handle.write(line + "\n")


def mediad_bin(app_dir):
    name = "mediad.exe" if sys.platform == "win32" else "mediad"
    if sys.platform == "darwin" and app_dir.endswith(".app"):
        return os.path.join(app_dir, "Contents", "MacOS", "mediad")
    return os.path.join(app_dir, name)


class Mediad:
    """mediad as chatd runs it: a length and a JSON frame each way."""

    def __init__(self, binary, env, log):
        kwargs = {"env": env, "stdin": subprocess.PIPE, "stdout": subprocess.PIPE, "stderr": log}
        if sys.platform == "win32":
            kwargs["creationflags"] = 0x08000000
        self.proc = subprocess.Popen([binary, "1"], **kwargs)
        self.frames = queue.Queue()
        self.seen = []
        threading.Thread(target=self.read, daemon=True).start()

    def read(self):
        out = self.proc.stdout
        while True:
            head = out.read(4)
            if len(head) < 4:
                return
            body = out.read(struct.unpack(">I", head)[0])
            try:
                self.frames.put(json.loads(body.decode("utf-8")))
            except ValueError:
                return

    def ask(self, request):
        body = json.dumps(request).encode("utf-8")
        try:
            self.proc.stdin.write(struct.pack(">I", len(body)) + body)
            self.proc.stdin.flush()
        except OSError:
            return False
        return True

    def take(self):
        """Everything mediad has said so far."""
        while True:
            try:
                self.seen.append(self.frames.get_nowait())
            except queue.Empty:
                return self.seen

    def said(self, kind):
        return [frame for frame in self.take() if frame.get("media") == kind]

    def wait(self, kind, within=PATIENCE):
        deadline = time.time() + within
        while time.time() < deadline:
            found = self.said(kind)
            if found:
                return found[0]
            if self.said("failed") and kind != "failed":
                return None
            time.sleep(0.02)
        return None

    def hang_up(self):
        """Closing stdin is the hang-up. The exit code, or None when it did not go."""
        try:
            self.proc.stdin.close()
        except OSError:
            pass
        try:
            return self.proc.wait(timeout=10)
        except subprocess.TimeoutExpired:
            return None

    def kill(self):
        if self.proc.poll() is None:
            self.proc.kill()
            self.proc.wait(timeout=5)


def answered(mediad, request):
    """Sends a request and waits for one more reply than mediad has given. True when it was done."""
    count, done = len(mediad.said("done")) + len(mediad.said("refused")), len(mediad.said("done"))
    if not mediad.ask(request):
        return False
    deadline = time.time() + PATIENCE
    while time.time() < deadline:
        replies, dones = len(mediad.said("done")) + len(mediad.said("refused")), len(mediad.said("done"))
        if replies > count:
            return dones > done
        time.sleep(0.02)
    return False


def device(listed, side, wanted):
    """The device with this id on one side of a device list, or None when it is not there."""
    return next((one for one in listed.get(side) or [] if one.get("id") == wanted), None)


def chosen(listed, side):
    """The ids on one side that a call uses when nobody chose."""
    return [one.get("id") for one in listed.get(side) or [] if one.get("auto")]


def check(listed, what):
    """The steps on one device list: what it says of the headset and of the cable."""
    adapter_in, adapter_out = device(listed, "inputs", "adapter"), device(listed, "outputs", "adapter")
    cable_in, cable_out = device(listed, "inputs", "cable-in"), device(listed, "outputs", "cable-out")
    both = adapter_in is not None and adapter_out is not None
    step("%s: the headset adapter is listed as hardware on both sides" % what,
          both and not adapter_in.get("virtual") and not adapter_out.get("virtual"))
    # Only the adapter: the cable beside it is passed over, as software always is.
    step("%s: with nobody choosing, the headset adapter is the microphone and the speaker" % what,
          both and chosen(listed, "inputs") == ["adapter"] and chosen(listed, "outputs") == ["adapter"])
    step("%s: the cable is still listed as software" % what,
          cable_in is not None and cable_out is not None and cable_in.get("virtual") and cable_out.get("virtual"))


def listed_again(mediad, before):
    """A device list beyond the `before` ones already read, or None when none comes."""
    deadline = time.time() + PATIENCE
    while time.time() < deadline:
        found = mediad.said("devicelist")
        if len(found) > before:
            return found[-1]
        if mediad.said("failed"):
            return None
        time.sleep(0.02)
    return None


def run(binary):
    data = os.path.join(OUT, "data")
    os.makedirs(data, exist_ok=True)
    devices = os.path.join(data, "devices.json")
    with open(devices, "w", encoding="utf-8") as handle:
        json.dump(DEVICES, handle, indent=1)
    env = os.environ.copy()
    env["TINYCLIENT_DIR"] = data
    env["TINYCLIENT_MEDIAD_AUDIO"] = "null"
    env["TINYCLIENT_MEDIAD_DEVICES"] = devices
    env["TINYCLIENT_LOG_LEVEL"] = "info"
    with open(os.path.join(OUT, "app.err.log"), "w", encoding="utf-8") as log:
        mediad = Mediad(binary, env, log)
        try:
            step("mediad starts", mediad.wait("ready") is not None)
            first = mediad.wait("devicelist")
            step("the device list arrives at start", first is not None)
            if first is not None:
                print("devices at start: %s" % json.dumps(first, sort_keys=True), flush=True)
                check(first, "at start")
            # The device menu opens, as it does from Settings: the list comes again at once.
            before = len(mediad.said("devicelist"))
            step("the device menu opens", answered(mediad, {"media": "meter", "on": True}))
            again = listed_again(mediad, before)
            step("the open device menu lists the devices again", again is not None)
            if again is not None:
                check(again, "from the open menu")
            step("the device menu closes", answered(mediad, {"media": "meter", "on": False}))
            step("hanging up ends it cleanly", mediad.hang_up() == 0)
        finally:
            mediad.kill()


def main():
    global STEPS
    if not OUT or not APP:
        print("E2E_OUT and E2E_APP_DIR are required", file=sys.stderr)
        return 1
    os.makedirs(OUT, exist_ok=True)
    STEPS = os.path.join(OUT, "steps.jsonl")
    open(STEPS, "w", encoding="utf-8").close()
    binary = mediad_bin(APP)
    if not os.path.isfile(binary):
        step("mediad is in E2E_APP_DIR", False)
        return 1
    try:
        run(binary)
    except Exception as err:  # A driver that crashes is a failed step, not a pass.
        step("the driver ran to its end (%s)" % type(err).__name__, False)
        print(repr(err), flush=True)
    return 1 if FAILED else 0


if __name__ == "__main__":
    sys.exit(main())
