"""The driver's reading of what the system shows, on text written here. Standard library only.

    python -B -m unittest discover -s e2e/scenarios/lock-reminder-notification -p "test_*.py"
"""

import json
import os
from pathlib import Path
import sys
import tempfile
import unittest

os.environ.setdefault("E2E_OUT", tempfile.gettempdir())
os.environ.setdefault("E2E_APP_DIR", tempfile.gettempdir())
sys.path.insert(0, str(Path(__file__).resolve().parent))
import drive  # noqa: E402

ME = "a1a1a1a1-0000-4000-8000-000000000001"
GRACE = "b2b2b2b2-0000-4000-8000-000000000002"
MESSAGE = "m:signal:%s:%s" % (ME, GRACE)
REMINDER = "d:signal:%s:%s:1794000000000-%s" % (ME, GRACE, GRACE)

# What chatd writes for a toast (`notifier::toast_xml`).
LOCKED_MESSAGE = (
    '<toast launch="open:%s" activationType="foreground"><visual><binding template="ToastGeneric">'
    "<text>New message</text></binding></visual><actions>"
    '<action content="Mark as read" arguments="read:%s" activationType="foreground"/></actions>'
    '<audio silent="true"/></toast>' % (MESSAGE, MESSAGE)
)
UNLOCKED_MESSAGE = (
    '<toast launch="open:%s" activationType="foreground"><visual><binding template="ToastGeneric">'
    "<text>Grace Ombra</text><text>the door code is 4711</text></binding></visual><actions>"
    '<input id="reply" type="text" placeHolderContent="Reply to Grace"/>'
    '<action content="Send" arguments="reply:%s" hint-inputId="reply" activationType="foreground"/>'
    '<action content="Mark as read" arguments="read:%s" activationType="foreground"/></actions>'
    '<audio silent="true"/></toast>' % (MESSAGE, MESSAGE, MESSAGE)
)
LOCKED_REMINDER = (
    '<toast launch="open:%s" activationType="foreground"><visual><binding template="ToastGeneric">'
    '<text>New message</text></binding></visual><audio silent="true"/></toast>' % REMINDER
)
# What a build from before the fix posts.
LEAKING_REMINDER = (
    '<toast launch="open:%s" activationType="foreground"><visual><binding template="ToastGeneric">'
    "<text>Grace Ombra</text><text>the door code is 4711</text></binding></visual>"
    '<audio silent="true"/></toast>' % REMINDER
)

# What dbus-monitor writes for a Notify call, each argument a line.
BUS_CALL = """method call time=1700000000.500000 sender=:1.72 -> destination=org.freedesktop.Notifications serial=18 path=/org/freedesktop/Notifications; interface=org.freedesktop.Notifications; member=Notify
   string "tinyclient"
   uint32 0
   string ""
   string "%(title)s"
   string "%(body)s"
   array [
      string "default"
      string "Open"%(actions)s
   ]
   array [
      dict entry(
         string "suppress-sound"
         variant             boolean true
      )
   ]
   int32 -1
"""
REPLY_ACTIONS = '\n      string "inline-reply"\n      string "Reply"\n      string "read"\n      string "Mark as read"'
READ_ACTIONS = '\n      string "read"\n      string "Mark as read"'


def toast(tag, xml):
    return json.dumps({"tag": tag, "xml": xml}) + "\n"


def bus_call(title, body, actions=READ_ACTIONS):
    return BUS_CALL % {"title": title, "body": body, "actions": actions}


