#!/usr/bin/env python3
"""A headset whose name says "virtual" is hardware: a call where nobody chose uses it.

Starts this build's mediad the way chatd does (frames on stdin and stdout) and reads the device
list it hands chatd for the device menu: once at start, and once more when the menu opens. No
lab machine has a headset whose name says "virtual", so the driver writes a list and names it
in TINYCLIENT_MEDIAD_DEVICES, the stand-in for the system's list. Nothing is opened: the sound
is the usual stand-in (TINYCLIENT_MEDIAD_AUDIO=null).

This build's chatd and window are open beside it for the recording, on a directory of their
own and with the same stand-in list, so the app is there as a person has it. The window is
opened once, and its pid goes to `app.pid`: the Mac's recorder films that process's window and
no other. What this scenario decides (a flag on each listed device, and which ones a call takes
when nobody chose) is in no text the window prints, so it is read from the mediad the driver
talks to, not from the window's own.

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

Env from the lab: E2E_OUT, E2E_T0, E2E_APP_DIR. E2E_NO_WINDOW=1 skips the window, for a run
with no display.
"""

import json
import os
import queue
import re
import socket
import struct
import subprocess
import sys
import threading
import time

OUT = os.environ.get("E2E_OUT", "")
T0 = float(os.environ.get("E2E_T0") or time.time())
APP = os.environ.get("E2E_APP_DIR", "")
NO_WINDOW = os.environ.get("E2E_NO_WINDOW") == "1"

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


def binaries(app_dir):
    """chatd, the window, and mediad: this build's, where the lab put them."""
    if sys.platform == "win32":
        names = ("chatd.exe", "tinyclient.exe", "mediad.exe")
    elif sys.platform == "darwin" and app_dir.endswith(".app"):
        return tuple(os.path.join(app_dir, "Contents", "MacOS", name) for name in ("chatd", "tinyclient", "mediad"))
    else:
        names = ("chatd", "tinyclient", "mediad")
    return tuple(os.path.join(app_dir, name) for name in names)


def chat_pipes():
    """The chat pipes open on this Windows machine right now: `tinyclient-` and sixteen hex
    digits, the name chatd hashes out of its `chat.sock` path (`protocol::ipc::socket_path`).
    The invite pipe has a word between, and is another program's."""
    chat_pipe = re.compile(r"tinyclient-[0-9a-f]{16}$")
    return {name for name in os.listdir("\\\\.\\pipe\\") if chat_pipe.match(name)}


def served_by(stream):
    """The process id of the program serving a named pipe, None when Windows will not say."""
    import ctypes
    import msvcrt
    from ctypes import wintypes

    kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
    kernel32.GetNamedPipeServerProcessId.argtypes = [wintypes.HANDLE, ctypes.POINTER(wintypes.ULONG)]
    kernel32.GetNamedPipeServerProcessId.restype = wintypes.BOOL
    server = wintypes.ULONG()
    if not kernel32.GetNamedPipeServerProcessId(msvcrt.get_osfhandle(stream.fileno()), ctypes.byref(server)):
        return None
    return server.value


def listening(data, pid, seen):
    """True once chatd's chat socket is there: `chat.sock` under the directory on Unix, and on
    Windows the named pipe chatd makes after that path, among those that appeared since `seen`
    was listed and served by the chatd this driver started. The connection is closed at once:
    this driver talks to mediad, not to chatd."""
    try:
        if sys.platform != "win32":
            stream = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            stream.settimeout(5)
            stream.connect(os.path.join(data, "chat.sock"))
        else:
            for name in chat_pipes() - seen:
                try:
                    stream = open("\\\\.\\pipe\\" + name, "r+b", buffering=0)
                except OSError:
                    # Busy this instant. It is looked at again on the next pass.
                    continue
                if served_by(stream) != pid:
                    # Another chatd's, started in the same moment.
                    seen.add(name)
                    stream.close()
                    continue
                break
            else:
                return False
        stream.close()
        return True
    except OSError:
        return False


def wait_until(limit, predicate):
    deadline = time.time() + limit
    while time.time() < deadline:
        if predicate():
            return True
        time.sleep(0.1)
    return False


def stop(proc):
    if proc is None or proc.poll() is not None:
        return
    proc.terminate()
    try:
        proc.wait(timeout=5)
    except subprocess.TimeoutExpired:
        proc.kill()


def open_window(tinyclient, data, env):
    """This build's window on chatd's own directory and environment, the way a person opens
    it. Its pid goes to `app.pid`: the Mac's recorder films that process's window and no other."""
    window = subprocess.Popen([tinyclient], cwd=data, env=env, stdin=subprocess.DEVNULL)
    with open(os.path.join(OUT, "app.pid"), "w", encoding="utf-8") as handle:
        handle.write(str(window.pid))
    return window


