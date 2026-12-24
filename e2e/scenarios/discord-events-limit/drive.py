#!/usr/bin/env python3
"""Open two channels of a Discord server while messages arrive in another one."""
import csv
import io
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time
from contextlib import contextmanager

import pyautogui

from fixture import TOKEN, discord_fixture

out = Path(os.environ['E2E_OUT'])
t0 = float(os.environ['E2E_T0'])
modifier = 'command' if sys.argv[1] == 'macos' else 'ctrl'
scale = (1, 1)


def read_screen(name):
    global scale
    path = out / (name + '.png')
    image = pyautogui.screenshot()
    image.save(path)
    width, height = pyautogui.size()
    scale = (width / image.width, height / image.height)
    ocr = subprocess.run(['tesseract', str(path), 'stdout', 'tsv'], check=True,
                         capture_output=True, text=True, encoding='utf-8')
    rows = csv.DictReader(io.StringIO(ocr.stdout), delimiter='\t')
    lines = {}
    for word in rows:
        if word['text'].strip():
            key = tuple(word[field] for field in ('block_num', 'par_num', 'line_num'))
            lines.setdefault(key, []).append(word)
    return path, list(lines.values())


def find(lines, words):
    wanted = words.lower().split()
    for line in lines:
        tokens = [word['text'].lower().strip('.,…:').removeprefix('https://') for word in line]
        for index in range(len(line) - len(wanted) + 1):
            last = index + len(wanted)
            if tokens[index:last] == wanted:
                start, end = line[index], line[last - 1]
                x = (int(start['left']) + int(end['left']) + int(end['width'])) // 2
                y = int(start['top']) + int(start['height']) // 2
                return round(x * scale[0]), round(y * scale[1])
    return None


def step(name, ok, path):
    with (out / 'steps.jsonl').open('a', encoding='utf-8') as steps:
        steps.write(json.dumps(dict(t=round(time.time() - t0, 2), step=name,
                                    ok=ok, shot=path.name)) + '\n')
    if not ok:
        raise RuntimeError(name)


def expect(name, present, absent=()):
    deadline = time.monotonic() + 15
    while True:
        path, lines = read_screen(name)
        ok = all(find(lines, text) for text in present) and not any(find(lines, text) for text in absent)
        if ok or time.monotonic() >= deadline:
            step(name, bool(ok), path)
            return path, lines
        time.sleep(0.4)


def jump(name, place, words):
    pyautogui.hotkey(modifier, 'k')
    time.sleep(1)
    pyautogui.write(place, interval=0.05)
    time.sleep(1.5)
    pyautogui.press('enter')
    expect(name, words)


def drive(discord):
    # A channel opened once hears every later message, wherever the person goes next.
    jump('01-busy-channel-was-opened', 'market', ['The market is open'])
    jump('02-server-is-on-screen', 'Wave Server', ['harbor', 'lantern'])
    jump('03-first-channel-shows-its-messages', 'harbor', ['The harbor is quiet', 'lantern'])
    for number in range(1, 41):
        discord.busy_message(number)
        time.sleep(0.5)
    expect('04-messages-arrived-in-another-server', ['The harbor is quiet'])
    jump('05-second-channel-shows-its-messages', 'lantern', ['The lantern is lit'])
    path, _ = read_screen('06-events-were-asked-for-once')
    print('events asked for', discord.asked, 'times')
    step('06-events-were-asked-for-once', discord.asked == 1, path)


@contextmanager
def launch(binary, env, log_name, hidden=False):
    options = {}
    if hidden and sys.platform == 'win32':
        options['creationflags'] = subprocess.CREATE_NO_WINDOW
    with (out / log_name).open('w', encoding='utf-8') as log:
        process = subprocess.Popen([str(binary)], env=env, stdout=log, stderr=subprocess.STDOUT,
                                   **options)
        try:
            yield process
        finally:
            if process.poll() is None:
                process.terminate()
                try:
                    process.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.wait()


def main():
    out.mkdir(parents=True, exist_ok=True)
    (out / 'steps.jsonl').write_text('', encoding='utf-8')
    app = Path(os.environ['E2E_APP_DIR'])
    if sys.argv[1] == 'macos':
        app = app / 'Contents' / 'MacOS'
    suffix = '.exe' if sys.argv[1] == 'windows' else ''
    scratch = '/tmp' if sys.argv[1] == 'macos' else None
    with discord_fixture() as discord, tempfile.TemporaryDirectory(prefix='events-', dir=scratch) as data:
        port = discord.server_port
        env = dict(os.environ, TINYCLIENT_DIR=data,
                   TINYCLIENT_SESSION_DISCORD=json.dumps({'token': TOKEN}),
                   TINYCLIENT_DISCORD_API=f'http://127.0.0.1:{port}',
                   TINYCLIENT_DISCORD_GATEWAY=f'ws://127.0.0.1:{port}/?encoding=json&v=9',
                   TINYCLIENT_DISCORD_CDN=f'http://127.0.0.1:{port}/media')
        with launch(app / ('chatd' + suffix), env, 'chatd.log', hidden=True):
            with launch(app / ('tinyclient' + suffix), env, 'app.log') as process:
                (out / 'app.pid').write_text(str(process.pid), encoding='utf-8')
                expect('00-discord-connected', ['Wave Chat'])
                drive(discord)


if __name__ == '__main__':
    try:
        main()
    except Exception as error:
        print(error, file=sys.stderr)
        sys.exit(1)