class ToastTests(unittest.TestCase):
    def test_a_locked_message_toast_says_only_new_message_and_has_no_reply(self):
        note = drive.toast_note(json.dumps({"tag": "a1", "xml": LOCKED_MESSAGE}))
        self.assertEqual((note["key"], note["kind"], note["title"], note["lines"], note["reply"]), ("a1", "m", "New message", [], False))
        self.assertTrue(drive.says_only_new_message(note))

    def test_a_locked_reminder_toast_names_its_note_and_says_only_new_message(self):
        note = drive.toast_note(json.dumps({"tag": "b2", "xml": LOCKED_REMINDER}))
        self.assertEqual((note["kind"], note["title"], note["lines"]), ("d", "New message", []))
        self.assertTrue(drive.says_only_new_message(note))

    def test_the_reminder_a_build_before_the_fix_posts_names_grace_and_her_message(self):
        note = drive.toast_note(json.dumps({"tag": "b2", "xml": LEAKING_REMINDER}))
        self.assertEqual((note["kind"], note["title"], note["lines"], note["reply"]), ("d", "Grace Ombra", ["the door code is 4711"], False))
        self.assertFalse(drive.says_only_new_message(note))
        self.assertEqual(drive.said(note), "Grace Ombra / the door code is 4711")

    def test_an_unlocked_message_toast_offers_a_reply(self):
        note = drive.toast_note(json.dumps({"tag": "a1", "xml": UNLOCKED_MESSAGE}))
        self.assertEqual((note["kind"], note["title"], note["lines"], note["reply"]), ("m", "Grace Ombra", ["the door code is 4711"], True))
        self.assertEqual(drive.said(note), "Grace Ombra / the door code is 4711 (it offers a reply)")
        # The words alone would pass: the reply field is what keeps this one out.
        self.assertFalse(drive.says_only_new_message(dict(note, title="New message", lines=[])))


class BusTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.log = os.path.join(self.temp.name, "dbus-monitor.log")
        # Not None: on Linux the driver reads the bus, not the toast history.
        drive.MONITOR = object()
        drive.MONITOR_LOG = self.log

    def tearDown(self):
        drive.MONITOR = None
        self.temp.cleanup()

    def write(self, text):
        with open(self.log, "w", encoding="utf-8") as handle:
            handle.write(text)

    def test_the_calls_are_read_in_order_and_the_locked_ones_name_nothing(self):
        self.write(
            "signal time=1700000000.100000 sender=org.freedesktop.DBus -> destination=:1.72 serial=4 path=/org/freedesktop/DBus; "
            "interface=org.freedesktop.DBus; member=NameAcquired\n"
            + bus_call("New message", "")
            + "method return time=1700000000.501000 sender=:1.55 -> destination=:1.72 serial=99 reply_serial=18\n   uint32 3\n"
            + bus_call("Grace Ombra", "the door code is 4711", actions="")
        )
        notes = drive.shown()
        self.assertEqual([(note["key"], note["kind"], note["title"], note["lines"], note["reply"]) for note in notes], [
            (0, None, "New message", [""], False),
            (1, None, "Grace Ombra", ["the door code is 4711"], False),
        ])
        self.assertTrue(drive.says_only_new_message(notes[0]))
        self.assertFalse(drive.says_only_new_message(notes[1]))

    def test_a_call_with_an_inline_reply_action_offers_a_reply(self):
        self.write(bus_call("Grace Ombra", "New message", actions=REPLY_ACTIONS))
        note = drive.shown()[0]
        self.assertEqual((note["title"], note["lines"], note["reply"]), ("Grace Ombra", ["New message"], True))
        self.assertEqual(drive.said(note), "Grace Ombra / New message (it offers a reply)")

    def test_a_call_whose_lines_are_still_being_written_waits_for_them(self):
        whole = bus_call("Grace Ombra", "the door code is 4711", actions="")
        lines = whole.splitlines(keepends=True)
        for cut in (1, 3, 4):
            self.write(lines[0] + "".join(lines[1:cut + 1]))
            self.assertEqual(drive.shown(), [], "the first %d lines alone are not a whole call" % cut)
        self.write(whole)
        self.assertEqual(len(drive.shown()), 1)