def window_open(window, data):
    """True once the window's own log says its window is open and the program is still up."""
    if window.poll() is not None:
        return False
    try:
        with open(os.path.join(data, "logs", "tinyclient.log"), "rb") as handle:
            return b"tinyclient: window open" in handle.read()
    except OSError:
        return False


def start_chatd(binary, data, env):
    """chatd on `data`, started the way a person's window starts it, with its output kept. The
    log files are the caller's to close once chatd has ended."""
    kwargs = {"cwd": data, "env": env, "stdin": subprocess.DEVNULL}
    if sys.platform == "win32":
        kwargs["creationflags"] = 0x08000000
    logs = [open(os.path.join(OUT, "chatd.%s.log" % kind), "w", encoding="utf-8") for kind in ("out", "err")]
    kwargs["stdout"], kwargs["stderr"] = logs
    return subprocess.Popen([binary], **kwargs), logs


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
            self.proc.stdin.write(struct.pack("!I", len(body)) + body)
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
        found = mediad.said("device_list")
        if len(found) > before:
            return found[-1]
        if mediad.said("failed"):
            return None
        time.sleep(0.02)
    return None


def environment(data, devices):
    """What the lab sets for a run: the directory, the stand-in device list and the stand-in
    sound, and no account of another run's left in the environment."""
    env = os.environ.copy()
    env["TINYCLIENT_DIR"] = data
    env["TINYCLIENT_MEDIAD_AUDIO"] = "null"
    env["TINYCLIENT_MEDIAD_DEVICES"] = devices
    env["TINYCLIENT_LOG_LEVEL"] = "info"
    for other in ("DISCORD", "SLACK", "TELEGRAM", "TEAMS", "SIGNAL", "MESSAGES"):
        env.pop("TINYCLIENT_SESSION_" + other, None)
    return env


def run(chatd_bin, tiny_bin, mediad_bin):
    # The list both mediads read: the window's own, and the one the driver talks to.
    devices = os.path.join(OUT, "devices.json")
    with open(devices, "w", encoding="utf-8") as handle:
        json.dump(DEVICES, handle, indent=1)
    # chatd and the window on a directory of their own, so the window is the app for the
    # recording, and chatd is this driver's to stop.
    app = os.path.join(OUT, "app")
    os.makedirs(app, exist_ok=True)
    env = environment(app, devices)
    # The chat pipes open before chatd starts are another program's, or another chatd's.
    seen = chat_pipes() if sys.platform == "win32" else set()
    chatd, logs = start_chatd(chatd_bin, app, env)
    window = None
    try:
        step("chatd opens its socket", wait_until(15, lambda: chatd.poll() is None and listening(app, chatd.pid, seen)))
        if not NO_WINDOW:
            window = open_window(tiny_bin, app, env)
            opened = wait_until(30, lambda: window.poll() is not None or window_open(window, app))
            step("the window opens on chatd's own directory", opened and window_open(window, app))
        ask_mediad(mediad_bin, devices)
    finally:
        # The window goes before chatd does: a shell that outlives its chatd starts another.
        stop(window)
        stop(chatd)
        for handle in logs:
            handle.close()


def ask_mediad(binary, devices):
    """The steps of the scenario, put to a mediad of its own: the way chatd starts one."""
    data = os.path.join(OUT, "data")
    os.makedirs(data, exist_ok=True)
    with open(os.path.join(OUT, "app.err.log"), "w", encoding="utf-8") as log:
        mediad = Mediad(binary, environment(data, devices), log)
        try:
            step("mediad starts", mediad.wait("ready") is not None)
            first = mediad.wait("device_list")
            step("the device list arrives at start", first is not None)
            if first is not None:
                print("devices at start: %s" % json.dumps(first, sort_keys=True), flush=True)
                check(first, "at start")
            # The device menu opens, as it does from Settings: the list comes again at once.
            before = len(mediad.said("device_list"))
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
    chatd_bin, tiny_bin, mediad_bin = binaries(APP)
    if not all(os.path.isfile(binary) for binary in (chatd_bin, tiny_bin, mediad_bin)):
        step("chatd, tinyclient and mediad are in E2E_APP_DIR", False)
        return 1
    try:
        run(chatd_bin, tiny_bin, mediad_bin)
    except Exception as err:  # A driver that crashes is a failed step, not a pass.
        step("the driver ran to its end (%s)" % type(err).__name__, False)
        print(repr(err), flush=True)
    return 1 if FAILED else 0


if __name__ == "__main__":
    sys.exit(main())