class NewNoteTests(unittest.TestCase):
    """Which notification is the one posted after a mark."""

    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.toasts = os.path.join(self.temp.name, "toasts.json")
        self.log = os.path.join(self.temp.name, "dbus-monitor.log")
        drive.TOASTS = self.toasts
        drive.MONITOR_LOG = self.log
        self.listed = drive.windows_toasts
        drive.windows_toasts = lambda: None

    def tearDown(self):
        drive.windows_toasts = self.listed
        drive.MONITOR = None
        self.temp.cleanup()

    def put(self, text):
        with open(self.toasts, "w", encoding="utf-8") as handle:
            handle.write(text)

    def test_on_windows_the_new_toast_is_the_one_whose_tag_was_not_listed_at_the_mark(self):
        drive.MONITOR = None
        # Windows lists the newest first.
        self.put(toast("a1", LOCKED_MESSAGE))
        mark = drive.noted()
        self.assertEqual(mark, {"a1"})
        self.assertIsNone(drive.note_after(mark, "d"))
        self.assertIsNone(drive.note_after(mark, "m"))
        self.put(toast("b2", LEAKING_REMINDER) + toast("a1", LOCKED_MESSAGE))
        found = drive.note_after(mark, "d")
        self.assertEqual((found["key"], found["title"], found["lines"]), ("b2", "Grace Ombra", ["the door code is 4711"]))
        # The message's toast was there at the mark: it is not the new one, whatever is asked for.
        self.assertIsNone(drive.note_after(mark, "m"))

    def test_a_toast_whose_launch_names_no_note_is_never_taken_for_a_new_one(self):
        drive.MONITOR = None
        self.put(toast("c3", '<toast activationType="foreground"><visual><binding template="ToastGeneric"><text>New message</text></binding></visual></toast>') + toast("b2", LOCKED_REMINDER))
        self.assertEqual([note["kind"] for note in drive.shown()], ["", "d"])
        self.assertEqual(drive.note_after(set(), "d")["key"], "b2")
        self.assertIsNone(drive.note_after({"b2"}, "d"))

    def test_on_the_bus_the_first_call_after_the_mark_is_the_new_one_whatever_is_asked_for(self):
        drive.MONITOR = object()
        with open(self.log, "w", encoding="utf-8") as handle:
            handle.write(bus_call("New message", ""))
        mark = drive.noted()
        self.assertEqual(mark, {0})
        self.assertIsNone(drive.note_after(mark, "d"))
        with open(self.log, "a", encoding="utf-8") as handle:
            handle.write(bus_call("New message", "", actions=""))
        found = drive.note_after(mark, "d")
        self.assertEqual((found["key"], found["title"]), (1, "New message"))
        self.assertEqual(drive.note_after(mark, "m")["key"], 1)


class LockTests(unittest.TestCase):
    def test_the_lock_is_armed_the_way_the_window_reads_it(self):
        with tempfile.TemporaryDirectory() as data:
            drive.arm_lock(data)
            with open(os.path.join(data, "shell.prefs"), encoding="utf-8") as handle:
                lines = [line.split("\t") for line in handle.read().splitlines()]
        self.assertEqual([line[0] for line in lines], ["lock_away", "lock_salt", "lock_hash"])
        # A minute away covers the window from its start. The salt is hex and the hash 64 hex
        # digits (`gui::lock::Policy::read_salt` and `read_hash`), or the window ignores them and
        # Linux never arms the lock.
        self.assertEqual(lines[0][1], "1m")
        self.assertTrue(all(char in "0123456789abcdef" for char in lines[1][1] + lines[2][1]))
        self.assertEqual(len(lines[2][1]), 64)
        # `gui::lock::digest` of the passphrase "lab-lock": the salt, one zero byte, the phrase.
        self.assertEqual(lines[2][1], "8a029090e36fc2c7736e89e159255e038c1992d700a5363011d44dbb0dd798d6")

    def test_the_users_bus_socket_is_named_when_the_shell_has_no_bus_address(self):
        with tempfile.TemporaryDirectory() as runtime:
            open(os.path.join(runtime, "bus"), "w").close()
            env = {"XDG_RUNTIME_DIR": runtime}
            self.assertTrue(drive.session_bus(env))
            self.assertEqual(env["DBUS_SESSION_BUS_ADDRESS"], "unix:path=" + os.path.join(runtime, "bus"))
            # A shell that has the address keeps it.
            kept = {"DBUS_SESSION_BUS_ADDRESS": "unix:abstract=/tmp/dbus-x", "XDG_RUNTIME_DIR": runtime}
            self.assertTrue(drive.session_bus(kept))
            self.assertEqual(kept["DBUS_SESSION_BUS_ADDRESS"], "unix:abstract=/tmp/dbus-x")

    def test_with_no_bus_socket_there_is_no_bus_to_reach(self):
        with tempfile.TemporaryDirectory() as runtime:
            env = {"XDG_RUNTIME_DIR": runtime}
            self.assertFalse(drive.session_bus(env))
            self.assertNotIn("DBUS_SESSION_BUS_ADDRESS", env)


class StepTests(unittest.TestCase):
    def setUp(self):
        self.lines = []
        self.step = drive.step
        drive.step = lambda words, ok: self.lines.append((words, ok))

    def tearDown(self):
        drive.step = self.step

    def test_a_check_says_what_was_shown_when_it_is_not_only_new_message(self):
        self.assertTrue(drive.check("it says only New message", drive.toast_note(json.dumps({"tag": "b2", "xml": LOCKED_REMINDER}))))
        self.assertFalse(drive.check("it says only New message", drive.toast_note(json.dumps({"tag": "b2", "xml": LEAKING_REMINDER}))))
        self.assertEqual(self.lines, [
            ("it says only New message", True),
            ("it says only New message (it showed: Grace Ombra / the door code is 4711)", False),
        ])


class FakeChatd:
    """chatd's answers over its socket, and the notifications it asks the system to show as the
    driver goes on: Grace's message once its scripted line is taken, the reminder once it is set.
    `message` and `reminder` say what the system shows for each: (title, body, toast XML, the
    actions of the bus call)."""

    def __init__(self, control, system, message, reminder):
        self.control = control
        self.system = system
        self.message = message
        self.reminder = reminder
        self.message_id = None
        self.waiting = []

    def ask(self, request):
        op = request["op"]
        if op == "status":
            return {"op": "status", "accounts": [{"key": {}, "link": "connected"}]}
        if op == "conversation":
            return {"op": "conversation", "conversation": {"key": request["conversation"], "title": "Bridge club"}}
        if op == "messages":
            if self.message_id is None and os.path.getsize(self.control) > 0:
                with open(self.control, encoding="utf-8") as handle:
                    self.message_id = "%s-%s" % (handle.read().split()[2], GRACE)
                self.system.post("m", *self.message)
            stored = [{"id": self.message_id, "text": drive.TEXT}] if self.message_id else []
            return {"op": "messages", "messages": stored}
        if op == "remind":
            self.waiting = [{"message_id": request["message_id"], "due": request["remind_at"]}]
            self.system.post("d", *self.reminder)
            return {"op": "ok"}
        if op == "reminders":
            # Asked once while the reminder waits, then after it fired.
            waiting, self.waiting = self.waiting, []
            return {"op": "reminders", "reminders": waiting}
        raise AssertionError(op)


class System:
    """What the system shows for chatd's notifications: on Windows the toasts it lists, the
    newest first; on Linux the Notify calls dbus-monitor copies into its log."""

    def __init__(self, windows, folder):
        self.windows = windows
        self.lines = ""
        drive.MONITOR = None
        if windows:
            drive.TOASTS = os.path.join(folder, "toasts.json")
        else:
            drive.MONITOR = object()
            drive.MONITOR_LOG = os.path.join(folder, "dbus-monitor.log")
        drive.windows_toasts = self.asked

    def asked(self):
        if self.windows:
            with open(drive.TOASTS, "w", encoding="utf-8") as handle:
                handle.write(self.lines)

    def post(self, kind, title, body, xml, actions):
        if self.windows:
            self.lines = toast(kind + str(len(self.lines) + 1), xml) + self.lines
            return
        with open(drive.MONITOR_LOG, "a", encoding="utf-8") as handle:
            handle.write(bus_call(title, body, actions))


class DriveTests(unittest.TestCase):
    """The steps, on the answers chatd gives and on what the system shows. The reminder a build
    from before the fix posts makes the driver fail; the one the fix posts makes it pass."""

    # (title, body, the toast's XML, the actions of the bus call)
    message_locked = ("New message", "", LOCKED_MESSAGE, READ_ACTIONS)
    reminder_fixed = ("New message", "", LOCKED_REMINDER, "")
    reminder_leaking = ("Grace Ombra", drive.TEXT, LEAKING_REMINDER, "")
    message_unlocked = ("Grace Ombra", drive.TEXT, UNLOCKED_MESSAGE, REPLY_ACTIONS)

    CHECKS = [
        "Grace's message is notified with only New message and no reply",
        "the reminder's notification says only New message, with no sender and no text",
    ]

    def steps(self, windows, message, reminder):
        """The driver's steps as (words, ok), on a chatd and a system standing in for the real
        ones."""
        saved = (drive.step, drive.windows_toasts, drive.TOASTS, drive.MONITOR)
        with tempfile.TemporaryDirectory() as folder:
            control = os.path.join(folder, "signal.ctl")
            open(control, "w", encoding="utf-8").close()
            system = System(windows, folder)
            steps = []
            drive.step = lambda words, ok: steps.append((words, ok))
            try:
                drive.drive(FakeChatd(control, system, message, reminder), control)
            finally:
                drive.step, drive.windows_toasts, drive.TOASTS, drive.MONITOR = saved
        return steps

    def failed(self, steps):
        return [words for words, ok in steps if not ok]

    def passed(self):
        """Every step, in order, when all pass."""
        return [
            "chatd answers its status",
            "Signal is connected",
            "the fake's group is known",
            "Grace's message is stored",
            "a notification for the message is posted",
            self.CHECKS[0],
            "a reminder is set on the message, %d seconds ahead" % drive.AHEAD,
            "the reminder waits in the store",
            "a notification for the reminder is posted",
            self.CHECKS[1],
            "the reminder is taken out of the store once it has fired",
        ]

    def test_on_windows_the_reminder_a_build_before_the_fix_posts_fails_the_driver(self):
        steps = self.steps(windows=True, message=self.message_locked, reminder=self.reminder_leaking)
        self.assertEqual(self.failed(steps), [self.CHECKS[1] + " (it showed: Grace Ombra / the door code is 4711)"])

    def test_on_linux_the_reminder_a_build_before_the_fix_posts_fails_the_driver(self):
        steps = self.steps(windows=False, message=self.message_locked, reminder=self.reminder_leaking)
        self.assertEqual(self.failed(steps), [self.CHECKS[1] + " (it showed: Grace Ombra / the door code is 4711)"])

    def test_on_windows_the_reminder_the_fix_posts_passes_the_driver(self):
        steps = self.steps(windows=True, message=self.message_locked, reminder=self.reminder_fixed)
        self.assertEqual([words for words, _ in steps], self.passed())
        self.assertEqual(self.failed(steps), [])

    def test_on_linux_the_reminder_the_fix_posts_passes_the_driver(self):
        steps = self.steps(windows=False, message=self.message_locked, reminder=self.reminder_fixed)
        self.assertEqual([words for words, _ in steps], self.passed())
        self.assertEqual(self.failed(steps), [])

    def test_without_the_lock_in_force_the_message_itself_fails_the_driver(self):
        for windows in (True, False):
            steps = self.steps(windows=windows, message=self.message_unlocked, reminder=self.reminder_leaking)
            self.assertEqual(self.failed(steps), [
                self.CHECKS[0] + " (it showed: Grace Ombra / the door code is 4711 (it offers a reply))",
                self.CHECKS[1] + " (it showed: Grace Ombra / the door code is 4711)",
            ], "windows" if windows else "linux")


if __name__ == "__main__":
    unittest.main()
